pub mod backend;
pub mod codex;
pub mod target;

use std::fmt;
use std::time::Duration;

pub use backend::{
    BackendClient, BackendErrorKind, BackendHttpDiagnostic, DEFAULT_BACKEND_TIMEOUT, EngineDiscovery,
    MAX_BACKEND_RESPONSE_BYTES, UsageSummary, format_backend_error, sanitize_diagnostic_text,
    validate_discovered_signaling_url,
};
pub use codex::{
    AuthSource, DEFAULT_EXPIRY_LEEWAY, TokenFreshness, inspect_token_freshness, inspect_token_freshness_at,
    resolve_credentials, resolve_from_auth_file, start_codex_login,
};
pub use target::{TargetError, check_credential_target, credential_http_client, is_loopback_host};

pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct Credentials {
    pub access_token: String,
    pub account_id: Option<String>,
    pub source: AuthSource,
}

impl Credentials {
    /// Replaces the access token (and account ID, if present) in already-decoded text bound for output or logs,
    /// redacting the union of any overlapping matches in the original text without scanning replacement markers.
    pub fn redact(&self, text: &str) -> String {
        let secrets: Vec<&str> = [self.access_token.as_str(), self.account_id.as_deref().unwrap_or("")]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if secrets.is_empty() {
            return text.to_string();
        }
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for secret in secrets {
            let mut offset = 0;
            while let Some(pos) = text[offset..].find(secret) {
                let start = offset + pos;
                let end = start + secret.len();
                ranges.push((start, end));
                offset = start + text[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
        if ranges.is_empty() {
            return text.to_string();
        }
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for (start, end) in merged {
            out.push_str(&text[cursor..start]);
            out.push_str("<redacted>");
            cursor = end;
        }
        out.push_str(&text[cursor..]);
        out
    }

    /// Redacts decoded JSON keys and string values in place, so serializing the result cannot re-escape a
    /// token or account ID past the redactor.
    pub fn redact_json(&self, value: &mut serde_json::Value) {
        if self.access_token.is_empty() && self.account_id.as_deref().unwrap_or("").is_empty() {
            return;
        }
        match value {
            serde_json::Value::String(s) => *s = self.redact(s),
            serde_json::Value::Array(items) => items.iter_mut().for_each(|item| self.redact_json(item)),
            serde_json::Value::Object(map) => {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut item)| {
                        self.redact_json(&mut item);
                        (self.redact(&key), item)
                    })
                    .collect();
            }
            _ => {}
        }
    }

    /// Reads an unsuccessful response's body for an error message, withholding it whole once it passes
    /// `MAX_ERROR_BODY_BYTES` so a large body is never buffered or decoded.
    pub async fn read_error_body(&self, mut resp: reqwest::Response) -> Result<String, reqwest::Error> {
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if body.len() + chunk.len() > MAX_ERROR_BODY_BYTES {
                return Ok(format!("<body withheld, over {MAX_ERROR_BODY_BYTES} bytes>"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(self.redact_body(&body))
    }

    /// Sanitizes a raw HTTP response body for an error message. A JSON body is decoded, redacted and
    /// re-serialized; any other body is withheld, since its escapes cannot be decoded reliably.
    pub fn redact_body(&self, body: &[u8]) -> String {
        match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(mut json) => {
                self.redact_json(&mut json);
                self.redact(&json.to_string())
            }
            Err(_) => format!("<non-JSON body withheld, {} bytes>", body.len()),
        }
    }
    /// Inspects the access token's JWT `exp` claim against the current clock using `DEFAULT_EXPIRY_LEEWAY`.
    pub fn freshness(&self) -> TokenFreshness {
        inspect_token_freshness(&self.access_token)
    }

    /// Inspects the access token's JWT `exp` claim against `now_unix` and `leeway`.
    pub fn freshness_at(&self, now_unix: i64, leeway: Duration) -> TokenFreshness {
        inspect_token_freshness_at(&self.access_token, now_unix, leeway)
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("account_id", &self.account_id.as_ref().map(|_| "<redacted>"))
            .field("source", &self.source)
            .finish()
    }
}

impl fmt::Display for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "source={:?}, account_id={}, freshness={}",
            self.source,
            if self.account_id.is_some() { "<redacted>" } else { "(none)" },
            self.freshness(),
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(
        "Refusing to use Codex credentials. Rename {0} or unset the legacy variables. Account overrides require a nonblank OPENDYV_ACCESS_TOKEN."
    )]
    LegacyOverride(&'static str),
    #[error("not signed in to ChatGPT/Codex: {0}")]
    NotSignedIn(String),
    #[error("{0} Run `opendyv auth login` or `codex login` to sign in again.")]
    TokenExpired(String),
    #[error("codex CLI not found (set CODEX_CLI_PATH or install `codex`)")]
    CodexNotFound,
    #[error("codex app-server error: {0}")]
    AppServer(String),
    #[error("refused backend target: {0}")]
    InvalidTarget(#[from] TargetError),
    #[error("{}", crate::backend::BackendHttpDiagnostic::from_http(*status, body))]
    Http { status: u16, body: String },
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

impl AuthError {
    /// Returns structured diagnostic metadata when this error is an HTTP failure from the backend.
    pub fn http_diagnostic(&self) -> Option<BackendHttpDiagnostic> {
        match self {
            Self::Http { status, body } => Some(BackendHttpDiagnostic::from_http(*status, body)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> Credentials {
        Credentials { access_token: "synthetic-test-token".into(), account_id: None, source: AuthSource::EnvVar }
    }

    #[test]
    fn redacts_plain_and_json_escaped_tokens() {
        assert_eq!(creds().redact("echo synthetic-test-token"), "echo <redacted>");
        assert_eq!(creds().redact_body(br#"{"echo":"\u0073ynthetic-test-token"}"#), r#"{"echo":"<redacted>"}"#);
    }

    #[test]
    fn withholds_non_json_bodies() {
        let body = br#"upstream said {"echo":"\u0073ynthetic-test-token"}"#;
        assert_eq!(creds().redact_body(body), format!("<non-JSON body withheld, {} bytes>", body.len()));
        let invalid_utf8 = b"{\"echo\":\"\xff\"}";
        assert_eq!(
            creds().redact_body(invalid_utf8),
            format!("<non-JSON body withheld, {} bytes>", invalid_utf8.len())
        );
    }

    #[test]
    fn redacts_tokens_that_json_would_re_escape() {
        let creds = Credentials { access_token: r#"tok"en\x"#.into(), ..creds() };
        let body = br#"{"tok\"en\\x":["Bearer tok\"en\\x"]}"#;
        assert_eq!(creds.redact_body(body), r#"{"<redacted>":["Bearer <redacted>"]}"#);
    }

    #[test]
    fn credentials_debug_and_display_never_disclose_token_or_claims() {
        use base64::Engine;

        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"exp":4102444800,"secret":"synthetic-secret-claim-value"}"#);
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("synthetic_sig_value");
        let jwt = format!("{header}.{payload}.{sig}");
        let creds = Credentials {
            access_token: jwt.clone(),
            account_id: Some("acct_synthetic".into()),
            source: AuthSource::EnvVar,
        };

        let debug = format!("{creds:?}");
        let display = format!("{creds}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(display.contains("valid (expires in "), "{display}");
        for output in [&debug, &display] {
            assert!(!output.contains(&jwt), "leaked JWT: {output}");
            assert!(!output.contains(&payload), "leaked payload b64: {output}");
            assert!(!output.contains(&sig), "leaked sig: {output}");
            assert!(!output.contains("synthetic-secret-claim-value"), "leaked claim: {output}");
        }

        let opaque = Credentials { access_token: "synthetic-opaque-secret".into(), ..creds };
        let opaque_debug = format!("{opaque:?}");
        let opaque_display = format!("{opaque}");
        assert!(!opaque_debug.contains("synthetic-opaque-secret"));
        assert!(!opaque_display.contains("synthetic-opaque-secret"));
        assert!(!opaque_debug.contains("acct_synthetic"));
        assert!(!opaque_display.contains("acct_synthetic"));
        assert!(opaque_display.contains("non-JWT token"), "{opaque_display}");

        // Even if an access token is accidentally placed in `account_id`, neither formatter leaks it.
        let mispopulated =
            Credentials { access_token: jwt.clone(), account_id: Some(jwt.clone()), source: AuthSource::EnvVar };
        let mis_debug = format!("{mispopulated:?}");
        let mis_display = format!("{mispopulated}");
        assert!(!mis_debug.contains(&jwt), "Debug leaked mispopulated account_id: {mis_debug}");
        assert!(!mis_display.contains(&jwt), "Display leaked mispopulated account_id: {mis_display}");
    }

    #[test]
    fn redacts_account_id_and_overlapping_secrets_without_corrupting_placeholder() {
        let creds = Credentials {
            access_token: "tok-prefix-acct-synthetic".into(),
            account_id: Some("acct-synthetic".into()),
            source: AuthSource::EnvVar,
        };
        assert_eq!(
            creds.redact("token=tok-prefix-acct-synthetic account=acct-synthetic"),
            "token=<redacted> account=<redacted>"
        );
        assert_eq!(
            creds.redact_body(br#"{"acct":"acct-synthetic","tok":"\u0074ok-prefix-acct-synthetic"}"#),
            r#"{"acct":"<redacted>","tok":"<redacted>"}"#
        );

        // Even if a secret is a substring of "<redacted>", single-pass replacement must not re-match placeholder text.
        let tricky = Credentials {
            access_token: "synthetic-token".into(),
            account_id: Some("red".into()),
            source: AuthSource::EnvVar,
        };
        assert_eq!(tricky.redact("a synthetic-token b red c"), "a <redacted> b <redacted> c");

        // Partially overlapping account_id + access_token must redact the full union so no token suffix leaks.
        let overlapping = Credentials {
            access_token: "123secret-token".into(),
            account_id: Some("acct123".into()),
            source: AuthSource::EnvVar,
        };
        let redacted = overlapping.redact("prefix acct123secret-token suffix");
        assert_eq!(redacted, "prefix <redacted> suffix");
        assert!(!redacted.contains("secret-token"));
        assert!(!redacted.contains("acct123"));
    }
}
