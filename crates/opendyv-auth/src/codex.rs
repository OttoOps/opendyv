use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tracing::{debug, warn};

use crate::{AuthError, Credentials};

/// Default leeway before JWT `exp` during which a token is treated as near-expiry
/// and proactively refreshed through `codex app-server`.
pub const DEFAULT_EXPIRY_LEEWAY: Duration = Duration::from_secs(300);

const MAX_JWT_BYTES: usize = 64 * 1024;
const APP_SERVER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const APP_SERVER_REFRESH_TIMEOUT: Duration = Duration::from_secs(60);
const APP_SERVER_STALL_TIMEOUT: Duration = Duration::from_secs(120);
const APP_SERVER_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSource {
    EnvVar,
    CodexAuthFile(PathBuf),
    CodexAppServer(PathBuf),
}

/// Expiry metadata parsed from an access token's JWT `exp` claim without storing or exposing token bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TokenFreshness {
    Valid { expires_at_unix: i64, seconds_remaining: i64 },
    NearExpiry { expires_at_unix: i64, seconds_remaining: i64 },
    Expired { expires_at_unix: i64, seconds_remaining: i64 },
    MissingExpiry,
    Malformed,
    NonJwt,
}

impl TokenFreshness {
    pub fn is_valid(&self) -> bool {
        matches!(self, Self::Valid { .. })
    }

    pub fn is_near_expiry(&self) -> bool {
        matches!(self, Self::NearExpiry { .. })
    }

    pub fn is_expired(&self) -> bool {
        matches!(self, Self::Expired { .. })
    }

    pub fn needs_refresh(&self) -> bool {
        matches!(self, Self::NearExpiry { .. } | Self::Expired { .. })
    }

    pub fn expires_at_unix(&self) -> Option<i64> {
        match self {
            Self::Valid { expires_at_unix, .. }
            | Self::NearExpiry { expires_at_unix, .. }
            | Self::Expired { expires_at_unix, .. } => Some(*expires_at_unix),
            Self::MissingExpiry | Self::Malformed | Self::NonJwt => None,
        }
    }

    pub fn seconds_remaining(&self) -> Option<i64> {
        match self {
            Self::Valid { seconds_remaining, .. }
            | Self::NearExpiry { seconds_remaining, .. }
            | Self::Expired { seconds_remaining, .. } => Some(*seconds_remaining),
            Self::MissingExpiry | Self::Malformed | Self::NonJwt => None,
        }
    }
}

impl fmt::Display for TokenFreshness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Valid { seconds_remaining, .. } => write!(f, "valid (expires in {seconds_remaining}s)"),
            Self::NearExpiry { seconds_remaining, .. } => write!(f, "near expiry (expires in {seconds_remaining}s)"),
            Self::Expired { seconds_remaining, .. } => {
                write!(f, "expired ({}s ago)", seconds_remaining.unsigned_abs())
            }
            Self::MissingExpiry => f.write_str("unknown (JWT missing exp claim)"),
            Self::Malformed => f.write_str("malformed JWT"),
            Self::NonJwt => f.write_str("non-JWT token"),
        }
    }
}

#[derive(Deserialize)]
struct CodexAuthJson {
    #[serde(default)]
    auth_mode: Option<String>,
    #[serde(default)]
    tokens: Option<CodexTokensJson>,
}

#[derive(Deserialize)]
struct CodexTokensJson {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
}

/// Account/user identity extracted from a credential so refresh cannot silently switch accounts or workspaces.
/// Intentionally omits `Debug` and `Display` so identifiers are never printed in logs or errors.
#[derive(Clone, PartialEq, Eq)]
struct TokenIdentity {
    account_id: Option<String>,
    user_id: Option<String>,
}

impl TokenIdentity {
    fn can_verify_refresh(&self) -> bool {
        self.user_id.is_some()
    }
}

#[derive(Clone)]
struct RefreshContext {
    original_token: String,
    identity: TokenIdentity,
}

#[derive(Clone, Copy)]
struct AppServerTimeouts {
    read: Duration,
    refresh: Duration,
    supervisor_grace: Duration,
    stall_timeout: Duration,
    shutdown_grace: Duration,
}

impl AppServerTimeouts {
    fn in_flight_lease(&self) -> Duration {
        self.refresh.saturating_add(self.supervisor_grace).saturating_add(self.stall_timeout)
    }
}

impl Default for AppServerTimeouts {
    fn default() -> Self {
        Self {
            read: APP_SERVER_READ_TIMEOUT,
            refresh: APP_SERVER_REFRESH_TIMEOUT,
            supervisor_grace: APP_SERVER_REFRESH_TIMEOUT,
            stall_timeout: APP_SERVER_STALL_TIMEOUT,
            shutdown_grace: APP_SERVER_SHUTDOWN_GRACE,
        }
    }
}

enum JwtParseError {
    NonJwt,
    Malformed,
}

enum RpcReadError {
    JsonRpc(Option<i64>),
    Eof,
    TimedOut,
    Io(std::io::Error),
}

fn current_unix_timestamp() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

fn current_unix_millis() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

fn decode_jwt_payload(jwt: &str) -> Result<Map<String, Value>, JwtParseError> {
    let mut parts = jwt.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(JwtParseError::NonJwt);
    };

    if jwt.len() > MAX_JWT_BYTES
        || header_b64.is_empty()
        || payload_b64.is_empty()
        || base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sig_b64).is_err()
    {
        return Err(JwtParseError::Malformed);
    }

    let header_bytes =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(header_b64).map_err(|_| JwtParseError::Malformed)?;
    let header: Value = serde_json::from_slice(&header_bytes).map_err(|_| JwtParseError::Malformed)?;
    if !header.is_object() {
        return Err(JwtParseError::Malformed);
    }

    let payload_bytes =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64).map_err(|_| JwtParseError::Malformed)?;
    let payload: Value = serde_json::from_slice(&payload_bytes).map_err(|_| JwtParseError::Malformed)?;
    match payload {
        Value::Object(map) => Ok(map),
        _ => Err(JwtParseError::Malformed),
    }
}

fn extract_exp_claim(payload: &Map<String, Value>) -> Result<Option<i64>, ()> {
    let Some(exp_val) = payload.get("exp") else {
        return Ok(None);
    };
    if let Some(n) = exp_val.as_i64() {
        return Ok(Some(n));
    }
    if exp_val.as_u64().is_some() {
        return Ok(Some(i64::MAX));
    }
    if let Some(f) = exp_val.as_f64()
        && f.is_finite()
    {
        let floored = f.floor();
        if floored >= (i64::MAX as f64) {
            return Ok(Some(i64::MAX));
        }
        if floored <= (i64::MIN as f64) {
            return Ok(Some(i64::MIN));
        }
        return Ok(Some(floored as i64));
    }
    Err(())
}

fn sanitize_account_id(
    id: &str,
    access_token: &str,
    id_token: Option<&str>,
    refresh_token: Option<&str>,
) -> Option<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if (!access_token.is_empty() && trimmed.contains(access_token))
        || id_token.is_some_and(|tok| !tok.is_empty() && trimmed.contains(tok))
        || refresh_token.is_some_and(|tok| !tok.is_empty() && trimmed.contains(tok))
        || decode_jwt_payload(trimmed).is_ok()
        || (lower.starts_with("bearer") && trimmed.as_bytes().get(6).is_some_and(u8::is_ascii_whitespace))
        || lower.starts_with("sk-")
        || lower.starts_with("sk_")
        || lower.starts_with("rt_")
        || lower.starts_with("rt-")
        || lower.starts_with("sess-")
        || lower.starts_with("sess_")
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn extract_chatgpt_account_id_from_jwt(jwt: &str) -> Option<String> {
    let payload = decode_jwt_payload(jwt).ok()?;
    payload
        .get("https://api.openai.com/auth")?
        .get("chatgpt_account_id")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalize_email_identity(email: &str) -> Option<String> {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("email:{}", trimmed.to_ascii_lowercase()))
}

fn extract_user_id_from_jwt(jwt: &str) -> Option<String> {
    let payload = decode_jwt_payload(jwt).ok()?;
    if let Some(id) = payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_user_id"))
        .or_else(|| payload.get("sub"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_owned());
    }
    payload.get("email").and_then(|v| v.as_str()).and_then(normalize_email_identity)
}

fn extract_token_identity(creds: &Credentials) -> TokenIdentity {
    let account_id = creds
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| extract_chatgpt_account_id_from_jwt(&creds.access_token));
    let user_id = extract_user_id_from_jwt(&creds.access_token);
    TokenIdentity { account_id, user_id }
}

fn merge_identity(mut base: TokenIdentity, fallback_user_id: Option<&str>) -> TokenIdentity {
    if base.user_id.is_none() {
        base.user_id = fallback_user_id.map(str::to_owned);
    }
    base
}

fn matches_original_identity(original: &TokenIdentity, candidate: &TokenIdentity) -> bool {
    let Some(orig_user) = original.user_id.as_deref() else {
        return false;
    };
    candidate.user_id.as_deref() == Some(orig_user) && candidate.account_id == original.account_id
}

/// Inspects a token's JWT `exp` claim against the current clock using `DEFAULT_EXPIRY_LEEWAY`.
pub fn inspect_token_freshness(token: &str) -> TokenFreshness {
    inspect_token_freshness_at(token, current_unix_timestamp(), DEFAULT_EXPIRY_LEEWAY)
}

/// Inspects a token's JWT `exp` claim against `now_unix` and `leeway` without logging or exposing token bytes.
pub fn inspect_token_freshness_at(token: &str, now_unix: i64, leeway: Duration) -> TokenFreshness {
    let payload = match decode_jwt_payload(token) {
        Ok(map) => map,
        Err(JwtParseError::NonJwt) => return TokenFreshness::NonJwt,
        Err(JwtParseError::Malformed) => return TokenFreshness::Malformed,
    };

    let expires_at_unix = match extract_exp_claim(&payload) {
        Ok(Some(exp)) => exp,
        Ok(None) => return TokenFreshness::MissingExpiry,
        Err(()) => return TokenFreshness::Malformed,
    };

    let seconds_remaining = expires_at_unix.saturating_sub(now_unix);
    let leeway_secs = i64::try_from(leeway.as_secs()).unwrap_or(i64::MAX);

    if seconds_remaining <= 0 {
        TokenFreshness::Expired { expires_at_unix, seconds_remaining }
    } else if seconds_remaining <= leeway_secs {
        TokenFreshness::NearExpiry { expires_at_unix, seconds_remaining }
    } else {
        TokenFreshness::Valid { expires_at_unix, seconds_remaining }
    }
}

/// Resolves Skydive/ChatGPT credentials, rejecting legacy MYDIVE overrides before Codex fallback.
/// 1. `OPENDYV_ACCESS_TOKEN` (+ optional `OPENDYV_ACCOUNT_ID`)
/// 2. `$CODEX_HOME/auth.json` or `~/.codex/auth.json` (triggering `codex app-server` refresh when expired/near-expiry)
/// 3. `codex app-server` JSON-RPC (`account/read` and `getAuthStatus`)
pub async fn resolve_credentials() -> Result<Credentials, AuthError> {
    resolve_with(|key| std::env::var_os(key), resolve_from_codex()).await
}

async fn resolve_with(
    get: impl Fn(&str) -> Option<OsString>,
    codex: impl Future<Output = Result<Credentials, AuthError>>,
) -> Result<Credentials, AuthError> {
    let nonblank =
        |key: &str| get(key).and_then(|v| v.into_string().ok()).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    if let Some(access_token) = nonblank("OPENDYV_ACCESS_TOKEN") {
        let account_id =
            nonblank("OPENDYV_ACCOUNT_ID").and_then(|id| sanitize_account_id(&id, &access_token, None, None));
        return Ok(Credentials { access_token, account_id, source: AuthSource::EnvVar });
    }

    let rename = match (get("MYDIVE_ACCESS_TOKEN").is_some(), get("MYDIVE_ACCOUNT_ID").is_some()) {
        (false, false) => return codex.await,
        (true, false) => "MYDIVE_ACCESS_TOKEN to OPENDYV_ACCESS_TOKEN",
        (false, true) => "MYDIVE_ACCOUNT_ID to OPENDYV_ACCOUNT_ID",
        (true, true) => "MYDIVE_ACCESS_TOKEN to OPENDYV_ACCESS_TOKEN and MYDIVE_ACCOUNT_ID to OPENDYV_ACCOUNT_ID",
    };
    Err(AuthError::LegacyOverride(rename))
}

async fn resolve_from_codex() -> Result<Credentials, AuthError> {
    let auth_path = codex_auth_json_path();
    let auth_path_for_rpc = auth_path.clone();
    resolve_from_codex_with(
        auth_path,
        current_unix_timestamp,
        DEFAULT_EXPIRY_LEEWAY,
        APP_SERVER_REFRESH_TIMEOUT,
        move |refresh_token, refresh_ctx, lock| {
            let auth_path = auth_path_for_rpc.clone();
            async move {
                let codex_bin = locate_codex_cli().ok_or(AuthError::CodexNotFound)?;
                query_codex_app_server(
                    &codex_bin,
                    auth_path.as_deref(),
                    refresh_token,
                    refresh_ctx.as_ref(),
                    lock,
                    current_unix_timestamp,
                    DEFAULT_EXPIRY_LEEWAY,
                    AppServerTimeouts::default(),
                )
                .await
            }
        },
    )
    .await
}

struct RefreshLockGuard(std::fs::File);

struct RefreshLease {
    hard_until_ms: u128,
    pid: Option<u32>,
}

impl RefreshLease {
    fn is_active(&self) -> bool {
        // Always enforce the hard deadline so a permanently stalled child cannot wedge the store forever.
        if current_unix_millis() >= self.hard_until_ms {
            return false;
        }
        if let Some(pid) = self.pid {
            // Check process liveness on every platform so an active child keeps ownership across parent
            // shutdown while an already-exited child releases peers immediately.
            return app_server_pid_is_alive(pid).unwrap_or(true);
        }
        true
    }
}

#[cfg(target_os = "linux")]
fn app_server_pid_is_alive(pid: u32) -> Option<bool> {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return Some(false);
    };
    // Process state is the first byte after the last `)` in `/proc/<pid>/stat`; 'Z'/'X' means exited.
    if let Some((_, after_comm)) = stat.rsplit_once(')')
        && after_comm.trim_start().starts_with(['Z', 'X'])
    {
        return Some(false);
    }
    // Verify argv contains `app-server` so an unrelated recycled PID cannot block refreshes.
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return Some(false);
    };
    Some(cmdline.split(|&b| b == 0).any(|arg| arg == b"app-server"))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn app_server_pid_is_alive(pid: u32) -> Option<bool> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "stat=,args="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return Some(false);
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Some(false);
    }
    let mut parts = trimmed.split_whitespace();
    let stat = parts.next().unwrap_or("");
    if stat.starts_with('Z') {
        return Some(false);
    }
    Some(parts.any(|arg| arg == "app-server"))
}

