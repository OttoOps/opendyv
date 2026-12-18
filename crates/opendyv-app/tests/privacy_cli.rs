use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod temp dir");
        }
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn isolated_privacy_cmd(temp: &Path, config_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opendyv"));
    cmd.env("HOME", temp)
        .env("XDG_CONFIG_HOME", temp.join("xdg-config"))
        .env("XDG_RUNTIME_DIR", temp)
        .env("OPENDYV_CONFIG_DIR", config_dir)
        .env("OPENDYV_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "warn")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env_remove("SWAYSOCK")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/missing", temp.display()));
    cmd
}

fn run_ok(cmd: &mut Command) -> (String, String) {
    let output = cmd.output().expect("failed to run opendyv");
    let stdout = String::from_utf8(output.stdout).expect("stdout UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr UTF-8");
    assert!(output.status.success(), "command failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}", output.status);
    (stdout, stderr)
}

fn run_err(cmd: &mut Command) -> (Output, String, String) {
    let output = cmd.output().expect("failed to run opendyv");
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout UTF-8");
    let stderr = String::from_utf8(output.stderr.clone()).expect("stderr UTF-8");
    assert!(!output.status.success(), "expected failure, got success\nstdout:\n{stdout}\nstderr:\n{stderr}");
    (output, stdout, stderr)
}

fn write_private_file(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn status_and_list_work_with_missing_preferences_without_creating_files() {
    let temp = TempDirGuard::new("opendyv-privacy-missing");
    let config_dir = temp.path().join("fresh-config");
    assert!(!config_dir.exists());

    let (status_json_out, _) =
        run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "status", "--json"]));
    let status: Value = serde_json::from_str(&status_json_out).expect("valid status JSON");
    assert_eq!(status["preferences"]["status"], "missing");
    assert_eq!(status["preferences"]["path"], config_dir.join("preferences.json").display().to_string());
    assert_eq!(status["active_profile"], "Default");
    assert_eq!(status["profile"], "Default");
    assert_eq!(status["app_policy_mode"], "denylist");
    assert_eq!(status["counts"]["app_rules"], 0);
    assert_eq!(status["counts"]["deny_app_rules"], 0);
    assert_eq!(status["counts"]["allow_app_rules"], 0);
    assert_eq!(status["counts"]["regions"], 0);
    assert_eq!(status["counts"]["presets"], 0);
    let (status_human, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "status"]));
    assert!(status_human.contains("Active profile : Default"), "{status_human}");

    let (list_json_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "list", "--json"]));
    let list: Value = serde_json::from_str(&list_json_out).expect("valid list JSON");
    assert_eq!(list["active_profile"], "Default");
    assert_eq!(list["profile"], "Default");
    assert_eq!(list["app_rules"], json!([]));
    assert_eq!(list["presets"], json!([]));
    assert_eq!(list["regions"], json!([]));

    let (list_human, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "list"]));
    assert!(list_human.contains("Saved app rules (0):"), "{list_human}");

    #[cfg(target_os = "linux")]
    {
        assert_eq!(status["window_tracking"]["capability"], "unavailable");
        assert!(status_human.contains("Tracking       : unavailable"), "{status_human}");
        assert_eq!(list["window_tracking"]["capability"], "unavailable");
        assert_eq!(list["windows"], json!([]));
        assert!(list_human.contains("Tracked windows (0):"), "{list_human}");
        assert!(list_human.contains("window tracking unavailable"), "{list_human}");
    }
    #[cfg(target_os = "windows")]
    {
        assert_eq!(status["window_tracking"]["source"], "win32");
        assert_eq!(status["window_tracking"]["capability"], "full");
        assert!(status_human.contains("Tracking       : full (win32)"), "{status_human}");
        assert_eq!(list["window_tracking"]["source"], "win32");
        assert_eq!(list["window_tracking"]["capability"], "full");
        assert!(list["windows"].is_array());
        assert!(list_human.contains("Tracking: full (win32)"), "{list_human}");
    }
    #[cfg(target_os = "macos")]
    {
        assert_eq!(status["window_tracking"]["source"], "core_graphics");
        assert_eq!(list["window_tracking"]["source"], "core_graphics");
        match status["window_tracking"]["capability"].as_str() {
            Some("full") => {
                assert!(status_human.contains("Tracking       : full (core_graphics)"), "{status_human}");
                assert_eq!(list["window_tracking"]["capability"], "full");
                assert!(list["windows"].is_array());
            }
            Some("unavailable") => {
                assert!(
                    status["window_tracking"]["reason"].as_str().is_some_and(|r| r.contains("Screen Recording")),
                    "{status}"
                );
                assert!(status_human.contains("Tracking       : unavailable (core_graphics:"), "{status_human}");
                assert_eq!(list["window_tracking"]["capability"], "unavailable");
                assert_eq!(list["windows"], json!([]));
            }
            other => panic!("unexpected macOS window_tracking capability: {other:?} ({status})"),
        }
    }

    assert!(!config_dir.exists(), "read-only privacy status/list must not create config dir");

    #[cfg(target_os = "linux")]
    {
        let (wayland_out, _) = run_ok(
            isolated_privacy_cmd(temp.path(), &config_dir)
                .env("XDG_SESSION_TYPE", "wayland")
                .env("WAYLAND_DISPLAY", "wayland-nonexistent")
                .args(["privacy", "status", "--json"]),
        );
        let wayland: Value = serde_json::from_str(&wayland_out).unwrap();
        assert_eq!(wayland["window_tracking"]["capability"], "unavailable");
        assert!(wayland["window_tracking"]["reason"].as_str().is_some_and(|r| r.contains("--ghost")), "{wayland}");
        // Without a D-Bus session bus / ScreenCast portal, portal_window must report false.
        assert_eq!(wayland["app_lens"], json!({"desktop": false, "portal_window": false}));
    }
}

