use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_protocol::{ClientEvent, CommandBody, CommandKind, CommandUpdate, CommandUpdateOp, parse_dsl_line};
use tokio::io::AsyncWriteExt;

const WAIT: Duration = Duration::from_secs(10);

fn ready(id: &str, cmd: CommandBody) -> CommandUpdate {
    CommandUpdate {
        op: CommandUpdateOp::Ready,
        id: id.into(),
        input_video_capture_ntp_ms: None,
        command: Some(cmd),
        preview: None,
        append: None,
        field: None,
        command_type: None,
    }
}

#[test]
fn cli_rejects_invalid_reasoning_and_lists_valid_variants() {
    let bin = env!("CARGO_BIN_EXE_opendyv");
    let output = Command::new(bin)
        .args(["run", "--reasoning", "invalid-effort"])
        .output()
        .expect("failed to execute opendyv run --reasoning invalid-effort");

    assert!(!output.status.success(), "invalid --reasoning must fail CLI parsing");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid value 'invalid-effort'"), "unexpected stderr: {stderr}");
    for variant in ["none", "xlow", "low", "medium", "high", "xhigh", "2xhigh", "3xhigh", "max"] {
        assert!(stderr.contains(variant), "expected possible value {variant} in stderr: {stderr}");
    }
}

#[tokio::test]
async fn cli_run_exits_cleanly_on_stop_disconnect_and_quit_against_mock_peer() {
    let bin = env!("CARGO_BIN_EXE_opendyv");

    // 1. Stop command: sends command results + telemetry report and exits 0 cleanly.
    {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();

        let child = tokio::process::Command::new(bin)
            .args([
                "run",
                "--no-video",
                "--no-ice-servers",
                "--dry-run",
                "--reasoning",
                "2xhigh",
                "--telemetry-report",
                "--signaling-url",
                &server.signaling_url(),
            ])
            .env("OPENDYV_ACCESS_TOKEN", "synthetic-cli-token")
            .env("OPENDYV_ACCOUNT_ID", "acct-synthetic")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        peer.wait_until(WAIT, |o| o.channel_opened).await.unwrap();
        // Wait for startup telemetry report so we know the runner loop is active.
        peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_))))
            .await
            .unwrap();

        peer.act(vec![PeerAction::commands(
            1,
            vec![
                ready("c1", parse_dsl_line("move 10,20").unwrap()),
                ready("c2", CommandBody::empty(CommandKind::Stop)),
                ready("c3", parse_dsl_line("click").unwrap()),
            ],
        )])
        .await
        .unwrap();

        let output = tokio::time::timeout(WAIT, child.wait_with_output())
            .await
            .expect("opendyv run did not exit on Stop")
            .unwrap();
        assert!(output.status.success(), "opendyv run exited with {:?}", output.status);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout.contains("synthetic-cli-token"), "token leaked in stdout: {stdout}");
        assert!(!stderr.contains("synthetic-cli-token"), "token leaked in stderr: {stderr}");
        assert!(stderr.contains("startup_timing"), "expected startup_timing log in stderr: {stderr}");
        assert!(stderr.contains("command_timing"), "expected command_timing log in stderr: {stderr}");

        let seen = peer
            .wait_until(WAIT, |o| {
                o.received.iter().any(|e| matches!(e, ClientEvent::ComputerCommandResults { batch_seq: Some(1), .. }))
            })
            .await
            .unwrap();
        let results = seen
            .received
            .iter()
            .find_map(|e| match e {
                ClientEvent::ComputerCommandResults { batch_seq: Some(1), results } => Some(results),
                _ => None,
            })
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[1].command_id, "c2");
        assert!(results[1].ok);
        assert!(results[1].timing.is_some());

        peer.shutdown().await;
        server.shutdown().await;
    }

    // 2. Remote peer disconnect exits cleanly with status 0.
    {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();

        let mut child = tokio::process::Command::new(bin)
            .args([
                "run",
                "--no-video",
                "--no-ice-servers",
                "--dry-run",
                "--telemetry-report",
                "--signaling-url",
                &server.signaling_url(),
            ])
            .env("OPENDYV_ACCESS_TOKEN", "synthetic-cli-token")
            .env("OPENDYV_ACCOUNT_ID", "acct-synthetic")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_))))
            .await
            .unwrap();
        peer.act(vec![PeerAction::Disconnect]).await.unwrap();

        let status = tokio::time::timeout(WAIT, child.wait())
            .await
            .expect("opendyv run did not exit on peer disconnect")
            .unwrap();
        assert!(status.success(), "opendyv run exited with {status:?}");

        peer.shutdown().await;
        server.shutdown().await;
    }

    // 3. Piped /quit on stdin exits cleanly with status 0 and closes the peer.
    {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();

        let mut child = tokio::process::Command::new(bin)
            .args([
                "run",
                "--no-video",
                "--no-ice-servers",
                "--dry-run",
                "--telemetry-report",
                "--signaling-url",
                &server.signaling_url(),
            ])
            .env("OPENDYV_ACCESS_TOKEN", "synthetic-cli-token")
            .env("OPENDYV_ACCOUNT_ID", "acct-synthetic")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let mut stdin = child.stdin.take().unwrap();
        peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_))))
            .await
            .unwrap();
        stdin.write_all(b"/quit\n").await.unwrap();
        stdin.flush().await.unwrap();
        drop(stdin);

        let status =
            tokio::time::timeout(WAIT, child.wait()).await.expect("opendyv run did not exit on /quit").unwrap();
        assert!(status.success(), "opendyv run exited with {status:?}");
        peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();

        peer.shutdown().await;
        server.shutdown().await;
    }

    // 4. Open idle stdin pipe does not block exit on Stop.
    {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();

        let mut child = tokio::process::Command::new(bin)
            .args([
                "run",
                "--no-video",
                "--no-ice-servers",
                "--dry-run",
                "--telemetry-report",
                "--signaling-url",
                &server.signaling_url(),
            ])
            .env("OPENDYV_ACCESS_TOKEN", "synthetic-cli-token")
            .env("OPENDYV_ACCOUNT_ID", "acct-synthetic")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let _keep_stdin_open = child.stdin.take().unwrap();
        peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_))))
            .await
            .unwrap();
        peer.act(vec![PeerAction::commands(1, vec![ready("stop-idle", CommandBody::empty(CommandKind::Stop))])])
            .await
            .unwrap();

        let status = tokio::time::timeout(WAIT, child.wait())
            .await
            .expect("opendyv run hung on open idle stdin during Stop")
            .unwrap();
        assert!(status.success(), "opendyv run exited with {status:?}");
        peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();

        peer.shutdown().await;
        server.shutdown().await;
    }

    // 5. Server error alone tears down and exits non-zero even while peer stays open.
    {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();

        let mut child = tokio::process::Command::new(bin)
            .args([
                "run",
                "--no-video",
                "--no-ice-servers",
                "--dry-run",
                "--telemetry-report",
                "--signaling-url",
                &server.signaling_url(),
            ])
            .env("OPENDYV_ACCESS_TOKEN", "synthetic-cli-token")
            .env("OPENDYV_ACCOUNT_ID", "acct-synthetic")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_))))
            .await
            .unwrap();
        peer.act(vec![PeerAction::error("fatal", "synthetic error")]).await.unwrap();

        let status = tokio::time::timeout(WAIT, child.wait())
            .await
            .expect("opendyv run did not tear down on server error")
            .unwrap();
        assert!(!status.success(), "opendyv run should exit non-zero on fatal server error");
        peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();

        peer.shutdown().await;
        server.shutdown().await;
    }
}
