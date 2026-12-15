use std::fmt;
use std::io;
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use opendyv_protocol::{DEFAULT_TBO_PRIMARY_URL, DEFAULT_USAGE_URL};

use crate::target::{TargetError, check_credential_target, credential_http_client, is_loopback_host};
use crate::{AuthError, Credentials};

const MAX_DIAGNOSTIC_DETAIL_CHARS: usize = 512;
pub const MAX_BACKEND_RESPONSE_BYTES: usize = 256 * 1024;
pub const DEFAULT_BACKEND_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendErrorKind {
    /// HTTP 401 Unauthorized: missing, invalid, or expired credentials.
    Unauthorized,
    /// HTTP 403 Forbidden: missing Skydive entitlement, plan restriction, or account mismatch.
    Forbidden,
    /// HTTP 429 Too Many Requests: rate limit or usage quota reached.
    RateLimited,
    /// Any other non-success HTTP status.
    HttpStatus(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendHttpDiagnostic {
    pub status: u16,
    pub kind: BackendErrorKind,
    pub summary: &'static str,
    pub hint: &'static str,
    /// Already-redacted, control-char-sanitized server detail.
    pub detail: String,
}

impl BackendHttpDiagnostic {
    /// Classifies an HTTP failure status and extracts a concise, display-safe detail from an
    /// already-redacted error body (such as `AuthError::Http::body` or
    /// `TransceiverError::SignalingRejected::body`).
    pub fn from_http(status: u16, redacted_body: &str) -> Self {
        let (kind, summary, hint) = match status {
            401 => (
                BackendErrorKind::Unauthorized,
                "authentication failed (token invalid or expired)",
                "Run `opendyv auth login` or `codex login` (or update OPENDYV_ACCESS_TOKEN) to re-authenticate.",
            ),
            403 => (
                BackendErrorKind::Forbidden,
                "access denied (missing Skydive entitlement or workspace/account mismatch)",
                "Verify that your ChatGPT plan or workspace has Skydive access (run `opendyv probe`) and check OPENDYV_ACCOUNT_ID.",
            ),
            429 => (
                BackendErrorKind::RateLimited,
                "rate limit or usage quota reached",
                "Wait before retrying, or run `opendyv probe` to inspect your plan and rate-limit status.",
            ),
            other => (
                BackendErrorKind::HttpStatus(other),
                "backend request failed",
                "Check network connectivity and run `opendyv probe` for backend diagnostics.",
            ),
        };
        let detail = extract_redacted_detail(redacted_body);
        Self { status, kind, summary, hint, detail }
    }

    /// Redacts `body` with `creds` (including JSON-escaped values) before classifying and formatting
    /// the HTTP diagnostic.
    pub fn from_http_redacted(creds: &Credentials, status: u16, body: &str) -> Self {
        let redacted = match serde_json::from_str::<Value>(body) {
            Ok(mut json) => {
                creds.redact_json(&mut json);
                creds.redact(&json.to_string())
            }
            Err(_) => creds.redact(body),
        };
        let mut diag = Self::from_http(status, &redacted);
        diag.detail = creds.redact(&diag.detail);
        diag
    }

    /// Returns true for HTTP 401, 403, and 429 rejections where the user should act on
    /// authentication, entitlement, or rate-limit guidance rather than retrying silently.
    pub fn is_actionable_rejection(&self) -> bool {
        matches!(
            self.kind,
            BackendErrorKind::Unauthorized | BackendErrorKind::Forbidden | BackendErrorKind::RateLimited
        )
    }
}

impl fmt::Display for BackendHttpDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            BackendErrorKind::Unauthorized | BackendErrorKind::Forbidden | BackendErrorKind::RateLimited => {
                let status_label = match self.status {
                    401 => "401 Unauthorized",
                    403 => "403 Forbidden",
                    429 => "429 Too Many Requests",
                    _ => unreachable!(),
                };
                if self.detail.is_empty() {
                    write!(f, "HTTP {status_label} - {}. Hint: {}", self.summary, self.hint)
                } else {
                    write!(f, "HTTP {status_label} - {}: {}. Hint: {}", self.summary, self.detail, self.hint)
                }
            }
            BackendErrorKind::HttpStatus(status) => {
                if self.detail.is_empty() {
                    write!(f, "HTTP error ({status})")
                } else {
                    write!(f, "HTTP error ({status}): {}", self.detail)
                }
            }
        }
    }
}

