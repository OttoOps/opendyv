use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_opendyv");

#[test]
fn only_run_with_ghost_accepts_cow_home() {
    for command in ["run", "gui", "mcp", "fork"] {
        let help = Command::new(BIN).args([command, "--help"]).output().unwrap();
        assert!(help.status.success());
        assert_eq!(String::from_utf8_lossy(&help.stdout).contains("--ghost-cow-home"), command == "run");

        let mut invalid = Command::new(BIN);
        invalid.arg(command).arg("--ghost-cow-home");
        if command != "run" {
            invalid.arg("--ghost");
        }
        let output = invalid.output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{command}: {error}");
        if command == "run" {
            assert!(error.lines().any(|line| line.trim() == "--ghost"), "{error}");
        } else {
            assert!(error.contains("--ghost-cow-home"), "{error}");
        }
    }
}

#[cfg(target_os = "linux")]
#[path = "support/pty.rs"]
mod pty;

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Sway, dbus-daemon and bwrap with user namespaces and OverlayFS"]
async fn review_ghost_home_on_a_real_terminal() {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Duration;

    use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
    use opendyv_protocol::{CommandBody, CommandKind, CommandUpdate, CommandUpdateOp};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(20);
    for case in ["keep", "discard", "wrong", "eof", "interrupt", "quit", "pipe", "failure"] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join("modified"), "original").unwrap();
        fs::write(home.join("deleted"), "original").unwrap();
        let app = dir.path().join("opendyv-lab");
        fs::write(
            &app,
            r#"#!/bin/sh
set -eu
cd "$HOME"
printf changed > modified
rm deleted
mkdir notes
printf new > notes/added
"#,
        )
        .unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
        let unchanged = || {
            assert_eq!(fs::read_to_string(home.join("modified")).unwrap(), "original");
            assert!(home.join("deleted").exists());
            assert!(!home.join("notes").exists());
        };
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let (master, slave) = pty::open();
        let mut cmd = tokio::process::Command::new(BIN);
        cmd.args([
            "run",
            "--ghost",
            "--ghost-cow-home",
            "--launch",
            app.to_str().unwrap(),
            "--dry-run",
            "--no-video",
            "--no-audio",
            "--no-ice-servers",
            "--signaling-url",
            &server.signaling_url(),
            "inspect",
        ])
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("OPENDYV_CONFIG_DIR", dir.path().join("config"))
        .env("OPENDYV_ACCESS_TOKEN", "synthetic-cli-token")
        .env("OPENDYV_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .kill_on_drop(true);
        if case == "pipe" {
            cmd.stdin(Stdio::null()).stdout(Stdio::piped());
        } else {
            cmd.stdin(slave.try_clone().unwrap()).stdout(slave);
        }
        let mut terminal = BufReader::new(tokio::fs::File::from_std(master));
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        tokio::select! {
            status = child.wait() => panic!("{case} exited before review: {status:?}"),
            result = peer.wait_for_received(1, WAIT) => {result.unwrap();}
        }
        unchanged();
        if case == "quit" {
            terminal.write_all(b"/quit\n").await.unwrap();
        } else if case == "failure" {
            peer.act(vec![PeerAction::error("fatal", "synthetic failure")]).await.unwrap();
        } else {
            let stop = CommandUpdate {
                op: CommandUpdateOp::Ready,
                id: "stop".into(),
                command: Some(CommandBody::empty(CommandKind::Stop)),
                input_video_capture_ntp_ms: None,
                preview: None,
                append: None,
                field: None,
                command_type: None,
            };
            peer.act(vec![PeerAction::commands(1, vec![stop])]).await.unwrap();
            if case != "pipe" {
                let mut output = Vec::new();
                timeout(WAIT, async {
                    while !output.ends_with(b"Enter to discard: ") {
                        output.push(terminal.read_u8().await.unwrap());
                    }
                })
                .await
                .unwrap();
                let text = String::from_utf8(output).unwrap();
                for line in [
                    r#"Added "notes" (directory)"#,
                    r#"Added "notes/added""#,
                    r#"Modified "modified""#,
                    r#"Deleted "deleted""#,
                ] {
                    assert!(text.contains(line), "{text}");
                }
                unchanged();
                let code = text.rsplit_once("Enter y ").unwrap().1.split_whitespace().next().unwrap();
                match case {
                    "keep" => terminal.write_all(format!("y {code}\n").as_bytes()).await.unwrap(),
                    "wrong" => terminal.write_all(b"y wrong\n").await.unwrap(),
                    "eof" => terminal.write_all(b"\x04").await.unwrap(),
                    "interrupt" => {
                        let pid = child.id().unwrap() as libc::pid_t;
                        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
                    }
                    _ => terminal.write_all(b"\n").await.unwrap(),
                }
            }
        }
        let result = timeout(WAIT, child.wait_with_output()).await.unwrap().unwrap();
        assert_eq!(result.status.success(), case != "failure", "{case}: {result:?}");
        let runtime = dir.path().join(format!("opendyv-{}", home.metadata().unwrap().uid()));
        assert!(fs::read_dir(runtime).unwrap().next().is_none(), "ghost survived {case}");
        if case == "pipe" {
            let text = String::from_utf8(result.stdout).unwrap();
            assert!(
                text.contains("Discarded") && !text.contains("notes/added") && !text.contains("Enter y "),
                "{text}"
            );
        }
        if case == "keep" {
            assert_eq!(fs::read_to_string(home.join("modified")).unwrap(), "changed");
            assert_eq!(fs::read_to_string(home.join("notes/added")).unwrap(), "new");
            assert!(!home.join("deleted").exists());
        } else {
            unchanged();
        }
        peer.shutdown().await;
        server.shutdown().await;
    }
}
