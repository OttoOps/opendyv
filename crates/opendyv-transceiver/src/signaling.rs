use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use tracing::debug;
use url::Url;

use opendyv_auth::{Credentials, backend::skydive_user_agent, check_credential_target, credential_http_client};
use opendyv_protocol::{
    AnswerResponse, ComputerConfig, DATACHANNEL_ID, DEFAULT_SIGNALING_URL, MAX_BOOTSTRAP_BYTES, MAX_OFFER_BYTES,
    OfferRequest, OfferTransport, ProtocolError, SkydiveAppBootstrap,
};

use crate::TransceiverError;

#[derive(Debug, Clone)]
pub struct SignalingResponse {
    pub answer: AnswerResponse,
    pub cache_expires_at: Option<String>,
}

/// Normalizes `https+skydive-v1://...` into a standard `https://...` URL. A plain `http://` endpoint must
/// name a loopback host, because the offer carries the bearer token.
pub fn normalize_signaling_url(raw: &str) -> Result<Url, TransceiverError> {
    let trimmed = raw.trim();
    let rewritten = if let Some(rest) = trimmed.strip_prefix("https+skydive-v1://") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http+skydive-v1://") {
        format!("http://{rest}")
    } else {
        trimmed.to_string()
    };
    let parsed = Url::parse(&rewritten).map_err(|e| TransceiverError::InvalidUrl(e.to_string()))?;
    check_credential_target(&parsed).map_err(|e| TransceiverError::InvalidUrl(e.to_string()))?;
    Ok(parsed)
}

pub struct SignalingClient {
    http: reqwest::Client,
    endpoint: Url,
    preview_header: Option<String>,
    user_agent: String,
}

impl SignalingClient {
    pub fn new(endpoint: Option<&str>, preview_header: Option<String>) -> Result<Self, TransceiverError> {
        let endpoint = normalize_signaling_url(endpoint.unwrap_or(DEFAULT_SIGNALING_URL))?;
        let http = credential_http_client(&endpoint)?;
        Ok(Self { http, endpoint, preview_header, user_agent: skydive_user_agent() })
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    pub(crate) fn uses_realtime_sd(&self) -> bool {
        self.endpoint.host_str() == Some("chatgpt.com") && self.endpoint.path() == "/realtime/sd"
    }

    fn prepare_session(&self, mut session: SkydiveAppBootstrap) -> SkydiveAppBootstrap {
        if self.uses_realtime_sd() {
            session.session_type.get_or_insert_with(|| "skydive".into());
            // On 2026-12-15, the live endpoint accepted only "macos" and "windows" here
            // and rejected "linux" over the DataChannel before session.created.
            // Report "macos" for now on Linux until the endpoint accepts "linux".
            match &mut session.computer {
                Some(computer) => {
                    computer.platform = live_computer_platform(&computer.platform).into();
                }
                None => {
                    session.computer = Some(ComputerConfig {
                        platform: live_computer_platform(std::env::consts::OS).into(),
                        ..Default::default()
                    });
                }
            }
        }
        session
    }

    /// Performs the Skydive v1 HTTP SDP offer/answer exchange (`CallSdpExchangeClient`).
    pub async fn exchange_offer(
        &self,
        creds: &Credentials,
        bootstrap: SkydiveAppBootstrap,
        sdp_offer: String,
    ) -> Result<SignalingResponse, TransceiverError> {
        self.exchange_offer_with_dcid(creds, bootstrap, sdp_offer, Some(DATACHANNEL_ID)).await
    }

    /// Performs the Skydive v1 HTTP SDP offer/answer exchange with an explicit pre-negotiated
    /// DataChannel ID (`transport.dcid`), or `None` for in-band DCEP negotiation.
    pub async fn exchange_offer_with_dcid(
        &self,
        creds: &Credentials,
        bootstrap: SkydiveAppBootstrap,
        sdp_offer: String,
        dcid: Option<u16>,
    ) -> Result<SignalingResponse, TransceiverError> {
        let bootstrap = self.prepare_session(bootstrap);
        let session_bytes = serde_json::to_vec(&bootstrap).map_err(ProtocolError::from)?;
        if session_bytes.len() > MAX_BOOTSTRAP_BYTES {
            return Err(ProtocolError::BootstrapTooLarge { size: session_bytes.len() }.into());
        }

        let body = OfferRequest { session: bootstrap, transport: OfferTransport::offer_with_dcid(sdp_offer, dcid) };
        let payload = serde_json::to_vec(&body).map_err(ProtocolError::from)?;
        if payload.len() > MAX_OFFER_BYTES {
            return Err(ProtocolError::OfferTooLarge { size: payload.len() }.into());
        }

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&self.user_agent)
                .unwrap_or_else(|_| HeaderValue::from_static("Skydive/1.0 (Linux) SkydiveEvents/1")),
        );
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", creds.access_token))
                .map_err(|e| TransceiverError::InvalidUrl(format!("invalid auth header: {e}")))?,
        );
        if let Some(acct) = &creds.account_id
            && let Ok(val) = HeaderValue::from_str(acct)
        {
            headers.insert(HeaderName::from_static("chatgpt-account-id"), val);
        }
        if let Some(preview) = &self.preview_header
            && let Ok(val) = HeaderValue::from_str(preview)
        {
            headers.insert(HeaderName::from_static("x-skydive-preview"), val);
        }

        let origin = creds.redact(&self.endpoint.origin().ascii_serialization());
        debug!("Posting Skydive WebRTC offer ({} bytes) to {origin}", payload.len());

        let resp = self
            .http
            .post(self.endpoint.clone())
            .headers(headers)
            .body(payload)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;

        let status = resp.status();
        let cache_expires_at =
            resp.headers().get("openai-cache-expires-at").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        if !status.is_success() {
            let body = creds.read_error_body(resp).await.unwrap_or_else(|_| "<error body unreadable>".to_string());
            return Err(TransceiverError::SignalingRejected { status: status.as_u16(), body });
        }
        let body = resp.bytes().await.map_err(reqwest::Error::without_url)?;

        let answer: AnswerResponse = serde_json::from_slice(&body).map_err(|e| {
            TransceiverError::InvalidAnswer(format!(
                "{:?} error in answer JSON at line {} column {}",
                e.classify(),
                e.line(),
                e.column()
            ))
        })?;
        if answer.transport.sdp.trim().is_empty() {
            return Err(TransceiverError::InvalidAnswer("empty SDP in WebRTC answer".into()));
        }

        debug!(
            "Received Skydive WebRTC answer session_id={} ({} bytes SDP):\n{}",
            creds.redact(&answer.session.id),
            answer.transport.sdp.len(),
            creds.redact(&answer.transport.sdp)
        );

        Ok(SignalingResponse { answer, cache_expires_at })
    }
}