/// Formats an `AuthError` from a backend endpoint call with credentials defensively redacted.
pub fn format_backend_error(endpoint: &str, err: &AuthError, creds: &Credentials) -> String {
    let rendered = creds.redact(&err.to_string());
    format!("{endpoint} error: {rendered}")
}

fn extract_redacted_detail(redacted_body: &str) -> String {
    let trimmed = redacted_body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(json) = serde_json::from_str::<Value>(trimmed) {
        let candidate = [
            json.pointer("/error/message"),
            json.pointer("/detail/message"),
            json.get("detail"),
            json.get("message"),
            json.get("error"),
        ]
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(sanitize_diagnostic_text)
        .find(|s| !s.is_empty());
        if let Some(msg) = candidate {
            return truncate_chars(&msg, MAX_DIAGNOSTIC_DETAIL_CHARS);
        }
    }
    truncate_chars(&sanitize_diagnostic_text(trimmed), MAX_DIAGNOSTIC_DETAIL_CHARS)
}

/// Strips ANSI CSI escape sequences and replaces control/newline characters with spaces so untrusted
/// backend response text is safe for single-line CLI diagnostics and logs.
pub fn sanitize_diagnostic_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut prev_space = false;
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            // Drop ANSI CSI sequences (`ESC [ ... <final>`) so untrusted server text cannot inject terminal controls.
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim_end().to_string()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.char_indices();
    if let Some((idx, _)) = iter.nth(max_chars) { format!("{}...", &text[..idx]) } else { text.to_string() }
}

pub fn skydive_user_agent() -> String {
    let os = if cfg!(target_os = "linux") {
        "Linux"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Unix"
    };
    format!("Skydive/1.0 ({os}) SkydiveEvents/1")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineDiscovery {
    pub raw: Value,
    pub primary_url: Option<String>,
    pub default_model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSummary {
    pub raw: Value,
    pub plan_type: Option<String>,
    pub rate_limit_reached: Option<bool>,
}

impl UsageSummary {
    pub fn rate_limit_allowed(&self) -> Option<bool> {
        self.raw.pointer("/rate_limit/allowed").and_then(|v| v.as_bool())
    }

    pub fn is_rate_limited(&self) -> bool {
        self.rate_limit_reached == Some(true) || self.rate_limit_allowed() == Some(false)
    }

    /// Returns true only when the response affirmatively indicates usage is within rate limits.
    pub fn is_within_rate_limit(&self) -> bool {
        !self.is_rate_limited() && (self.rate_limit_reached == Some(false) || self.rate_limit_allowed() == Some(true))
    }

    pub fn primary_used_percent(&self) -> Option<u64> {
        self.raw.pointer("/rate_limit/primary_window/used_percent").and_then(json_u64_rounded)
    }

    pub fn reset_after_seconds(&self) -> Option<u64> {
        [
            self.raw.pointer("/rate_limit/primary_window/reset_after_seconds"),
            self.raw.pointer("/rate_limit/reset_after_seconds"),
        ]
        .into_iter()
        .flatten()
        .find_map(json_u64_rounded)
    }

    pub fn has_credits(&self) -> Option<bool> {
        self.raw.pointer("/credits/has_credits").and_then(|v| v.as_bool())
    }

    pub fn unlimited_credits(&self) -> Option<bool> {
        self.raw.pointer("/credits/unlimited").and_then(|v| v.as_bool())
    }
}

fn json_u64_rounded(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n.round() as u64))
}

pub struct BackendClient {
    http: reqwest::Client,
    tbo_primary_url: Url,
    usage_url: Url,
    timeout: Duration,
}