#[cfg(target_os = "windows")]
fn app_server_pid_is_alive(pid: u32) -> Option<bool> {
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(stdout.contains(&format!(",\"{pid}\",")))
}

impl RefreshLockGuard {
    fn write_lease(&mut self, duration: Duration, pid: Option<u32>) -> std::io::Result<u128> {
        use std::io::{Seek, SeekFrom, Write};

        let hard_until = current_unix_millis().saturating_add(duration.as_millis());
        self.0.seek(SeekFrom::Start(0))?;
        self.0.set_len(0)?;
        match pid {
            Some(pid) => write!(self.0, "{hard_until}:{pid}")?,
            None => write!(self.0, "{hard_until}")?,
        }
        self.0.flush()?;
        self.0.sync_data()?;
        Ok(hard_until)
    }

    fn write_and_verify_lease(&mut self, duration: Duration, pid: Option<u32>) -> Result<(), AuthError> {
        let expected_until = self.write_lease(duration, pid).map_err(AuthError::Io)?;
        match self.read_lease() {
            Some(lease) if lease.hard_until_ms == expected_until && lease.pid == pid => Ok(()),
            _ => Err(AuthError::AppServer("failed to verify persisted credential refresh lease".into())),
        }
    }

    fn clear_lease(&mut self) {
        use std::io::{Seek, SeekFrom, Write};

        if self.0.seek(SeekFrom::Start(0)).is_ok() && self.0.set_len(0).is_ok() {
            let _ = self.0.flush();
        }
    }

    fn read_lease(&mut self) -> Option<RefreshLease> {
        use std::io::{Read, Seek, SeekFrom};

        self.0.seek(SeekFrom::Start(0)).ok()?;
        let mut buf = String::new();
        self.0.read_to_string(&mut buf).ok()?;
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut parts = trimmed.split(':');
        let hard_until_ms = parts.next()?.parse::<u128>().ok()?;
        let pid = parts.next().and_then(|s| s.parse::<u32>().ok());
        Some(RefreshLease { hard_until_ms, pid })
    }
}

impl Drop for RefreshLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Canonicalizes the longest existing ancestor of `path` so symlinked `CODEX_HOME` aliases map to the
/// same store key even when leaf subdirectories do not exist yet.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let normalized: PathBuf = path.components().collect();
    if let Ok(canon) = std::fs::canonicalize(&normalized) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = normalized.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
        cur = parent;
    }
    normalized
}

fn store_key_for_lock(auth_path: Option<&Path>) -> PathBuf {
    let raw = auth_path
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .or_else(codex_home_dir)
        .unwrap_or_else(|| PathBuf::from("default"));
    canonicalize_existing_prefix(&raw)
}

#[cfg(unix)]
fn current_unix_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX `geteuid()` has no preconditions and cannot fail.
    unsafe { geteuid() }
}

#[cfg(unix)]
fn unix_o_nofollow_flag() -> Option<i32> {
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        Some(0o100000)
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")))]
    {
        Some(0o400000)
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    {
        Some(0x0100)
    }
    #[cfg(not(any(
        all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")),
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")),
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
    )))]
    {
        None
    }
}

fn lock_base_root() -> std::io::Result<PathBuf> {
    let base = directories::BaseDirs::new().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "could not determine user home directory for credential refresh lock",
        )
    })?;
    #[cfg(unix)]
    {
        Ok(base.home_dir().to_path_buf())
    }
    #[cfg(not(unix))]
    {
        Ok(base.cache_dir().to_path_buf())
    }
}

fn refresh_lock_path_in_base(base_root: Option<&Path>, store_key: &Path) -> std::io::Result<PathBuf> {
    let root = base_root.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "could not determine user home directory for credential refresh lock",
        )
    })?;
    let hash = fnv1a64(store_key.as_os_str().as_encoded_bytes());
    // Anchor under `home_dir/.cache/opendyv` on Unix (invariant to `XDG_RUNTIME_DIR` and `XDG_CACHE_HOME`)
    // and `cache_dir/opendyv` on non-Unix, never falling back to a shared temp directory.
    #[cfg(unix)]
    let lock_dir = root.join(".cache").join("opendyv");
    #[cfg(not(unix))]
    let lock_dir = root.join("opendyv");
    Ok(lock_dir.join(format!("refresh-{hash:016x}.lock")))
}

#[cfg(test)]
fn refresh_lock_path(store_key: &Path) -> std::io::Result<PathBuf> {
    let root = lock_base_root()?;
    refresh_lock_path_in_base(Some(&root), store_key)
}

#[cfg(unix)]
fn ensure_verified_unix_dir(path: &Path, euid: u32, require_private_mode: bool) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let mut meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "credential refresh lock directory must be a real directory, not a symlink",
        ));
    }
    if meta.uid() != euid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "credential refresh lock directory is not owned by the current user",
        ));
    }
    // Reject any directory writable by group or others so another user cannot plant symlinks inside it.
    if (meta.mode() & 0o022) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "credential refresh lock directory must not be group- or world-writable",
        ));
    }
    if require_private_mode && (meta.mode() & 0o077) != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink()
            || !meta.file_type().is_dir()
            || meta.uid() != euid
            || (meta.mode() & 0o077) != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "failed to verify user-private permissions on credential refresh lock directory",
            ));
        }
    }
    Ok(())
}

fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "credential refresh lock path must be a regular file, not a symlink",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        if let Some(o_nofollow) = unix_o_nofollow_flag() {
            opts.custom_flags(o_nofollow);
        }
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "credential refresh lock must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = current_unix_euid();
        if meta.uid() != euid || (meta.mode() & 0o022) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "credential refresh lock file is not owned exclusively by the current user",
            ));
        }
        if (meta.mode() & 0o077) != 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            let rechecked = file.metadata()?;
            if !rechecked.file_type().is_file() || rechecked.uid() != euid || (rechecked.mode() & 0o077) != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "failed to verify user-private permissions on credential refresh lock file",
                ));
            }
        }
    }
    Ok(file)
}

fn open_refresh_lock_file_in_base(base_root: Option<&Path>, store_key: &Path) -> std::io::Result<std::fs::File> {
    let lock_path = refresh_lock_path_in_base(base_root, store_key)?;
    let root = base_root.expect("refresh_lock_path_in_base validated base_root");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = current_unix_euid();
        let home_meta = std::fs::metadata(root)?;
        if !home_meta.is_dir() || home_meta.uid() != euid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "user home directory for credential refresh lock is not owned by the current user",
            ));
        }
        let cache_dir = root.join(".cache");
        ensure_verified_unix_dir(&cache_dir, euid, false)?;
        let lock_dir = cache_dir.join("opendyv");
        ensure_verified_unix_dir(&lock_dir, euid, true)?;
    }
    #[cfg(not(unix))]
    {
        let lock_dir = root.join("opendyv");
        match std::fs::create_dir(&lock_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = std::fs::symlink_metadata(&lock_dir)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "credential refresh lock directory must be a real directory",
            ));
        }
    }
    open_lock_file(&lock_path)
}

fn open_refresh_lock_file(auth_path: Option<&Path>) -> std::io::Result<std::fs::File> {
    let root = lock_base_root()?;
    open_refresh_lock_file_in_base(Some(&root), &store_key_for_lock(auth_path))
}

fn try_reuse_persisted_rotation(
    path: &Path,
    ctx: &RefreshContext,
    now_unix: &impl Fn() -> i64,
    leeway: Duration,
) -> Option<Result<Credentials, AuthError>> {
    let (reread_creds, reread_identity) = read_auth_file_with_identity(path).ok()?;
    let selection = select_best_candidate([(reread_creds, reread_identity)], true, Some(ctx), now_unix(), leeway);
    if let Some((fresh, _)) = selection.best {
        return Some(Ok(fresh));
    }
    if selection.saw_account_switch {
        return Some(Err(identity_mismatch_error(&ctx.identity)));
    }
    None
}

enum LockOutcome {
    Acquired(RefreshLockGuard),
    Reused(Result<Credentials, AuthError>),
}

