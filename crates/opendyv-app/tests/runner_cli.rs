use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_protocol::{ClientEvent, CommandBody, CommandKind, CommandUpdate, CommandUpdateOp, parse_dsl_line};
use tokio::io::AsyncWriteExt;
#[cfg(target_os = "linux")]
use tokio::io::{AsyncBufReadExt, BufReader};

#[cfg(target_os = "linux")]
mod support;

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
fn unknown_privacy_profile_stops_startup_before_auth_or_display_setup() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["run", "gui", "mcp", "exec"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_opendyv"));
        cmd.env("OPENDYV_CONFIG_DIR", dir.path()).args([command, "--dry-run", "--privacy-profile", "Missing"]);
        if command == "exec" {
            cmd.arg("click 1,1");
        }
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("--privacy-profile: unknown privacy profile"),
            "{command}: {stderr}"
        );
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
                "--no-audio",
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
        assert!(!stderr.contains("inbound_audio "));
        assert!(!stderr.contains("Outbound audio "), "{stderr}");
        assert!(stderr.contains("startup_timing"), "expected startup_timing log in stderr: {stderr}");
        assert!(stderr.contains("command_timing"), "expected command_timing log in stderr: {stderr}");

        let seen = peer
            .wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::ComputerCommandResults { .. })))
            .await
            .unwrap();
        let results = seen
            .received
            .iter()
            .find_map(|e| match e {
                ClientEvent::ComputerCommandResults { results, .. } => Some(results),
                _ => None,
            })
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[1].command_id, "c2");
        assert!(results[1].ok);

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
                "--no-audio",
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
                "--no-audio",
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
                "--no-audio",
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
                "--no-audio",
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

fn empty_runtime_dir() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    builder.prefix("opendyv-audio-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().expect("create an isolated audio runtime directory")
}

fn headless_audio_command(server: &MockServer, runtime: &tempfile::TempDir) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_opendyv"));
    cmd.args([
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
    .env("XDG_RUNTIME_DIR", runtime.path())
    .env("ALSA_CONFIG_PATH", runtime.path().join("nonexistent-alsa.conf"))
    .env_remove("DISPLAY")
    .env_remove("WAYLAND_DISPLAY")
    .env_remove("WAYLAND_SOCKET")
    .env_remove("XDG_SESSION_TYPE")
    .env_remove("PIPEWIRE_REMOTE")
    .env_remove("PIPEWIRE_RUNTIME_DIR")
    .env_remove("PULSE_SERVER")
    .env_remove("PULSE_RUNTIME_PATH")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    cmd
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cli_run_reports_the_screen_overlay_once_and_ink_never_claims_the_screen() {
    const GNOME: &[&str] = &["wl_compositor", "wl_shm", "wl_output", "xdg_wm_base"];
    let no_layer_shell = "the compositor has no wlr-layer-shell (GNOME has none) to draw above other windows";
    let ink = |points: serde_json::Value| {
        serde_json::from_value::<CommandBody>(serde_json::json!({"type":"computer.ink","tool":"pen","points":points}))
            .unwrap()
    };

    for opted_out in [false, true] {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let runtime = empty_runtime_dir();
        let compositor = support::FakeCompositor::start(&runtime.path().join("wayland-fake"), GNOME);
        let mut command = headless_audio_command(&server, &runtime);
        command.arg("--no-audio").env("XDG_SESSION_TYPE", "wayland").env("WAYLAND_DISPLAY", "wayland-fake");
        if opted_out {
            command.arg("--no-desktop-overlay");
        }
        let child = command.stdin(Stdio::null()).spawn().unwrap();
        peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_))))
            .await
            .unwrap();
        peer.act(vec![PeerAction::commands(
            1,
            vec![
                ready("ink-1", ink(serde_json::json!([[10, 20], [30, 40]]))),
                ready("ink-2", ink(serde_json::json!([[50, 60], [70, 80]]))),
                ready("ink-3", ink(serde_json::json!([[90, 100], [110, 120]]))),
                ready("stop", CommandBody::empty(CommandKind::Stop)),
            ],
        )])
        .await
        .unwrap();

        let output = tokio::time::timeout(WAIT, child.wait_with_output())
            .await
            .expect("opendyv run did not exit on Stop")
            .unwrap();
        assert!(output.status.success(), "opendyv run exited with {:?}", output.status);
        let (stdout, stderr) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let why = if opted_out { "--no-desktop-overlay" } else { no_layer_shell };
        let line = format!("Annotations stay off your screen ({why}); no video or preview shows them");
        assert_eq!(stderr.matches(&line).count(), 1, "{stderr}");
        assert_eq!(stderr.matches("Annotations stay off your screen").count(), 1, "{stderr}");
        assert!(!stderr.contains("Opened a window over the shared display"), "{stderr}");
        assert_eq!(stdout.matches("ink -> ok=true (annotations changed)").count(), 3, "{stdout}");
        assert!(!stdout.contains("overlay updated") && !stderr.contains("overlay updated"), "{stdout}{stderr}");
        let opened = compositor.binds().iter().any(|interface| interface == "wl_compositor");
        assert_eq!(opened, !opted_out, "{:?}", compositor.binds());

        peer.shutdown().await;
        server.shutdown().await;
    }
}

