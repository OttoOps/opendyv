use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "linux")]
mod support;
#[cfg(target_os = "linux")]
use support::FakeCompositor;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn synthetic_jwt(payload_json: &str) -> String {
    fn b64url(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = chunk.get(1).copied().map_or(0, u32::from);
            let b2 = chunk.get(2).copied().map_or(0, u32::from);
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 0x3f) as usize] as char);
            }
        }
        out
    }
    let header = b64url(br#"{"alg":"none","typ":"JWT"}"#);
    let payload = b64url(payload_json.as_bytes());
    let sig = b64url(b"synthetic_doctor_sig");
    format!("{header}.{payload}.{sig}")
}

fn isolated_doctor_cmd(temp: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opendyv"));
    cmd.env("PATH", "")
        .env("HOME", temp)
        .env("XDG_RUNTIME_DIR", temp)
        .env("ALSA_CONFIG_PATH", "/dev/null")
        .env("RUST_LOG", "warn")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/missing", temp.display()))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("PIPEWIRE_RUNTIME_DIR")
        .env_remove("YDOTOOL_SOCKET")
        .env_remove("LIBEI_SOCKET")
        .env_remove("OPENDYV_INPUT_BACKEND")
        .env_remove("OPENDYV_ACCESS_TOKEN")
        .env_remove("OPENDYV_ACCOUNT_ID")
        .env_remove("MYDIVE_ACCESS_TOKEN")
        .env_remove("MYDIVE_ACCOUNT_ID")
        .env_remove("CODEX_HOME")
        .env_remove("CODEX_CLI_PATH");
    cmd
}

#[test]
fn doctor_json_emits_single_json_object_on_stdout_when_wayland_falls_back() {
    let temp = TempDirGuard::new("opendyv-doctor-json-test");

    let output = isolated_doctor_cmd(temp.path())
        .args(["doctor", "--json"])
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "nonexistent-wayland-socket")
        .env("DISPLAY", ":99999")
        .env("OPENDYV_ACCESS_TOKEN", "test-synthetic-token")
        .env("OPENDYV_ACCOUNT_ID", "acct-synthetic")
        .output()
        .expect("failed to execute opendyv doctor --json");

    assert!(
        output.status.success(),
        "doctor --json exited with {:?}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("test-synthetic-token"), "doctor JSON must never print the access token");
    assert!(!stdout.contains("acct-synthetic"), "doctor JSON must never print the raw account_id");
    assert!(!stderr.contains("test-synthetic-token"), "doctor stderr must never print the access token");
    assert!(!stderr.contains("acct-synthetic"), "doctor stderr must never print the raw account_id");

    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not a single valid JSON object: {e}\n{stdout}"));
    assert_eq!(parsed["privacy"]["at_spi"], serde_json::json!({"available": false}));
    assert_eq!(parsed["privacy"]["lock_monitor"], serde_json::json!({"available": false}));
    assert!(parsed.get("platform").is_some(), "missing platform field in doctor JSON: {parsed}");
    assert!(
        parsed["platform"]["display_coordinate_space"].is_string(),
        "missing display_coordinate_space in doctor JSON: {parsed}"
    );
    assert_eq!(parsed["auth"]["authenticated"], serde_json::json!(true));
    assert_eq!(parsed["auth"]["account_id_present"], serde_json::json!(true));
    assert!(parsed["auth"].get("account_id").is_none(), "raw account_id field must be omitted: {parsed}");
    assert_eq!(parsed["auth"]["source"], serde_json::json!("env_var"));
    assert_eq!(parsed["auth"]["freshness"]["status"], serde_json::json!("non_jwt"));
    assert_eq!(parsed["readiness"]["auth"]["status"], serde_json::json!("degraded"));
    assert!(parsed["readiness"]["capture"]["status"].is_string(), "missing capture readiness: {parsed}");
    assert!(parsed["readiness"]["input"]["status"].is_string(), "missing input readiness: {parsed}");
    assert!(parsed["readiness"]["audio"]["status"].is_string(), "missing audio readiness: {parsed}");
    #[cfg(target_os = "macos")]
    assert_eq!(parsed["platform"]["desktop_annotations"]["status"], "unavailable", "{parsed}");
    #[cfg(windows)]
    {
        let annotations = &parsed["platform"]["desktop_annotations"];
        let shown = *annotations == serde_json::json!({"status": "available", "backend": "win32"});
        let hidden = annotations["status"] == "unavailable" && annotations["reason"].is_string();
        assert!(shown || hidden, "{parsed}");
    }

    #[cfg(target_os = "linux")]
    {
        let annotations = &parsed["platform"]["desktop_annotations"];
        assert_eq!(annotations["status"], "unknown", "an unreachable compositor cannot rule the window out: {parsed}");
        assert!(annotations["reason"].as_str().is_some_and(|reason| reason.contains("Wayland")), "{annotations}");
        assert_eq!(parsed["platform"]["display_server"], serde_json::json!("wayland"));
        assert_eq!(parsed["platform"]["linux"]["session"]["xdg_session_type"], serde_json::json!("wayland"));
        assert_eq!(parsed["platform"]["linux"]["session"]["wayland_display_set"], serde_json::json!(true));
        assert_eq!(parsed["platform"]["linux"]["portal"]["session_bus_available"], serde_json::json!(false));
        assert_eq!(parsed["platform"]["linux"]["pipewire"]["socket_present"], serde_json::json!(false));
        assert_eq!(parsed["platform"]["linux"]["pipewire"]["socket_accessible"], serde_json::json!(false));
        assert_eq!(parsed["platform"]["linux"]["x11"]["display_set"], serde_json::json!(true));
        assert_eq!(parsed["platform"]["linux"]["x11"]["server_reachable"], serde_json::json!(false));
        assert!(
            stderr.contains("Wayland display enumeration failed"),
            "expected Wayland fallback warning on stderr, got: {stderr}"
        );
    }
}