impl BackendClient {
    pub fn new() -> Result<Self, AuthError> {
        let tbo_primary_url = Url::parse(DEFAULT_TBO_PRIMARY_URL).map_err(|e| TargetError::Parse(e.to_string()))?;
        let usage_url = Url::parse(DEFAULT_USAGE_URL).map_err(|e| TargetError::Parse(e.to_string()))?;
        check_credential_target(&tbo_primary_url)?;
        check_credential_target(&usage_url)?;
        let http = credential_http_client(&tbo_primary_url)?;
        Ok(Self { http, tbo_primary_url, usage_url, timeout: DEFAULT_BACKEND_TIMEOUT })
    }

    /// Targets `<base>/tbo/primary` and `<base>/wham/usage`, where the production base is
    /// `https://chatgpt.com/backend-api`. A plain `http://` base must name a loopback host.
    pub fn with_base_url(base: &str) -> Result<Self, AuthError> {
        let base = Url::parse(base.trim()).map_err(|e| TargetError::Parse(e.to_string()))?;
        check_credential_target(&base)?;
        if base.query().is_some() || base.fragment().is_some() {
            return Err(TargetError::QueryOrFragment.into());
        }
        let tbo_primary_url = join_path(&base, &["tbo", "primary"])?;
        let usage_url = join_path(&base, &["wham", "usage"])?;
        let http = credential_http_client(&base)?;
        Ok(Self { http, tbo_primary_url, usage_url, timeout: DEFAULT_BACKEND_TIMEOUT })
    }

    /// Overrides the end-to-end deadline (request send through body completion) for backend calls.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn tbo_primary_url(&self) -> &Url {
        &self.tbo_primary_url
    }

    pub fn usage_url(&self) -> &Url {
        &self.usage_url
    }

    async fn get_json(&self, url: &Url, creds: &Credentials) -> Result<Value, AuthError> {
        let headers = self.auth_headers(creds)?;
        let started = tokio::time::Instant::now();
        let remaining = || self.timeout.saturating_sub(started.elapsed());
        let resp = tokio::time::timeout(remaining(), self.http.get(url.clone()).headers(headers).send())
            .await
            .map_err(|_| AuthError::Io(io::Error::new(io::ErrorKind::TimedOut, "backend request timed out")))?
            .map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        if !status.is_success() {
            let body = match tokio::time::timeout(remaining(), creds.read_error_body(resp)).await {
                Ok(Ok(body)) => body,
                Ok(Err(_)) | Err(_) => "<error body unreadable>".to_string(),
            };
            return Err(AuthError::Http { status: status.as_u16(), body });
        }
        let body = tokio::time::timeout(remaining(), read_bounded_body(resp, MAX_BACKEND_RESPONSE_BYTES))
            .await
            .map_err(|_| AuthError::Io(io::Error::new(io::ErrorKind::TimedOut, "backend request timed out")))??;
        let raw: Value = serde_json::from_slice(&body)?;
        Ok(raw)
    }

    fn auth_headers(&self, creds: &Credentials) -> Result<HeaderMap, AuthError> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&skydive_user_agent()).unwrap_or_else(|_| HeaderValue::from_static("Skydive/1.0")),
        );
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", creds.access_token))
                .map_err(|e| AuthError::NotSignedIn(format!("invalid token header: {e}")))?,
        );
        headers.insert(HeaderName::from_static("oai-client-version"), HeaderValue::from_static("26.1213.1002518"));
        headers.insert(HeaderName::from_static("x-openai-product-sku"), HeaderValue::from_static("skydive"));
        if let Some(acct) = &creds.account_id
            && let Ok(val) = HeaderValue::from_str(acct)
        {
            headers.insert(HeaderName::from_static("chatgpt-account-id"), val);
        }
        Ok(headers)
    }

    /// Calls `GET https://chatgpt.com/backend-api/tbo/primary` to inspect Skydive engine/dot assignment.
    pub async fn fetch_tbo_primary(&self, creds: &Credentials) -> Result<EngineDiscovery, AuthError> {
        let raw = self.get_json(&self.tbo_primary_url, creds).await?;
        let primary_url = [raw.get("url"), raw.get("signaling_url"), raw.pointer("/engine/url")]
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(|s| s.to_string());
        let default_model = [
            raw.get("model"),
            raw.get("default_model"),
            raw.pointer("/engine/model"),
            raw.pointer("/engine/default_model"),
        ]
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(|s| s.to_string());

        Ok(EngineDiscovery { raw, primary_url, default_model })
    }

    /// Calls `GET https://chatgpt.com/backend-api/wham/usage` to check account plan & rate limits.
    pub async fn fetch_usage(&self, creds: &Credentials) -> Result<UsageSummary, AuthError> {
        let raw = self.get_json(&self.usage_url, creds).await?;
        let plan_type = [raw.get("plan_type"), raw.pointer("/account/plan_type")]
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(|s| s.to_string());
        let rate_limit_reached = [raw.pointer("/rate_limit/limit_reached"), raw.get("rate_limit_reached")]
            .into_iter()
            .flatten()
            .find_map(|v| v.as_bool());

        Ok(UsageSummary { raw, plan_type, rate_limit_reached })
    }
}