#[test]
fn block_allow_and_unblock_persist_preserve_unrelated_settings_and_respect_privacy() {
    let temp = TempDirGuard::new("opendyv-privacy-persist");
    let config_dir = temp.path().join("cfg");
    let prefs_path = config_dir.join("preferences.json");

    let initial = json!({
        "schema": 2,
        "active_profile": "Default",
        "profiles": {
            "Default": {
                "app_policy_mode": "denylist",
                "presets": ["authenticators"],
                "app_rules": [
                    {
                        "id": "r-keep-deny",
                        "label": "ExistingVaultLabel",
                        "mode": "deny",
                        "match": { "app_id": "org.example.KeepDeny" }
                    },
                    {
                        "id": "r-keep-allow",
                        "label": "ExistingAllowLabel",
                        "mode": "allow",
                        "match": { "app_id": "org.example.KeepAllow" }
                    }
                ],
                "regions": [
                    {
                        "id": "z-keep",
                        "label": "PrivateSidebarZone",
                        "kind": "exclude",
                        "display": "DP-1",
                        "rect": [0.75, 0.0, 0.25, 0.5],
                        "enabled": true
                    }
                ],
                "mask_style": "opaque_labeled",
                "secret_patterns": [
                    { "literal": "SYNTHETIC_SECRET_PATTERN_42" }
                ],
                "shields": {
                    "mask_self": true,
                    "mask_notifications": false,
                    "mask_password_fields": false,
                    "redact_secret_patterns": true,
                    "mask_unknown_windows": false,
                    "blank_on_screen_lock": true,
                    "mute_mic_on_curtain": true
                },
                "input_gates": {
                    "confirm_on_app_switch": false,
                    "confirm_on_password_field": false,
                    "confirm_on_terminal_type": false,
                    "denied_hotkeys": ["super+l"]
                }
            },
            "Team Demo": {
                "app_policy_mode": "denylist",
                "app_rules": [
                    {
                        "id": "team-rule",
                        "label": "",
                        "mode": "deny",
                        "match": { "app_id": "org.example.TeamOnly" }
                    }
                ]
            }
        }
    });
    write_private_file(&prefs_path, &serde_json::to_string_pretty(&initial).unwrap());

    // 1. Block an app by explicit field; verify idempotency and empty mask label.
    let (block_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "app_id=org.example.Vault",
    ]));
    assert!(block_out.contains("Saved block rule"), "{block_out}");
    let (block_again, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "app_id=org.example.Vault",
    ]));
    assert!(block_again.contains("already blocks"), "{block_again}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::symlink_metadata(&prefs_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "preferences.json must stay owner-only 0600");
    }

    // 2. Allow the same app: must keep the deny rule intact and note precedence.
    let (allow_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "allow-app",
        "app_id=org.example.Vault",
    ]));
    assert!(allow_out.contains("Saved allow rule"), "{allow_out}");
    assert!(allow_out.contains("deny rules take precedence"), "{allow_out}");

    // 3. Status must report updated counts and NEVER leak rule names, labels, regions, or secret patterns.
    let (status_json_out, _) =
        run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "status", "--json"]));
    let (status_human, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "status"]));
    let status: Value = serde_json::from_str(&status_json_out).unwrap();
    assert_eq!(status["preferences"]["status"], "loaded");
    assert_eq!(status["active_profile"], "Default");
    assert_eq!(status["counts"]["app_rules"], 4);
    assert_eq!(status["counts"]["deny_app_rules"], 2);
    assert_eq!(status["counts"]["allow_app_rules"], 2);
    assert_eq!(status["counts"]["regions"], 1);
    assert_eq!(status["counts"]["presets"], 1);
    assert_eq!(status["counts"]["secret_patterns"], 1);
    assert_eq!(status["profiles"], json!(["Default", "Strict", "Coding", "Single-App", "Team Demo"]));
    for rendered in [&status_json_out, &status_human] {
        for sensitive in [
            "org.example.Vault",
            "org.example.KeepDeny",
            "ExistingVaultLabel",
            "PrivateSidebarZone",
            "SYNTHETIC_SECRET_PATTERN_42",
        ] {
            assert!(!rendered.contains(sensitive), "status leaked {sensitive}: {rendered}");
        }
    }

    // 4. Unblock removes ONLY the deny rule for Vault, preserving the allow rule and all unrelated rules/settings.
    let (unblock_out, _) =
        run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "unblock-app", "org.example.vault"]));
    assert!(unblock_out.contains("Removed 1 block rule"), "{unblock_out}");

    // 5. Verify fresh process list sees exact surviving rules and preserves unrelated settings & profiles.
    let (list_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "list", "--json"]));
    assert!(!list_out.contains("SYNTHETIC_SECRET_PATTERN_42"), "list must never expose secret patterns");
    let list: Value = serde_json::from_str(&list_out).unwrap();
    let rules = list["app_rules"].as_array().unwrap();
    assert_eq!(rules.len(), 3, "{rules:?}");
    assert!(rules.iter().any(|r| r["id"] == "r-keep-deny" && r["mode"] == "deny"));
    assert!(rules.iter().any(|r| r["id"] == "r-keep-allow" && r["mode"] == "allow"));
    let vault_allow = rules
        .iter()
        .find(|r| r["match"]["app_id"] == "org.example.Vault" && r["mode"] == "allow")
        .expect("allow rule for Vault must be preserved");
    assert_eq!(vault_allow["label"], "", "CLI-created rules must leave label empty");
    assert!(!rules.iter().any(|r| r["match"]["app_id"] == "org.example.Vault" && r["mode"] == "deny"));

    // Verify disk document still has schema 2, presets, regions, secret_patterns, hotkeys, and Team Demo intact.
    let saved: Value = serde_json::from_str(&fs::read_to_string(&prefs_path).unwrap()).unwrap();
    assert_eq!(saved["schema"], 2);
    assert_eq!(saved["active_profile"], "Default");
    assert_eq!(saved["profiles"]["Default"]["presets"], json!(["authenticators"]));
    assert_eq!(saved["profiles"]["Default"]["regions"][0]["id"], "z-keep");
    assert_eq!(saved["profiles"]["Default"]["secret_patterns"][0]["literal"], "SYNTHETIC_SECRET_PATTERN_42");
    assert_eq!(saved["profiles"]["Default"]["input_gates"]["denied_hotkeys"], json!(["super+l"]));
    assert_eq!(saved["profiles"]["Team Demo"]["app_rules"][0]["id"], "team-rule");
}

