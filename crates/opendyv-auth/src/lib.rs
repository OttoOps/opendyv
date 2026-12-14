pub mod backend;
pub mod codex;

use std::fmt;

pub use backend::{BackendClient, EngineDiscovery, UsageSummary};
pub use codex::{AuthSource, resolve_credentials, resolve_from_auth_file, start_codex_login};

#[derive(Clone)]
pub struct Credentials {
    pub access_token: String,
    pub account_id: Option<String>,
    pub source: AuthSource,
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
    #[error("not signed in to ChatGPT/Codex: {0}")]
    NotSignedIn(String),
    #[error("codex CLI not found (set CODEX_CLI_PATH or install `codex`)")]
    CodexNotFound,
    #[error("codex app-server error: {0}")]
    AppServer(String),
    #[error("HTTP error ({status}): {body}")]
    Http { status: u16, body: String },
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}