#[tokio::test]
async fn cli_run_no_audio_negotiates_headless_without_audio_track() {
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let runtime = empty_runtime_dir();
    let child = headless_audio_command(&server, &runtime)
        .args(["--no-audio", "--audio-summary", "--outbound-audio-summary"])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_)))).await.unwrap();

    let seen = peer.observation();
    assert_eq!(seen.offered_audio, vec![false], "expected SDP offer without audio track");
    assert!(seen.audio.is_empty(), "expected no inbound audio track: {:?}", seen.audio);

    peer.act(vec![PeerAction::commands(1, vec![ready("stop-no-audio", CommandBody::empty(CommandKind::Stop))])])
        .await
        .unwrap();

    let output = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("opendyv run --no-audio did not exit on Stop")
        .unwrap();
    assert!(output.status.success(), "opendyv run --no-audio exited with {:?}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("inbound_audio ").count(), 1);
    assert!(stderr.contains("inbound_audio outcome=disabled sink=off recv=false"));
    assert!(
        stderr.contains("Outbound audio final capture=disabled negotiated_send=false peak=none rms=none"),
        "{stderr}"
    );
    assert!(stderr.contains("Audio disabled (--no-audio)"), "expected --no-audio log in stderr: {stderr}");
    assert!(!stderr.contains("Started microphone audio capture"), "must not open capture under --no-audio: {stderr}");
    assert!(!stderr.contains("Started audio playback output"), "must not open playback under --no-audio: {stderr}");

    peer.shutdown().await;
    assert!(peer.observation().video.is_empty(), "the audio test must not send screen frames");
    server.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cli_run_degrades_gracefully_without_audio_devices_and_handles_audio_clear() {
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let runtime = empty_runtime_dir();
    let mut child = headless_audio_command(&server, &runtime)
        .args(["--audio-summary", "--outbound-audio-summary"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stderr_pipe = child.stderr.take().unwrap();
    let (degraded_tx, degraded_rx) = tokio::sync::oneshot::channel::<()>();
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr_pipe).lines();
        let mut all = String::new();
        let mut degraded_tx = Some(degraded_tx);
        let mut saw_mic = false;
        let mut saw_speaker = false;
        while let Ok(Some(line)) = reader.next_line().await {
            if line.contains("continuing without microphone input") {
                saw_mic = true;
            }
            if line.contains("continuing without speaker playback") {
                saw_speaker = true;
            }
            all.push_str(&line);
            all.push('\n');
            if saw_mic
                && saw_speaker
                && let Some(tx) = degraded_tx.take()
            {
                let _ = tx.send(());
            }
        }
        all
    });
    // Wait until startup telemetry arrives (proving the session loop started immediately).
    peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_)))).await.unwrap();

    let seen = peer.observation();
    assert_eq!(seen.offered_audio, vec![true], "expected SDP offer with audio track when --no-audio is omitted");

    stdin.write_all(b"/audio-clear\n").await.unwrap();
    stdin.flush().await.unwrap();
    peer.wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::AudioClear {}))).await.unwrap();

    // Wait until both non-blocking audio openers finish and log graceful headless degradation
    // before quitting the session.
    let _ = tokio::time::timeout(WAIT, degraded_rx).await;

    stdin.write_all(b"/quit\n").await.unwrap();
    stdin.flush().await.unwrap();
    drop(stdin);

    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("opendyv run did not exit on /quit after headless audio degradation")
        .unwrap();
    let stderr = tokio::time::timeout(WAIT, stderr_task).await.unwrap().unwrap();
    assert!(
        stderr.contains("Outbound audio final capture=unavailable negotiated_send=true peak=none rms=none"),
        "{stderr}"
    );
    assert!(status.success(), "opendyv run exited with {status:?}, stderr:\n{stderr}");
    let summaries: Vec<_> = stderr.lines().filter(|line| line.starts_with("inbound_audio ")).collect();
    assert_eq!(summaries.len(), 1, "{stderr}");
    let line = summaries[0];
    assert!(
        line.contains("outcome=absent") && line.contains("recv=true tracks=0 rtp=0") && line.contains(" clears=1 "),
        "{line}"
    );
    assert!(line.contains("sink=unavailable") || line.contains("sink=failed"), "{line}");
    assert!(
        stderr.contains("continuing without microphone input"),
        "expected graceful microphone degradation log in stderr: {stderr}"
    );
    assert!(
        stderr.contains("continuing without speaker playback"),
        "expected graceful playback degradation log in stderr: {stderr}"
    );

    peer.shutdown().await;
    assert!(peer.observation().video.is_empty(), "the audio test must not send screen frames");
    server.shutdown().await;
}