/// Acquires an exclusive cross-process advisory lock around credential refreshes so concurrent `opendyv`
/// invocations serialize single-use refresh token exchanges and can reuse a peer's freshly persisted token.
/// Honors an unexpired in-flight lease left on disk if a previous CLI exited while Codex was still rotating.
async fn acquire_refresh_lock(
    auth_path: Option<&Path>,
    refresh_ctx: Option<&RefreshContext>,
    now_unix: &impl Fn() -> i64,
    leeway: Duration,
    timeout: Duration,
) -> Result<LockOutcome, AuthError> {
    let file = open_refresh_lock_file(auth_path).map_err(AuthError::Io)?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut guard = loop {
        match file.try_lock() {
            Ok(()) => break RefreshLockGuard(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(AuthError::AppServer("timed out waiting for credential refresh lock".into()));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(AuthError::Io(err)),
        }
    };

    // If a prior CLI exited while Codex was still finishing a rotation, it left a lease (with child PID
    // and deadline) in the lock file. Wait for a persisted rotation or child exit instead of racing Codex.
    if let Some(lease) = guard.read_lease() {
        while lease.is_active() {
            if let (Some(path), Some(ctx)) = (auth_path, refresh_ctx)
                && let Some(reused) = try_reuse_persisted_rotation(path, ctx, now_unix, leeway)
            {
                guard.clear_lease();
                return Ok(LockOutcome::Reused(reused));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AuthError::AppServer("timed out waiting for credential refresh lock".into()));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        guard.clear_lease();
    }

    Ok(LockOutcome::Acquired(guard))
}

type AppServerOutcome = (Credentials, TokenIdentity, Option<RefreshLockGuard>);

async fn resolve_from_codex_with<F, Fut>(
    auth_path: Option<PathBuf>,
    now_unix: impl Fn() -> i64,
    leeway: Duration,
    lock_timeout: Duration,
    app_server: F,
) -> Result<Credentials, AuthError>
where
    F: Fn(bool, Option<RefreshContext>, Option<RefreshLockGuard>) -> Fut,
    Fut: Future<Output = Result<AppServerOutcome, AuthError>>,
{
    if let Some(ref path) = auth_path
        && path.exists()
    {
        match read_auth_file_with_identity(path) {
            Ok((creds, identity)) => {
                let freshness = creds.freshness_at(now_unix(), leeway);
                if !freshness.needs_refresh() {
                    return Ok(creds);
                }
                if !identity.can_verify_refresh() {
                    return Err(unverifiable_identity_error());
                }
                warn!(
                    path = %path.display(),
                    freshness = %freshness,
                    "Access token in auth.json requires refresh; requesting refresh via codex app-server"
                );
                let ctx = RefreshContext { original_token: creds.access_token.clone(), identity };
                let lock = match acquire_refresh_lock(Some(path), Some(&ctx), &now_unix, leeway, lock_timeout).await {
                    Ok(LockOutcome::Acquired(guard)) => Some(guard),
                    Ok(LockOutcome::Reused(result)) => return result,
                    Err(lock_err) => {
                        if let Some(reused) = try_reuse_persisted_rotation(path, &ctx, &now_unix, leeway) {
                            return reused;
                        }
                        return Err(refresh_failed_error(&freshness, lock_err));
                    }
                };

                // Re-check auth.json after acquiring the lock: a peer process may have already refreshed it.
                if let Some(reused) = try_reuse_persisted_rotation(path, &ctx, &now_unix, leeway) {
                    return reused;
                }

                return validate_refreshed_result(
                    &freshness,
                    &ctx,
                    app_server(true, Some(ctx.clone()), lock).await,
                    auth_path.as_deref(),
                    &now_unix,
                    leeway,
                );
            }
            Err(err) => {
                warn!("Could not use {}: {err}; falling back to codex app-server", path.display());
            }
        }
    }

    // Hold the credential-store lock across the fileless RPC path too, since Codex can proactively
    // rotate credentials during `getAuthStatus` even with `refreshToken: false`.
    let lock = match acquire_refresh_lock(auth_path.as_deref(), None, &now_unix, leeway, lock_timeout).await? {
        LockOutcome::Acquired(guard) => Some(guard),
        LockOutcome::Reused(result) => return result,
    };
    let (creds, identity, lock) = app_server(false, None, lock).await?;
    let freshness = creds.freshness_at(now_unix(), leeway);
    if !freshness.needs_refresh() {
        return Ok(creds);
    }
    if !identity.can_verify_refresh() {
        return Err(unverifiable_identity_error());
    }

    warn!(
        freshness = %freshness,
        "Access token from codex app-server requires refresh; retrying with refreshToken=true"
    );
    let ctx = RefreshContext { original_token: creds.access_token.clone(), identity };
    let lock = match lock {
        Some(guard) => Some(guard),
        None => match acquire_refresh_lock(auth_path.as_deref(), Some(&ctx), &now_unix, leeway, lock_timeout).await {
            Ok(LockOutcome::Acquired(guard)) => Some(guard),
            Ok(LockOutcome::Reused(result)) => return result,
            Err(lock_err) => return Err(refresh_failed_error(&freshness, lock_err)),
        },
    };
    validate_refreshed_result(
        &freshness,
        &ctx,
        app_server(true, Some(ctx.clone()), lock).await,
        auth_path.as_deref(),
        &now_unix,
        leeway,
    )
}

fn validate_refreshed_result(
    initial_freshness: &TokenFreshness,
    ctx: &RefreshContext,
    result: Result<AppServerOutcome, AuthError>,
    auth_path: Option<&Path>,
    now_unix: &impl Fn() -> i64,
    leeway: Duration,
) -> Result<Credentials, AuthError> {
    match result {
        Ok((refreshed, mut refreshed_identity, _lock)) => {
            if refreshed.access_token == ctx.original_token {
                return Err(unrotated_after_refresh_error(initial_freshness));
            }
            let refreshed_freshness = refreshed.freshness_at(now_unix(), leeway);
            if matches!(refreshed_freshness, TokenFreshness::Malformed) {
                return Err(malformed_after_refresh_error());
            }
            if refreshed_freshness.is_expired() {
                return Err(expired_after_refresh_error(initial_freshness));
            }
            if refreshed_identity.user_id.is_none()
                && let Some(path) = auth_path
                && let Ok((disk_creds, disk_identity)) = read_auth_file_with_identity(path)
                && disk_creds.access_token == refreshed.access_token
            {
                refreshed_identity = merge_identity(refreshed_identity, disk_identity.user_id.as_deref());
            }
            if !matches_original_identity(&ctx.identity, &refreshed_identity) {
                return Err(identity_mismatch_error(&ctx.identity));
            }
            Ok(refreshed)
        }
        Err(err) => Err(refresh_failed_error(initial_freshness, err)),
    }
}

fn identity_mismatch_error(original: &TokenIdentity) -> AuthError {
    if !original.can_verify_refresh() {
        return unverifiable_identity_error();
    }
    account_switched_error()
}

fn unverifiable_identity_error() -> AuthError {
    AuthError::TokenExpired(
        "ChatGPT/Codex access token lacks user identity claims required to verify automatic token refresh.".into(),
    )
}

fn account_switched_error() -> AuthError {
    AuthError::TokenExpired(
        "ChatGPT/Codex account or workspace changed during automatic token refresh; refusing to switch accounts silently."
            .into(),
    )
}

fn expired_after_refresh_error(initial: &TokenFreshness) -> AuthError {
    let verb = if initial.is_expired() { "remained expired" } else { "is expired" };
    AuthError::TokenExpired(format!(
        "ChatGPT/Codex access token {verb} after automatic refresh via `codex app-server`."
    ))
}

fn unrotated_after_refresh_error(initial: &TokenFreshness) -> AuthError {
    let state = if initial.is_expired() { "remained expired" } else { "is near expiry and was not rotated" };
    AuthError::TokenExpired(format!(
        "ChatGPT/Codex access token {state} after automatic refresh via `codex app-server`."
    ))
}

fn malformed_after_refresh_error() -> AuthError {
    AuthError::TokenExpired("ChatGPT/Codex automatic refresh via `codex app-server` returned a malformed JWT.".into())
}

fn refresh_failed_error(initial: &TokenFreshness, err: AuthError) -> AuthError {
    if matches!(err, AuthError::TokenExpired(_)) {
        return err;
    }
    let state = if initial.is_expired() { "is expired" } else { "is near expiry" };
    let detail = match err {
        AuthError::CodexNotFound => "the codex CLI was not found (set CODEX_CLI_PATH or install `codex`)".to_string(),
        AuthError::AppServer(msg) | AuthError::NotSignedIn(msg) => msg,
        AuthError::Io(io_err) => format!("I/O error ({:?})", io_err.kind()),
        _ => "unexpected error".to_string(),
    };
    AuthError::TokenExpired(format!(
        "ChatGPT/Codex access token {state} and automatic refresh via `codex app-server` failed ({detail})."
    ))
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

fn serde_json_error_kind(category: serde_json::error::Category) -> &'static str {
    match category {
        serde_json::error::Category::Io => "I/O error",
        serde_json::error::Category::Syntax => "JSON syntax error",
        serde_json::error::Category::Data => "unexpected JSON structure",
        serde_json::error::Category::Eof => "unexpected end of file",
    }
}

pub fn resolve_from_auth_file(path: &Path) -> Result<Credentials, AuthError> {
    read_auth_file_with_identity(path).map(|(creds, _)| creds)
}

fn read_auth_file_with_identity(path: &Path) -> Result<(Credentials, TokenIdentity), AuthError> {
    let raw = std::fs::read_to_string(path)?;
    let parsed: CodexAuthJson = serde_json::from_str(&raw).map_err(|err| {
        AuthError::NotSignedIn(format!(
            "Failed to parse auth.json ({} at line {}, column {}).",
            serde_json_error_kind(err.classify()),
            err.line(),
            err.column(),
        ))
    })?;
    if parsed.auth_mode.as_deref() == Some("apikey") {
        return Err(AuthError::NotSignedIn("Codex is using an API key; Skydive requires ChatGPT sign-in.".into()));
    }
    let tokens = parsed.tokens.ok_or_else(|| AuthError::NotSignedIn("No ChatGPT tokens found in auth.json.".into()))?;
    let access_token = tokens
        .access_token
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AuthError::NotSignedIn("Empty access_token in auth.json.".into()))?;
    let id_token = tokens.id_token.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let refresh_token = tokens.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let account_id = tokens
        .account_id
        .as_deref()
        .and_then(|id| sanitize_account_id(id, &access_token, id_token, refresh_token))
        .or_else(|| {
            id_token
                .and_then(extract_chatgpt_account_id_from_jwt)
                .and_then(|id| sanitize_account_id(&id, &access_token, id_token, refresh_token))
        })
        .or_else(|| {
            extract_chatgpt_account_id_from_jwt(&access_token)
                .and_then(|id| sanitize_account_id(&id, &access_token, id_token, refresh_token))
        });
    let user_id = id_token.and_then(extract_user_id_from_jwt).or_else(|| extract_user_id_from_jwt(&access_token));
    let identity = TokenIdentity { account_id: account_id.clone(), user_id };

    Ok((Credentials { access_token, account_id, source: AuthSource::CodexAuthFile(path.to_path_buf()) }, identity))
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

/// Manages a `codex app-server` child so an in-flight OAuth refresh is never killed mid-rotation
/// if the caller cancels or times out before Codex finishes persisting the replacement credential.
struct AppServerChild {
    child: Option<tokio::process::Child>,
    stdin: Option<tokio::process::ChildStdin>,
    reader: Option<tokio::io::Lines<BufReader<tokio::process::ChildStdout>>>,
    in_flight_refresh_id: Option<u64>,
    refresh_grace: Duration,
    stall_timeout: Duration,
    shutdown_grace: Duration,
    lock: Option<RefreshLockGuard>,
}

impl AppServerChild {
    fn spawn(codex_bin: &Path, timeouts: AppServerTimeouts, lock: Option<RefreshLockGuard>) -> Result<Self, AuthError> {
        let mut child = Command::new(codex_bin)
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let stdin = child.stdin.take().ok_or_else(|| AuthError::AppServer("failed to open stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| AuthError::AppServer("failed to open stdout".into()))?;
        let reader = BufReader::new(stdout).lines();

        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            reader: Some(reader),
            in_flight_refresh_id: None,
            refresh_grace: timeouts.supervisor_grace,
            stall_timeout: timeouts.stall_timeout,
            shutdown_grace: timeouts.shutdown_grace,
            lock,
        })
    }

    /// Persists and verifies the child lease under the store lock before dispatching any RPC that can
    /// rotate single-use credentials, so an abrupt parent exit (without `Drop`) still serializes peers.
    fn begin_in_flight_rpc(&mut self, id: u64, lease_duration: Duration) -> Result<(), AuthError> {
        let child_pid = self.child.as_ref().and_then(tokio::process::Child::id);
        if let Some(ref mut guard) = self.lock {
            guard.write_and_verify_lease(lease_duration, child_pid)?;
        }
        self.in_flight_refresh_id = Some(id);
        Ok(())
    }

    fn clear_in_flight_rpc(&mut self) {
        self.in_flight_refresh_id = None;
        if let Some(ref mut guard) = self.lock {
            guard.clear_lease();
        }
    }

    async fn send_json(&mut self, value: &Value) -> Result<(), AuthError> {
        let stdin = self.stdin.as_mut().ok_or_else(|| AuthError::AppServer("stdin closed".into()))?;
        send_json_line(stdin, value).await
    }

    async fn read_response(&mut self, id: u64, timeout: Duration) -> Result<Value, RpcReadError> {
        let reader = match self.reader.as_mut() {
            Some(reader) => reader,
            None => return Err(RpcReadError::Eof),
        };
        read_response_for_id(reader, id, timeout).await
    }

    /// Closes stdin so `codex app-server` flushes and exits cleanly, falling back to kill/reap after grace,
    /// clears any refresh lease, and returns the held refresh lock so callers can keep or release it.
    async fn finish(mut self) -> Option<RefreshLockGuard> {
        self.in_flight_refresh_id = None;
        drop(self.stdin.take());
        drop(self.reader.take());
        if let Some(mut child) = self.child.take() {
            reap_child(&mut child, self.shutdown_grace).await;
        }
        if let Some(ref mut lock) = self.lock {
            lock.clear_lease();
        }
        self.lock.take()
    }
}

impl Drop for AppServerChild {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let stdin = self.stdin.take();
        let reader = self.reader.take();
        let in_flight_refresh_id = self.in_flight_refresh_id;
        let refresh_grace = self.refresh_grace;
        let stall_timeout = self.stall_timeout;
        let shutdown_grace = self.shutdown_grace;
        let mut lock = self.lock.take();

        // Synchronously refresh the lease (with child PID and hard ceiling) before spawning or returning
        // so even if a CLI's Tokio runtime shuts down immediately, peers wait while the child is active
        // yet recover once the hard stall ceiling expires.
        if in_flight_refresh_id.is_some()
            && let Some(ref mut guard) = lock
        {
            let _ = guard.write_lease(refresh_grace.saturating_add(stall_timeout), child.id());
        }

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(id) = in_flight_refresh_id {
                    // Keep stdin open and drain stdout until a matching RPC response arrives or grace expires
                    // so Codex can persist any rotated single-use refresh token.
                    let completed = match reader {
                        Some(mut reader) => matches!(
                            read_response_for_id(&mut reader, id, refresh_grace).await,
                            Ok(_) | Err(RpcReadError::JsonRpc(_))
                        ),
                        None => false,
                    };
                    drop(stdin);
                    if completed {
                        reap_child(&mut child, shutdown_grace).await;
                    } else {
                        // Do not kill on short shutdown_grace when no matching response was observed (timeout,
                        // early stdout EOF, or I/O error): let Codex finish and exit naturally, reaping only
                        // if the child stays permanently stalled past `stall_timeout`.
                        reap_child(&mut child, stall_timeout).await;
                    }
                } else {
                    drop(stdin);
                    reap_child(&mut child, shutdown_grace).await;
                }
                if let Some(ref mut guard) = lock {
                    guard.clear_lease();
                }
            });
        } else if in_flight_refresh_id.is_none() {
            drop(stdin);
            let _ = child.start_kill();
        }
    }
}