async fn read_bounded_body(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, AuthError> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(AuthError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("backend response exceeded {max_bytes} bytes"),
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Validates a signaling URL returned by `tbo/primary` against the backend URL that returned it.
///
/// Prevents a discovery response from redirecting credentials to an unapproved host or downgrading
/// a non-loopback backend to plain HTTP. Returns the validated origin (`scheme://host[:port]`) for
/// safe logging without exposing path or query components.
pub fn validate_discovered_signaling_url(raw: &str, backend_url: &Url) -> Result<String, String> {
    let trimmed = raw.trim();
    let rewritten = if let Some(rest) = trimmed.strip_prefix("https+skydive-v1://") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http+skydive-v1://") {
        format!("http://{rest}")
    } else {
        trimmed.to_string()
    };
    let discovered = Url::parse(&rewritten).map_err(|e| format!("invalid signaling URL: {e}"))?;
    check_credential_target(&discovered).map_err(|e| format!("disallowed signaling target: {e}"))?;

    let same_origin = discovered.origin() == backend_url.origin();
    let allowed = if is_loopback_host(backend_url) {
        same_origin
    } else if discovered.scheme() != "https" {
        return Err(format!(
            "non-loopback backend returned a non-HTTPS signaling URL ({}); refusing to send credentials over plain HTTP",
            discovered.scheme()
        ));
    } else {
        same_origin || (is_official_chatgpt_origin(backend_url) && is_approved_skydive_origin(&discovered))
    };

    if !allowed {
        return Err(format!(
            "discovered signaling origin '{}' is not allowed for backend '{}' (pass --signaling-url to target another host explicitly)",
            discovered.origin().ascii_serialization(),
            backend_url.origin().ascii_serialization(),
        ));
    }

    Ok(discovered.origin().ascii_serialization())
}

fn is_official_chatgpt_origin(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && matches!(url.host(), Some(url::Host::Domain(domain)) if domain.eq_ignore_ascii_case("chatgpt.com"))
}

fn is_approved_skydive_origin(url: &Url) -> bool {
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        return false;
    }
    let Some(url::Host::Domain(domain)) = url.host() else {
        return false;
    };
    let lower = domain.to_ascii_lowercase();
    lower == "chatgpt.com"
        || lower.strip_suffix(".chatgpt.com").is_some_and(|prefix| !prefix.is_empty() && !prefix.ends_with('.'))
        || lower.strip_suffix(".openai.com").is_some_and(|prefix| !prefix.is_empty() && !prefix.ends_with('.'))
}