#[test]
fn profile_isolation_and_case_insensitive_custom_profile_edits() {
    let temp = TempDirGuard::new("opendyv-privacy-profiles");
    let config_dir = temp.path().join("cfg");
    let prefs_path = config_dir.join("preferences.json");

    let initial = json!({
        "schema": 2,
        "active_profile": "Default",
        "profiles": {
            "Team Demo": {
                "app_policy_mode": "denylist",
                "shields": { "mask_self": true }
            }
        }
    });
    write_private_file(&prefs_path, &serde_json::to_string_pretty(&initial).unwrap());

    // Edit Coding profile: must not alter Default or active_profile, and must keep Coding's built-in env rule.
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "wm_class=Vault",
        "--profile",
        "coding",
    ]));

    // Edit custom profile using different case: must keep stored spelling "Team Demo".
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "app_id=org.example.Chat",
        "--title",
        "*DM*",
        "--profile",
        "team demo",
    ]));

    // Default remains active and empty.
    let (default_list, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "list", "--json"]));
    let default_json: Value = serde_json::from_str(&default_list).unwrap();
    assert_eq!(default_json["active_profile"], "Default");
    assert_eq!(default_json["profile"], "Default");
    assert_eq!(default_json["app_rules"], json!([]));

    // Coding has both its built-in coding-env-files rule and the new Vault rule.
    let (coding_list, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "list",
        "--profile",
        "Coding",
        "--json",
    ]));
    let coding_json: Value = serde_json::from_str(&coding_list).unwrap();
    assert_eq!(coding_json["active_profile"], "Default");
    assert_eq!(coding_json["profile"], "Coding");
    let coding_rules = coding_json["app_rules"].as_array().unwrap();
    assert!(coding_rules.iter().any(|r| r["id"] == "coding-env-files"));
    assert!(coding_rules.iter().any(|r| r["match"]["wm_class"] == "Vault"));

    // Team Demo preserves its spelling and has the conjunctive app+title rule.
    let (team_list, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "list",
        "--profile",
        "TEAM DEMO",
        "--json",
    ]));
    let team_json: Value = serde_json::from_str(&team_list).unwrap();
    assert_eq!(team_json["profile"], "Team Demo");
    let team_rules = team_json["app_rules"].as_array().unwrap();
    assert_eq!(team_rules.len(), 1);
    assert_eq!(team_rules[0]["match"], json!({ "app_id": "org.example.Chat", "title_glob": "*DM*" }));

    // Unblocking Vault in Coding removes Vault but preserves coding-env-files (title-only rule).
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "unblock-app",
        "Vault",
        "--profile",
        "Coding",
    ]));
    let (coding_after, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "list",
        "--profile",
        "Coding",
        "--json",
    ]));
    let coding_after: Value = serde_json::from_str(&coding_after).unwrap();
    let remaining = coding_after["app_rules"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["id"], "coding-env-files");
}

#[test]
fn title_matching_rules_combine_app_and_title_and_unblock_precisely() {
    let temp = TempDirGuard::new("opendyv-privacy-title");
    let config_dir = temp.path().join("cfg");

    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "app_id=org.example.Browser",
        "--title",
        "*Bank*",
    ]));
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "app_id=org.example.Browser",
        "--title",
        "*Mail*",
    ]));
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "allow-app",
        "Firefox",
        "--title",
        "*Docs*",
        "--profile",
        "Single-App",
    ]));

    // Unblock only *Bank* on Default: *Mail* must stay.
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "unblock-app",
        "app_id=org.example.Browser",
        "--title",
        "*Bank*",
    ]));

    let (default_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "list", "--json"]));
    let default_json: Value = serde_json::from_str(&default_out).unwrap();
    let rules = default_json["app_rules"].as_array().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["match"], json!({ "app_id": "org.example.Browser", "title_glob": "*Mail*" }));

    // Every allow rule generated for bare "Firefox --title *Docs*" must carry title_glob.
    let (single_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "list",
        "--profile",
        "Single-App",
        "--json",
    ]));
    let single_json: Value = serde_json::from_str(&single_out).unwrap();
    let allow_rules = single_json["app_rules"].as_array().unwrap();
    assert_eq!(allow_rules.len(), 4);
    assert!(allow_rules.iter().all(|r| r["mode"] == "allow" && r["match"]["title_glob"] == "*Docs*"));
}