async fn reap_child(child: &mut tokio::process::Child, grace: Duration) {
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

fn candidate_rank(freshness: &TokenFreshness, refresh_mode: bool) -> Option<u8> {
    match freshness {
        TokenFreshness::Valid { .. } => Some(4),
        TokenFreshness::NonJwt | TokenFreshness::MissingExpiry => Some(3),
        TokenFreshness::NearExpiry { .. } => Some(2),
        TokenFreshness::Malformed => (!refresh_mode).then_some(1),
        TokenFreshness::Expired { .. } => (!refresh_mode).then_some(0),
    }
}

fn extract_account_read_credentials(account_resp: &Value, codex_bin: &Path) -> Option<Credentials> {
    let result = account_resp.get("result")?;
    let token = result
        .get("accessToken")
        .or_else(|| result.pointer("/account/accessToken"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)?;
    let account_id = result
        .get("accountId")
        .or_else(|| result.pointer("/account/accountId"))
        .and_then(|v| v.as_str())
        .and_then(|id| sanitize_account_id(id, &token, None, None))
        .or_else(|| {
            extract_chatgpt_account_id_from_jwt(&token).and_then(|id| sanitize_account_id(&id, &token, None, None))
        });

    Some(Credentials { access_token: token, account_id, source: AuthSource::CodexAppServer(codex_bin.to_path_buf()) })
}

enum AuthStatusOutcome {
    Credentials(Credentials),
    ApiKey,
    None,
}

fn parse_get_auth_status(resp: &Value, codex_bin: &Path) -> AuthStatusOutcome {
    let Some(result) = resp.get("result") else {
        return AuthStatusOutcome::None;
    };
    let auth_method = result.get("authMethod").and_then(|v| v.as_str());
    match auth_method {
        Some("apikey") => return AuthStatusOutcome::ApiKey,
        Some("chatgpt" | "chatgptAuthTokens") => {}
        _ => return AuthStatusOutcome::None,
    }
    let Some(token) =
        result.get("authToken").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
    else {
        return AuthStatusOutcome::None;
    };
    let account_id =
        extract_chatgpt_account_id_from_jwt(&token).and_then(|id| sanitize_account_id(&id, &token, None, None));
    AuthStatusOutcome::Credentials(Credentials {
        access_token: token,
        account_id,
        source: AuthSource::CodexAppServer(codex_bin.to_path_buf()),
    })
}

fn account_read_user_id(resp: &Value) -> Option<String> {
    if let Some(id) = resp.pointer("/result/userId").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(id.to_owned());
    }
    resp.pointer("/result/account/email").and_then(|v| v.as_str()).and_then(normalize_email_identity)
}

fn account_read_non_chatgpt_error(resp: &Value) -> Option<AuthError> {
    let account_type = resp.pointer("/result/account/type").and_then(|v| v.as_str())?;
    match account_type {
        "chatgpt" => None,
        "apiKey" => Some(AuthError::NotSignedIn("Codex is using an API key; Skydive requires ChatGPT sign-in.".into())),
        _ => Some(AuthError::NotSignedIn("Codex is not signed in with a ChatGPT account.".into())),
    }
}

fn rpc_error_to_auth_error(method: &str, err: RpcReadError) -> AuthError {
    match err {
        RpcReadError::JsonRpc(Some(code)) => {
            AuthError::AppServer(format!("{method} failed (JSON-RPC error code {code})"))
        }
        RpcReadError::JsonRpc(None) => AuthError::AppServer(format!("{method} failed (JSON-RPC error)")),
        RpcReadError::Eof => AuthError::AppServer("codex app-server exited before returning a response".into()),
        RpcReadError::TimedOut => AuthError::AppServer("timed out waiting for codex app-server".into()),
        RpcReadError::Io(io_err) => AuthError::Io(io_err),
    }
}

struct CandidateSelection {
    best: Option<(Credentials, TokenIdentity)>,
    saw_expired: bool,
    saw_malformed: bool,
    saw_unrotated: bool,
    saw_account_switch: bool,
}

fn select_best_candidate(
    candidates: impl IntoIterator<Item = (Credentials, TokenIdentity)>,
    refresh_mode: bool,
    refresh_ctx: Option<&RefreshContext>,
    now: i64,
    leeway: Duration,
) -> CandidateSelection {
    let mut best: Option<(u8, Credentials, TokenIdentity)> = None;
    let mut saw_expired = false;
    let mut saw_malformed = false;
    let mut saw_unrotated = false;
    let mut saw_account_switch = false;

    for (candidate, identity) in candidates {
        let freshness = candidate.freshness_at(now, leeway);
        if let Some(ctx) = refresh_ctx {
            if candidate.access_token == ctx.original_token {
                saw_unrotated = true;
                if freshness.is_expired() {
                    saw_expired = true;
                }
                continue;
            }
            if matches!(freshness, TokenFreshness::Malformed) {
                saw_malformed = true;
                continue;
            }
            if !matches_original_identity(&ctx.identity, &identity) {
                saw_account_switch = true;
                continue;
            }
        }

        if freshness.is_expired() {
            saw_expired = true;
        }
        if matches!(freshness, TokenFreshness::Malformed) {
            saw_malformed = true;
        }

        if let Some(rank) = candidate_rank(&freshness, refresh_mode)
            && best.as_ref().is_none_or(|(best_rank, _, _)| rank > *best_rank)
        {
            best = Some((rank, candidate, identity));
        }
    }

    CandidateSelection {
        best: best.map(|(_, creds, identity)| (creds, identity)),
        saw_expired,
        saw_malformed,
        saw_unrotated,
        saw_account_switch,
    }
}

fn reconcile_disk_on_timeout(
    auth_path: Option<&Path>,
    codex_bin: &Path,
    refresh_token: bool,
    refresh_ctx: Option<&RefreshContext>,
    fallback_user_id: Option<&str>,
    now: i64,
    leeway: Duration,
) -> Option<Result<AppServerOutcome, AuthError>> {
    let (disk_creds, disk_identity) = read_disk_candidate(auth_path, codex_bin)?;
    let identity = merge_identity(disk_identity, fallback_user_id);
    let selection = select_best_candidate([(disk_creds, identity)], true, refresh_ctx, now, leeway);
    if let Some((creds, resolved_identity)) = selection.best {
        // Never reconcile an expired or near-expiry token from an initial (`refreshToken: false`)
        // timeout, which would drop the lock and trigger an unlocked retry while the supervisor runs.
        if !refresh_token && creds.freshness_at(now, leeway).needs_refresh() {
            return None;
        }
        return Some(Ok((creds, resolved_identity, None)));
    }
    if selection.saw_account_switch {
        return Some(
            Err(refresh_ctx.map_or_else(account_switched_error, |ctx| identity_mismatch_error(&ctx.identity))),
        );
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn query_codex_app_server(
    codex_bin: &Path,
    auth_path: Option<&Path>,
    refresh_token: bool,
    refresh_ctx: Option<&RefreshContext>,
    lock: Option<RefreshLockGuard>,
    now_unix: impl Fn() -> i64,
    leeway: Duration,
    timeouts: AppServerTimeouts,
) -> Result<AppServerOutcome, AuthError> {
    debug!(codex = %codex_bin.display(), refresh_token, "Querying codex app-server");

    let mut proc = AppServerChild::spawn(codex_bin, timeouts, lock)?;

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
    if let Err(err) = proc.send_json(&init_req).await {
        let _ = proc.finish().await;
        return Err(err);
    }
    if let Err(err) = proc.read_response(1, timeouts.read).await {
        let _ = proc.finish().await;
        return Err(rpc_error_to_auth_error("initialize", err));
    }

    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    });
    if let Err(err) = proc.send_json(&initialized_notif).await {
        let _ = proc.finish().await;
        return Err(err);
    }

    let read_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "account/read",
        "params": { "refreshToken": refresh_token }
    });
    // Persist and verify the child lease BEFORE dispatching any RPC that can rotate credentials,
    // so an abrupt parent exit, timeout, or cancellation never races or kills Codex mid-persistence.
    if let Err(err) = proc.begin_in_flight_rpc(2, timeouts.in_flight_lease()) {
        let _ = proc.finish().await;
        return Err(err);
    }
    if let Err(err) = proc.send_json(&read_req).await {
        let _ = proc.finish().await;
        return Err(err);
    }

    let account_read_res = proc.read_response(2, timeouts.refresh).await;
    if let Err(err @ (RpcReadError::TimedOut | RpcReadError::Eof | RpcReadError::Io(_))) = account_read_res {
        // No matching RPC response arrived (timeout, early stdout EOF, or I/O error). Drop `proc` with
        // `in_flight_refresh_id = Some(2)` so the supervisor holds the lock and waits past short grace.
        drop(proc);
        if let Some(reconciled) =
            reconcile_disk_on_timeout(auth_path, codex_bin, refresh_token, refresh_ctx, None, now_unix(), leeway)
        {
            return reconciled;
        }
        return Err(rpc_error_to_auth_error("account/read", err));
    }
    proc.clear_in_flight_rpc();

    let mut rpc_candidates: Vec<(Credentials, TokenIdentity)> = Vec::new();
    let mut rpc_user_id: Option<String> = None;
    let mut signed_out = false;
    let mut account_read_missing_result = false;
    let mut account_read_err: Option<AuthError> = None;
    let mut need_get_auth_status = false;
    let mut get_auth_status_refresh = false;

    match account_read_res {
        Ok(resp) => {
            if let Some(err) = account_read_non_chatgpt_error(&resp) {
                let _ = proc.finish().await;
                return Err(err);
            }
            rpc_user_id = account_read_user_id(&resp);
            if resp.get("result").is_none() {
                account_read_missing_result = true;
            } else if resp.pointer("/result/account") == Some(&Value::Null) {
                signed_out = true;
            }
            if let Some(creds) = extract_account_read_credentials(&resp, codex_bin) {
                let id = merge_identity(extract_token_identity(&creds), rpc_user_id.as_deref());
                rpc_candidates.push((creds, id));
            } else if !signed_out {
                // Standard Codex `account/read` omits token fields; query `getAuthStatus` if disk has no usable token.
                let disk_terminal = read_disk_candidate(auth_path, codex_bin).is_some_and(|(disk, id)| {
                    let id = merge_identity(id, rpc_user_id.as_deref());
                    let sel = select_best_candidate([(disk, id)], refresh_token, refresh_ctx, now_unix(), leeway);
                    sel.best.is_some() || sel.saw_account_switch
                });
                if !disk_terminal {
                    need_get_auth_status = true;
                }
            }
        }
        Err(RpcReadError::JsonRpc(code)) => {
            account_read_err = Some(rpc_error_to_auth_error("account/read", RpcReadError::JsonRpc(code)));
            // Codex may have refreshed credentials before failing workspace discovery (e.g. -32603),
            // or the server may not implement `account/read` (-32601).
            let disk_terminal = read_disk_candidate(auth_path, codex_bin).is_some_and(|disk| {
                let sel = select_best_candidate([disk], refresh_token, refresh_ctx, now_unix(), leeway);
                sel.best.is_some() || sel.saw_account_switch
            });
            if !disk_terminal {
                need_get_auth_status = true;
                get_auth_status_refresh = refresh_token && code == Some(JSONRPC_METHOD_NOT_FOUND);
            }
        }
        Err(err) => {
            account_read_err = Some(rpc_error_to_auth_error("account/read", err));
        }
    }

    let mut auth_status_api_key = false;
    if need_get_auth_status {
        let status_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "getAuthStatus",
            "params": {
                "includeToken": true,
                "refreshToken": get_auth_status_refresh
            }
        });
        // Codex can proactively rotate credentials during `getAuthStatus` even when `refreshToken: false`.
        if let Err(err) = proc.begin_in_flight_rpc(3, timeouts.in_flight_lease()) {
            let _ = proc.finish().await;
            return Err(err);
        }
        if proc.send_json(&status_req).await.is_ok() {
            match proc.read_response(3, timeouts.refresh).await {
                Ok(status_resp) => {
                    proc.clear_in_flight_rpc();
                    match parse_get_auth_status(&status_resp, codex_bin) {
                        AuthStatusOutcome::Credentials(creds) => {
                            let id = merge_identity(extract_token_identity(&creds), rpc_user_id.as_deref());
                            rpc_candidates.push((creds, id));
                        }
                        AuthStatusOutcome::ApiKey => auth_status_api_key = true,
                        AuthStatusOutcome::None => {}
                    }
                }
                Err(err @ (RpcReadError::TimedOut | RpcReadError::Eof | RpcReadError::Io(_))) => {
                    // No matching response arrived on `getAuthStatus`: keep `in_flight_refresh_id = Some(3)`
                    // so the supervisor never SIGKILLs an in-flight proactive rotation.
                    drop(proc);
                    if let Some(reconciled) = reconcile_disk_on_timeout(
                        auth_path,
                        codex_bin,
                        refresh_token,
                        refresh_ctx,
                        rpc_user_id.as_deref(),
                        now_unix(),
                        leeway,
                    ) {
                        return reconciled;
                    }
                    if let Some(prev_err) = account_read_err {
                        return Err(prev_err);
                    }
                    return Err(rpc_error_to_auth_error("getAuthStatus", err));
                }
                Err(RpcReadError::JsonRpc(_)) => {
                    proc.clear_in_flight_rpc();
                }
            }
        } else {
            proc.clear_in_flight_rpc();
        }
    }

    let lock = proc.finish().await;

    if auth_status_api_key {
        return Err(AuthError::NotSignedIn("Codex is using an API key; Skydive requires ChatGPT sign-in.".into()));
    }

    let mut all_candidates = Vec::with_capacity(rpc_candidates.len() + 1);
    if let Some((disk_creds, disk_identity)) = read_disk_candidate(auth_path, codex_bin) {
        all_candidates.push((disk_creds, merge_identity(disk_identity, rpc_user_id.as_deref())));
    }
    all_candidates.extend(rpc_candidates);

    let selection = select_best_candidate(all_candidates, refresh_token, refresh_ctx, now_unix(), leeway);
    if let Some((creds, resolved_identity)) = selection.best {
        return Ok((creds, resolved_identity, lock));
    }

    if selection.saw_account_switch {
        return Err(refresh_ctx.map_or_else(account_switched_error, |ctx| identity_mismatch_error(&ctx.identity)));
    }

    if let Some(err) = account_read_err {
        return Err(err);
    }

    if refresh_token {
        if selection.saw_malformed {
            return Err(malformed_after_refresh_error());
        }
        if selection.saw_expired {
            return Err(AuthError::TokenExpired(
                "ChatGPT/Codex access token remained expired after automatic refresh via `codex app-server`.".into(),
            ));
        }
        if selection.saw_unrotated || signed_out {
            return Err(AuthError::TokenExpired(
                "ChatGPT/Codex access token was not rotated during automatic refresh via `codex app-server`.".into(),
            ));
        }
    }

    if account_read_missing_result {
        return Err(AuthError::AppServer("missing result from account/read".into()));
    }

    Err(AuthError::NotSignedIn(
        "Sign in with `codex login` or `opendyv auth login` to authenticate with ChatGPT.".into(),
    ))
}