#[tokio::test]
async fn cli_procedure_record_review_validate_and_use_one_file_offline() {
    use serde_json::{Value, json};
    use std::fs;

    let bin = env!("CARGO_BIN_EXE_opendyv");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let child = tokio::process::Command::new(bin)
        .current_dir(path)
        .args([
            "run",
            "--no-video",
            "--no-audio",
            "--no-ice-servers",
            "--dry-run",
            "--record-procedure",
            "--save-as-procedure",
            "draft.json",
            "--signaling-url",
            &server.signaling_url(),
            "inspect",
        ])
        .env("OPENDYV_ACCESS_TOKEN", "synthetic-cli-token")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    peer.wait_for_received(1, WAIT).await.unwrap();
    peer.act(vec![PeerAction::commands(
        1,
        vec![
            ready("entry", parse_dsl_line("type private-example").unwrap()),
            ready("stop", CommandBody::empty(CommandKind::Stop)),
        ],
    )])
    .await
    .unwrap();
    let output = tokio::time::timeout(WAIT, child.wait_with_output()).await.unwrap().unwrap();
    assert!(output.status.success(), "{output:?}");
    peer.shutdown().await;
    server.shutdown().await;

    let draft = fs::read_to_string(path.join("draft.json")).unwrap();
    assert!(!draft.contains("private-example") && !draft.contains("synthetic-cli-token"));
    let call = |args: &[&str]| {
        Command::new(bin).current_dir(path).arg("procedure").args(args).stdin(Stdio::null()).output().unwrap()
    };
    let review = call(&["review", "draft.json"]);
    assert!(!review.status.success());
    let mut edited: Value = serde_json::from_slice(&review.stdout).unwrap();
    let step = &mut edited["steps"][0];
    step["target"] = json!({"role":"textbox","name":"Filename"});
    step["explanation"] = json!("Choose the output name");
    step["expected"] = json!({"kind":"file_exists","input":"value_1"});
    edited["checks"] = json!([step["expected"]]);
    fs::write(path.join("edited.json"), edited.to_string()).unwrap();
    assert!(call(&["review", "edited.json"]).status.success());
    fs::write(path.join("example.json"), r#"{"value_1":"private-example"}"#).unwrap();
    fs::write(path.join("fresh.json"), r#"{"value_1":"private-result.csv"}"#).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let validate = tokio::process::Command::new(bin)
        .current_dir(path)
        .args([
            "procedure",
            "validate",
            "edited.json",
            "--reviewed",
            "--example",
            "example.json",
            "--bindings",
            "fresh.json",
            "--ui-port",
            &port,
            "--ui-scope",
            "orders/main/table",
            "--save-as",
            "verified.json",
        ])
        .kill_on_drop(true)
        .output();
    let observe = async {
        let state = json!({
            "scope":"orders/main/table","coordinate_space":"physical",
            "display":{"id":1,"name":"main","x":0,"y":0,"width":800,"height":600,"scale_factor":1,"is_primary":true},
            "controls":[{"role":"textbox","name":"Filename","x":100,"y":50,"width":200,"height":30}]
        })
        .to_string();
        for i in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            if i == 1 {
                fs::write(path.join("private-result.csv"), "output").unwrap();
            }
            stream.write_all(state.as_bytes()).await.unwrap();
        }
    };
    let (result, _) = tokio::time::timeout(WAIT, async { tokio::join!(validate, observe) }).await.unwrap();
    let result = result.unwrap();
    assert!(result.status.success(), "{result:?}");
    let guidance = String::from_utf8(result.stdout).unwrap();
    assert!(
        guidance.contains("Target (#) on primary display") && guidance.contains("|      ############"),
        "{guidance}"
    );
    let saved = fs::read_to_string(path.join("verified.json")).unwrap();
    assert!(saved.contains("\"verified\"") && !saved.contains("private-"));
    for (mode, flag, success) in
        [("run", "--dry-run", true), ("run", "--ui-port=1", false), ("verify", "--ui-port=1", true)]
    {
        let out = call(&[mode, "verified.json", "--bindings", "fresh.json", "--ui-scope", "orders/main/table", flag]);
        assert_eq!(out.status.success(), success, "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("private-result"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-result"));
        if mode == "verify" {
            assert!(String::from_utf8_lossy(&out.stdout).contains("passed"));
        }
    }
}
