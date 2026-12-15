use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use opendyv_protocol::{DEFAULT_TBO_PRIMARY_URL, DEFAULT_USAGE_URL};

use crate::target::{TargetError, check_credential_target, credential_http_client};
use crate::{AuthError, Credentials};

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

pub struct BackendClient {
    http: reqwest::Client,
    tbo_primary_url: Url,
    usage_url: Url,
}

impl BackendClient {
    pub fn new() -> Result<Self, AuthError> {
        let tbo_primary_url = Url::parse(DEFAULT_TBO_PRIMARY_URL).map_err(|e| TargetError::Parse(e.to_string()))?;
        let usage_url = Url::parse(DEFAULT_USAGE_URL).map_err(|e| TargetError::Parse(e.to_string()))?;
        check_credential_target(&tbo_primary_url)?;
        check_credential_target(&usage_url)?;
        let http = credential_http_client(&tbo_primary_url)?;
        Ok(Self { http, tbo_primary_url, usage_url })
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
        Ok(Self { http, tbo_primary_url, usage_url })
    }

    pub fn tbo_primary_url(&self) -> &Url {
        &self.tbo_primary_url
    }

    pub fn usage_url(&self) -> &Url {
        &self.usage_url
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
        let resp = self.http.get(self.tbo_primary_url.clone()).headers(self.auth_headers(creds)?).send().await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(AuthError::Http { status: status.as_u16(), body: creds.read_error_body(resp).await? });
        }
        let body = resp.bytes().await?;
        let raw: Value = serde_json::from_slice(&body)?;
        let primary_url = raw
            .get("url")
            .or_else(|| raw.get("signaling_url"))
            .or_else(|| raw.pointer("/engine/url"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let default_model =
            raw.get("model").or_else(|| raw.get("default_model")).and_then(|v| v.as_str()).map(|s| s.to_string());

        Ok(EngineDiscovery { raw, primary_url, default_model })
    }

    /// Calls `GET https://chatgpt.com/backend-api/wham/usage` to check account plan & rate limits.
    pub async fn fetch_usage(&self, creds: &Credentials) -> Result<UsageSummary, AuthError> {
        let resp = self.http.get(self.usage_url.clone()).headers(self.auth_headers(creds)?).send().await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(AuthError::Http { status: status.as_u16(), body: creds.read_error_body(resp).await? });
        }
        let body = resp.bytes().await?;
        let raw: Value = serde_json::from_slice(&body)?;
        let plan_type = raw.get("plan_type").and_then(|v| v.as_str()).map(|s| s.to_string());
        let rate_limit_reached = raw
            .pointer("/rate_limit/limit_reached")
            .or_else(|| raw.get("rate_limit_reached"))
            .and_then(|v| v.as_bool());

        Ok(UsageSummary { raw, plan_type, rate_limit_reached })
    }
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
}
