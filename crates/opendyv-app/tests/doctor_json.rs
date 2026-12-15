use std::process::Command;

#[test]
fn doctor_json_emits_single_json_object_on_stdout_when_wayland_falls_back() {
    let bin = env!("CARGO_BIN_EXE_opendyv");
    let temp = std::env::temp_dir().join(format!("opendyv-doctor-json-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&temp);

    let output = Command::new(bin)
        .args(["doctor", "--json"])
        .env("PATH", "")
        .env("HOME", &temp)
        .env("XDG_RUNTIME_DIR", &temp)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "nonexistent-wayland-socket")
        .env("DISPLAY", ":99999")
        .env("RUST_LOG", "warn")
        .env("OPENDYV_ACCESS_TOKEN", "test-synthetic-token")
        .env("OPENDYV_ACCOUNT_ID", "acct-synthetic")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("CODEX_HOME")
        .env_remove("CODEX_CLI_PATH")
        .output()
        .expect("failed to execute opendyv doctor --json");

    let _ = std::fs::remove_dir_all(&temp);

    assert!(
        output.status.success(),
        "doctor --json exited with {:?}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
    assert!(!stdout.contains("test-synthetic-token"), "doctor JSON must never print the access token");
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not a single valid JSON object: {e}\n{stdout}"));
    assert!(parsed.get("platform").is_some(), "missing platform field in doctor JSON: {parsed}");
    assert!(
        parsed["platform"]["display_coordinate_space"].is_string(),
        "missing display_coordinate_space in doctor JSON: {parsed}"
    );
    assert_eq!(parsed["auth"]["authenticated"], serde_json::json!(true));
    assert_eq!(parsed["auth"]["account_id"], serde_json::json!("acct-synthetic"));

    #[cfg(target_os = "linux")]
    {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Wayland display enumeration failed"),
            "expected Wayland fallback warning on stderr, got: {stderr}"
        );
    }
}