fn read_disk_candidate(auth_path: Option<&Path>, codex_bin: &Path) -> Option<(Credentials, TokenIdentity)> {
    let path = auth_path?;
    if !path.exists() {
        return None;
    }
    let (creds, identity) = read_auth_file_with_identity(path).ok()?;
    Some((Credentials { source: AuthSource::CodexAppServer(codex_bin.to_path_buf()), ..creds }, identity))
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
    timeout: Duration,
) -> Result<Value, RpcReadError> {
    tokio::time::timeout(timeout, async {
        while let Some(line) = reader.next_line().await.map_err(RpcReadError::Io)? {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v.get("id").and_then(|x| x.as_u64()) == Some(id)
            {
                if let Some(err) = v.get("error") {
                    let code = err.get("code").and_then(|c| c.as_i64());
                    return Err(RpcReadError::JsonRpc(code));
                }
                return Ok(v);
            }
        }
        Err(RpcReadError::Eof)
    })
    .await
    .map_err(|_| RpcReadError::TimedOut)?
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const TEST_NOW: i64 = 1_800_000_000;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("opendyv-auth-test-{label}-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Ok(lock_path) = refresh_lock_path(&store_key_for_lock(Some(&self.0.join("auth.json")))) {
                let _ = std::fs::remove_file(lock_path);
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_jwt(payload: Value) -> String {
        let header_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload_b64 =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        format!("{header_b64}.{payload_b64}.synthetic_sig_marker")
    }

    fn make_jwt_for_identity(exp: i64, account_id: Option<&str>, user_id: &str) -> String {
        let mut payload = json!({
            "exp": exp,
            "sub": user_id,
            "secret_claim": "synthetic-never-leak-claim",
        });
        if let Some(acct) = account_id {
            payload["https://api.openai.com/auth"] = json!({
                "chatgpt_account_id": acct,
                "chatgpt_user_id": user_id,
            });
        }
        make_jwt(payload)
    }

    fn make_jwt_with_exp(exp: i64, account_id: Option<&str>) -> String {
        make_jwt_for_identity(exp, account_id, "synthetic-user-subject")
    }

    fn write_auth_file(dir: &Path, access_token: &str, account_id: Option<&str>) -> PathBuf {
        let path = dir.join("auth.json");
        let body = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": access_token,
                "account_id": account_id,
            }
        });
        std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        path
    }

    async fn resolve_fixture(env: &[(&str, &str)]) -> Result<Credentials, AuthError> {
        let get = |key: &str| env.iter().find(|(name, _)| *name == key).map(|(_, value)| OsString::from(value));
        resolve_with(get, async {
            assert!(!env.iter().any(|(name, _)| name.starts_with("MYDIVE_")), "unexpected Codex lookup");
            Ok(Credentials {
                access_token: "synthetic-codex".into(),
                account_id: None,
                source: AuthSource::CodexAuthFile("auth.json".into()),
            })
        })
        .await
    }

    #[tokio::test]
    async fn legacy_overrides_block_codex_without_a_nonblank_token() {
        let token = ("MYDIVE_ACCESS_TOKEN", "synthetic-legacy-token");
        let account = ("MYDIVE_ACCOUNT_ID", "synthetic-legacy-account");
        for legacy in [vec![token], vec![account], vec![token, account]] {
            for modern in [None, Some(""), Some(" \t ")] {
                let mut env = legacy.clone();
                env.extend(modern.map(|value| ("OPENDYV_ACCESS_TOKEN", value)));
                let error = resolve_fixture(&env).await.unwrap_err().to_string();
                for (name, value) in &legacy {
                    assert!(error.contains(name));
                    assert!(error.contains(&name.replace("MYDIVE_", "OPENDYV_")));
                    assert!(!error.contains(value));
                }
                assert!(error.to_lowercase().contains("rename"));
                assert!(error.contains("unset"));
            }
        }
    }

    #[tokio::test]
    async fn empty_legacy_override_still_blocks_codex() {
        assert!(resolve_fixture(&[("MYDIVE_ACCESS_TOKEN", "")]).await.is_err());
        assert!(resolve_fixture(&[("MYDIVE_ACCOUNT_ID", "")]).await.is_err());
    }

    #[tokio::test]
    async fn modern_token_takes_precedence_and_never_uses_legacy_account() {
        for (account, expected) in [(" modern-account ", Some("modern-account")), ("  ", None)] {
            let creds = resolve_fixture(&[
                ("OPENDYV_ACCESS_TOKEN", " modern-token "),
                ("OPENDYV_ACCOUNT_ID", account),
                ("MYDIVE_ACCESS_TOKEN", "legacy-token"),
                ("MYDIVE_ACCOUNT_ID", "legacy-account"),
            ])
            .await
            .unwrap();
            assert_eq!(creds.source, AuthSource::EnvVar);
            assert_eq!(creds.access_token, "modern-token");
            assert_eq!(creds.account_id.as_deref(), expected);
        }
    }

    #[tokio::test]
    async fn no_legacy_overrides_preserves_codex_fallback() {
        for env in [&[][..], &[("OPENDYV_ACCESS_TOKEN", " \t ")], &[("OPENDYV_ACCOUNT_ID", "modern-account")]] {
            let creds = resolve_fixture(env).await.unwrap();
            assert_eq!(creds.source, AuthSource::CodexAuthFile("auth.json".into()));
            assert_eq!(creds.access_token, "synthetic-codex");
        }
    }

    #[tokio::test]
    async fn legacy_override_guard_blocks_even_when_auth_file_is_expired() {
        let dir = TempDirGuard::new("legacy-expired");
        let expired_jwt = make_jwt_with_exp(TEST_NOW - 600, Some("acct_expired"));
        let auth_path = write_auth_file(dir.path(), &expired_jwt, None);
        let app_server_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&app_server_calls);

        let env = [("MYDIVE_ACCESS_TOKEN", "synthetic-legacy-secret")];
        let get = |key: &str| env.iter().find(|(name, _)| *name == key).map(|(_, value)| OsString::from(value));
        let err = resolve_with(
            get,
            resolve_from_codex_with(
                Some(auth_path),
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                Duration::from_secs(2),
                move |_, _, _| {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    async { panic!("app-server must not run when MYDIVE_* is set") }
                },
            ),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, AuthError::LegacyOverride(_)));
        assert_eq!(app_server_calls.load(Ordering::SeqCst), 0);
        let display = err.to_string();
        assert!(!display.contains("synthetic-legacy-secret"));
        assert!(!display.contains(&expired_jwt));
    }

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

    #[test]
    fn inspects_valid_near_expiry_and_expired_jwt_claims() {
        let valid_jwt = make_jwt_with_exp(TEST_NOW + 301, None);
        let valid = inspect_token_freshness_at(&valid_jwt, TEST_NOW, DEFAULT_EXPIRY_LEEWAY);
        assert_eq!(valid, TokenFreshness::Valid { expires_at_unix: TEST_NOW + 301, seconds_remaining: 301 });
        assert!(valid.is_valid());
        assert!(!valid.needs_refresh());
        assert!(!valid.is_expired());
        assert_eq!(valid.expires_at_unix(), Some(TEST_NOW + 301));
        assert_eq!(valid.seconds_remaining(), Some(301));

        for remaining in [300, 120, 1] {
            let near_jwt = make_jwt_with_exp(TEST_NOW + remaining, None);
            let near = inspect_token_freshness_at(&near_jwt, TEST_NOW, DEFAULT_EXPIRY_LEEWAY);
            assert_eq!(
                near,
                TokenFreshness::NearExpiry { expires_at_unix: TEST_NOW + remaining, seconds_remaining: remaining }
            );
            assert!(near.is_near_expiry());
            assert!(near.needs_refresh());
            assert!(!near.is_expired());
        }

        for remaining in [0, -1, -3600] {
            let exp_jwt = make_jwt_with_exp(TEST_NOW + remaining, None);
            let expired = inspect_token_freshness_at(&exp_jwt, TEST_NOW, DEFAULT_EXPIRY_LEEWAY);
            assert_eq!(
                expired,
                TokenFreshness::Expired { expires_at_unix: TEST_NOW + remaining, seconds_remaining: remaining }
            );
            assert!(expired.is_expired());
            assert!(expired.needs_refresh());
            assert!(!expired.is_valid());
        }

        let extreme = inspect_token_freshness_at(&make_jwt_with_exp(i64::MIN, None), TEST_NOW, DEFAULT_EXPIRY_LEEWAY);
        assert!(extreme.is_expired());
        assert!(extreme.to_string().contains("expired"));
    }

    #[test]
    fn inspects_fractional_and_large_numeric_exp_claims() {
        let fractional = make_jwt(json!({ "exp": (TEST_NOW + 600) as f64 + 0.75 }));
        assert_eq!(
            inspect_token_freshness_at(&fractional, TEST_NOW, DEFAULT_EXPIRY_LEEWAY),
            TokenFreshness::Valid { expires_at_unix: TEST_NOW + 600, seconds_remaining: 600 }
        );

        let huge_u64 = make_jwt(json!({ "exp": u64::MAX }));
        assert!(inspect_token_freshness_at(&huge_u64, TEST_NOW, DEFAULT_EXPIRY_LEEWAY).is_valid());
    }

    #[test]
    fn inspects_missing_expiry_malformed_and_non_jwt_tokens() {
        let missing_exp = make_jwt(json!({ "sub": "synthetic-user" }));
        assert_eq!(
            inspect_token_freshness_at(&missing_exp, TEST_NOW, DEFAULT_EXPIRY_LEEWAY),
            TokenFreshness::MissingExpiry
        );

        let valid_header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let valid_payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{}}}"#, TEST_NOW + 600));
        let non_json_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("not-json");
        let array_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("[1,2,3]");
        let oversized = format!("{valid_header}.{}.sig", "a".repeat(MAX_JWT_BYTES + 1));

        for malformed in [
            format!("{valid_header}.!!!invalid-base64!!!.sig"),
            format!("!!!invalid-header!!!.{valid_payload}.sig"),
            format!("{valid_header}.{non_json_b64}.sig"),
            format!("{non_json_b64}.{valid_payload}.sig"),
            format!("{array_b64}.{valid_payload}.sig"),
            format!("{valid_header}.{array_b64}.sig"),
            format!(".{valid_payload}.sig"),
            format!("{valid_header}..sig"),
            format!("{valid_header}.{valid_payload}.bad sig!"),
            format!("{valid_header}.{valid_payload}.a"),
            format!("{valid_header}.{valid_payload}.abcde"),
            make_jwt(json!({ "exp": "1800000600" })),
            make_jwt(json!({ "exp": true })),
            make_jwt(json!({ "exp": null })),
            make_jwt(json!({ "exp": {} })),
            oversized,
        ] {
            assert_eq!(
                inspect_token_freshness_at(&malformed, TEST_NOW, DEFAULT_EXPIRY_LEEWAY),
                TokenFreshness::Malformed,
                "expected Malformed for token length {}",
                malformed.len()
            );
        }

        for non_jwt in ["", "synthetic-opaque-token", "two.segments", "a.b.c.d"] {
            assert_eq!(
                inspect_token_freshness_at(non_jwt, TEST_NOW, DEFAULT_EXPIRY_LEEWAY),
                TokenFreshness::NonJwt,
                "expected NonJwt for {non_jwt:?}"
            );
        }
    }

    #[test]
    fn token_freshness_debug_display_and_json_never_disclose_token_contents() {
        let jwt = make_jwt_with_exp(TEST_NOW + 600, Some("acct_secret_id"));
        let freshness = inspect_token_freshness_at(&jwt, TEST_NOW, DEFAULT_EXPIRY_LEEWAY);
        let serialized = serde_json::to_string(&freshness).unwrap();
        let debug = format!("{freshness:?}");
        let display = format!("{freshness}");

        for output in [&serialized, &debug, &display] {
            assert!(!output.contains(&jwt));
            assert!(!output.contains("synthetic_sig_marker"));
            assert!(!output.contains("synthetic-never-leak-claim"));
            assert!(!output.contains("acct_secret_id"));
        }
        assert!(serialized.contains(r#""status":"valid""#));
        assert!(serialized.contains(&format!(r#""expires_at_unix":{}"#, TEST_NOW + 600)));
    }

    #[test]
    fn malformed_auth_file_error_never_discloses_token() {
        let dir = TempDirGuard::new("malformed-auth-json");
        let path = dir.path().join("auth.json");
        let secret = "synthetic-do-not-leak-secret-token";
        std::fs::write(&path, format!(r#"{{"tokens": "{secret}"}}"#)).unwrap();

        let err = resolve_from_auth_file(&path).unwrap_err();
        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(!display.contains(secret), "Display leaked token: {display}");
        assert!(!debug.contains(secret), "Debug leaked token: {debug}");
        assert!(display.contains("auth.json"));
    }

    fn ok_outcome(creds: Credentials, lock: Option<RefreshLockGuard>) -> Result<AppServerOutcome, AuthError> {
        let id = extract_token_identity(&creds);
        Ok((creds, id, lock))
    }

    #[tokio::test]
    async fn valid_and_non_jwt_auth_files_skip_app_server() {
        let dir = TempDirGuard::new("skip-refresh");
        for token in [
            make_jwt_with_exp(TEST_NOW + 3600, Some("acct_valid")),
            make_jwt(json!({ "sub": "no-exp" })),
            "synthetic-opaque-token".to_string(),
        ] {
            let auth_path = write_auth_file(dir.path(), &token, Some("acct_valid"));
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_ref = Arc::clone(&calls);

            let creds = resolve_from_codex_with(
                Some(auth_path.clone()),
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                Duration::from_secs(2),
                move |_, _, _| {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    async { panic!("app-server should not be invoked for non-expiring token") }
                },
            )
            .await
            .unwrap();

            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(creds.access_token, token);
            assert_eq!(creds.source, AuthSource::CodexAuthFile(auth_path));
        }
    }

    #[tokio::test]
    async fn expired_and_near_expiry_auth_files_trigger_refresh_with_refresh_token_true() {
        for (label, initial_exp) in [("expired", TEST_NOW - 120), ("near-expiry", TEST_NOW + 60)] {
            let dir = TempDirGuard::new(label);
            let old_jwt = make_jwt_with_exp(initial_exp, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 7200, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &old_jwt, None);

            let refresh_flags = Arc::new(tokio::sync::Mutex::new(Vec::new()));
            let flags_ref = Arc::clone(&refresh_flags);
            let fresh_clone = fresh_jwt.clone();

            let creds = resolve_from_codex_with(
                Some(auth_path),
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                Duration::from_secs(2),
                move |refresh_token, _ctx, lock| {
                    let flags_ref = Arc::clone(&flags_ref);
                    let fresh_clone = fresh_clone.clone();
                    async move {
                        flags_ref.lock().await.push(refresh_token);
                        ok_outcome(
                            Credentials {
                                access_token: fresh_clone,
                                account_id: Some("acct_same".into()),
                                source: AuthSource::CodexAppServer(PathBuf::from("codex")),
                            },
                            lock,
                        )
                    }
                },
            )
            .await
            .unwrap();

            assert_eq!(*refresh_flags.lock().await, vec![true], "case={label}");
            assert_eq!(creds.access_token, fresh_jwt);
            assert_eq!(creds.account_id.as_deref(), Some("acct_same"));
            assert_eq!(creds.source, AuthSource::CodexAppServer(PathBuf::from("codex")));
        }
    }

    #[tokio::test]
    async fn refresh_rejects_account_or_user_switch() {
        for (label, replacement_acct, replacement_user) in [
            ("workspace-switch", Some("acct_other"), "synthetic-user-subject"),
            ("user-switch", Some("acct_orig"), "other-user-subject"),
        ] {
            let dir = TempDirGuard::new(label);
            let old_jwt = make_jwt_for_identity(TEST_NOW - 60, Some("acct_orig"), "synthetic-user-subject");
            let switched_jwt = make_jwt_for_identity(TEST_NOW + 3600, replacement_acct, replacement_user);
            let auth_path = write_auth_file(dir.path(), &old_jwt, Some("acct_orig"));
            let switched_clone = switched_jwt.clone();
            let acct_owned = replacement_acct.map(str::to_owned);

            let err = resolve_from_codex_with(
                Some(auth_path),
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                Duration::from_secs(2),
                move |refresh_token, _, lock| {
                    assert!(refresh_token);
                    let token = switched_clone.clone();
                    let acct = acct_owned.clone();
                    async move {
                        ok_outcome(
                            Credentials {
                                access_token: token,
                                account_id: acct,
                                source: AuthSource::CodexAppServer(PathBuf::from("codex")),
                            },
                            lock,
                        )
                    }
                },
            )
            .await
            .unwrap_err();

            assert!(matches!(err, AuthError::TokenExpired(_)), "case={label}: {err}");
            let display = err.to_string();
            assert!(display.contains("account or workspace changed"), "{display}");
            assert!(display.contains("opendyv auth login"), "{display}");
            assert!(!display.contains("acct_orig"), "leaked original account id: {display}");
            assert!(!display.contains("acct_other"), "leaked switched account id: {display}");
            assert!(!display.contains(&switched_jwt), "leaked switched token: {display}");
        }
    }

    #[tokio::test]
    async fn refresh_rejects_unrotated_near_expiry_and_malformed_replacements() {
        let dir = TempDirGuard::new("unrotated-near");
        let near_jwt = make_jwt_with_exp(TEST_NOW + 60, Some("acct_same"));
        let auth_path = write_auth_file(dir.path(), &near_jwt, Some("acct_same"));
        let near_clone = near_jwt.clone();

        let err = resolve_from_codex_with(
            Some(auth_path),
            || TEST_NOW,
            DEFAULT_EXPIRY_LEEWAY,
            Duration::from_secs(2),
            move |refresh_token, _, lock| {
                assert!(refresh_token);
                let same = near_clone.clone();
                async move {
                    ok_outcome(
                        Credentials {
                            access_token: same,
                            account_id: Some("acct_same".into()),
                            source: AuthSource::CodexAppServer(PathBuf::from("codex")),
                        },
                        lock,
                    )
                }
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AuthError::TokenExpired(_)));
        assert!(err.to_string().contains("not rotated"), "{err}");
        assert!(!err.to_string().contains(&near_jwt));

        let dir2 = TempDirGuard::new("malformed-replacement");
        let expired_jwt = make_jwt_with_exp(TEST_NOW - 60, None);
        let auth_path2 = write_auth_file(dir2.path(), &expired_jwt, None);
        let malformed = "eyJhbGciOiJub25lIn0.!!!bad-base64!!!.sig".to_string();
        let malformed_clone = malformed.clone();

        let err2 = resolve_from_codex_with(
            Some(auth_path2),
            || TEST_NOW,
            DEFAULT_EXPIRY_LEEWAY,
            Duration::from_secs(2),
            move |refresh_token, _, lock| {
                assert!(refresh_token);
                let bad = malformed_clone.clone();
                async move {
                    ok_outcome(
                        Credentials {
                            access_token: bad,
                            account_id: None,
                            source: AuthSource::CodexAppServer(PathBuf::from("codex")),
                        },
                        lock,
                    )
                }
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err2, AuthError::TokenExpired(_)));
        assert!(err2.to_string().contains("malformed"), "{err2}");
        assert!(!err2.to_string().contains(&malformed));
    }

    #[tokio::test]
    async fn refresh_failure_when_codex_missing_returns_clear_relogin_error() {
        let dir = TempDirGuard::new("codex-missing");
        let old_jwt = make_jwt_with_exp(TEST_NOW - 10, None);
        let auth_path = write_auth_file(dir.path(), &old_jwt, None);

        let err = resolve_from_codex_with(
            Some(auth_path),
            || TEST_NOW,
            DEFAULT_EXPIRY_LEEWAY,
            Duration::from_secs(2),
            |refresh_token, _, _| {
                assert!(refresh_token);
                async { Err(AuthError::CodexNotFound) }
            },
        )
        .await
        .unwrap_err();

        let display = err.to_string();
        assert!(matches!(err, AuthError::TokenExpired(_)));
        assert!(display.contains("CODEX_CLI_PATH"), "{display}");
        assert!(display.contains("opendyv auth login"), "{display}");
        assert!(display.contains("codex login"), "{display}");
        assert!(!display.contains(&old_jwt));
    }

    #[tokio::test]
    async fn refreshed_token_still_expired_fails_with_clear_relogin_instructions() {
        let dir = TempDirGuard::new("still-expired");
        let old_jwt = make_jwt_with_exp(TEST_NOW - 100, None);
        let still_expired_jwt = make_jwt_with_exp(TEST_NOW - 5, None);
        let auth_path = write_auth_file(dir.path(), &old_jwt, None);
        let returned = still_expired_jwt.clone();

        let err = resolve_from_codex_with(
            Some(auth_path),
            || TEST_NOW,
            DEFAULT_EXPIRY_LEEWAY,
            Duration::from_secs(2),
            move |refresh_token, _, lock| {
                assert!(refresh_token);
                let returned = returned.clone();
                async move {
                    ok_outcome(
                        Credentials {
                            access_token: returned,
                            account_id: None,
                            source: AuthSource::CodexAppServer(PathBuf::from("codex")),
                        },
                        lock,
                    )
                }
            },
        )
        .await
        .unwrap_err();

        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(matches!(err, AuthError::TokenExpired(_)));
        assert!(display.contains("remained expired"), "{display}");
        assert!(display.contains("opendyv auth login"), "{display}");
        assert!(display.contains("codex login"), "{display}");
        assert!(!display.contains(&old_jwt));
        assert!(!display.contains(&still_expired_jwt));
        assert!(!debug.contains(&old_jwt));
        assert!(!debug.contains(&still_expired_jwt));
    }

    #[tokio::test]
    async fn missing_auth_file_retries_with_refresh_token_true_when_app_server_returns_expired() {
        let expired_jwt = make_jwt_with_exp(TEST_NOW - 10, Some("acct_keyring"));
        let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_keyring"));
        let seen_flags = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let flags_ref = Arc::clone(&seen_flags);
        let expired_clone = expired_jwt.clone();
        let fresh_clone = fresh_jwt.clone();

        let creds = resolve_from_codex_with(
            None,
            || TEST_NOW,
            DEFAULT_EXPIRY_LEEWAY,
            Duration::from_secs(2),
            move |refresh_token, _, lock| {
                let flags_ref = Arc::clone(&flags_ref);
                let expired_clone = expired_clone.clone();
                let fresh_clone = fresh_clone.clone();
                async move {
                    flags_ref.lock().await.push(refresh_token);
                    let token = if refresh_token { fresh_clone } else { expired_clone };
                    ok_outcome(
                        Credentials {
                            access_token: token,
                            account_id: Some("acct_keyring".into()),
                            source: AuthSource::CodexAppServer(PathBuf::from("codex")),
                        },
                        lock,
                    )
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(*seen_flags.lock().await, vec![false, true]);
        assert_eq!(creds.access_token, fresh_jwt);
    }

    #[cfg(unix)]
    mod unix_app_server_tests {
        use super::*;

        fn write_fake_codex(dir: &Path, script_body: &str) -> PathBuf {
            use std::io::Write;

            let bin_path = dir.join("fake-codex");
            let full = format!("#!/bin/sh\nset -eu\n{script_body}\n");
            // Write and chmod in a child process so the test process never holds a writable fd across
            // concurrent forks in parallel tests (which can otherwise trigger ETXTBSY on Linux).
            let mut child = std::process::Command::new("sh")
                .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "sh"])
                .arg(&bin_path)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(full.as_bytes()).unwrap();
            assert!(child.wait().unwrap().success());
            bin_path
        }

        fn fast_timeouts() -> AppServerTimeouts {
            AppServerTimeouts {
                read: Duration::from_secs(5),
                refresh: Duration::from_secs(5),
                supervisor_grace: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(5),
                shutdown_grace: Duration::from_millis(500),
            }
        }

        async fn resolve_with_fake_codex(
            fake_codex: &Path,
            auth_path: Option<PathBuf>,
        ) -> Result<Credentials, AuthError> {
            resolve_with_fake_codex_timeouts(fake_codex, auth_path, fast_timeouts(), Duration::from_secs(5)).await
        }

        async fn resolve_with_fake_codex_timeouts(
            fake_codex: &Path,
            auth_path: Option<PathBuf>,
            timeouts: AppServerTimeouts,
            lock_timeout: Duration,
        ) -> Result<Credentials, AuthError> {
            let fake_codex = fake_codex.to_path_buf();
            let auth_path_for_rpc = auth_path.clone();
            resolve_from_codex_with(
                auth_path,
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                lock_timeout,
                move |refresh_token, refresh_ctx, lock| {
                    let fake_codex = fake_codex.clone();
                    let auth_path = auth_path_for_rpc.clone();
                    async move {
                        query_codex_app_server(
                            &fake_codex,
                            auth_path.as_deref(),
                            refresh_token,
                            refresh_ctx.as_ref(),
                            lock,
                            || TEST_NOW,
                            DEFAULT_EXPIRY_LEEWAY,
                            timeouts,
                        )
                        .await
                    }
                },
            )
            .await
        }

        #[tokio::test]
        async fn app_server_refresh_sends_refresh_token_true_and_reloads_updated_auth_json() {
            let dir = TempDirGuard::new("rpc-disk-refresh");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let req_log = dir.path().join("requests.jsonl");
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            let fresh_auth_json = json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": fresh_jwt,
                    "account_id": "acct_same",
                }
            });
            std::fs::write(&fresh_auth_path, serde_json::to_vec(&fresh_auth_json).unwrap()).unwrap();

            let script = format!(
                r#"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{req_log}"
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"serverInfo":{{"name":"fake-codex"}}}}}}'
      ;;
    *'"method":"account/read"'*)
      cp "{fresh_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                req_log = req_log.display(),
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let creds = resolve_with_fake_codex(&fake_codex, Some(auth_path)).await.unwrap();

            assert_eq!(creds.access_token, fresh_jwt);
            assert_eq!(creds.account_id.as_deref(), Some("acct_same"));
            assert_eq!(creds.source, AuthSource::CodexAppServer(fake_codex));
            assert!(creds.freshness_at(TEST_NOW, DEFAULT_EXPIRY_LEEWAY).is_valid());

            let logged = std::fs::read_to_string(&req_log).unwrap();
            let requests: Vec<Value> = logged.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            assert_eq!(requests.len(), 3, "expected initialize + initialized + account/read: {logged}");
            assert_eq!(requests[0]["method"], "initialize");
            assert_eq!(requests[1]["method"], "initialized");
            assert_eq!(requests[2]["method"], "account/read");
            assert_eq!(requests[2]["params"]["refreshToken"], json!(true));
        }

        #[tokio::test]
        async fn app_server_fileless_keyring_uses_get_auth_status_and_refreshes_expired_token() {
            let dir = TempDirGuard::new("rpc-keyring-get-auth-status");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 60, Some("acct_keyring"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_keyring"));
            let marker = dir.path().join("refreshed");

            let resp_expired = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "authMethod": "chatgpt",
                    "authToken": expired_jwt,
                    "requiresOpenaiAuth": true
                }
            })
            .to_string();
            let resp_fresh = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "authMethod": "chatgpt",
                    "authToken": fresh_jwt,
                    "requiresOpenaiAuth": true
                }
            })
            .to_string();

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      case "$line" in
        *'"refreshToken":true'*)
          : > "{marker}"
          ;;
      esac
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt","email":"synth@example.test","planType":"plus"}},"requiresOpenaiAuth":true}}}}'
      ;;
    *'"method":"getAuthStatus"'*)
      if [ -f "{marker}" ]; then
        printf '%s\n' '{resp_fresh}'
      else
        printf '%s\n' '{resp_expired}'
      fi
      ;;
  esac
