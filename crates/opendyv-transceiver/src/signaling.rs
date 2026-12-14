use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use tracing::debug;
use url::Url;

use opendyv_auth::{Credentials, backend::skydive_user_agent};
use opendyv_protocol::{
    AnswerResponse, DEFAULT_SIGNALING_URL, MAX_BOOTSTRAP_BYTES, MAX_OFFER_BYTES, OfferRequest, OfferTransport,
    ProtocolError, SkydiveAppBootstrap,
};

use crate::TransceiverError;

#[derive(Debug, Clone)]
pub struct SignalingResponse {
    pub answer: AnswerResponse,
    pub cache_expires_at: Option<String>,
}

/// Normalizes `https+skydive-v1://...` into a standard `https://...` URL.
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
    match parsed.scheme() {
        "https" | "http" => Ok(parsed),
        other => Err(TransceiverError::InvalidUrl(format!("unsupported scheme: {other}"))),
    }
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
        // Mirror `SignalingRedirectRejector` in SkydiveTransceiver: never follow redirects with auth headers.
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build()?;
        Ok(Self { http, endpoint, preview_header, user_agent: skydive_user_agent() })
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// Performs the Skydive v1 HTTP SDP offer/answer exchange (`CallSdpExchangeClient`).
    pub async fn exchange_offer(
        &self,
        creds: &Credentials,
        bootstrap: SkydiveAppBootstrap,
        sdp_offer: String,
    ) -> Result<SignalingResponse, TransceiverError> {
        let session_bytes = serde_json::to_vec(&bootstrap).map_err(ProtocolError::from)?;
        if session_bytes.len() > MAX_BOOTSTRAP_BYTES {
            return Err(ProtocolError::OfferTooLarge { size: session_bytes.len() }.into());
        }

        let body = OfferRequest { session: bootstrap, transport: OfferTransport::offer(sdp_offer) };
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

        debug!("Posting Skydive WebRTC offer ({} bytes) to {}", payload.len(), self.endpoint);

        let resp = self.http.post(self.endpoint.clone()).headers(headers).body(payload).send().await?;

        let status = resp.status();
        let cache_expires_at =
            resp.headers().get("openai-cache-expires-at").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        let text = resp.text().await?;

        if !status.is_success() {
            return Err(TransceiverError::SignalingRejected { status: status.as_u16(), body: text });
        }

        let answer: AnswerResponse =
            serde_json::from_str(&text).map_err(|e| TransceiverError::InvalidAnswer(format!("{e}: {text}")))?;
        if answer.transport.sdp.trim().is_empty() {
            return Err(TransceiverError::InvalidAnswer("empty SDP in WebRTC answer".into()));
        }

        debug!(
            "Received Skydive WebRTC answer session_id={} ({} bytes SDP):\n{}",
            answer.session.id,
            answer.transport.sdp.len(),
            answer.transport.sdp
        );

        Ok(SignalingResponse { answer, cache_expires_at })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_skydive_scheme() {
        let u = normalize_signaling_url("https+skydive-v1://chatgpt.com/realtime/sd").unwrap();
        assert_eq!(u.as_str(), "https://chatgpt.com/realtime/sd");
    }
}