#[test]
fn failure_paths_fail_closed_and_leave_preferences_untouched() {
    let temp = TempDirGuard::new("opendyv-privacy-failures");
    let missing_dir = temp.path().join("never-created");

    // 1. Relative OPENDYV_CONFIG_DIR fails.
    let (_, _, stderr) =
        run_err(isolated_privacy_cmd(temp.path(), Path::new("relative/config")).args(["privacy", "status"]));
    assert!(stderr.contains("OPENDYV_CONFIG_DIR must be an absolute path"), "{stderr}");

    // 2. Unknown custom profile fails without creating directory.
    let (_, _, stderr) = run_err(isolated_privacy_cmd(temp.path(), &missing_dir).args([
        "privacy",
        "block-app",
        "org.example.Vault",
        "--profile",
        "NoSuchProfile",
    ]));
    assert!(stderr.contains("unknown privacy profile"), "{stderr}");
    assert!(!missing_dir.exists());

    // 3. Invalid profile name fails with clap validation without echoing invalid text.
    let (out, _, stderr) =
        run_err(isolated_privacy_cmd(temp.path(), &missing_dir).args(["privacy", "status", "--profile", "bad\nname"]));
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr.contains("--profile") && !stderr.contains("bad"), "{stderr}");

    // 4. Invalid app matcher and blank title fail with clap exit 2.
    for args in [
        &["privacy", "block-app", "title=Vault"][..],
        &["privacy", "block-app", "app_id="][..],
        &["privacy", "block-app", "   "][..],
        &["privacy", "block-app", "Vault", "--title", "   "][..],
        &["privacy", "allow-app", "title=Docs"][..],
        &["privacy", "unblock-app", "   "][..],
    ] {
        let (out, _, _) = run_err(isolated_privacy_cmd(temp.path(), &missing_dir).args(args));
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }

    // 5. Path-qualified executables are refused cleanly without touching disk (trackers report basenames).
    for args in [
        &["privacy", "block-app", "executable=/usr/bin/keepassxc"][..],
        &["privacy", "allow-app", "executable=/usr/bin/keepassxc"][..],
        &["privacy", "block-app", "/usr/bin/keepassxc"][..],
        &["privacy", "block-app", r"executable=C:\Apps\KeePass.exe"][..],
    ] {
        let (_, _, stderr) = run_err(isolated_privacy_cmd(temp.path(), &missing_dir).args(args));
        assert!(stderr.contains("without a path"), "{args:?}: {stderr}");
    }
    assert!(!missing_dir.exists());

    // 6. Unblocking an app with no saved block rule fails cleanly without creating files.
    let (_, _, stderr) =
        run_err(isolated_privacy_cmd(temp.path(), &missing_dir).args(["privacy", "unblock-app", "org.example.Absent"]));
    assert!(stderr.contains("no saved block rule"), "{stderr}");
    assert!(!missing_dir.exists());

    // 6. Unblocking a preset-blocked app in Strict fails and names the preset instead of removing it.
    let (_, _, stderr) = run_err(isolated_privacy_cmd(temp.path(), &missing_dir).args([
        "privacy",
        "unblock-app",
        "org.keepassxc.KeePassXC",
        "--profile",
        "Strict",
    ]));
    assert!(stderr.contains("no saved block rule") && stderr.contains("password_managers"), "{stderr}");
    assert!(!missing_dir.exists());

    // 7. Corrupt / unknown-field / newer-schema preferences fail closed across all subcommands without modifying disk.
    let bad_dir = temp.path().join("bad-prefs");
    let bad_path = bad_dir.join("preferences.json");
    for payload in [
        r#"{"schema": 3, "profiles": {"Default": {}}}"#,
        r#"{"schema": 2, "profiles": {"Default": {"future_flag": true}}}"#,
        r#"{not json"#,
    ] {
        write_private_file(&bad_path, payload);
        for args in [
            &["privacy", "status"][..],
            &["privacy", "status", "--json"][..],
            &["privacy", "list", "--json"][..],
            &["privacy", "block-app", "org.example.Vault"][..],
            &["privacy", "allow-app", "org.example.Editor"][..],
            &["privacy", "unblock-app", "org.example.Vault"][..],
        ] {
            run_err(isolated_privacy_cmd(temp.path(), &bad_dir).args(args));
        }
        assert_eq!(fs::read_to_string(&bad_path).unwrap(), payload, "broken preferences must never be overwritten");
    }

    // 8. Unix-specific fail-closed checks: symlink, world-writable permissions, and lock contention.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let link_dir = temp.path().join("symlink-prefs");
        fs::create_dir_all(&link_dir).unwrap();
        fs::set_permissions(&link_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let target = link_dir.join("target.json");
        write_private_file(&target, r#"{"schema":2}"#);
        symlink(&target, link_dir.join("preferences.json")).unwrap();
        let (_, _, stderr) =
            run_err(isolated_privacy_cmd(temp.path(), &link_dir).args(["privacy", "block-app", "org.example.Vault"]));
        assert!(stderr.contains("symbolic link"), "{stderr}");
        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"schema":2}"#);

        let writable_dir = temp.path().join("writable-prefs");
        let writable_path = writable_dir.join("preferences.json");
        write_private_file(&writable_path, r#"{"schema":2}"#);
        fs::set_permissions(&writable_path, fs::Permissions::from_mode(0o666)).unwrap();
        let (_, _, stderr) = run_err(isolated_privacy_cmd(temp.path(), &writable_dir).args(["privacy", "status"]));
        assert!(stderr.contains("can write"), "{stderr}");

        let lock_dir = temp.path().join("locked-prefs");
        let lock_prefs = lock_dir.join("preferences.json");
        let existing_block = json!({
            "schema": 2,
            "active_profile": "Default",
            "profiles": {
                "Default": {
                    "app_rules": [
                        {
                            "id": "r-vault",
                            "label": "",
                            "mode": "deny",
                            "match": { "app_id": "org.example.Vault" }
                        }
                    ]
                }
            }
        })
        .to_string();
        write_private_file(&lock_prefs, &existing_block);
        let lock_file_path = lock_dir.join("preferences.lock");
        let lock_file = fs::OpenOptions::new().write(true).create(true).truncate(false).open(&lock_file_path).unwrap();
        fs::set_permissions(&lock_file_path, fs::Permissions::from_mode(0o600)).unwrap();
        lock_file.try_lock().unwrap();
        // Even when the rule already appears on disk, a held lock must fail with Busy rather than
        // reporting "already blocks" against a potentially stale snapshot.
        let (_, _, stderr) = run_err(isolated_privacy_cmd(temp.path(), &lock_dir).args([
            "privacy",
            "block-app",
            "app_id=org.example.Vault",
        ]));
        assert!(stderr.contains("Another launcher is saving preferences"), "{stderr}");
        assert_eq!(fs::read_to_string(&lock_prefs).unwrap(), existing_block);
        drop(lock_file);
    }
}

#[test]
fn unblock_app_removes_compound_multi_field_deny_rules_without_touching_unrelated_rules() {
    let temp = TempDirGuard::new("opendyv-privacy-compound");
    let config_dir = temp.path().join("cfg");
    let prefs_path = config_dir.join("preferences.json");

    let initial = json!({
        "schema": 2,
        "active_profile": "Default",
        "profiles": {
            "Default": {
                "app_rules": [
                    {
                        "id": "compound-vault",
                        "label": "",
                        "mode": "deny",
                        "match": {
                            "app_id": "org.example.Vault",
                            "wm_class": "Vault"
                        }
                    },
                    {
                        "id": "compound-mail",
                        "label": "",
                        "mode": "deny",
                        "match": {
                            "app_id": "org.example.Mail",
                            "wm_class": "Mail"
                        }
                    },
                    {
                        "id": "keep-other",
                        "label": "",
                        "mode": "deny",
                        "match": { "app_id": "org.example.Keep" }
                    }
                ]
            }
        }
    });
    write_private_file(&prefs_path, &serde_json::to_string_pretty(&initial).unwrap());

    // Field-qualified unblock matches a multi-field rule that specifies that field.
    let (out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "unblock-app",
        "app_id=org.example.Vault",
    ]));
    assert!(out.contains("Removed 1 block rule"), "{out}");

    // Bare name unblock matches a multi-field rule where any identity field matches.
    let (out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "unblock-app", "Mail"]));
    assert!(out.contains("Removed 1 block rule"), "{out}");

    let (list_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "list", "--json"]));
    let list: Value = serde_json::from_str(&list_out).unwrap();
    let rules = list["app_rules"].as_array().unwrap();
    assert_eq!(rules.len(), 1, "{rules:?}");
    assert_eq!(rules[0]["id"], "keep-other");
}