done
"#,
                marker = marker.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let creds = resolve_with_fake_codex(&fake_codex, None).await.unwrap();

            assert!(marker.exists(), "expected refreshToken:true on second call");
            assert_eq!(creds.access_token, fresh_jwt);
            assert_eq!(creds.account_id.as_deref(), Some("acct_keyring"));
        }

        #[tokio::test]
        async fn app_server_reconciles_persisted_rotation_when_workspace_discovery_returns_rpc_error() {
            let dir = TempDirGuard::new("rpc-workspace-error-after-rotation");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            let fresh_auth_json = json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": fresh_jwt,
                    "account_id": "acct_same",
                }
            });
            std::fs::write(&fresh_auth_path, serde_json::to_vec(&fresh_auth_json).unwrap()).unwrap();

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      cp "{fresh_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"error":{{"code":-32603,"message":"workspace lookup 503"}}}}'
      ;;
    *'"method":"getAuthStatus"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"authMethod":null,"authToken":null,"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let creds = resolve_with_fake_codex(&fake_codex, Some(auth_path)).await.unwrap();

            assert_eq!(creds.access_token, fresh_jwt);
            assert_eq!(creds.account_id.as_deref(), Some("acct_same"));
        }

        #[tokio::test]
        async fn app_server_rejects_near_expiry_unchanged_file_when_account_read_returns_signed_out() {
            let dir = TempDirGuard::new("rpc-near-expiry-signed-out");
            let near_jwt = make_jwt_with_exp(TEST_NOW + 90, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &near_jwt, Some("acct_same"));

            let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'
      ;;
  esac
done
"#;
            let fake_codex = write_fake_codex(dir.path(), script);

            let err = resolve_with_fake_codex(&fake_codex, Some(auth_path)).await.unwrap_err();

            assert!(matches!(err, AuthError::TokenExpired(_)));
            let display = err.to_string();
            assert!(display.contains("opendyv auth login"), "{display}");
            assert!(!display.contains(&near_jwt));
        }

        #[tokio::test]
        async fn app_server_rpc_error_omits_unseen_opaque_credentials_from_error_message_and_data() {
            let dir = TempDirGuard::new("rpc-error-zero-disclosure");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 60, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let unseen_refresh_token = "rt_unseen_opaque_secret_987654321";
            let rpc_err = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "error": {
                    "code": -32001,
                    "message": format!("refresh token {unseen_refresh_token} failed for {expired_jwt}"),
                    "data": { "raw_token": "synthetic-data-secret" }
                }
            })
            .to_string();

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{rpc_err}'
      ;;
    *'"method":"getAuthStatus"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"authMethod":null,"authToken":null,"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let err = resolve_with_fake_codex(&fake_codex, Some(auth_path)).await.unwrap_err();

            assert!(matches!(err, AuthError::TokenExpired(_)));
            let display = err.to_string();
            let debug = format!("{err:?}");
            for out in [&display, &debug] {
                assert!(!out.contains(&expired_jwt), "leaked expired_jwt: {out}");
                assert!(!out.contains(unseen_refresh_token), "leaked unseen opaque refresh token: {out}");
                assert!(!out.contains("synthetic-data-secret"), "leaked error data: {out}");
            }
            assert!(display.contains("-32001"), "{display}");
            assert!(display.contains("opendyv auth login"), "{display}");
            assert!(display.contains("codex login"), "{display}");
        }

        #[tokio::test]
        async fn app_server_refresh_rejects_malformed_replacement_token() {
            let dir = TempDirGuard::new("rpc-malformed-replacement");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, None);
            let auth_path = write_auth_file(dir.path(), &expired_jwt, None);
            let malformed_token = "eyJhbGciOiJub25lIn0.!!!bad-base64!!!.sig";
            let rpc_resp = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "accessToken": malformed_token
                }
            })
            .to_string();

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{rpc_resp}'
      ;;
  esac
done
"#
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let err = resolve_with_fake_codex(&fake_codex, Some(auth_path)).await.unwrap_err();

            assert!(matches!(err, AuthError::TokenExpired(_)));
            assert!(err.to_string().contains("malformed"), "{err}");
            assert!(!err.to_string().contains(malformed_token));
        }

        #[tokio::test]
        async fn app_server_refresh_supervisor_lets_in_flight_rotation_persist_after_client_timeout() {
            let dir = TempDirGuard::new("rpc-timeout-supervisor");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            let fresh_auth_json = json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": fresh_jwt,
                    "account_id": "acct_same",
                }
            });
            std::fs::write(&fresh_auth_path, serde_json::to_vec(&fresh_auth_json).unwrap()).unwrap();

            // Delays 250ms before persisting `auth.json` and replying, exceeding the 50ms client timeout.
            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      sleep 0.25
      cp "{fresh_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let timeouts = AppServerTimeouts {
                read: Duration::from_secs(5),
                refresh: Duration::from_millis(50),
                supervisor_grace: Duration::from_secs(2),
                stall_timeout: Duration::from_secs(2),
                shutdown_grace: Duration::from_secs(2),
            };
            let ctx = RefreshContext {
                original_token: expired_jwt.clone(),
                identity: TokenIdentity {
                    account_id: Some("acct_same".into()),
                    user_id: Some("synthetic-user-subject".into()),
                },
            };
            let err = query_codex_app_server(
                &fake_codex,
                Some(&auth_path),
                true,
                Some(&ctx),
                None,
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                timeouts,
            )
            .await
            .map(|(c, _, _)| c)
            .unwrap_err();
            assert!(matches!(err, AuthError::AppServer(ref msg) if msg.contains("timed out")), "{err}");

            // Wait for the detached supervisor to let the mock finish writing `auth.json`.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(creds) = resolve_from_auth_file(&auth_path)
                    && creds.access_token == fresh_jwt
                {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline, "in-flight refresh was killed before persisting");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        #[tokio::test]
        async fn app_server_rejects_apikey_auth_method_in_account_read_and_get_auth_status() {
            let dir = TempDirGuard::new("rpc-apikey-rejected");
            let account_read_apikey = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"account":{"type":"apiKey"},"requiresOpenaiAuth":true}}'
      ;;
  esac
done
"#;
            let fake_codex = write_fake_codex(dir.path(), account_read_apikey);
            let err = query_codex_app_server(
                &fake_codex,
                None,
                false,
                None,
                None,
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                fast_timeouts(),
            )
            .await
            .map(|(c, _, _)| c)
            .unwrap_err();
            assert!(matches!(err, AuthError::NotSignedIn(ref msg) if msg.contains("API key")), "{err}");

            let dir2 = TempDirGuard::new("rpc-get-auth-status-apikey");
            let status_apikey = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"method not found"}}'
      ;;
    *'"method":"getAuthStatus"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"authMethod":"apikey","authToken":"sk-synthetic","requiresOpenaiAuth":true}}'
      ;;
  esac