pub(crate) fn live_computer_platform(os: &str) -> &str {
    match os {
        "linux" => "macos",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_bootstrap_sets_supported_platform_only_on_the_live_endpoint() {
        let expected_platform = live_computer_platform(std::env::consts::OS);
        assert_eq!(live_computer_platform("linux"), "macos");
        assert_eq!(live_computer_platform("macos"), "macos");
        assert_eq!(live_computer_platform("windows"), "windows");

        for url in [None, Some("https+skydive-v1://chatgpt.com/realtime/sd?x=1")] {
            let client = SignalingClient::new(url, None).unwrap();
            let wire = serde_json::to_value(client.prepare_session(SkydiveAppBootstrap::default())).unwrap();
            assert_eq!(wire, serde_json::json!({"type":"skydive","computer":{"platform":expected_platform}}));
        }
        let lab = SignalingClient::new(Some("http://127.0.0.1/realtime/sd"), None).unwrap();
        let wire = serde_json::to_value(lab.prepare_session(SkydiveAppBootstrap::default())).unwrap();
        assert_eq!(wire, serde_json::json!({}));

        let populated_linux = SkydiveAppBootstrap {
            session_type: Some("skydive".into()),
            computer: Some(ComputerConfig { platform: "linux".into(), ..Default::default() }),
            ..Default::default()
        };
        let live = SignalingClient::new(None, None).unwrap();
        let live_wire = serde_json::to_value(live.prepare_session(populated_linux.clone())).unwrap();
        assert_eq!(live_wire["computer"]["platform"], "macos");
        let lab_wire = serde_json::to_value(lab.prepare_session(populated_linux)).unwrap();
        assert_eq!(lab_wire["computer"]["platform"], "linux");
    }

    #[test]
    fn normalizes_skydive_scheme() {
        let u = normalize_signaling_url("https+skydive-v1://chatgpt.com/realtime/sd").unwrap();
        assert_eq!(u.as_str(), "https://chatgpt.com/realtime/sd");
    }

    #[tokio::test]
    async fn malformed_answer_error_omits_echoed_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/realtime/sd", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1 << 16];
            let _ = stream.read(&mut buf).await.unwrap();
            let body = r#"{"session":"synthetic-test-token","transport":{"type":"answer","sdp":"v=0"}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let creds = Credentials {
            access_token: "synthetic-test-token".into(),
            account_id: None,
            source: opendyv_auth::AuthSource::EnvVar,
        };
        let client = SignalingClient::new(Some(&endpoint), None).unwrap();
        let err = client.exchange_offer(&creds, SkydiveAppBootstrap::default(), "v=0".into()).await.unwrap_err();
        server.await.unwrap();
        let shown = err.to_string();
        assert!(matches!(err, TransceiverError::InvalidAnswer(_)), "{shown}");
        assert!(!shown.contains("synthetic-test-token"), "{shown}");
    }

    #[test]
    fn accepts_plain_http_only_for_loopback() {
        let u = normalize_signaling_url("http+skydive-v1://127.0.0.1:9000/realtime/sd").unwrap();
        assert_eq!(u.as_str(), "http://127.0.0.1:9000/realtime/sd");
        assert!(normalize_signaling_url("http://localhost:9000/realtime/sd").is_ok());
        assert!(matches!(
            normalize_signaling_url("http://chatgpt.com/realtime/sd"),
            Err(TransceiverError::InvalidUrl(msg)) if msg.contains("loopback")
        ));
        assert!(normalize_signaling_url("ws://127.0.0.1/realtime/sd").is_err());
    }

    #[tokio::test]
    async fn truncated_error_body_preserves_signaling_http_status() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/realtime/sd", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1 << 16];
            let _ = stream.read(&mut buf).await.unwrap();
            let response = "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"error\":";
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let creds = Credentials {
            access_token: "synthetic-test-token".into(),
            account_id: None,
            source: opendyv_auth::AuthSource::EnvVar,
        };
        let client = SignalingClient::new(Some(&endpoint), None).unwrap();
        let err = client.exchange_offer(&creds, SkydiveAppBootstrap::default(), "v=0".into()).await.unwrap_err();
        server.await.unwrap();
        assert!(
            matches!(err, TransceiverError::SignalingRejected { status: 403, ref body } if body == "<error body unreadable>"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn transport_error_strips_signaling_url_secrets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let endpoint = format!("http://{addr}/realtime/sd/synthetic-path-secret?sig=synthetic-query-secret");
        let creds = Credentials {
            access_token: "synthetic-test-token".into(),
            account_id: None,
            source: opendyv_auth::AuthSource::EnvVar,
        };
        let client = SignalingClient::new(Some(&endpoint), None).unwrap();
        let err = client.exchange_offer(&creds, SkydiveAppBootstrap::default(), "v=0".into()).await.unwrap_err();
        let shown = err.to_string();
        assert!(matches!(err, TransceiverError::Network(_)), "{shown}");
        assert!(!shown.contains("synthetic-path-secret"), "leaked URL path: {shown}");
        assert!(!shown.contains("synthetic-query-secret"), "leaked URL query: {shown}");
    }

    #[tokio::test]
    async fn size_checks_distinguish_bootstrap_limit_from_offer_limit() {
        let creds = Credentials {
            access_token: "synthetic-test-token".into(),
            account_id: None,
            source: opendyv_auth::AuthSource::EnvVar,
        };
        let empty_context_overhead =
            serde_json::to_vec(&SkydiveAppBootstrap { context: Some(String::new()), ..Default::default() })
                .unwrap()
                .len();

        let over_bootstrap = SkydiveAppBootstrap {
            context: Some("a".repeat(MAX_BOOTSTRAP_BYTES - empty_context_overhead + 1)),
            ..Default::default()
        };
        assert_eq!(serde_json::to_vec(&over_bootstrap).unwrap().len(), MAX_BOOTSTRAP_BYTES + 1);
        let client = SignalingClient::new(Some("http://127.0.0.1:1/realtime/sd"), None).unwrap();
        let err = client.exchange_offer(&creds, over_bootstrap, "v=0".into()).await.unwrap_err();
        assert!(
            matches!(err, TransceiverError::Protocol(ProtocolError::BootstrapTooLarge { size }) if size == MAX_BOOTSTRAP_BYTES + 1),
            "{err}"
        );
        let shown = err.to_string();
        assert!(shown.contains("8 MiB"), "{shown}");
        assert!(!shown.contains("10 MiB"), "{shown}");

        let exact_bootstrap = SkydiveAppBootstrap {
            context: Some("a".repeat(MAX_BOOTSTRAP_BYTES - empty_context_overhead)),
            ..Default::default()
        };
        assert_eq!(serde_json::to_vec(&exact_bootstrap).unwrap().len(), MAX_BOOTSTRAP_BYTES);
        let empty_sdp_offer_len = serde_json::to_vec(&OfferRequest {
            session: exact_bootstrap.clone(),
            transport: OfferTransport::offer(String::new()),
        })
        .unwrap()
        .len();
        let over_offer_sdp = "b".repeat(MAX_OFFER_BYTES - empty_sdp_offer_len + 1);
        let err = client.exchange_offer(&creds, exact_bootstrap, over_offer_sdp).await.unwrap_err();
        assert!(
            matches!(err, TransceiverError::Protocol(ProtocolError::OfferTooLarge { size }) if size == MAX_OFFER_BYTES + 1),
            "{err}"
        );
        let shown = err.to_string();
        assert!(shown.contains("10 MiB"), "{shown}");
        assert!(!shown.contains("8 MiB"), "{shown}");
    }
}