#[test]
fn reenabling_disabled_deny_rule_clears_its_mask_label_while_preserving_unrelated_labels() {
    let temp = TempDirGuard::new("opendyv-privacy-reenable");
    let config_dir = temp.path().join("cfg");
    let prefs_path = config_dir.join("preferences.json");

    let initial = json!({
        "schema": 2,
        "active_profile": "Default",
        "profiles": {
            "Default": {
                "app_rules": [
                    {
                        "id": "disabled-vault",
                        "label": "Personal Vault",
                        "mode": "deny",
                        "enabled": false,
                        "match": { "app_id": "org.example.Vault" }
                    },
                    {
                        "id": "unrelated-keep",
                        "label": "Custom Mask",
                        "mode": "deny",
                        "enabled": true,
                        "match": { "app_id": "org.example.Keep" }
                    }
                ]
            }
        }
    });
    write_private_file(&prefs_path, &serde_json::to_string_pretty(&initial).unwrap());

    let (out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "app_id=org.example.Vault",
    ]));
    assert!(out.contains("1 enabled"), "{out}");

    let (list_out, _) = run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args(["privacy", "list", "--json"]));
    let list: Value = serde_json::from_str(&list_out).unwrap();
    let rules = list["app_rules"].as_array().unwrap();
    let vault = rules.iter().find(|r| r["id"] == "disabled-vault").unwrap();
    assert_eq!(vault["enabled"], true);
    assert_eq!(vault["label"], "", "re-enabled deny rule must clear its mask label");
    let keep = rules.iter().find(|r| r["id"] == "unrelated-keep").unwrap();
    assert_eq!(keep["label"], "Custom Mask", "unrelated rule label must stay preserved");
}