done
"#;
            let fake_codex2 = write_fake_codex(dir2.path(), status_apikey);
            let err2 = query_codex_app_server(
                &fake_codex2,
                None,
                false,
                None,
                None,
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                fast_timeouts(),
            )
            .await
            .map(|(c, _, _)| c)
            .unwrap_err();
            assert!(matches!(err2, AuthError::NotSignedIn(ref msg) if msg.contains("API key")), "{err2}");
            assert!(!err2.to_string().contains("sk-synthetic"));
        }

        #[tokio::test]
        async fn id_token_user_identity_rejects_same_workspace_user_switch_when_access_token_has_no_sub() {
            let dir = TempDirGuard::new("id-token-user-switch");
            let old_access = make_jwt(json!({ "exp": TEST_NOW - 60 }));
            let old_id_token = make_jwt_for_identity(TEST_NOW + 3600, Some("acct_shared"), "user_alice");
            let auth_path = dir.path().join("auth.json");
            std::fs::write(
                &auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": old_access,
                        "id_token": old_id_token,
                        "account_id": "acct_shared",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            let bob_access = make_jwt(json!({ "exp": TEST_NOW + 3600 }));
            let bob_id_token = make_jwt_for_identity(TEST_NOW + 3600, Some("acct_shared"), "user_bob");
            let bob_auth_path = dir.path().join("bob-auth.json");
            std::fs::write(
                &bob_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": bob_access,
                        "id_token": bob_id_token,
                        "account_id": "acct_shared",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      cp "{bob_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"userId":"user_bob","requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                bob_auth = bob_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let err = resolve_with_fake_codex(&fake_codex, Some(auth_path)).await.unwrap_err();
            assert!(matches!(err, AuthError::TokenExpired(_)), "{err}");
            assert!(err.to_string().contains("account or workspace changed"), "{err}");
            assert!(!err.to_string().contains("user_alice"));
            assert!(!err.to_string().contains("user_bob"));
        }

        #[tokio::test]
        async fn app_server_reconciles_persisted_rotation_when_account_read_times_out_after_saving() {
            let dir = TempDirGuard::new("rpc-timeout-after-persist");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            std::fs::write(
                &fresh_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": fresh_jwt,
                        "account_id": "acct_same",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      cp "{fresh_auth}" "{auth_path}"
      sleep 0.4
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let timeouts = AppServerTimeouts {
                read: Duration::from_secs(5),
                refresh: Duration::from_millis(80),
                supervisor_grace: Duration::from_secs(2),
                stall_timeout: Duration::from_secs(2),
                shutdown_grace: Duration::from_secs(1),
            };
            let ctx = RefreshContext {
                original_token: expired_jwt,
                identity: TokenIdentity {
                    account_id: Some("acct_same".into()),
                    user_id: Some("synthetic-user-subject".into()),
                },
            };
            let (creds, _, _) = query_codex_app_server(
                &fake_codex,
                Some(&auth_path),
                true,
                Some(&ctx),
                None,
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                timeouts,
            )
            .await
            .unwrap();
            assert_eq!(creds.access_token, fresh_jwt);
        }

        #[test]
        fn get_auth_status_proactive_rotation_survives_cli_runtime_shutdown() {
            let dir = TempDirGuard::new("rpc-get-auth-status-cli-shutdown");
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let marker_path = dir.path().join("persisted-token");

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
    *'"method":"getAuthStatus"'*)
      sleep 0.25
      printf '%s' "{fresh_jwt}" > "{marker}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"authMethod":"chatgpt","authToken":"{fresh_jwt}","requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                fresh_jwt = fresh_jwt,
                marker = marker_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            // Simulate a CLI process whose Tokio runtime shuts down immediately after timing out.
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let err = rt
                .block_on(query_codex_app_server(
                    &fake_codex,
                    None,
                    false,
                    None,
                    None,
                    || TEST_NOW,
                    DEFAULT_EXPIRY_LEEWAY,
                    AppServerTimeouts {
                        read: Duration::from_secs(5),
                        refresh: Duration::from_millis(50),
                        supervisor_grace: Duration::from_secs(2),
                        stall_timeout: Duration::from_secs(2),
                        shutdown_grace: Duration::from_secs(1),
                    },
                ))
                .map(|(c, _, _)| c);
            assert!(matches!(err, Err(AuthError::AppServer(ref msg)) if msg.contains("timed out")), "{err:?}");
            drop(rt);

            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                if std::fs::read_to_string(&marker_path).ok().as_deref() == Some(fresh_jwt.as_str()) {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "child was killed before finishing proactive rotation");
                std::thread::sleep(Duration::from_millis(25));
            }
        }

        #[tokio::test]
        async fn concurrent_refreshes_serialize_on_lock_and_reuse_persisted_rotation() {
            let dir = TempDirGuard::new("concurrent-refresh-lock");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let app_server_calls = Arc::new(AtomicUsize::new(0));

            let run_one = |auth_path: PathBuf, fresh_jwt: String, calls: Arc<AtomicUsize>| async move {
                let auth_for_write = auth_path.clone();
                resolve_from_codex_with(
                    Some(auth_path),
                    || TEST_NOW,
                    DEFAULT_EXPIRY_LEEWAY,
                    Duration::from_secs(5),
                    move |refresh_token, _, lock| {
                        let calls = Arc::clone(&calls);
                        let auth_for_write = auth_for_write.clone();
                        let fresh_jwt = fresh_jwt.clone();
                        async move {
                            assert!(refresh_token);
                            calls.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            std::fs::write(
                                &auth_for_write,
                                serde_json::to_vec(&json!({
                                    "auth_mode": "chatgpt",
                                    "tokens": {
                                        "access_token": fresh_jwt,
                                        "account_id": "acct_same",
                                    }
                                }))
                                .unwrap(),
                            )
                            .unwrap();
                            ok_outcome(
                                Credentials {
                                    access_token: fresh_jwt,
                                    account_id: Some("acct_same".into()),
                                    source: AuthSource::CodexAppServer(PathBuf::from("codex")),
                                },
                                lock,
                            )
                        }
                    },
                )
                .await
            };

            let (r1, r2) = tokio::join!(
                run_one(auth_path.clone(), fresh_jwt.clone(), Arc::clone(&app_server_calls)),
                run_one(auth_path, fresh_jwt.clone(), Arc::clone(&app_server_calls)),
            );

            assert_eq!(r1.unwrap().access_token, fresh_jwt);
            assert_eq!(r2.unwrap().access_token, fresh_jwt);
            assert_eq!(app_server_calls.load(Ordering::SeqCst), 1, "expected second waiter to reuse refreshed file");
        }

        #[test]
        fn mispopulated_jwt_account_id_is_stripped_from_credentials() {
            let inner_jwt = make_jwt_with_exp(TEST_NOW + 3600, None);
            let outer_jwt = make_jwt(json!({
                "exp": TEST_NOW + 3600,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": inner_jwt,
                }
            }));
            let resp = json!({
                "result": {
                    "authMethod": "chatgpt",
                    "authToken": outer_jwt,
                    "requiresOpenaiAuth": true,
                }
            });
            match parse_get_auth_status(&resp, Path::new("codex")) {
                AuthStatusOutcome::Credentials(creds) => {
                    assert_eq!(creds.account_id, None, "JWT in chatgpt_account_id must not populate account_id");
                }
                _ => panic!("expected Credentials"),
            }
        }

        #[test]
        fn opaque_refresh_token_copied_into_auth_file_account_id_is_stripped() {
            let dir = TempDirGuard::new("opaque-rt-in-account-id");
            let jwt = make_jwt(json!({ "exp": TEST_NOW + 3600 }));
            let opaque_rt = "opaque_secret_without_known_prefix_12345";
            let auth_path = dir.path().join("auth.json");
            std::fs::write(
                &auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": jwt,
                        "refresh_token": opaque_rt,
                        "account_id": opaque_rt,
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            let creds = resolve_from_auth_file(&auth_path).unwrap();
            assert_eq!(creds.account_id, None, "opaque refresh_token must not leak through Credentials.account_id");
        }

        #[tokio::test]
        async fn fileless_refresh_preserves_account_read_user_id_and_rejects_user_switch() {
            let dir = TempDirGuard::new("fileless-userid-switch");
            let alice_expired = make_jwt(json!({
                "exp": TEST_NOW - 60,
                "https://api.openai.com/auth": { "chatgpt_account_id": "acct_shared" }
            }));
            let bob_fresh = make_jwt(json!({
                "exp": TEST_NOW + 3600,
                "https://api.openai.com/auth": { "chatgpt_account_id": "acct_shared" }
            }));
            let marker = dir.path().join("refreshed");

            let resp_alice = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": { "authMethod": "chatgpt", "authToken": alice_expired, "requiresOpenaiAuth": true }
            })
            .to_string();
            let resp_bob = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": { "authMethod": "chatgpt", "authToken": bob_fresh, "requiresOpenaiAuth": true }
            })
            .to_string();

            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      case "$line" in
        *'"refreshToken":true'*)
          : > "{marker}"
          printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"userId":"user_bob","requiresOpenaiAuth":true}}}}'
          ;;
        *)
          printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"userId":"user_alice","requiresOpenaiAuth":true}}}}'
          ;;
      esac
      ;;
    *'"method":"getAuthStatus"'*)
      if [ -f "{marker}" ]; then
        printf '%s\n' '{resp_bob}'
      else
        printf '%s\n' '{resp_alice}'
      fi
      ;;
  esac