#[test]
fn doctor_json_reports_valid_and_expired_auth_json_freshness_without_leaking_secrets_or_mutating_file() {
    let temp = TempDirGuard::new("opendyv-doctor-auth-freshness");
    let codex_dir = temp.path().join("codex-home-private-marker");
    std::fs::create_dir_all(&codex_dir).unwrap();
    let auth_path = codex_dir.join("auth.json");

    let valid_jwt = synthetic_jwt(r#"{"exp":4102444800,"secret":"synthetic-valid-jwt-secret"}"#);
    let valid_body = serde_json::json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "access_token": valid_jwt,
            "account_id": "acct-synthetic-file-secret",
            "refresh_token": "refresh-synthetic-secret"
        }
    })
    .to_string();
    std::fs::write(&auth_path, &valid_body).unwrap();

    let output = isolated_doctor_cmd(temp.path())
        .args(["doctor", "--json"])
        .env("CODEX_HOME", &codex_dir)
        .output()
        .expect("failed to execute opendyv doctor --json");
    assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));

    let stdout = String::from_utf8(output.stdout).expect("stdout UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["auth"]["authenticated"], serde_json::json!(true));
    assert_eq!(parsed["auth"]["account_id_present"], serde_json::json!(true));
    assert!(parsed["auth"].get("account_id").is_none());
    assert_eq!(parsed["auth"]["source"], serde_json::json!("codex_auth_file"));
    assert_eq!(parsed["auth"]["freshness"]["status"], serde_json::json!("valid"));
    assert_eq!(parsed["auth"]["freshness"]["expires_at_unix"], serde_json::json!(4_102_444_800i64));
    assert_eq!(parsed["readiness"]["auth"]["status"], serde_json::json!("ready"));

    for text in [stdout.as_str(), stderr.as_ref()] {
        assert!(!text.contains(&valid_jwt), "leaked valid JWT: {text}");
        assert!(!text.contains("synthetic-valid-jwt-secret"), "leaked JWT claim: {text}");
        assert!(!text.contains("synthetic_doctor_sig"), "leaked JWT sig: {text}");
        assert!(!text.contains("acct-synthetic-file-secret"), "leaked account_id: {text}");
        assert!(!text.contains("refresh-synthetic-secret"), "leaked refresh_token: {text}");
        assert!(!text.contains("codex-home-private-marker"), "leaked CODEX_HOME path: {text}");
    }

    // Overwrite auth.json with an expired JWT and verify doctor reports expired without mutating auth.json.
    let expired_jwt = synthetic_jwt(r#"{"exp":1000000000,"secret":"synthetic-expired-jwt-secret"}"#);
    let expired_body = serde_json::json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "access_token": expired_jwt,
            "account_id": "acct-synthetic-expired"
        }
    })
    .to_string();
    std::fs::write(&auth_path, &expired_body).unwrap();

    let expired_output = isolated_doctor_cmd(temp.path())
        .args(["doctor", "--json"])
        .env("CODEX_HOME", &codex_dir)
        .output()
        .expect("failed to execute opendyv doctor --json for expired token");
    assert!(expired_output.status.success(), "stderr: {}", String::from_utf8_lossy(&expired_output.stderr));

    let expired_stdout = String::from_utf8(expired_output.stdout).expect("stdout UTF-8");
    let expired_parsed: serde_json::Value = serde_json::from_str(&expired_stdout).unwrap();
    assert_eq!(expired_parsed["auth"]["authenticated"], serde_json::json!(false));
    assert_eq!(expired_parsed["auth"]["source"], serde_json::json!("codex_auth_file"));
    assert_eq!(expired_parsed["auth"]["freshness"]["status"], serde_json::json!("expired"));
    assert_eq!(expired_parsed["readiness"]["auth"]["status"], serde_json::json!("unavailable"));
    assert!(
        expired_parsed["auth"]["remediation"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str().is_some_and(|s| s.contains("opendyv auth")))),
        "expected auth remediation hint: {expired_parsed}"
    );
    assert!(!expired_stdout.contains(&expired_jwt));
    assert!(!expired_stdout.contains("synthetic-expired-jwt-secret"));
    assert!(!expired_stdout.contains("acct-synthetic-expired"));
    assert_eq!(
        std::fs::read_to_string(&auth_path).unwrap(),
        expired_body,
        "opendyv doctor must never mutate auth.json"
    );

    // Existing API-key-only auth.json with a fake codex binary on PATH must NOT claim "no auth.json found".
    let fake_bin = temp.path().join("bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let fake_codex = fake_bin.join("codex");
    std::fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(&auth_path, r#"{"auth_mode":"apikey"}"#).unwrap();
    let apikey_out = isolated_doctor_cmd(temp.path())
        .args(["doctor", "--json"])
        .env("CODEX_HOME", &codex_dir)
        .env("PATH", &fake_bin)
        .output()
        .expect("doctor --json apikey");
    assert!(apikey_out.status.success());
    let apikey_parsed: serde_json::Value = serde_json::from_slice(&apikey_out.stdout).unwrap();
    assert_eq!(apikey_parsed["auth"]["authenticated"], serde_json::json!(false));
    let summary = apikey_parsed["auth"]["summary"].as_str().unwrap();
    assert!(summary.contains("API key"), "expected specific API-key diagnosis, got: {summary}");
    assert!(!summary.contains("no auth.json found"), "must not claim missing auth.json when file exists: {summary}");
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_probes_simulated_linux_wayland_x11_and_headless_states_offline() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixDatagram, UnixListener};

    let temp = TempDirGuard::new("opendyv-doctor-linux-states");
    let valid_jwt = synthetic_jwt(r#"{"exp":4102444800}"#);

    // 1. Simulated Wayland with PipeWire socket (must NOT be connected to) and reachable ydotoold DGRAM socket.
    let pw_listener = UnixListener::bind(temp.path().join("pipewire-0")).expect("bind fake pipewire socket");
    pw_listener.set_nonblocking(true).unwrap();
    let _ydotoold_sock =
        UnixDatagram::bind(temp.path().join(".ydotool_socket")).expect("bind fake ydotoold dgram socket");

    // Fake `ydotool` on PATH that logs its env and outputs 1.x flags; doctor must strip OPENDYV_* secrets.
    let bin_dir = temp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let ydotool_env_log = temp.path().join("ydotool-env.log");
    let fake_ydotool = bin_dir.join("ydotool");
    std::fs::write(
        &fake_ydotool,
        format!("#!/bin/sh\nexport -p > '{}'\necho '--absolute --wheel'\n", ydotool_env_log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fake_ydotool, std::fs::Permissions::from_mode(0o755)).unwrap();

    let wayland_json_out = isolated_doctor_cmd(temp.path())
        .args(["doctor", "--json"])
        .env("PATH", &bin_dir)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "nonexistent-wayland")
        .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
        .env("OPENDYV_ACCOUNT_ID", "acct-wayland-secret")
        .output()
        .expect("doctor --json wayland");
    assert!(wayland_json_out.status.success());
    let wayland_stdout = String::from_utf8(wayland_json_out.stdout).unwrap();
    let wayland_parsed: serde_json::Value = serde_json::from_str(&wayland_stdout).unwrap();
    assert_eq!(wayland_parsed["platform"]["display_server"], serde_json::json!("wayland"));
    assert_eq!(wayland_parsed["platform"]["linux"]["pipewire"]["socket_present"], serde_json::json!(true));
    assert_eq!(wayland_parsed["platform"]["linux"]["pipewire"]["socket_accessible"], serde_json::json!(true));
    assert_eq!(wayland_parsed["platform"]["linux"]["ydotool"]["socket_present"], serde_json::json!(true));
    assert_eq!(wayland_parsed["platform"]["linux"]["ydotool"]["socket_reachable"], serde_json::json!(true));
    assert_eq!(wayland_parsed["platform"]["linux"]["ydotool"]["cli_compatible"], serde_json::json!(true));
    assert_eq!(wayland_parsed["platform"]["linux"]["portal"]["session_bus_available"], serde_json::json!(false));
    assert_eq!(wayland_parsed["platform"]["linux"]["x11"]["display_set"], serde_json::json!(false));
    assert!(!wayland_stdout.contains("acct-wayland-secret"));
    assert!(!wayland_stdout.contains(&valid_jwt));

    // PipeWire probe must never connect to a socket-activated listener.
    assert!(
        matches!(pw_listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "doctor connected to pipewire-0 socket and could trigger systemd activation"
    );
    // ydotool subprocess must never inherit OPENDYV_ACCESS_TOKEN or OPENDYV_ACCOUNT_ID.
    let ydotool_env = std::fs::read_to_string(&ydotool_env_log).expect("ydotool env log written on Wayland");
    assert!(!ydotool_env.contains(&valid_jwt), "ydotool inherited access token: {ydotool_env}");
    assert!(!ydotool_env.contains("acct-wayland-secret"), "ydotool inherited account_id: {ydotool_env}");
    let _ = std::fs::remove_file(&ydotool_env_log);

    // Verify the pidfd-supervised ydotool probe still succeeds under inherited SIGCHLD=SIG_IGN.
    {
        use std::os::unix::process::CommandExt;

        let mut sigign_cmd = isolated_doctor_cmd(temp.path());
        sigign_cmd
            .args(["doctor", "--json"])
            .env("PATH", &bin_dir)
            .env("XDG_SESSION_TYPE", "wayland")
            .env("WAYLAND_DISPLAY", "nonexistent-wayland")
            .env("OPENDYV_ACCESS_TOKEN", &valid_jwt);
        // SAFETY: `signal(SIGCHLD, SIG_IGN)` is async-signal-safe between `fork` and `exec`.
        unsafe {
            sigign_cmd.pre_exec(|| {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                Ok(())
            });
        }
        let sigign_out = sigign_cmd.output().expect("doctor --json under SIGCHLD=SIG_IGN");
        assert!(sigign_out.status.success());
        let sigign_parsed: serde_json::Value = serde_json::from_slice(&sigign_out.stdout).unwrap();
        assert_eq!(sigign_parsed["platform"]["linux"]["ydotool"]["cli_compatible"], serde_json::json!(true));
        let _ = std::fs::remove_file(&ydotool_env_log);
    }

    let wayland_human_out = isolated_doctor_cmd(temp.path())
        .args(["doctor"])
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "nonexistent-wayland")
        .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
        .env("OPENDYV_ACCOUNT_ID", "acct-wayland-secret")
        .output()
        .expect("doctor human wayland");
    assert!(wayland_human_out.status.success());
    let wayland_human = String::from_utf8(wayland_human_out.stdout).unwrap();
    assert!(wayland_human.contains("Linux probes"), "{wayland_human}");
    assert!(wayland_human.contains("PipeWire     : socket present (accessible)"), "{wayland_human}");
    assert!(wayland_human.contains("ydotoold=reachable"), "{wayland_human}");
    assert!(wayland_human.contains("Remediation"), "{wayland_human}");
    assert!(wayland_human.contains("opendyv run --dry-run"), "{wayland_human}");
    assert!(!wayland_human.contains("acct-wayland-secret"), "leaked account_id in human output: {wayland_human}");
    assert!(!wayland_human.contains(&valid_jwt), "leaked JWT in human output: {wayland_human}");

    // 2. Simulated X11 with unreachable DISPLAY (must NOT spawn ydotool and must NOT suggest `xauth list`).
    let x11_json_out = isolated_doctor_cmd(temp.path())
        .args(["doctor", "--json"])
        .env("PATH", &bin_dir)
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", ":99999")
        .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
        .output()
        .expect("doctor --json x11");
    assert!(x11_json_out.status.success());
    assert!(!ydotool_env_log.exists(), "doctor must not spawn ydotool on X11");
    let x11_parsed: serde_json::Value = serde_json::from_slice(&x11_json_out.stdout).unwrap();
    assert_eq!(x11_parsed["platform"]["display_server"], serde_json::json!("x11"));
    assert_eq!(x11_parsed["platform"]["linux"]["x11"]["display_set"], serde_json::json!(true));
    assert_eq!(x11_parsed["platform"]["linux"]["x11"]["server_reachable"], serde_json::json!(false));
    assert_eq!(x11_parsed["platform"]["linux"]["x11"]["xtest_available"], serde_json::json!(false));
    assert_eq!(x11_parsed["readiness"]["capture"]["status"], serde_json::json!("unavailable"));
    assert_eq!(x11_parsed["readiness"]["input"]["status"], serde_json::json!("unavailable"));
    assert_eq!(
        x11_parsed["platform"]["desktop_annotations"],
        serde_json::json!({"status": "unknown", "reason": "cannot reach the X server"})
    );
    let malformed_display = |args: &[&str]| {
        let output = isolated_doctor_cmd(temp.path())
            .args(args)
            .env("XDG_SESSION_TYPE", "x11")
            .env("DISPLAY", "synthetic-private-display")
            .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
            .output()
            .expect("doctor with a malformed DISPLAY");
        assert!(output.status.success());
        (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    };
    let (malformed_json_stdout, malformed_json_stderr) = malformed_display(&["doctor", "--json"]);
    assert!(
        !malformed_json_stdout.contains("synthetic-private-display"),
        "doctor JSON stdout repeated $DISPLAY: {malformed_json_stdout}"
    );
    assert!(
        !malformed_json_stderr.contains("synthetic-private-display"),
        "doctor JSON stderr repeated $DISPLAY: {malformed_json_stderr}"
    );
    let malformed_json: serde_json::Value = serde_json::from_str(&malformed_json_stdout).unwrap();
    assert_eq!(
        malformed_json["platform"]["desktop_annotations"],
        serde_json::json!({"status": "unknown", "reason": "cannot reach the X server"})
    );
    assert_eq!(
        malformed_json["privacy"]["window_tracking"],
        serde_json::json!({"capability": "unavailable", "source": "x11", "reason": "X11 $DISPLAY is malformed"})
    );
    let (malformed_human, malformed_human_stderr) = malformed_display(&["doctor"]);
    assert!(
        !malformed_human.contains("synthetic-private-display"),
        "doctor human stdout repeated $DISPLAY: {malformed_human}"
    );
    assert!(
        !malformed_human_stderr.contains("synthetic-private-display"),
        "doctor human stderr repeated $DISPLAY: {malformed_human_stderr}"
    );
    let overlay = malformed_human.lines().find(|line| line.contains("Screen overlay")).expect("no Screen overlay line");
    assert!(overlay.ends_with(": unknown (cannot reach the X server)"), "doctor repeated $DISPLAY: {overlay}");
    let tracking = malformed_human.lines().find(|line| line.contains("Tracking")).expect("no Tracking line");
    assert!(
        tracking.ends_with(": unavailable (x11: X11 $DISPLAY is malformed)"),
        "unexpected x11 tracking line: {tracking}"
    );

    let malformed_sway = |args: &[&str]| {
        let output = isolated_doctor_cmd(temp.path())
            .args(args)
            .env("XDG_SESSION_TYPE", "wayland")
            .env("WAYLAND_SOCKET", "synthetic-private-wayland-socket")
            .env("SWAYSOCK", "/tmp/synthetic-private-swaysock")
            .env("DISPLAY", "synthetic-private-display")
            .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
            .output()
            .expect("doctor with Sway and malformed DISPLAY");
        assert!(output.status.success());
        (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    };
    let (sway_json_stdout, sway_json_stderr) = malformed_sway(&["doctor", "--json"]);
    let (sway_human_stdout, sway_human_stderr) = malformed_sway(&["doctor"]);
    for text in [&sway_json_stdout, &sway_json_stderr, &sway_human_stdout, &sway_human_stderr] {
        for secret in ["synthetic-private-display", "synthetic-private-swaysock", "synthetic-private-wayland-socket"] {
            assert!(!text.contains(secret), "doctor leaked {secret}: {text}");
        }
    }
    let sway_json: serde_json::Value = serde_json::from_str(&sway_json_stdout).unwrap();
    assert_eq!(
        sway_json["privacy"]["window_tracking"],
        serde_json::json!({
            "capability": "unavailable",
            "source": "sway",
            "reason": "cannot connect to the inherited Wayland display"
        })
    );
    let sway_tracking = sway_human_stdout.lines().find(|line| line.contains("Tracking")).expect("no Tracking line");
    assert!(
        sway_tracking.ends_with(": unavailable (sway: cannot connect to the inherited Wayland display)"),
        "unexpected sway tracking line: {sway_tracking}"
    );

    let x11_human_out = isolated_doctor_cmd(temp.path())
        .args(["doctor"])
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", ":99999")
        .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
        .output()
        .expect("doctor human x11");
    assert!(x11_human_out.status.success());
    let x11_human = String::from_utf8(x11_human_out.stdout).unwrap();
    assert!(x11_human.contains("X11          : server unreachable"), "{x11_human}");
    assert!(x11_human.contains("xauth info && xdpyinfo >/dev/null"), "{x11_human}");
    assert!(!x11_human.contains("xauth list"), "remediation must never dump Xauthority cookies: {x11_human}");

    // 3. Simulated Headless session.
    let headless_json_out = isolated_doctor_cmd(temp.path())
        .args(["doctor", "--json"])
        .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
        .output()
        .expect("doctor --json headless");
    assert!(headless_json_out.status.success());
    let headless_parsed: serde_json::Value = serde_json::from_slice(&headless_json_out.stdout).unwrap();
    assert_eq!(headless_parsed["platform"]["display_server"], serde_json::json!("headless"));
    assert_eq!(headless_parsed["readiness"]["overall"], serde_json::json!("unavailable"));
    assert_eq!(headless_parsed["readiness"]["capture"]["status"], serde_json::json!("unavailable"));
    assert_eq!(headless_parsed["readiness"]["input"]["status"], serde_json::json!("unavailable"));
    assert_eq!(headless_parsed["readiness"]["auth"]["status"], serde_json::json!("ready"));
    assert_eq!(
        headless_parsed["platform"]["desktop_annotations"],
        serde_json::json!({"status": "unavailable", "reason": "no X11 or Wayland desktop to draw on"})
    );

    let headless_human_out = isolated_doctor_cmd(temp.path())
        .args(["doctor"])
        .env("OPENDYV_ACCESS_TOKEN", &valid_jwt)
        .output()
        .expect("doctor human headless");
    assert!(headless_human_out.status.success());
    let headless_human = String::from_utf8(headless_human_out.stdout).unwrap();
    assert!(headless_human.contains("Overall      : UNAVAILABLE"), "{headless_human}");
    assert!(headless_human.contains("opendyv run --no-video --dry-run"), "{headless_human}");
}

#[cfg(target_os = "linux")]
fn doctor_on_compositor(
    temp: &TempDirGuard,
    globals: &'static [&'static str],
) -> (serde_json::Value, String, Vec<String>) {
    let compositor = FakeCompositor::start(&temp.path().join("wayland-fake"), globals);
    let run = |args: &[&str]| {
        let output = isolated_doctor_cmd(temp.path())
            .args(args)
            .env("XDG_SESSION_TYPE", "wayland")
            .env("WAYLAND_DISPLAY", "wayland-fake")
            .env("OPENDYV_ACCESS_TOKEN", "test-synthetic-token")
            .output()
            .unwrap();
        assert!(output.status.success(), "doctor failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    let json = serde_json::from_str(&run(&["doctor", "--json"])).unwrap();
    let human = run(&["doctor"]);
    (json, human, compositor.binds())
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_reports_the_screen_overlay_from_compositor_globals_without_opening_a_window() {
    const GNOME: &[&str] = &["wl_compositor", "wl_shm", "wl_output", "xdg_wm_base"];
    const SWAY: &[&str] = &["wl_compositor", "wl_shm", "wl_output", "xdg_wm_base", "zwlr_layer_shell_v1"];
    let reason = "the compositor has no wlr-layer-shell (GNOME has none) to draw above other windows, \
                  and XWayland cannot stand in: $DISPLAY is not set";

    let temp = TempDirGuard::new("opendyv-doctor-gnome");
    let (gnome, human, binds) = doctor_on_compositor(&temp, GNOME);
    assert_eq!(gnome["platform"]["display_server"], "wayland");
    assert_eq!(
        gnome["platform"]["desktop_annotations"],
        serde_json::json!({"status": "unavailable", "reason": reason})
    );
    assert!(human.contains(&format!("Screen overlay : unavailable ({reason})")), "{human}");
    assert!(
        !binds.iter().any(|interface| ["wl_compositor", "wl_shm", "xdg_wm_base"].contains(&interface.as_str())),
        "doctor bound a global it could open a window with: {binds:?}"
    );

    let temp = TempDirGuard::new("opendyv-doctor-sway");
    let (sway, human, binds) = doctor_on_compositor(&temp, SWAY);
    assert_eq!(
        sway["platform"]["desktop_annotations"],
        serde_json::json!({"status": "available", "backend": "wlr-layer-shell"})
    );
    assert!(human.contains("Screen overlay : available (wlr-layer-shell)"), "{human}");
    assert!(!binds.iter().any(|interface| interface != "wl_output"), "doctor bound more than outputs: {binds:?}");
    assert_eq!(gnome["readiness"], sway["readiness"], "the screen overlay changed readiness");
}

#[test]
fn ghost_prerequisites_are_checked_before_authentication_or_gui_startup() {
    let temp = TempDirGuard::new("opendyv-ghost-missing");
    let output = isolated_doctor_cmd(temp.path()).args(["doctor", "--json"]).output().unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ghost"]["check"]["status"], "unavailable");
    let summary = report["ghost"]["check"]["summary"].as_str().unwrap();
    for command in ["run", "gui", "mcp"] {
        let result = isolated_doctor_cmd(temp.path()).args([command, "--ghost"]).output().unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(error.contains(summary) && error.contains("sway") && error.contains("dbus-daemon"), "{error}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ghost_tool_presence_does_not_claim_compositor_compatibility() {
    let temp = tempfile::tempdir().unwrap();
    for tool in ["sway", "dbus-daemon"] {
        std::os::unix::fs::symlink("/bin/false", temp.path().join(tool)).unwrap();
    }
    let doctor = |args: &[&str]| {
        let result =
            isolated_doctor_cmd(temp.path()).env("PATH", temp.path()).arg("doctor").args(args).output().unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout).unwrap()
    };
    let report: serde_json::Value = serde_json::from_str(&doctor(&["--json"])).unwrap();
    let check = &report["ghost"]["check"];
    assert_eq!(check["status"], "ready");
    assert!(check["summary"].as_str().unwrap().contains("unverified"));
    let text = doctor(&[]);
    assert!(text.contains("Ghost tools") && text.contains("unverified"));
    let overlay = &report["ghost"]["cow_home"];
    assert_eq!(overlay["status"], "unavailable");
    let summary = overlay["summary"].as_str().unwrap();
    let hint = overlay["remediation"][0].as_str().unwrap();
    assert!(summary.contains("Missing bwrap"));
    assert!(text.contains(&format!("Ghost home     : [UNAVAILABLE] {summary}")) && text.contains(hint), "{text}");

    let result = isolated_doctor_cmd(temp.path())
        .env("PATH", temp.path())
        .args(["run", "--ghost", "--ghost-cow-home"])
        .output()
        .unwrap();
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(
        !result.status.success()
            && error.contains("--ghost-cow-home")
            && error.contains(summary)
            && error.contains(hint),
        "{error}"
    );
}
