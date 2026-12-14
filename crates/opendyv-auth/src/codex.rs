use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tracing::{debug, warn};

use crate::{AuthError, Credentials};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSource {
    EnvVar,
    CodexAuthFile(PathBuf),
    CodexAppServer(PathBuf),
}

#[derive(Debug, Deserialize)]
struct CodexAuthJson {
    #[serde(default)]
    auth_mode: Option<String>,
    #[serde(default)]
    tokens: Option<CodexTokensJson>,
}

#[derive(Debug, Deserialize)]
struct CodexTokensJson {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

/// Resolves Skydive/ChatGPT credentials in the same priority order as `Skydive.app`:
/// 1. `OPENDYV_ACCESS_TOKEN` (+ optional `OPENDYV_ACCOUNT_ID`)
/// 2. `$CODEX_HOME/auth.json` or `~/.codex/auth.json`
/// 3. `codex app-server` JSON-RPC (`account/read`)
pub async fn resolve_credentials() -> Result<Credentials, AuthError> {
    if let Ok(token) = std::env::var("OPENDYV_ACCESS_TOKEN") {
        let token = token.trim().to_string();
        if !token.is_empty() {
            let account_id =
                std::env::var("OPENDYV_ACCOUNT_ID").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
            return Ok(Credentials { access_token: token, account_id, source: AuthSource::EnvVar });
        }
    }

    if let Some(auth_path) = codex_auth_json_path()
        && auth_path.exists()
    {
        match resolve_from_auth_file(&auth_path) {
            Ok(creds) => return Ok(creds),
            Err(err) => {
                warn!("Could not use {}: {err}; falling back to codex app-server", auth_path.display());
            }
        }
    }

    resolve_via_codex_app_server().await
}

pub fn codex_home_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("CODEX_HOME")
        && !home.trim().is_empty()
    {
        return Some(PathBuf::from(home));
    }
    directories::BaseDirs::new().map(|b| b.home_dir().join(".codex"))
}

pub fn codex_auth_json_path() -> Option<PathBuf> {
    codex_home_dir().map(|d| d.join("auth.json"))
}

pub fn resolve_from_auth_file(path: &Path) -> Result<Credentials, AuthError> {
    let raw = std::fs::read_to_string(path)?;
    let parsed: CodexAuthJson = serde_json::from_str(&raw)?;
    if parsed.auth_mode.as_deref() == Some("apikey") {
        return Err(AuthError::NotSignedIn("Codex is using an API key; Skydive requires ChatGPT sign-in.".into()));
    }
    let tokens = parsed.tokens.ok_or_else(|| AuthError::NotSignedIn("No ChatGPT tokens found in auth.json.".into()))?;
    let access_token = tokens
        .access_token
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| AuthError::NotSignedIn("Empty access_token in auth.json.".into()))?;
    let account_id = tokens
        .account_id
        .filter(|v| !v.trim().is_empty())
        .or_else(|| tokens.id_token.as_deref().and_then(extract_chatgpt_account_id_from_jwt))
        .or_else(|| extract_chatgpt_account_id_from_jwt(&access_token));

    Ok(Credentials { access_token, account_id, source: AuthSource::CodexAuthFile(path.to_path_buf()) })
}

/// Extracts `https://api.openai.com/auth -> chatgpt_account_id` from a JWT payload (without logging).
fn extract_chatgpt_account_id_from_jwt(jwt: &str) -> Option<String> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let v: Value = serde_json::from_slice(&decoded).ok()?;
    v.get("https://api.openai.com/auth")?.get("chatgpt_account_id")?.as_str().map(|s| s.to_string())
}