done
"#,
                marker = marker.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let err = resolve_with_fake_codex(&fake_codex, None).await.unwrap_err();
            assert!(matches!(err, AuthError::TokenExpired(_)), "{err}");
            assert!(err.to_string().contains("account or workspace changed"), "{err}");
            assert!(!err.to_string().contains("user_alice"));
            assert!(!err.to_string().contains("user_bob"));
        }

        #[tokio::test]
        async fn supervisor_holds_lock_and_never_kills_slow_refresh_past_grace_on_live_runtime() {
            let dir = TempDirGuard::new("supervisor-lock-and-no-kill");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            let invocations = dir.path().join("invocations");
            std::fs::write(
                &fresh_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": fresh_jwt,
                        "account_id": "acct_same",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            // Mock takes 300ms — longer than BOTH client refresh timeout (40ms) AND supervisor_grace (40ms) —
            // proving the supervisor neither SIGKILLs Codex nor releases the lock until Codex persists and exits.
            let script = format!(
                r#"
printf 'x\n' >> "{invocations}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      sleep 0.30
      cp "{fresh_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                invocations = invocations.display(),
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let short_timeouts = AppServerTimeouts {
                read: Duration::from_secs(5),
                refresh: Duration::from_millis(40),
                supervisor_grace: Duration::from_millis(40),
                stall_timeout: Duration::from_secs(2),
                shutdown_grace: Duration::from_millis(40),
            };

            // First caller times out at 40ms; supervisor keeps child alive and holds the lock until exit (~300ms).
            let err1 = resolve_with_fake_codex_timeouts(
                &fake_codex,
                Some(auth_path.clone()),
                short_timeouts,
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
            assert!(matches!(err1, AuthError::TokenExpired(_)), "{err1}");

            // Second caller waits on the held lock (NOT racing), then reuses the freshly persisted token!
            let creds2 =
                resolve_with_fake_codex_timeouts(&fake_codex, Some(auth_path), fast_timeouts(), Duration::from_secs(2))
                    .await
                    .unwrap();
            assert_eq!(creds2.access_token, fresh_jwt);

            let count = std::fs::read_to_string(&invocations).unwrap().lines().count();
            assert_eq!(count, 1, "second caller must not spawn a second codex app-server while first is active");
        }

        #[tokio::test]
        async fn supervisor_does_not_kill_child_when_stdout_closes_before_persistence() {
            let dir = TempDirGuard::new("supervisor-stdout-eof-no-kill");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            std::fs::write(
                &fresh_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": fresh_jwt,
                        "account_id": "acct_same",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            // Delays 80ms (triggering client timeout at 30ms), then closes stdout early (EOF), sleeps 180ms
            // (past shutdown_grace=20ms), and finally persists `auth.json`.
            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      sleep 0.08
      exec 1>&-
      sleep 0.18
      cp "{fresh_auth}" "{auth_path}"
      exit 0
      ;;
  esac
done
"#,
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let err = resolve_with_fake_codex_timeouts(
                &fake_codex,
                Some(auth_path.clone()),
                AppServerTimeouts {
                    read: Duration::from_secs(5),
                    refresh: Duration::from_millis(30),
                    supervisor_grace: Duration::from_secs(2),
                    stall_timeout: Duration::from_secs(2),
                    shutdown_grace: Duration::from_millis(20),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
            assert!(matches!(err, AuthError::TokenExpired(_)), "{err}");

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(creds) = resolve_from_auth_file(&auth_path)
                    && creds.access_token == fresh_jwt
                {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline, "supervisor killed child after stdout EOF");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        #[test]
        fn cli_shutdown_lease_prevents_second_caller_from_racing_active_refresh() {
            let dir = TempDirGuard::new("cli-shutdown-lease");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            let invocations = dir.path().join("invocations");
            std::fs::write(
                &fresh_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": fresh_jwt,
                        "account_id": "acct_same",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            let script = format!(
                r#"
printf 'x\n' >> "{invocations}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      sleep 0.25
      cp "{fresh_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                invocations = invocations.display(),
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            // Process 1 (CLI) times out at 40ms with a tiny 20ms wall-clock lease (shorter than the 250ms
            // mock rotation) and shuts down its Tokio runtime immediately.
            let rt1 = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let err1 = rt1.block_on(resolve_with_fake_codex_timeouts(
                &fake_codex,
                Some(auth_path.clone()),
                AppServerTimeouts {
                    read: Duration::from_secs(5),
                    refresh: Duration::from_millis(40),
                    supervisor_grace: Duration::from_millis(20),
                    stall_timeout: Duration::from_secs(2),
                    shutdown_grace: Duration::from_secs(1),
                },
                Duration::from_secs(2),
            ));
            assert!(matches!(err1, Err(AuthError::TokenExpired(_))), "{err1:?}");
            drop(rt1);

            // Wait past the 20ms wall-clock lease while the child is still running (~250ms) so the
            // PID-backed liveness check on Linux is exercised directly.
            std::thread::sleep(Duration::from_millis(40));

            // Process 2 starts on a separate runtime; it must see the still-running child via the lease,
            // wait for Process 1's Codex child to persist `auth.json`, and reuse it without racing.
            let rt2 = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let creds2 = rt2
                .block_on(resolve_with_fake_codex_timeouts(
                    &fake_codex,
                    Some(auth_path),
                    fast_timeouts(),
                    Duration::from_secs(2),
                ))
                .unwrap();
            assert_eq!(creds2.access_token, fresh_jwt);
            let count = std::fs::read_to_string(&invocations).unwrap().lines().count();
            assert_eq!(count, 1, "second CLI process must honor lease and not spawn a racing codex app-server");
        }

        #[tokio::test]
        async fn fresh_install_without_codex_home_directory_reaches_app_server() {
            let dir = TempDirGuard::new("fresh-install-no-codex-dir");
            let nonexistent_home = dir.path().join("missing-codex-home");
            let missing_auth = nonexistent_home.join("auth.json");
            assert!(!nonexistent_home.exists());

            let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'
      ;;
  esac
done
"#;
            let fake_codex = write_fake_codex(dir.path(), script);

            let err = resolve_with_fake_codex(&fake_codex, Some(missing_auth.clone())).await.unwrap_err();
            if let Ok(lock_path) = refresh_lock_path(&store_key_for_lock(Some(&missing_auth))) {
                let _ = std::fs::remove_file(lock_path);
            }
            assert!(
                matches!(err, AuthError::NotSignedIn(_)),
                "fresh install without ~/.codex should reach app-server and report NotSignedIn, got: {err:?}"
            );
        }

        #[test]
        fn initial_timeout_reconciliation_rejects_expired_and_near_expiry_disk_tokens() {
            let dir = TempDirGuard::new("initial-timeout-reconcile");
            for exp in [TEST_NOW - 60, TEST_NOW + 60] {
                let jwt = make_jwt_with_exp(exp, Some("acct_same"));
                let auth_path = write_auth_file(dir.path(), &jwt, Some("acct_same"));
                let reconciled = reconcile_disk_on_timeout(
                    Some(&auth_path),
                    Path::new("codex"),
                    false,
                    None,
                    None,
                    TEST_NOW,
                    DEFAULT_EXPIRY_LEEWAY,
                );
                assert!(reconciled.is_none(), "initial timeout must not reconcile expired/near-expiry disk token");
            }
        }

        #[tokio::test]
        async fn early_stdout_eof_before_timeout_does_not_kill_child_before_persistence() {
            let dir = TempDirGuard::new("early-eof-before-timeout");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            std::fs::write(
                &fresh_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": fresh_jwt,
                        "account_id": "acct_same",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            // Closes stdout immediately (WELL BEFORE the 5s refresh timeout), sleeps 180ms (past the
            // 20ms shutdown_grace), then persists `auth.json`.
            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      exec 1>&-
      sleep 0.18
      cp "{fresh_auth}" "{auth_path}"
      exit 0
      ;;
  esac
done
"#,
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let err = resolve_with_fake_codex_timeouts(
                &fake_codex,
                Some(auth_path.clone()),
                AppServerTimeouts {
                    read: Duration::from_secs(5),
                    refresh: Duration::from_secs(5),
                    supervisor_grace: Duration::from_secs(2),
                    stall_timeout: Duration::from_secs(2),
                    shutdown_grace: Duration::from_millis(20),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
            assert!(matches!(err, AuthError::TokenExpired(_)), "{err}");

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(creds) = resolve_from_auth_file(&auth_path)
                    && creds.access_token == fresh_jwt
                {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline, "pre-timeout stdout EOF caused child SIGKILL");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        #[test]
        fn symlinked_codex_home_alias_resolves_to_same_lock_file() {
            let dir = TempDirGuard::new("symlink-lock-key");
            let real_home = dir.path().join("real-home");
            std::fs::create_dir_all(&real_home).unwrap();
            let link_home = dir.path().join("link-home");
            std::os::unix::fs::symlink(&real_home, &link_home).unwrap();

            let lock_real = refresh_lock_path(&store_key_for_lock(Some(&real_home.join("auth.json")))).unwrap();
            let lock_link = refresh_lock_path(&store_key_for_lock(Some(&link_home.join("auth.json")))).unwrap();
            assert_eq!(lock_real, lock_link, "symlink alias must share the same refresh lock file");

            let lock_nested_real =
                refresh_lock_path(&store_key_for_lock(Some(&real_home.join("nested").join("auth.json")))).unwrap();
            let lock_nested_link =
                refresh_lock_path(&store_key_for_lock(Some(&link_home.join("nested").join("auth.json")))).unwrap();
            assert_eq!(
                lock_nested_real, lock_nested_link,
                "symlinked ancestor for nonexistent leaf must share the same refresh lock file"
            );
        }

        #[tokio::test]
        async fn refresh_rejects_expired_token_without_verifiable_user_identity() {
            let dir = TempDirGuard::new("unverifiable-identity");
            // Case 1: Expired token has neither account_id nor user_id.
            let no_id_expired = make_jwt(json!({ "exp": TEST_NOW - 120 }));
            let other_login_fresh = make_jwt_for_identity(TEST_NOW + 3600, Some("acct_other"), "user_other");
            let auth_path = write_auth_file(dir.path(), &no_id_expired, None);

            let err = resolve_from_codex_with(
                Some(auth_path.clone()),
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                Duration::from_secs(5),
                |_, _, _| async {
                    panic!("must fail before invoking refresh when original user identity cannot be established")
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err, AuthError::TokenExpired(_)), "{err:?}");

            // Even direct persisted-rotation reuse must reject replacement for an unidentified token.
            let ctx_none = RefreshContext {
                original_token: no_id_expired,
                identity: TokenIdentity { account_id: None, user_id: None },
            };
            write_auth_file(dir.path(), &other_login_fresh, Some("acct_other"));
            let reused = try_reuse_persisted_rotation(&auth_path, &ctx_none, &|| TEST_NOW, DEFAULT_EXPIRY_LEEWAY);
            assert!(matches!(reused, Some(Err(AuthError::TokenExpired(_)))), "{reused:?}");

            // Case 2: Expired token has workspace account_id only (no user_id) -> must not accept another user.
            let workspace_only_expired = make_jwt(json!({
                "exp": TEST_NOW - 120,
                "https://api.openai.com/auth": { "chatgpt_account_id": "acct_shared" }
            }));
            let auth_path_ws = write_auth_file(dir.path(), &workspace_only_expired, Some("acct_shared"));
            let err_ws = resolve_from_codex_with(
                Some(auth_path_ws.clone()),
                || TEST_NOW,
                DEFAULT_EXPIRY_LEEWAY,
                Duration::from_secs(5),
                |_, _, _| async { panic!("must fail before invoking refresh when only workspace ID is present") },
            )
            .await
            .unwrap_err();
            assert!(matches!(err_ws, AuthError::TokenExpired(_)), "{err_ws:?}");

            let ctx_ws_only = RefreshContext {
                original_token: workspace_only_expired,
                identity: TokenIdentity { account_id: Some("acct_shared".into()), user_id: None },
            };
            let different_user_same_ws = make_jwt_for_identity(TEST_NOW + 3600, Some("acct_shared"), "user_b");
            write_auth_file(dir.path(), &different_user_same_ws, Some("acct_shared"));
            let reused_ws =
                try_reuse_persisted_rotation(&auth_path_ws, &ctx_ws_only, &|| TEST_NOW, DEFAULT_EXPIRY_LEEWAY);
            assert!(matches!(reused_ws, Some(Err(AuthError::TokenExpired(_)))), "{reused_ws:?}");

            // Case 3: Personal account (user_id present, account_id None) matches same personal account
            // and rejects switching into a workspace or another user.
            let personal_orig = TokenIdentity { account_id: None, user_id: Some("user_a".into()) };
            assert!(matches_original_identity(
                &personal_orig,
                &TokenIdentity { account_id: None, user_id: Some("user_a".into()) }
            ));
            assert!(!matches_original_identity(
                &personal_orig,
                &TokenIdentity { account_id: Some("acct_new".into()), user_id: Some("user_a".into()) }
            ));
            assert!(!matches_original_identity(
                &personal_orig,
                &TokenIdentity { account_id: None, user_id: Some("user_b".into()) }
            ));
        }

        #[tokio::test]
        async fn lease_is_persisted_before_dispatching_rotation_capable_rpc() {
            let dir = TempDirGuard::new("lease-before-rpc");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            let observed_lease_path = dir.path().join("observed-lease");
            let lock_path = refresh_lock_path(&store_key_for_lock(Some(&auth_path))).unwrap();
            std::fs::write(
                &fresh_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": fresh_jwt,
                        "account_id": "acct_same",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            // At the exact moment `account/read` arrives (before any response or Drop), copy the lock
            // file contents and child PID to a marker so we verify the lease was already persisted.
            let script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      lease_content="$(cat "{lock_path}" 2>/dev/null || true)"
      printf '%s|%s' "$$" "$lease_content" > "{observed}"
      cp "{fresh_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                lock_path = lock_path.display(),
                observed = observed_lease_path.display(),
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let fake_codex = write_fake_codex(dir.path(), &script);

            let creds = resolve_with_fake_codex(&fake_codex, Some(auth_path)).await.unwrap();
            assert_eq!(creds.access_token, fresh_jwt);

            let observed = std::fs::read_to_string(&observed_lease_path).unwrap();
            let (child_pid_str, lease_text) = observed.split_once('|').unwrap();
            let child_pid: u32 = child_pid_str.trim().parse().unwrap();
            let mut parts = lease_text.trim().split(':');
            let hard_until: u128 = parts
                .next()
                .expect("lease deadline must be written before sending account/read")
                .parse()
                .expect("lease deadline must be numeric");
            let lease_pid: u32 = parts
                .next()
                .expect("lease child PID must be written before sending account/read")
                .parse()
                .expect("lease PID must be numeric");
            assert_eq!(lease_pid, child_pid, "persisted lease must record the running child's PID");
            assert!(hard_until > 0);
        }

        #[tokio::test]
        async fn hung_app_server_is_reaped_after_stall_timeout_so_next_refresh_recovers() {
            let dir = TempDirGuard::new("hung-app-server-recovery");
            let expired_jwt = make_jwt_with_exp(TEST_NOW - 120, Some("acct_same"));
            let fresh_jwt = make_jwt_with_exp(TEST_NOW + 3600, Some("acct_same"));
            let auth_path = write_auth_file(dir.path(), &expired_jwt, Some("acct_same"));
            let fresh_auth_path = dir.path().join("fresh-auth.json");
            std::fs::write(
                &fresh_auth_path,
                serde_json::to_vec(&json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": fresh_jwt,
                        "account_id": "acct_same",
                    }
                }))
                .unwrap(),
            )
            .unwrap();

            // Hung server: replies to initialize, then hangs even after stdin closes while keeping `app-server` in argv.
            let hung_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
      ;;
    *'"method":"account/read"'*)
      i=0
      while [ "$i" -lt 150 ]; do sleep 0.2; i=$((i + 1)); done
      ;;
  esac
done
i=0
while [ "$i" -lt 150 ]; do sleep 0.2; i=$((i + 1)); done
"#;
            let hung_codex = write_fake_codex(dir.path(), hung_script);

            let err1 = resolve_with_fake_codex_timeouts(
                &hung_codex,
                Some(auth_path.clone()),
                AppServerTimeouts {
                    read: Duration::from_secs(5),
                    refresh: Duration::from_millis(40),
                    supervisor_grace: Duration::from_millis(30),
                    stall_timeout: Duration::from_millis(120),
                    shutdown_grace: Duration::from_millis(30),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
            assert!(matches!(err1, AuthError::TokenExpired(_)), "{err1}");

            // Healthy server: once the supervisor reaps the stalled child after stall_timeout, the next
            // refresh acquires the lock cleanly and succeeds.
            let healthy_dir = TempDirGuard::new("hung-app-server-recovery-healthy");
            let healthy_script = format!(
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
      ;;
    *'"method":"account/read"'*)
      cp "{fresh_auth}" "{auth_path}"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"account":{{"type":"chatgpt"}},"requiresOpenaiAuth":true}}}}'
      ;;
  esac
done
"#,
                fresh_auth = fresh_auth_path.display(),
                auth_path = auth_path.display(),
            );
            let healthy_codex = write_fake_codex(healthy_dir.path(), &healthy_script);

            let creds2 = resolve_with_fake_codex_timeouts(
                &healthy_codex,
                Some(auth_path),
                fast_timeouts(),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
            assert_eq!(creds2.access_token, fresh_jwt);
        }

        #[test]
        fn expired_hard_lease_releases_store_even_when_child_pid_is_still_running() {
            use std::io::BufRead;

            let dir = TempDirGuard::new("expired-hard-lease");
            let script = "printf 'ready\\n'\ni=0\nwhile [ \"$i\" -lt 150 ]; do sleep 0.2; i=$((i + 1)); done\n";
            let fake_codex = write_fake_codex(dir.path(), script);
            let mut child = std::process::Command::new(&fake_codex)
                .arg("app-server")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ready");
            let pid = child.id();

            let active_lease =
                RefreshLease { hard_until_ms: current_unix_millis().saturating_add(60_000), pid: Some(pid) };
            assert!(active_lease.is_active(), "live app-server inside hard ceiling must keep lease active");

            let expired_lease = RefreshLease { hard_until_ms: current_unix_millis().saturating_sub(1), pid: Some(pid) };
            assert!(
                !expired_lease.is_active(),
                "lease past hard ceiling must expire even if a stalled child PID is still alive"
            );

            let _ = child.kill();
            let _ = child.wait();
        }

        #[test]
        fn lock_file_enforces_verified_user_private_directory_and_blocks_symlinks() {
            use std::os::unix::fs::PermissionsExt;

            let dir = TempDirGuard::new("lock-dir-security");
            let store_key = dir.path().join("store");

            // 1. Missing home directory must error instead of falling back to a shared temp directory.
            let missing_home_err = open_refresh_lock_file_in_base(None, &store_key).unwrap_err();
            assert_eq!(missing_home_err.kind(), std::io::ErrorKind::NotFound);

            // 2. Symlink at lock file path must fail without truncating the target file.
            let home_symlink_file = dir.path().join("home-symlink-file");
            std::fs::create_dir_all(&home_symlink_file).unwrap();
            let lock_path = refresh_lock_path_in_base(Some(&home_symlink_file), &store_key).unwrap();
            std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
            std::fs::set_permissions(lock_path.parent().unwrap(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let victim = dir.path().join("victim.txt");
            std::fs::write(&victim, "untouched-victim-content").unwrap();
            std::os::unix::fs::symlink(&victim, &lock_path).unwrap();

            let err = open_refresh_lock_file_in_base(Some(&home_symlink_file), &store_key).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(
                std::fs::read_to_string(&victim).unwrap(),
                "untouched-victim-content",
                "symlinked lock path must never modify or truncate target file"
            );

            // 3. Symlink at `.cache/opendyv` must be rejected.
            let home_symlink_dir = dir.path().join("home-symlink-dir");
            std::fs::create_dir_all(home_symlink_dir.join(".cache")).unwrap();
            let target_dir = dir.path().join("elsewhere");
            std::fs::create_dir_all(&target_dir).unwrap();
            std::os::unix::fs::symlink(&target_dir, home_symlink_dir.join(".cache").join("opendyv")).unwrap();
            let err_dir_link = open_refresh_lock_file_in_base(Some(&home_symlink_dir), &store_key).unwrap_err();
            assert_eq!(err_dir_link.kind(), std::io::ErrorKind::PermissionDenied);

            // 4. World-writable `.cache/opendyv` (0o777) must be rejected.
            let home_world_writable = dir.path().join("home-world-writable");
            let lock_dir_ww = home_world_writable.join(".cache").join("opendyv");
            std::fs::create_dir_all(&lock_dir_ww).unwrap();
            std::fs::set_permissions(&lock_dir_ww, std::fs::Permissions::from_mode(0o777)).unwrap();
            let err_ww = open_refresh_lock_file_in_base(Some(&home_world_writable), &store_key).unwrap_err();
            assert_eq!(err_ww.kind(), std::io::ErrorKind::PermissionDenied);

            // 5. Valid user-owned home directory creates private 0o700 dir and 0o600 lock file.
            let home_ok = dir.path().join("home-ok");
            std::fs::create_dir_all(&home_ok).unwrap();
            let file = open_refresh_lock_file_in_base(Some(&home_ok), &store_key).unwrap();
            let dir_mode =
                std::fs::symlink_metadata(home_ok.join(".cache").join("opendyv")).unwrap().permissions().mode();
            let file_mode = file.metadata().unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o077, 0);
            assert_eq!(file_mode & 0o077, 0);
        }
    }
}
