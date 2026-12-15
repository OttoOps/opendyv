pub mod backend;
pub mod codex;
pub mod target;

use std::fmt;

pub use backend::{BackendClient, EngineDiscovery, UsageSummary};
pub use codex::{AuthSource, resolve_credentials, resolve_from_auth_file, start_codex_login};
pub use target::{TargetError, check_credential_target, credential_http_client, is_loopback_host};

pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct Credentials {
    pub access_token: String,
    pub account_id: Option<String>,
    pub source: AuthSource,
}

impl Credentials {
    /// Replaces the access token in already-decoded text bound for output or logs.
    pub fn redact(&self, text: &str) -> String {
        if self.access_token.is_empty() { text.to_string() } else { text.replace(&self.access_token, "<redacted>") }
    }

    /// Redacts decoded JSON keys and string values in place, so serializing the result cannot re-escape a
    /// token past the redactor.
    pub fn redact_json(&self, value: &mut serde_json::Value) {
        if self.access_token.is_empty() {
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
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("account_id", &self.account_id)
            .field("source", &self.source)
            .finish()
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
    #[error("codex CLI not found (set CODEX_CLI_PATH or install `codex`)")]
    CodexNotFound,
    #[error("codex app-server error: {0}")]
    AppServer(String),
    #[error("refused backend target: {0}")]
    InvalidTarget(#[from] TargetError),
    #[error("HTTP error ({status}): {body}")]
    Http { status: u16, body: String },
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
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
}
