use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use opendyv_protocol::{DEFAULT_TBO_PRIMARY_URL, DEFAULT_USAGE_URL};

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
    tbo_primary_url: String,
    usage_url: String,
}

impl BackendClient {
    pub fn new() -> Result<Self, AuthError> {
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build()?;
        Ok(Self {
            http,
            tbo_primary_url: DEFAULT_TBO_PRIMARY_URL.to_string(),
            usage_url: DEFAULT_USAGE_URL.to_string(),
        })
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
        let resp = self.http.get(&self.tbo_primary_url).headers(self.auth_headers(creds)?).send().await?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(AuthError::Http { status: status.as_u16(), body: text });
        }
        let raw: Value = serde_json::from_str(&text)?;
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
        let resp = self.http.get(&self.usage_url).headers(self.auth_headers(creds)?).send().await?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(AuthError::Http { status: status.as_u16(), body: text });
        }
        let raw: Value = serde_json::from_str(&text)?;
        let plan_type = raw.get("plan_type").and_then(|v| v.as_str()).map(|s| s.to_string());
        let rate_limit_reached = raw
            .pointer("/rate_limit/limit_reached")
            .or_else(|| raw.get("rate_limit_reached"))
            .and_then(|v| v.as_bool());

        Ok(UsageSummary { raw, plan_type, rate_limit_reached })
    }
}