pub fn locate_codex_cli() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("CODEX_CLI_PATH") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }

    let bin_name = if cfg!(windows) { "codex.exe" } else { "codex" };

    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(base) = directories::BaseDirs::new() {
        let candidates = [
            base.home_dir().join(".local/bin").join(bin_name),
            base.home_dir().join(".cargo/bin").join(bin_name),
            PathBuf::from("/opt/homebrew/bin").join(bin_name),
            PathBuf::from("/usr/local/bin").join(bin_name),
        ];
        for c in candidates {
            if c.is_file() {
                return Some(c);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let bundled = [
            PathBuf::from("/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex"),
            PathBuf::from("/Applications/Codex.app/Contents/Resources/codex"),
        ];
        for c in bundled {
            if c.is_file() {
                return Some(c);
            }
        }
    }

    None
}

async fn resolve_via_codex_app_server() -> Result<Credentials, AuthError> {
    let codex_bin = locate_codex_cli().ok_or(AuthError::CodexNotFound)?;
    debug!("Querying codex app-server at {}", codex_bin.display());

    let mut child = Command::new(&codex_bin)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut stdin = child.stdin.take().ok_or_else(|| AuthError::AppServer("failed to open stdin".into()))?;
    let stdout = child.stdout.take().ok_or_else(|| AuthError::AppServer("failed to open stdout".into()))?;
    let mut reader = BufReader::new(stdout).lines();

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "opendyv",
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {}
        }
    });
    send_json_line(&mut stdin, &init_req).await?;
    let _ = read_response_for_id(&mut reader, 1).await?;

    let read_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "account/read",
        "params": { "refreshToken": false }
    });
    send_json_line(&mut stdin, &read_req).await?;
    let account_resp = read_response_for_id(&mut reader, 2).await?;

    let _ = child.kill().await;

    // Re-check auth.json after `codex app-server` (which may have refreshed tokens on disk).
    if let Some(auth_path) = codex_auth_json_path()
        && auth_path.exists()
        && let Ok(creds) = resolve_from_auth_file(&auth_path)
    {
        return Ok(Credentials { source: AuthSource::CodexAppServer(codex_bin), ..creds });
    }

    // Or extract token fields directly if returned in JSON-RPC result.
    let result =
        account_resp.get("result").ok_or_else(|| AuthError::AppServer("missing result from account/read".into()))?;
    let token = result
        .get("accessToken")
        .or_else(|| result.pointer("/account/accessToken"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            AuthError::NotSignedIn(
                "Sign in with `codex login` or `opendyv auth login` to authenticate with ChatGPT.".into(),
            )
        })?;
    let account_id = result
        .get("accountId")
        .or_else(|| result.pointer("/account/accountId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    Ok(Credentials { access_token: token, account_id, source: AuthSource::CodexAppServer(codex_bin) })
}

/// Launches `codex login` interactively so the user can sign in with ChatGPT on Linux/Windows/macOS.
pub async fn start_codex_login() -> Result<(), AuthError> {
    let codex_bin = locate_codex_cli().ok_or(AuthError::CodexNotFound)?;
    let status = Command::new(&codex_bin)
        .arg("login")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await?;
    if !status.success() {
        return Err(AuthError::NotSignedIn(format!("codex login exited with status {status}")));
    }
    Ok(())
}

async fn send_json_line(stdin: &mut tokio::process::ChildStdin, v: &Value) -> Result<(), AuthError> {
    let mut line = serde_json::to_string(v)?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_response_for_id(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: u64,
) -> Result<Value, AuthError> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = reader.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v.get("id").and_then(|x| x.as_u64()) == Some(id)
            {
                if let Some(err) = v.get("error") {
                    return Err(AuthError::AppServer(err.to_string()));
                }
                return Ok(v);
            }
        }
        Err(AuthError::AppServer("codex app-server exited before returning a response".into()))
    })
    .await
    .map_err(|_| AuthError::AppServer("timed out waiting for codex app-server".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_account_id_from_jwt() {
        let payload = json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_test_123"
            }
        });
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let jwt = format!("eyJhbGciOiJub25lIn0.{b64}.sig");
        assert_eq!(extract_chatgpt_account_id_from_jwt(&jwt).as_deref(), Some("acct_test_123"));
    }
}