#[cfg(target_os = "linux")]
#[test]
fn list_and_status_read_live_sway_windows_classify_rules_and_sanitize_titles() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration;

    const SWAY_MAGIC: &[u8; 6] = b"i3-ipc";
    const GET_WORKSPACES: u32 = 1;
    const GET_TREE: u32 = 4;

    let temp = TempDirGuard::new("opendyv-privacy-sway");
    let config_dir = temp.path().join("cfg");
    let sock_path = temp.path().join("sway.sock");
    let wayland_name = "wayland-fake";
    let wayland_sock_path = temp.path().join(wayland_name);

    let workspaces_json = serde_json::to_vec(&json!([
        { "name": "1", "visible": true, "output": "HEADLESS-1" },
        { "name": "2", "visible": true, "output": "HEADLESS-2" }
    ]))
    .unwrap();
    let tree_json = serde_json::to_vec(&json!({
        "id": 1,
        "type": "root",
        "rect": { "x": 0, "y": 0, "width": 2560, "height": 720 },
        "nodes": [
            {
                "id": 2,
                "type": "output",
                "name": "HEADLESS-1",
                "rect": { "x": 0, "y": 0, "width": 1280, "height": 720 },
                "nodes": [{
                    "id": 3,
                    "type": "workspace",
                    "name": "1",
                    "rect": { "x": 0, "y": 0, "width": 1280, "height": 720 },
                    "nodes": [
                        {
                            "id": 101,
                            "type": "con",
                            "shell": "xdg_shell",
                            "name": "\u{001b}]0;spoof\u{0007}Online \u{001b}[31mBank\u{001b}[0m\n\u{202e}Portal",
                            "app_id": "org.example.Browser",
                            "pid": 1001,
                            "focused": true,
                            "visible": true,
                            "rect": { "x": 0, "y": 0, "width": 640, "height": 720 },
                            "deco_rect": { "x": 0, "y": 0, "width": 0, "height": 0 },
                            "nodes": [],
                            "floating_nodes": []
                        },
                        {
                            "id": 102,
                            "type": "con",
                            "shell": "xdg_shell",
                            "name": "Same Output Docs",
                            "app_id": "org.example.Browser",
                            "pid": 1001,
                            "focused": false,
                            "visible": true,
                            "rect": { "x": 640, "y": 0, "width": 640, "height": 720 },
                            "deco_rect": { "x": 0, "y": 0, "width": 0, "height": 0 },
                            "nodes": [],
                            "floating_nodes": []
                        }
                    ],
                    "floating_nodes": []
                }],
                "floating_nodes": []
            },
            {
                "id": 4,
                "type": "output",
                "name": "HEADLESS-2",
                "rect": { "x": 1280, "y": 0, "width": 1280, "height": 720 },
                "nodes": [{
                    "id": 5,
                    "type": "workspace",
                    "name": "2",
                    "rect": { "x": 1280, "y": 0, "width": 1280, "height": 720 },
                    "nodes": [
                        {
                            "id": 103,
                            "type": "con",
                            "shell": "xdg_shell",
                            "name": "Project Docs",
                            "app_id": "org.example.Browser",
                            "pid": 1001,
                            "focused": false,
                            "visible": true,
                            "rect": { "x": 1280, "y": 0, "width": 640, "height": 360 },
                            "deco_rect": { "x": 0, "y": 0, "width": 0, "height": 0 },
                            "nodes": [],
                            "floating_nodes": []
                        },
                        {
                            "id": 104,
                            "type": "con",
                            "shell": "xdg_shell",
                            "name": "Bank Notes",
                            "app_id": "org.example.Notes",
                            "pid": 1002,
                            "focused": false,
                            "visible": true,
                            "rect": { "x": 1920, "y": 360, "width": 640, "height": 360 },
                            "deco_rect": { "x": 0, "y": 0, "width": 0, "height": 0 },
                            "nodes": [],
                            "floating_nodes": []
                        }
                    ],
                    "floating_nodes": []
                }],
                "floating_nodes": []
            }
        ],
        "floating_nodes": []
    }))
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));

    // Minimal Wayland server advertising two wl_outputs ("HEADLESS-1" and "HEADLESS-2") plus
    // zxdg_output_manager_v1 from the same PID so SwayWindowTracker's SO_PEERCRED check and
    // authoritative display discovery succeed offline.
    let wl_listener = UnixListener::bind(&wayland_sock_path).unwrap();
    wl_listener.set_nonblocking(true).unwrap();
    let stop_wl = Arc::clone(&stop);
    let wl_server = thread::spawn(move || {
        let word = |bytes: &[u8], at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let wl_msg = |object: u32, opcode: u32, args: &[u8]| {
            let mut bytes = object.to_ne_bytes().to_vec();
            bytes.extend_from_slice(&(((8 + args.len()) as u32) << 16 | opcode).to_ne_bytes());
            bytes.extend_from_slice(args);
            bytes
        };
        let wl_str = |s: &str| {
            let mut out = (s.len() as u32 + 1).to_ne_bytes().to_vec();
            out.extend_from_slice(s.as_bytes());
            out.resize(out.len() + (s.len() + 1).div_ceil(4) * 4 - s.len(), 0);
            out
        };
        while !stop_wl.load(Ordering::Acquire) {
            match wl_listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    thread::spawn(move || {
                        let mut registries = Vec::new();
                        let mut xdg_managers = Vec::new();
                        let mut output_specs = std::collections::HashMap::<u32, (&'static str, i32)>::new();
                        let mut header = [0u8; 8];
                        while stream.read_exact(&mut header).is_ok() {
                            let (object, opcode) = (word(&header, 0), word(&header, 4) & 0xffff);
                            let len = (word(&header, 4) >> 16) as usize;
                            if len < 8 {
                                break;
                            }
                            let mut body = vec![0u8; len - 8];
                            if stream.read_exact(&mut body).is_err() {
                                break;
                            }
                            let replies = match (object, opcode) {
                                (1, 1) => {
                                    // wl_display::get_registry
                                    let reg = word(&body, 0);
                                    registries.push(reg);
                                    let mut g1 = 1u32.to_ne_bytes().to_vec();
                                    g1.extend_from_slice(&wl_str("wl_output"));
                                    g1.extend_from_slice(&4u32.to_ne_bytes());
                                    let mut g2 = 2u32.to_ne_bytes().to_vec();
                                    g2.extend_from_slice(&wl_str("wl_output"));
                                    g2.extend_from_slice(&4u32.to_ne_bytes());
                                    let mut g3 = 3u32.to_ne_bytes().to_vec();
                                    g3.extend_from_slice(&wl_str("zxdg_output_manager_v1"));
                                    g3.extend_from_slice(&3u32.to_ne_bytes());
                                    [wl_msg(reg, 0, &g1), wl_msg(reg, 0, &g2), wl_msg(reg, 0, &g3)].concat()
                                }
                                (1, 0) => {
                                    // wl_display::sync
                                    let cb = word(&body, 0);
                                    [wl_msg(cb, 0, &0u32.to_ne_bytes()), wl_msg(1, 1, &cb.to_ne_bytes())].concat()
                                }
                                (reg, 0) if registries.contains(&reg) => {
                                    // wl_registry::bind(name, interface, version, new_id)
                                    let global = word(&body, 0);
                                    let name_len = word(&body, 4) as usize;
                                    let padded = name_len.div_ceil(4) * 4;
                                    let new_id = word(&body, 8 + padded + 4);
                                    if global == 3 {
                                        xdg_managers.push(new_id);
                                        Vec::new()
                                    } else {
                                        let (name, x) =
                                            if global == 1 { ("HEADLESS-1", 0i32) } else { ("HEADLESS-2", 1280i32) };
                                        output_specs.insert(new_id, (name, x));
                                        let mut geom = Vec::new();
                                        for v in [x, 0, 0, 0, 0] {
                                            geom.extend_from_slice(&v.to_ne_bytes());
                                        }
                                        geom.extend_from_slice(&wl_str("Fake"));
                                        geom.extend_from_slice(&wl_str("Headless"));
                                        geom.extend_from_slice(&0i32.to_ne_bytes());
                                        let mut mode = Vec::new();
                                        mode.extend_from_slice(&1u32.to_ne_bytes()); // Current
                                        mode.extend_from_slice(&1280i32.to_ne_bytes());
                                        mode.extend_from_slice(&720i32.to_ne_bytes());
                                        mode.extend_from_slice(&60000i32.to_ne_bytes());
                                        [
                                            wl_msg(new_id, 0, &geom),
                                            wl_msg(new_id, 1, &mode),
                                            wl_msg(new_id, 3, &1i32.to_ne_bytes()),
                                            wl_msg(new_id, 4, &wl_str(name)),
                                            wl_msg(new_id, 2, &[]),
                                        ]
                                        .concat()
                                    }
                                }
                                (mgr, 1) if xdg_managers.contains(&mgr) => {
                                    // zxdg_output_manager_v1::get_xdg_output(id, output)
                                    let xdg_out = word(&body, 0);
                                    let output_id = word(&body, 4);
                                    let (name, x) = output_specs.get(&output_id).copied().unwrap_or(("HEADLESS-1", 0));
                                    let pos = [x.to_ne_bytes(), 0i32.to_ne_bytes()].concat();
                                    let size = [1280i32.to_ne_bytes(), 720i32.to_ne_bytes()].concat();
                                    [
                                        wl_msg(xdg_out, 0, &pos),
                                        wl_msg(xdg_out, 1, &size),
                                        wl_msg(xdg_out, 3, &wl_str(name)),
                                        wl_msg(xdg_out, 2, &[]),
                                    ]
                                    .concat()
                                }
                                _ => Vec::new(),
                            };
                            if !replies.is_empty() && stream.write_all(&replies).is_err() {
                                break;
                            }
                        }
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    });

    let listener = UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop_srv = Arc::clone(&stop);
    let server = thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut header = [0u8; 14];
                    while stream.read_exact(&mut header).is_ok() {
                        assert_eq!(&header[..6], SWAY_MAGIC);
                        let len = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
                        let kind = u32::from_ne_bytes(header[10..14].try_into().unwrap());
                        let mut req_body = vec![0u8; len];
                        if len > 0 && stream.read_exact(&mut req_body).is_err() {
                            break;
                        }
                        let payload = match kind {
                            GET_WORKSPACES => &workspaces_json,
                            GET_TREE => &tree_json,
                            other => panic!("unexpected sway IPC message {other}"),
                        };
                        let mut reply = Vec::with_capacity(14 + payload.len());
                        reply.extend_from_slice(SWAY_MAGIC);
                        reply.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
                        reply.extend_from_slice(&kind.to_ne_bytes());
                        reply.extend_from_slice(payload);
                        if stream.write_all(&reply).is_err() {
                            break;
                        }
                    }
                }
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    });

    // Save a title-scoped block rule on Default and a title-scoped allow rule on Single-App.
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "block-app",
        "app_id=org.example.Browser",
        "--title",
        "*Bank*",
    ]));
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "allow-app",
        "org.example.Browser",
        "--title",
        "*Docs*",
        "--profile",
        "Single-App",
    ]));

    let sway_cmd = |args: &[&str]| {
        let mut cmd = isolated_privacy_cmd(temp.path(), &config_dir);
        cmd.env("XDG_SESSION_TYPE", "wayland")
            .env("WAYLAND_DISPLAY", "wayland-fake")
            .env("SWAYSOCK", &sock_path)
            .args(args);
        cmd
    };

    // 1. status --json reports full Sway tracking with limits, and portal_window false without a session portal.
    let (status_out, _) = run_ok(&mut sway_cmd(&["privacy", "status", "--json"]));
    let status: Value = serde_json::from_str(&status_out).unwrap();
    assert_eq!(status["window_tracking"]["capability"], "full");
    assert_eq!(status["window_tracking"]["source"], "sway");
    assert!(!status["window_tracking"]["limits"].as_array().unwrap().is_empty());
    assert_eq!(status["app_lens"], json!({"desktop": true, "portal_window": false}));

    // 2. list --json on Default:
    // - 101 (Browser+Bank on HEADLESS-1) is denied, and Sway's output-wide UnownedPopup cover
    //   masks sibling 102 on HEADLESS-1.
    // - 103 (Browser+Docs) and 104 (Notes+Bank) on HEADLESS-2 stay visible because the conjunctive
    //   app+title rule does not broaden and HEADLESS-2 has no protected window.
    let (list_out, _) = run_ok(&mut sway_cmd(&["privacy", "list", "--json"]));
    assert!(!list_out.contains('\u{001b}'), "JSON must not contain raw ESC: {list_out}");
    assert!(!list_out.contains('\u{202e}'), "JSON must not contain BiDi override: {list_out}");
    let list: Value = serde_json::from_str(&list_out).unwrap();
    assert_eq!(list["evaluation_scope"], "saved_profile");
    let windows = list["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 4, "{windows:?}");
    let by_id = |id: u64| windows.iter().find(|w| w["id"] == id).expect("window present");
    assert_eq!(by_id(101)["status"], "denied");
    assert_eq!(by_id(101)["title"], "Online Bank Portal");
    assert_eq!(by_id(102)["status"], "masked");
    assert_eq!(by_id(103)["status"], "visible");
    assert_eq!(by_id(104)["status"], "visible");

    // 3. Human list output also sanitizes the hostile title.
    let (list_human, _) = run_ok(&mut sway_cmd(&["privacy", "list"]));
    assert!(!list_human.contains('\u{001b}'), "human list must strip ESC: {list_human:?}");
    assert!(!list_human.contains('\u{202e}'), "human list must strip BiDi: {list_human:?}");
    assert!(list_human.contains("Online Bank Portal"), "{list_human}");
    assert!(list_human.contains("Tracking: full (sway)"), "{list_human}");

    // 4. list --json on Single-App: 101 and 104 are not_allowlisted, which triggers Sway's
    // output-wide mask on 102 and 103 until Notes is also allowed on HEADLESS-2.
    let (single_out, _) = run_ok(&mut sway_cmd(&["privacy", "list", "--profile", "Single-App", "--json"]));
    let single: Value = serde_json::from_str(&single_out).unwrap();
    let single_windows = single["windows"].as_array().unwrap();
    let single_by_id = |id: u64| single_windows.iter().find(|w| w["id"] == id).expect("window present");
    assert_eq!(single_by_id(101)["status"], "not_allowlisted");
    assert_eq!(single_by_id(102)["status"], "masked");
    assert_eq!(single_by_id(103)["status"], "masked");
    assert_eq!(single_by_id(104)["status"], "not_allowlisted");

    // Allowing Notes on Single-App clears HEADLESS-2, proving 103 matched Browser+*Docs* while 101 did not.
    run_ok(isolated_privacy_cmd(temp.path(), &config_dir).args([
        "privacy",
        "allow-app",
        "org.example.Notes",
        "--profile",
        "Single-App",
    ]));
    let (single_out2, _) = run_ok(&mut sway_cmd(&["privacy", "list", "--profile", "Single-App", "--json"]));
    let single2: Value = serde_json::from_str(&single_out2).unwrap();
    let single_windows2 = single2["windows"].as_array().unwrap();
    let single2_by_id = |id: u64| single_windows2.iter().find(|w| w["id"] == id).expect("window present");
    assert_eq!(single2_by_id(101)["status"], "not_allowlisted");
    assert_eq!(single2_by_id(102)["status"], "masked");
    assert_eq!(single2_by_id(103)["status"], "visible");
    assert_eq!(single2_by_id(104)["status"], "visible");

    // 5. A saved exclude region covering the bottom-right quadrant of HEADLESS-2 marks Notes+Bank (104)
    // masked while Browser+Docs (103) in the top-left quadrant remains visible.
    let prefs_path = config_dir.join("preferences.json");
    let mut doc: Value = serde_json::from_str(&fs::read_to_string(&prefs_path).unwrap()).unwrap();
    doc["profiles"]["Default"]["regions"] = json!([
        {
            "id": "z-bottom-right",
            "label": "",
            "kind": "exclude",
            "display": "HEADLESS-2",
            "rect": [0.5, 0.5, 0.5, 0.5],
            "enabled": true
        }
    ]);
    write_private_file(&prefs_path, &serde_json::to_string_pretty(&doc).unwrap());
    let (region_out, _) = run_ok(&mut sway_cmd(&["privacy", "list", "--json"]));
    let region_list: Value = serde_json::from_str(&region_out).unwrap();
    let region_windows = region_list["windows"].as_array().unwrap();
    let region_by_id = |id: u64| region_windows.iter().find(|w| w["id"] == id).expect("window present");
    assert_eq!(region_by_id(101)["status"], "denied");
    assert_eq!(region_by_id(102)["status"], "masked");
    assert_eq!(region_by_id(103)["status"], "visible");
    assert_eq!(region_by_id(104)["status"], "masked");

    stop.store(true, Ordering::Release);
    server.join().unwrap();
    wl_server.join().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn privacy_pick_unsupported_wayland_returns_actionable_fallback_without_hanging_or_editing() {
    let temp = TempDirGuard::new("opendyv-privacy-pick-unsup");
    let config_dir = temp.path().join("config");
    let data_dir = temp.path().join("xdg-data");
    let apps_dir = data_dir.join("applications");
    fs::create_dir_all(&apps_dir).unwrap();
    fs::write(
        apps_dir.join("org.example.Vault.desktop"),
        "[Desktop Entry]\nType=Application\nName=Example Vault\nExec=/usr/bin/example-vault %u\nStartupWMClass=ExampleVault\n",
    )
    .unwrap();

    // Simulate an unsupported Wayland compositor (WAYLAND_DISPLAY set, SWAYSOCK unset).
    let mut cmd = isolated_privacy_cmd(temp.path(), &config_dir);
    cmd.env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "wayland-nonexistent")
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_DATA_DIRS", &data_dir)
        .args(["privacy", "pick", "--block", "--json"]);

    let output = cmd.output().expect("run opendyv privacy pick");
    assert!(!output.status.success(), "unsupported compositor pick must exit nonzero");
    assert!(
        !config_dir.join("preferences.json").exists(),
        "unsupported pick --block must not create or modify preferences.json"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: Value = serde_json::from_str(&stdout).expect("pick --json emits valid JSON");
    assert_eq!(report["outcome"], "unsupported");
    assert_eq!(report["saved"], false);
    assert_eq!(report["fallback"]["portal_window_lens"]["command"], "opendyv run --app-lens portal");
    let apps = report["fallback"]["apps"].as_array().expect("fallback apps array");
    let vault =
        apps.iter().find(|entry| entry["app_id"] == "org.example.Vault").expect("synthetic .desktop entry discovered");
    assert_eq!(vault["name"], "Example Vault");
    assert_eq!(vault["wm_class"], "ExampleVault");
    assert_eq!(vault["executable"], "example-vault");
    assert_eq!(vault["rule_spec"], "app_id=org.example.Vault");

    // Human mode also exits promptly with portal App Lens and app list guidance, and no edits for --allow.
    let mut human_cmd = isolated_privacy_cmd(temp.path(), &config_dir);
    human_cmd
        .env("XDG_SESSION_TYPE", "wayland")
        .env("WAYLAND_DISPLAY", "wayland-nonexistent")
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_DATA_DIRS", &data_dir)
        .args(["privacy", "pick", "--allow"]);
    let human = human_cmd.output().expect("run opendyv privacy pick human");
    assert!(!human.status.success());
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(stderr.contains("opendyv run --app-lens portal"), "{stderr}");
    assert!(stderr.contains("Example Vault"), "{stderr}");
    assert!(stderr.contains("opendyv privacy allow-app app_id=org.example.Vault"), "{stderr}");
    assert!(!config_dir.join("preferences.json").exists());
}

#[cfg(not(target_os = "linux"))]
#[test]
fn privacy_pick_non_linux_returns_unsupported_without_hanging_or_editing() {
    let temp = TempDirGuard::new("opendyv-privacy-pick-unsup-non-linux");
    let config_dir = temp.path().join("config");

    let output = isolated_privacy_cmd(temp.path(), &config_dir)
        .args(["privacy", "pick", "--block", "--json"])
        .output()
        .expect("run opendyv privacy pick");
    assert!(!output.status.success(), "unsupported platform pick must exit nonzero");
    assert!(!config_dir.join("preferences.json").exists());

    let report: Value = serde_json::from_slice(&output.stdout).expect("pick --json emits valid JSON");
    assert_eq!(report["outcome"], "unsupported");
    assert_eq!(report["saved"], false);
}

#[test]
fn privacy_pick_validates_flags_and_preferences_before_arming() {
    let temp = TempDirGuard::new("opendyv-privacy-pick-validate");
    let config_dir = temp.path().join("config");

    // --block and --allow conflict.
    let conflict = isolated_privacy_cmd(temp.path(), &config_dir)
        .args(["privacy", "pick", "--block", "--allow"])
        .output()
        .expect("run conflict");
    assert!(!conflict.status.success());

    // --title requires --block or --allow.
    let title_only = isolated_privacy_cmd(temp.path(), &config_dir)
        .args(["privacy", "pick", "--title", "*Secret*"])
        .output()
        .expect("run title only");
    assert!(!title_only.status.success());

    // Unknown profile fails closed before arming.
    let unknown = isolated_privacy_cmd(temp.path(), &config_dir)
        .args(["privacy", "pick", "--block", "--profile", "DoesNotExist"])
        .output()
        .expect("run unknown profile");
    assert!(!unknown.status.success());
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(stderr.contains("unknown privacy profile"), "{stderr}");
    assert!(!config_dir.join("preferences.json").exists());

    // Corrupt preferences.json fails closed before arming and leaves file untouched.
    fs::create_dir_all(&config_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let prefs_path = config_dir.join("preferences.json");
    let corrupt = "{ not valid json";
    write_private_file(&prefs_path, corrupt);
    for args in [&["privacy", "pick"][..], &["privacy", "pick", "--block"][..]] {
        let failed = isolated_privacy_cmd(temp.path(), &config_dir).args(args).output().expect("run corrupt prefs");
        assert!(!failed.status.success(), "corrupt preferences must fail closed for {args:?}");
        assert_eq!(fs::read_to_string(&prefs_path).unwrap(), corrupt);
    }
}