fn join_path(base: &Url, segments: &[&str]) -> Result<Url, TargetError> {
    let mut url = base.clone();
    url.path_segments_mut().map_err(|()| TargetError::MissingHost)?.pop_if_empty().extend(segments);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::AuthSource;

    fn synthetic_creds() -> Credentials {
        Credentials {
            access_token: "synthetic-test-token".into(),
            account_id: Some("acct-synthetic".into()),
            source: AuthSource::EnvVar,
        }
    }

    async fn serve_once(listener: TcpListener, status: &'static str, body: &'static str) -> String {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        String::from_utf8(request).unwrap()
    }

    #[test]
    fn default_client_targets_production() {
        let client = BackendClient::new().unwrap();
        assert_eq!(client.tbo_primary_url().as_str(), DEFAULT_TBO_PRIMARY_URL);
        assert_eq!(client.usage_url().as_str(), DEFAULT_USAGE_URL);
    }

    #[test]
    fn base_url_derives_both_endpoints() {
        for base in ["https://lab.example.test/backend-api", "https://lab.example.test/backend-api/"] {
            let client = BackendClient::with_base_url(base).unwrap();
            assert_eq!(client.tbo_primary_url().as_str(), "https://lab.example.test/backend-api/tbo/primary");
            assert_eq!(client.usage_url().as_str(), "https://lab.example.test/backend-api/wham/usage");
        }
    }

    #[test]
    fn plain_http_override_is_refused_for_non_loopback_host() {
        let err = BackendClient::with_base_url("http://chatgpt.com/backend-api").err().unwrap();
        assert!(
            matches!(&err, AuthError::InvalidTarget(TargetError::PlainHttpNonLoopback(host)) if host == "chatgpt.com"),
            "{err}"
        );
    }

    #[test]
    fn override_with_query_or_fragment_is_refused() {
        for base in ["https://lab.example.test/backend-api?x=1", "https://lab.example.test/backend-api#x"] {
            let err = BackendClient::with_base_url(base).err().unwrap();
            assert!(matches!(err, AuthError::InvalidTarget(TargetError::QueryOrFragment)), "{base}");
        }
    }

    #[tokio::test]
    async fn client_calls_overridden_loopback_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server = tokio::spawn(serve_once(
            listener,
            "200 OK",
            r#"{"url":"https+skydive-v1://127.0.0.1/realtime/sd","model":"synthetic"}"#,
        ));

        let client = BackendClient::with_base_url(&base).unwrap();
        let engine = client.fetch_tbo_primary(&synthetic_creds()).await.unwrap();
        let request = server.await.unwrap();

        assert!(request.starts_with("GET /backend-api/tbo/primary HTTP/1.1\r\n"), "{request}");
        assert!(request.to_ascii_lowercase().contains("authorization: bearer synthetic-test-token\r\n"));
        assert_eq!(engine.primary_url.as_deref(), Some("https+skydive-v1://127.0.0.1/realtime/sd"));
        assert_eq!(engine.default_model.as_deref(), Some("synthetic"));
    }

    #[tokio::test]
    async fn echoed_token_is_redacted_from_http_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server =
            tokio::spawn(serve_once(listener, "403 Forbidden", r#"{"echo":"Bearer \u0073ynthetic-test-token"}"#));
        let err = BackendClient::with_base_url(&base).unwrap().fetch_usage(&synthetic_creds()).await.unwrap_err();
        server.await.unwrap();
        let shown = err.to_string();
        assert!(matches!(err, AuthError::Http { status: 403, .. }), "{shown}");
        assert!(shown.contains("Bearer <redacted>") && !shown.contains("synthetic-test-token"), "{shown}");
    }

    #[tokio::test]
    async fn oversized_error_body_is_withheld() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let body: &'static str =
            Box::leak(format!("[\"{}\"]", "x".repeat(crate::MAX_ERROR_BODY_BYTES)).into_boxed_str());
        let server = tokio::spawn(serve_once(listener, "500 Internal Server Error", body));
        let err = BackendClient::with_base_url(&base).unwrap().fetch_usage(&synthetic_creds()).await.unwrap_err();
        let _ = server.await;
        assert!(err.to_string().contains("<body withheld, over 65536 bytes>"), "{err}");
    }

    #[tokio::test]
    async fn usage_parses_untouched_when_token_matches_json_syntax() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server =
            tokio::spawn(serve_once(listener, "200 OK", r#"{"plan_type":"synthetic","rate_limit_reached":false}"#));
        let creds = Credentials { access_token: "false".into(), ..synthetic_creds() };
        let usage = BackendClient::with_base_url(&base).unwrap().fetch_usage(&creds).await.unwrap();
        server.await.unwrap();
        assert_eq!(usage.rate_limit_reached, Some(false));
    }

    #[tokio::test]
    async fn usage_calls_overridden_loopback_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://localhost:{}/backend-api/", listener.local_addr().unwrap().port());
        let server =
            tokio::spawn(serve_once(listener, "200 OK", r#"{"plan_type":"synthetic","rate_limit_reached":false}"#));

        let client = BackendClient::with_base_url(&base).unwrap();
        let usage = client.fetch_usage(&synthetic_creds()).await.unwrap();
        let request = server.await.unwrap();

        assert!(request.starts_with("GET /backend-api/wham/usage HTTP/1.1\r\n"), "{request}");
        assert_eq!(usage.plan_type.as_deref(), Some("synthetic"));
        assert_eq!(usage.rate_limit_reached, Some(false));
    }

    #[tokio::test]
    async fn classifies_http_401_403_429_with_actionable_redacted_hints() {
        let creds = synthetic_creds();
        let cases = [
            (
                "401 Unauthorized",
                401u16,
                BackendErrorKind::Unauthorized,
                r#"{"error":{"message":"expired token \u0073ynthetic-test-token for acct-synthetic"}}"#,
                "opendyv auth login",
            ),
            (
                "403 Forbidden",
                403u16,
                BackendErrorKind::Forbidden,
                r#"{"error":{"message":"workspace acct-synthetic lacks entitlement"}}"#,
                "OPENDYV_ACCOUNT_ID",
            ),
            (
                "429 Too Many Requests",
                429u16,
                BackendErrorKind::RateLimited,
                r#"{"detail":"rate limit exceeded for synthetic-test-token"}"#,
                "Wait before retrying",
            ),
        ];

        for (http_status, code, expected_kind, body, expected_hint) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
            let server = tokio::spawn(serve_once(listener, http_status, body));

            let err = BackendClient::with_base_url(&base).unwrap().fetch_tbo_primary(&creds).await.unwrap_err();
            server.await.unwrap();

            let diag = err.http_diagnostic().expect("expected HTTP diagnostic");
            assert_eq!(diag.status, code);
            assert_eq!(diag.kind, expected_kind);
            assert!(diag.is_actionable_rejection());

            let rendered = format_backend_error("tbo/primary", &err, &creds);
            assert!(rendered.contains(&code.to_string()), "{rendered}");
            assert!(rendered.contains(expected_hint), "missing hint {expected_hint:?} in {rendered}");
            assert!(rendered.contains("<redacted>"), "{rendered}");
            assert!(!rendered.contains("synthetic-test-token"), "leaked access token: {rendered}");
            assert!(!rendered.contains("acct-synthetic"), "leaked account_id: {rendered}");
        }

        let server_err = BackendHttpDiagnostic::from_http(500, r#"{"error":{"message":"internal"}}"#);
        assert_eq!(server_err.kind, BackendErrorKind::HttpStatus(500));
        assert!(!server_err.is_actionable_rejection());
    }

    #[test]
    fn extract_detail_handles_nested_and_sanitizes_control_chars() {
        let diag = BackendHttpDiagnostic::from_http(
            403,
            r#"{"detail":{"code":"forbidden"},"message":"access\n\u001b[31mdenied\u001b[0m\there"}"#,
        );
        assert_eq!(diag.detail, "access denied here");

        let long_msg = "é".repeat(MAX_DIAGNOSTIC_DETAIL_CHARS + 20);
        let body = serde_json::json!({ "message": long_msg }).to_string();
        let truncated = BackendHttpDiagnostic::from_http(429, &body);
        assert!(truncated.detail.ends_with("..."));
        assert_eq!(truncated.detail.chars().count(), MAX_DIAGNOSTIC_DETAIL_CHARS + 3);
    }

    #[test]
    fn from_http_redacted_redacts_json_escaped_token_and_preserves_withheld_notice() {
        let creds = synthetic_creds();
        let diag = BackendHttpDiagnostic::from_http_redacted(
            &creds,
            401,
            r#"{"error":{"message":"Bearer \u0073ynthetic-test-token acct-synthetic"}}"#,
        );
        assert_eq!(diag.detail, "Bearer <redacted> <redacted>");
        assert!(!diag.to_string().contains("synthetic-test-token"));
        assert!(!diag.to_string().contains("acct-synthetic"));

        let withheld = BackendHttpDiagnostic::from_http_redacted(&creds, 403, "<non-JSON body withheld, 42 bytes>");
        assert_eq!(withheld.detail, "<non-JSON body withheld, 42 bytes>");
    }

    #[tokio::test]
    async fn tbo_primary_ignores_blank_fields_and_reads_nested_engine_model() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server = tokio::spawn(serve_once(
            listener,
            "200 OK",
            r#"{"url":"   ","model":null,"engine":{"url":"https+skydive-v1://lab.example.test/realtime/sd","default_model":"synthetic-nested"}}"#,
        ));

        let engine = BackendClient::with_base_url(&base).unwrap().fetch_tbo_primary(&synthetic_creds()).await.unwrap();
        server.await.unwrap();

        assert_eq!(engine.primary_url.as_deref(), Some("https+skydive-v1://lab.example.test/realtime/sd"));
        assert_eq!(engine.default_model.as_deref(), Some("synthetic-nested"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server = tokio::spawn(serve_once(listener, "200 OK", r#"{"url":"   ","model":""}"#));

        let blank = BackendClient::with_base_url(&base).unwrap().fetch_tbo_primary(&synthetic_creds()).await.unwrap();
        server.await.unwrap();

        assert_eq!(blank.primary_url, None);
        assert_eq!(blank.default_model, None);
    }

    #[test]
    fn usage_summary_helpers_extract_rate_limit_and_credits() {
        let usage = UsageSummary {
            raw: serde_json::json!({
                "plan_type": "pro",
                "rate_limit": {
                    "allowed": false,
                    "limit_reached": false,
                    "reset_after_seconds": 600,
                    "primary_window": { "used_percent": 99.6, "reset_after_seconds": null }
                },
                "credits": { "has_credits": true, "unlimited": false }
            }),
            plan_type: Some("pro".into()),
            rate_limit_reached: Some(false),
        };
        assert_eq!(usage.rate_limit_allowed(), Some(false));
        assert!(usage.is_rate_limited());
        assert!(!usage.is_within_rate_limit());
        assert_eq!(usage.primary_used_percent(), Some(100));
        assert_eq!(usage.reset_after_seconds(), Some(600));
        assert_eq!(usage.has_credits(), Some(true));
        assert_eq!(usage.unlimited_credits(), Some(false));

        let unknown = UsageSummary {
            raw: serde_json::json!({"plan_type": "pro"}),
            plan_type: Some("pro".into()),
            rate_limit_reached: None,
        };
        assert!(!unknown.is_rate_limited());
        assert!(!unknown.is_within_rate_limit());

        let healthy = UsageSummary {
            raw: serde_json::json!({"plan_type": "pro", "rate_limit": {"limit_reached": false}}),
            plan_type: Some("pro".into()),
            rate_limit_reached: Some(false),
        };
        assert!(healthy.is_within_rate_limit());
    }

    #[test]
    fn discovered_signaling_origin_policy_allows_same_or_approved_origins_only() {
        let prod = Url::parse(DEFAULT_TBO_PRIMARY_URL).unwrap();
        assert_eq!(
            validate_discovered_signaling_url("https+skydive-v1://chatgpt.com/realtime/sd", &prod).as_deref(),
            Ok("https://chatgpt.com")
        );
        assert_eq!(
            validate_discovered_signaling_url("https+skydive-v1://dot1.chatgpt.com/realtime/sd?x=1", &prod).as_deref(),
            Ok("https://dot1.chatgpt.com")
        );
        assert_eq!(
            validate_discovered_signaling_url("https://skydive.openai.com/v1/connect", &prod).as_deref(),
            Ok("https://skydive.openai.com")
        );
        for rejected in [
            "https://evil.example/realtime/sd",
            "https://evilchatgpt.com/realtime/sd",
            "https://chatgpt.com:8443/realtime/sd",
            "http://127.0.0.1:9000/realtime/sd",
            "https://user:pass@chatgpt.com/realtime/sd",
        ] {
            assert!(validate_discovered_signaling_url(rejected, &prod).is_err(), "{rejected}");
        }

        let loopback = Url::parse("http://127.0.0.1:9000/backend-api/tbo/primary").unwrap();
        assert_eq!(
            validate_discovered_signaling_url("http+skydive-v1://127.0.0.1:9000/realtime/sd", &loopback).as_deref(),
            Ok("http://127.0.0.1:9000")
        );
        assert!(validate_discovered_signaling_url("http://127.0.0.1:9001/realtime/sd", &loopback).is_err());
        assert!(validate_discovered_signaling_url("https://chatgpt.com/realtime/sd", &loopback).is_err());

        let custom = Url::parse("https://lab.example.test/backend-api/tbo/primary").unwrap();
        assert_eq!(
            validate_discovered_signaling_url("https+skydive-v1://lab.example.test/realtime/sd", &custom).as_deref(),
            Ok("https://lab.example.test")
        );
        assert!(validate_discovered_signaling_url("https://chatgpt.com/realtime/sd", &custom).is_err());
    }

    #[tokio::test]
    async fn truncated_error_body_preserves_http_status_and_hint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let response = "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"error\":";
            let _ = stream.write_all(response.as_bytes()).await;
        });

        let err = BackendClient::with_base_url(&base).unwrap().fetch_tbo_primary(&synthetic_creds()).await.unwrap_err();
        server.await.unwrap();
        let diag = err.http_diagnostic().expect("status 401 must be preserved");
        assert_eq!(diag.status, 401);
        assert_eq!(diag.kind, BackendErrorKind::Unauthorized);
        assert_eq!(diag.detail, "<error body unreadable>");
    }

    #[tokio::test]
    async fn stalled_error_body_timeout_preserves_http_status_and_hint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let response = "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"error\":";
            let _ = stream.write_all(response.as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = BackendClient::with_base_url(&base).unwrap().with_timeout(Duration::from_millis(80));
        let err = client.fetch_tbo_primary(&synthetic_creds()).await.unwrap_err();
        server.abort();
        let diag = err.http_diagnostic().expect("status 429 must be preserved on error-body timeout");
        assert_eq!(diag.status, 429);
        assert_eq!(diag.kind, BackendErrorKind::RateLimited);
        assert_eq!(diag.detail, "<error body unreadable>");
    }

    #[tokio::test]
    async fn max_duration_timeout_does_not_panic() {
        for timeout in [
            Duration::MAX,
            Duration::from_secs(u64::MAX / 2),
            Duration::from_secs(100 * 365 * 86_400),
            Duration::from_secs(366 * 86_400),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
            let server = tokio::spawn(serve_once(listener, "200 OK", r#"{"model":"synthetic"}"#));

            let client = BackendClient::with_base_url(&base).unwrap().with_timeout(timeout);
            let engine = client.fetch_tbo_primary(&synthetic_creds()).await.unwrap();
            server.await.unwrap();
            assert_eq!(engine.default_model.as_deref(), Some("synthetic"), "timeout={timeout:?}");
        }
    }

    #[tokio::test]
    async fn backend_client_enforces_timeout_and_success_body_cap() {
        // Timeout on stalled server.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let client = BackendClient::with_base_url(&base).unwrap().with_timeout(Duration::from_millis(50));
        let err = client.fetch_tbo_primary(&synthetic_creds()).await.unwrap_err();
        server.abort();
        assert!(
            matches!(&err, AuthError::Io(io_err) if io_err.kind() == io::ErrorKind::TimedOut),
            "expected TimedOut, got {err:?}"
        );

        // Oversized 200 OK body is rejected.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let big_body = format!(r#"{{"pad":"{}"}}"#, "x".repeat(MAX_BACKEND_RESPONSE_BYTES + 128));
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                big_body.len()
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(big_body.as_bytes()).await;
        });
        let err = BackendClient::with_base_url(&base).unwrap().fetch_tbo_primary(&synthetic_creds()).await.unwrap_err();
        let _ = server.await;
        assert!(
            matches!(&err, AuthError::Io(io_err) if io_err.kind() == io::ErrorKind::InvalidData),
            "expected InvalidData for oversized body, got {err:?}"
        );
    }
}
