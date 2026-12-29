use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_protocol::{
    CONFIRM_CONTINUED_OUTPUT, ClientEvent, CloseReason, CommandBody, CommandKind, CommandUpdate, CommandUpdateOp,
    MAX_EVENT_BYTES, SafetyOutcome, ServerEvent,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;

const TOKEN: &str = "synthetic-mcp-token";
const ACCOUNT: &str = "synthetic-mcp-account";
const WAIT: Duration = Duration::from_secs(15);

fn ready(id: &str, kind: CommandKind) -> CommandUpdate {
    let mut command = CommandBody::empty(kind);
    match command.kind {
        CommandKind::Hold => command.key = Some("shift".into()),
        CommandKind::Sleep => command.ms = Some(10_000),
        _ => {}
    }
    CommandUpdate {
        op: CommandUpdateOp::Ready,
        id: id.into(),
        command: Some(command),
        input_video_capture_ntp_ms: None,
        preview: None,
        append: None,
        field: None,
        command_type: None,
    }
}

struct Client {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    peer: MockPeer,
    server: MockServer,
    progress: Vec<String>,
}

impl Client {
    async fn start(explicit_off: bool) -> Self {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_opendyv"));
        cmd.args(["mcp", "--dry-run", "--no-video", "--no-ice-servers", "--signaling-url", &server.signaling_url()]);
        if explicit_off {
            cmd.arg("--no-audio");
        }
        let mut child = cmd
            .env("OPENDYV_ACCESS_TOKEN", TOKEN)
            .env("OPENDYV_ACCOUNT_ID", ACCOUNT)
            .env_remove("MYDIVE_ACCESS_TOKEN")
            .env_remove("MYDIVE_ACCOUNT_ID")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_SESSION_TYPE")
            .env("RUST_LOG", "warn")
            .env("OPENDYV_NO_UPDATE_CHECK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut client = Self { child, lines, peer, server, progress: vec![] };
        client.send(json!({"id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{"elicitation":{}},"clientInfo":{"name":"test","version":"1"}
        }})).await;
        let init = client.read().await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["capabilities"], json!({"tools":{}}));
        client.send(json!({"method":"notifications/initialized"})).await;
        client
    }

    async fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        self.child.stdin.as_mut().unwrap().write_all(format!("{message}\n").as_bytes()).await.unwrap();
    }

    async fn call(&mut self, id: u32, args: Value) {
        self.send(json!({"id":id,"method":"tools/call","params":{
            "name":"skydive_task","arguments":args,"_meta":{"progressToken":format!("progress-{ACCOUNT}-{TOKEN}")}
        }}))
        .await;
    }

    async fn read(&mut self) -> Value {
        let line = timeout(WAIT, self.lines.next_line()).await.unwrap().unwrap().expect("unexpected MCP EOF");
        assert!(!line.contains(TOKEN) && !line.contains(ACCOUNT), "{line}");
        for forbidden in [r#""image""#, "image/", "data:image", r#""frame""#, r#""frames""#] {
            assert!(!line.contains(forbidden), "{line}");
        }
        let msg: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["jsonrpc"], "2.0");
        if msg["method"] == "notifications/progress" {
            let p = &msg["params"];
            assert_eq!(p["progressToken"], "progress-<redacted>-<redacted>");
            self.progress.push(p["message"].as_str().unwrap().into());
            assert_eq!(p["progress"], self.progress.len());
        }
        msg
    }

    async fn response(&mut self, id: u32) -> Value {
        loop {
            let msg = self.read().await;
            if msg["method"] != "notifications/progress" {
                assert_eq!(msg["id"], id, "{msg}");
                return msg;
            }
        }
    }

    async fn task_result(&mut self, outcome: &str) -> Value {
        let msg = self.response(10).await;
        let result = &msg["result"];
        assert_eq!(result["content"][0]["type"], "text", "{msg}");
        let data = &result["structuredContent"];
        assert_eq!(serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap(), *data);
        assert_eq!(data["outcome"], outcome, "{msg}");
        assert_eq!(result["isError"], outcome != "finished");
        assert_eq!(self.peer.observation().offered_audio, vec![false]);
        assert!(self.progress.iter().any(|s| s == "stopping"));
        data.clone()
    }

    async fn finish(mut self) {
        drop(self.child.stdin.take());
        assert!(timeout(WAIT, self.child.wait()).await.unwrap().unwrap().success());
        assert_eq!(self.lines.next_line().await.unwrap(), None);
        self.peer.shutdown().await;
        self.server.shutdown().await;
    }
}

#[tokio::test]
async fn stdio_lists_the_tools_and_rejects_overrides_before_connecting() {
    let mut client = Client::start(true).await;
    client.send(json!({"id":2,"method":"tools/list"})).await;
    let msg = client.response(2).await;
    let tools = msg["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        match tool["name"].as_str().unwrap() {
            "skydive_task" => {
                assert_eq!(tool["inputSchema"]["required"], json!(["prompt"]));
                assert_eq!(tool["inputSchema"]["properties"]["prompt"]["maxLength"], MAX_EVENT_BYTES);
                assert_eq!(tool["inputSchema"]["properties"]["timeout_secs"]["exclusiveMinimum"], 0);
                assert_eq!(tool["inputSchema"]["properties"]["privacy"]["additionalProperties"], false);
            }
            "opendyv_doctor" => assert_eq!(tool["inputSchema"]["properties"], json!({})),
            "opendyv_privacy_status" => {
                assert_eq!(tool["inputSchema"]["properties"], json!({}));
                assert_eq!(tool["annotations"]["readOnlyHint"], true);
                assert_eq!(tool["annotations"]["destructiveHint"], false);
            }
            "opendyv_update_check" | "opendyv_update_dismiss" | "opendyv_update" => {
                assert_eq!(tool["inputSchema"]["properties"], json!({}));
                assert_eq!(tool["annotations"]["destructiveHint"] == true, tool["name"] == "opendyv_update");
            }
            other => panic!("{other}"),
        }
    }
    for key in [
        "dry_run",
        "ghost",
        "ghost_size",
        "launch",
        "live",
        "audio",
        "no_audio",
        "video",
        "backend_url",
        "signaling_url",
        "approve",
        "confirm",
        "anything",
    ] {
        client.call(3, json!({"prompt":"test",key:true})).await;
        assert_eq!(client.response(3).await["error"]["code"], -32602);
    }
    for args in [
        json!(null),
        json!({}),
        json!({"prompt":false}),
        json!({"prompt":""}),
        json!({"prompt":"  "}),
        json!({"prompt":"é".repeat(MAX_EVENT_BYTES/2+1)}),
        json!({"prompt":"\n".repeat(MAX_EVENT_BYTES/2) + "ok"}),
        json!({"prompt":"ok","timeout_secs":null}),
        json!({"prompt":"ok","timeout_secs":0}),
        json!({"prompt":"ok","timeout_secs":-1}),
        json!({"prompt":"ok","timeout_secs":"1"}),
        json!({"prompt":"ok","timeout_secs":1e100}),
    ] {
        client.call(4, args).await;
        assert_eq!(client.response(4).await["error"]["code"], -32602);
    }
    client
        .send(json!({"id":5,"method":"tools/call","params":{"name":"opendyv_doctor","arguments":{"approve":true}}}))
        .await;
    assert_eq!(client.response(5).await["error"]["code"], -32602);
    client
        .send(json!({"id":6,"method":"tools/call","params":{"name":"opendyv_privacy_status","arguments":{"curtain_active":false}}}))
        .await;
    assert_eq!(client.response(6).await["error"]["code"], -32602);
    for bad_privacy in [
        json!({"curtain":false}),
        json!({"mask_self":false}),
        json!({"allow_apps":["org.example.Editor"]}),
        json!({"privacy_profile":"Default"}),
    ] {
        client.call(7, json!({"prompt":"test","privacy":bad_privacy})).await;
        assert_eq!(client.response(7).await["error"]["code"], -32602);
    }
    client.send(json!({"id":format!("{TOKEN} {ACCOUNT}"),"method":"bogus"})).await;
    assert_eq!(client.read().await["id"], "<redacted> <redacted>");
    assert_eq!(client.peer.observation().answered, 0);
    client.finish().await;
}

#[tokio::test]
async fn default_audio_off_progress_and_dry_run_confirmation_until_task_finish() {
    let mut client = Client::start(false).await;
    client.call(10, json!({"prompt":"/quit"})).await;
    let prompt = client.peer.wait_for_received(1, WAIT).await.unwrap();
    assert!(matches!(prompt,ClientEvent::InputTextAppend {text,..} if text == "/quit"));
    client
        .peer
        .act(vec![
            PeerAction::Event(ServerEvent::ComputerLabelUpdated {
                label_id: None,
                title: Some(format!("checking {TOKEN} {ACCOUNT}")),
            }),
            PeerAction::Event(ServerEvent::ComputerSafetyFinished {
                check_id: None,
                outcome: SafetyOutcome::Allowed,
                explanation: Some(ACCOUNT.into()),
            }),
            PeerAction::commands(
                1,
                vec![
                    ready("ask", CommandKind::Confirm),
                    ready("click", CommandKind::Click),
                    ready(TOKEN, CommandKind::TaskFinish),
                ],
            ),
        ])
        .await
        .unwrap();
    let data = client.task_result("finished").await;
    assert_eq!(data["last_label"], "checking <redacted> <redacted>");
    assert_eq!(data["safety_outcomes"], json!(["allowed"]));
    assert_eq!(data["executed_commands"], 3);
    assert_eq!(data["failed_commands"], 0);
    assert!(data["close_reason"].is_null());
    for expected in [
        "connected",
        "checking <redacted> <redacted>",
        "safety: Allowed",
        "confirm succeeded",
        "click succeeded",
        "task.finish succeeded",
        "task finished",
    ] {
        assert!(client.progress.iter().any(|s| s == expected), "{:?}", client.progress);
    }
    let ClientEvent::ComputerCommandResults { results, .. } = client.peer.wait_for_received(2, WAIT).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|r| r.ok));
    assert_eq!(results[0].output.as_deref(), Some(CONFIRM_CONTINUED_OUTPUT));
    assert_eq!(results[1].output, None);
    assert_eq!(results[2].output, None);
    let obs = client.peer.observation();
    let wire: Value = serde_json::from_slice(&obs.command_result_messages[0]).unwrap();
    assert_eq!(
        wire["results"],
        json!([
            {"command_id": "ask", "status": "succeeded", "output": {"review": "continued"}},
            {"command_id": "click", "status": "succeeded"},
            {"command_id": TOKEN, "status": "succeeded"}
        ])
    );
    client.finish().await;
}

#[tokio::test]
async fn peer_disconnect_cancels_without_a_protocol_close_reason() {
    let mut client = Client::start(true).await;
    client.call(10, json!({"prompt":"test"})).await;
    client.peer.wait_for_received(1, WAIT).await.unwrap();
    client.peer.act(vec![PeerAction::Disconnect]).await.unwrap();
    let result = client.task_result("cancelled").await;
    assert_eq!(result.get("close_reason"), Some(&Value::Null));
    assert!(result.get("error").is_none());
    client.finish().await;
}

#[tokio::test]
async fn server_error_close_safety_and_terminal_commands() {
    for (action, outcome) in [
        (PeerAction::error(TOKEN, ACCOUNT), "error"),
        (PeerAction::session_closed(CloseReason::ServerClosed, ACCOUNT), "cancelled"),
        (PeerAction::commands(1, vec![ready("stop", CommandKind::Stop)]), "finished"),
        (PeerAction::commands(1, vec![ready("hangup", CommandKind::Hangup)]), "finished"),
        (
            PeerAction::Event(ServerEvent::ComputerSafetyFinished {
                check_id: None,
                outcome: SafetyOutcome::Blocked,
                explanation: Some(TOKEN.into()),
            }),
            "denied",
        ),
    ] {
        let mut client = Client::start(true).await;
        client.call(10, json!({"prompt":"test"})).await;
        client.peer.wait_for_received(1, WAIT).await.unwrap();
        client.peer.act(vec![action]).await.unwrap();
        if outcome == "denied" {
            client.peer.act(vec![PeerAction::session_closed(CloseReason::ServerClosed, TOKEN)]).await.unwrap();
        }
        let data = client.task_result(outcome).await;
        match outcome {
            "error" => assert!(data["error"].as_str().unwrap().contains("<redacted>")),
            "cancelled" => assert_eq!(data["close_reason"], "server_closed"),
            "denied" => assert_eq!(data["safety_outcomes"], json!(["blocked"])),
            _ => {}
        }
        client.finish().await;
    }
}

#[tokio::test]
async fn busy_ping_doctor_cancel_timeout_and_eof_during_command() {
    for end in ["cancelled", "timeout", "eof"] {
        let mut client = Client::start(true).await;
        let mut args = json!({"prompt":"test"});
        if end == "timeout" {
            args["timeout_secs"] = json!(3.5);
        }
        client.call(10, args).await;
        client.peer.wait_for_received(1, WAIT).await.unwrap();
        client
            .peer
            .act(vec![PeerAction::commands(
                1,
                vec![
                    ready("hold", CommandKind::Hold),
                    ready("sleep", CommandKind::Sleep),
                    ready("after", CommandKind::Click),
                ],
            )])
            .await
            .unwrap();
        while !client.progress.iter().any(|m| m == "starting sleep") {
            assert_eq!(client.read().await["method"], "notifications/progress");
        }
        if end == "cancelled" {
            client.send(json!({"method":"notifications/cancelled","params":{"requestId":"10"}})).await;
            client.call(11, json!({"prompt":"second"})).await;
            assert_eq!(client.response(11).await["error"]["message"], "Session busy");
            client.send(json!({"id":12,"method":"ping"})).await;
            assert_eq!(client.response(12).await["result"], json!({}));
            client.send(json!({"id":13,"method":"tools/call","params":{"name":"opendyv_doctor"}})).await;
            let report = client.response(13).await;
            let data = &report["result"]["structuredContent"];
            assert!(
                data["auth"]["authenticated"] == true
                    && data["ghost"]["check"].is_object()
                    && data["readiness"].is_object()
                    && data["platform"].is_object(),
                "{report}"
            );
            client.send(json!({"method":"notifications/cancelled","params":{"requestId":10}})).await;
        }
        if end == "eof" {
            drop(client.child.stdin.take());
        }
        let expected = if end == "timeout" { "timeout" } else { "cancelled" };
        let data = timeout(Duration::from_secs(7), client.task_result(expected)).await.unwrap();
        assert_eq!(data["executed_commands"], 2);
        assert_eq!(data["failed_commands"], 2);
        assert!(!client.progress.iter().any(|s| s == "starting click"));
        assert_eq!(client.peer.observation().answered, 1);
        client.peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();
        client.finish().await;
    }
}

#[tokio::test]
async fn auth_failure_redacts_local_and_environment_credentials_before_connect() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("auth.json"),
        json!({"tokens":{"access_token":TOKEN,"account_id":ACCOUNT}}).to_string(),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_opendyv"))
        .args(["mcp", "--dry-run", "--no-video", "--no-ice-servers"])
        .env("CODEX_HOME", home.path())
        .env_remove("OPENDYV_ACCESS_TOKEN")
        .env("OPENDYV_ACCOUNT_ID", "alternate-account")
        .env("MYDIVE_ACCESS_TOKEN", "obsolete")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let input = child.stdin.as_mut().unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":format!("{TOKEN} {ACCOUNT} alternate-account"),"method":"tools/call",
              "params":{"name":"skydive_task","arguments":{"prompt":"test"}}}),
    ] {
        input.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    }
    for i in 0..2 {
        let line = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
        assert!(!line.contains(TOKEN) && !line.contains(ACCOUNT) && !line.contains("alternate-account"));
        let message: Value = serde_json::from_str(&line).unwrap();
        if i == 1 {
            assert_eq!(message["id"], "<redacted> <redacted> <redacted>");
            assert_eq!(message["result"]["structuredContent"]["outcome"], "error");
            assert!(message["result"]["structuredContent"]["error"].as_str().unwrap().contains("credentials"));
        }
    }
    drop(child.stdin.take());
    assert!(timeout(WAIT, child.wait()).await.unwrap().unwrap().success());
    assert_eq!(lines.next_line().await.unwrap(), None);
}

#[tokio::test]
async fn persisted_profile_cli_flags_mcp_restrictions_and_privacy_status_end_to_end() {
    use opendyv_protocol::parse_dsl_line;
    use tokio::io::AsyncReadExt;

    let config_dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(config_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let prefs_path = config_dir.path().join("preferences.json");
    let prefs_json = json!({
        "schema": 2,
        "active_profile": "VaultProfile",
        "profiles": {
            "VaultProfile": {
                "regions": [{
                    "id": "saved-secret-zone",
                    "label": "SecretPayrollBand",
                    "kind": "exclude",
                    "rect": [0.0, 0.0, 0.25, 1.0],
                    "enabled": true
                }],
                "secret_patterns": [{"literal": "SYNTHETIC_CUSTOM_SECRET_XYZ"}],
                "input_gates": {
                    "denied_hotkeys": ["ctrl+alt+delete"]
                }
            }
        }
    })
    .to_string();
    std::fs::write(&prefs_path, &prefs_json).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&prefs_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_opendyv"))
        .args([
            "mcp",
            "--dry-run",
            "--no-video",
            "--no-ice-servers",
            "--telemetry-report",
            "--signaling-url",
            &server.signaling_url(),
            "--mask-region",
            "0.75,0,0.25,1:CliPrivateZone",
            "--deny-hotkeys",
            "ctrl+q",
        ])
        .env("OPENDYV_CONFIG_DIR", config_dir.path())
        .env("OPENDYV_ACCESS_TOKEN", TOKEN)
        .env("OPENDYV_ACCOUNT_ID", ACCOUNT)
        .env_remove("MYDIVE_ACCESS_TOKEN")
        .env_remove("MYDIVE_ACCOUNT_ID")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env("RUST_LOG", "debug")
        .env("OPENDYV_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let mut stdout_log = Vec::<String>::new();

    let send_msg = async |stdin: &mut tokio::process::ChildStdin, mut message: Value| {
        message["jsonrpc"] = json!("2.0");
        stdin.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    };
    let read_msg = async |lines: &mut Lines<BufReader<ChildStdout>>, log: &mut Vec<String>| -> Value {
        let line = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().expect("unexpected MCP EOF");
        log.push(line.clone());
        serde_json::from_str(&line).unwrap()
    };

    {
        let stdin = child.stdin.as_mut().unwrap();
        send_msg(
            stdin,
            json!({"id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}),
        )
        .await;
        assert_eq!(read_msg(&mut lines, &mut stdout_log).await["id"], 1);
        send_msg(stdin, json!({"method":"notifications/initialized"})).await;

        // Idle privacy status reflects persisted profile + CLI flags without sensitive names.
        send_msg(stdin, json!({"id":2,"method":"tools/call","params":{"name":"opendyv_privacy_status"}})).await;
        let idle = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(idle["id"], 2);
        let data = &idle["result"]["structuredContent"];
        assert_eq!(data["policy_valid"], true);
        assert_eq!(data["session_active"], false);
        assert_eq!(data["curtain_active"], false);
        assert_eq!(data["has_region_masks"], true);
        assert_eq!(data["has_spotlight"], false);
        assert_eq!(data["has_denied_hotkeys"], true);
        assert_eq!(data["has_cli_locks"], true);
        assert_eq!(data["dry_run"], true);

        // Doctor reflects CLI + persisted regions and omits preferences/profile.
        send_msg(stdin, json!({"id":3,"method":"tools/call","params":{"name":"opendyv_doctor"}})).await;
        let doc = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(doc["id"], 3);
        let doc_priv = &doc["result"]["structuredContent"]["privacy"];
        assert_eq!(doc_priv["has_regions"], true);
        assert!(doc_priv.get("preferences").is_none());
        assert!(doc_priv.get("active_profile").is_none());

        // Task 1: prompt "/curtain" + MCP session spotlight + extra mask region.
        send_msg(
            stdin,
            json!({
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "skydive_task",
                    "arguments": {
                        "prompt": "/curtain",
                        "privacy": {
                            "spotlight": "0,0,0.5,1",
                            "mask_regions": ["0.25,0,0.25,0.5:McpBand"]
                        }
                    }
                }
            }),
        )
        .await;
        let wait_result = |peer: &MockPeer, id: &'static str| {
            let peer = peer.clone();
            async move {
                let mut found = None;
                peer.wait_until(WAIT, |obs| {
                    found = obs.received.iter().find_map(|ev| match ev {
                        ClientEvent::ComputerCommandResults { results, .. } => {
                            results.iter().find(|r| r.command_id == id).cloned()
                        }
                        _ => None,
                    });
                    found.is_some()
                })
                .await
                .unwrap();
                found.unwrap()
            }
        };

        // Wait for startup prompt to arrive at peer (with --telemetry-report, startup_timing may arrive too).
        peer.wait_until(WAIT, |obs| {
            obs.received.iter().any(|ev| matches!(ev, ClientEvent::InputTextAppend { text, .. } if text == "/curtain"))
        })
        .await
        .unwrap();

        // Live opendyv_privacy_status mid-session shows session_active + MCP spotlight.
        send_msg(stdin, json!({"id":11,"method":"tools/call","params":{"name":"opendyv_privacy_status"}})).await;
        let active = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(active["id"], 11);
        assert_eq!(active["result"]["structuredContent"]["session_active"], true);
        assert_eq!(active["result"]["structuredContent"]["has_spotlight"], true);
        assert_eq!(active["result"]["structuredContent"]["curtain_active"], false);

        let make = |id: &str, dsl: &str| CommandUpdate {
            op: CommandUpdateOp::Ready,
            id: id.into(),
            command: Some(parse_dsl_line(dsl).unwrap()),
            input_video_capture_ntp_ms: None,
            preview: None,
            append: None,
            field: None,
            command_type: None,
        };
        // Send inspect + blocked commands in separate batches using normalized coordinates so the
        // assertions are independent of the host display's resolution.
        peer.act(vec![PeerAction::commands(1, vec![make("i1", "inspect"), make("c1", "click 0.1,0.5")])])
            .await
            .unwrap();
        let i1 = wait_result(&peer, "i1").await;
        let c1 = wait_result(&peer, "c1").await;
        assert!(i1.ok && i1.output.is_none(), "wire inspect keeps local diagnostics off the wire: {i1:?}");
        assert_eq!(c1.error.as_deref(), Some("masked_region"));

        peer.act(vec![PeerAction::commands(2, vec![make("c2", "click 0.625,0.25")])]).await.unwrap();
        let c2 = wait_result(&peer, "c2").await;
        assert_eq!(c2.error.as_deref(), Some("outside_geofence"));

        peer.act(vec![PeerAction::commands(3, vec![make("c3", "hotkey ctrl+q")])]).await.unwrap();
        let c3 = wait_result(&peer, "c3").await;
        assert_eq!(c3.error.as_deref(), Some("denied_hotkey"));

        peer.act(vec![PeerAction::commands(4, vec![ready("done", CommandKind::TaskFinish)])]).await.unwrap();
        let task1 = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(task1["id"], 10);
        assert_eq!(task1["result"]["structuredContent"]["outcome"], "finished");

        // After Task 1 ends, MCP spotlight is gone (session isolation).
        send_msg(stdin, json!({"id":12,"method":"tools/call","params":{"name":"opendyv_privacy_status"}})).await;
        let after1 = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(after1["id"], 12);
        assert_eq!(after1["result"]["structuredContent"]["session_active"], false);
        assert_eq!(after1["result"]["structuredContent"]["has_spotlight"], false);

        // Task 2: MCP enables curtain; "/curtain" prompt cannot lower it; typed password text is blocked and never leaks.
        let seen = peer.observation().received.len();
        send_msg(
            stdin,
            json!({
                "id": 20,
                "method": "tools/call",
                "params": {
                    "name": "skydive_task",
                    "arguments": {
                        "prompt": "/curtain",
                        "privacy": {"curtain": true}
                    }
                }
            }),
        )
        .await;
        peer.wait_until(WAIT, |obs| {
            obs.received
                .iter()
                .skip(seen)
                .any(|ev| matches!(ev, ClientEvent::InputTextAppend { text, .. } if text == "/curtain"))
        })
        .await
        .unwrap();

        send_msg(stdin, json!({"id":21,"method":"tools/call","params":{"name":"opendyv_privacy_status"}})).await;
        let active2 = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(active2["id"], 21);
        assert_eq!(active2["result"]["structuredContent"]["curtain_active"], true);

        peer.act(vec![PeerAction::commands(1, vec![make("t1", "type SYNTHETIC_TYPED_PASSWORD_123")])]).await.unwrap();
        let t1 = wait_result(&peer, "t1").await;
        assert_eq!(t1.error.as_deref(), Some("curtain_active"));

        peer.act(vec![PeerAction::commands(2, vec![ready("done2", CommandKind::TaskFinish)])]).await.unwrap();
        let task2 = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(task2["id"], 20);
        assert_eq!(task2["result"]["structuredContent"]["outcome"], "finished");
    }

    drop(child.stdin.take());
    assert!(timeout(WAIT, child.wait()).await.unwrap().unwrap().success());
    let stderr = stderr_task.await.unwrap();
    let stdout = stdout_log.join("\n");
    let wire_results_and_telemetry = serde_json::to_string(
        &peer
            .observation()
            .received
            .iter()
            .filter(|ev| matches!(ev, ClientEvent::ComputerCommandResults { .. } | ClientEvent::TelemetryReport(_)))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(
        peer.observation().received.iter().any(|ev| matches!(ev, ClientEvent::TelemetryReport(_))),
        "expected telemetry reports"
    );

    // Persisted preferences file was never modified by MCP.
    assert_eq!(std::fs::read_to_string(&prefs_path).unwrap(), prefs_json);

    // Audit MCP stdout, stderr logs, and wire results/telemetry for sensitive data leaks.
    for forbidden in [
        TOKEN,
        ACCOUNT,
        "VaultProfile",
        "SYNTHETIC_CUSTOM_SECRET_XYZ",
        "SYNTHETIC_TYPED_PASSWORD_123",
        "saved-secret-zone",
        "SecretPayrollBand",
        "CliPrivateZone",
        "McpBand",
        prefs_path.to_str().unwrap(),
    ] {
        assert!(!stdout.contains(forbidden), "MCP stdout leaked {forbidden:?}: {stdout}");
        assert!(!stderr.contains(forbidden), "stderr leaked {forbidden:?}: {stderr}");
        assert!(
            !wire_results_and_telemetry.contains(forbidden),
            "wire/telemetry leaked {forbidden:?}: {wire_results_and_telemetry}"
        );
    }
    assert!(stderr.contains("[privacy] refused click: masked_region\n"), "expected sanitized stderr audit: {stderr}");

    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn mcp_rejects_conflicting_spotlight_and_unusable_preferences_fail_closed() {
    let config_dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(config_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let prefs_path = config_dir.path().join("preferences.json");

    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_opendyv"))
        .args([
            "mcp",
            "--dry-run",
            "--no-video",
            "--no-ice-servers",
            "--signaling-url",
            &server.signaling_url(),
            "--spotlight",
            "0,0,0.5,1",
        ])
        .env("OPENDYV_CONFIG_DIR", config_dir.path())
        .env("OPENDYV_ACCESS_TOKEN", TOKEN)
        .env("OPENDYV_ACCOUNT_ID", ACCOUNT)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env("RUST_LOG", "warn")
        .env("OPENDYV_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let stdin = child.stdin.as_mut().unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"skydive_task",
               "arguments":{"prompt":"widen","privacy":{"spotlight":"0.5,0,0.5,1"}}}}),
    ] {
        stdin.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    }
    let _init = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
    let conflict_line = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
    let conflict: Value = serde_json::from_str(&conflict_line).unwrap();
    assert_eq!(conflict["id"], 2);
    assert_eq!(conflict["result"]["isError"], true);
    assert_eq!(conflict["result"]["structuredContent"]["outcome"], "error");
    assert_eq!(peer.observation().answered, 0, "conflicting MCP spotlight must fail before connecting");

    // Corrupt preferences.json on disk; status and task must fail closed without leaking file contents or path.
    std::fs::write(&prefs_path, r#"{"schema":2,"unknown_secret_key":"SENSITIVE_CORRUPT_MARKER"}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&prefs_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    for (request, expected_id, is_status) in [
        (json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"opendyv_privacy_status"}}), 3, true),
        (
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"skydive_task","arguments":{"prompt":"test"}}}),
            4,
            false,
        ),
    ] {
        stdin.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let line = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
        assert!(
            !line.contains("SENSITIVE_CORRUPT_MARKER") && !line.contains(prefs_path.to_str().unwrap()),
            "corrupt preferences leaked path or content: {line}"
        );
        let msg: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["id"], expected_id);
        assert_eq!(msg["result"]["isError"], true);
        if is_status {
            assert_eq!(msg["result"]["structuredContent"]["policy_valid"], false);
            assert_eq!(msg["result"]["structuredContent"]["curtain_active"], true);
            assert_eq!(msg["result"]["structuredContent"]["fail_closed"], true);
        } else {
            assert_eq!(msg["result"]["structuredContent"]["outcome"], "error");
        }
    }
    assert_eq!(peer.observation().answered, 0, "unusable preferences must fail before connecting");

    drop(child.stdin.take());
    assert!(timeout(WAIT, child.wait()).await.unwrap().unwrap().success());
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn allow_control_stdio_validates_enforces_privacy_no_video_exclusivity_and_cancel() {
    use tokio::io::AsyncReadExt;

    let config_dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(config_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_opendyv"))
        .args([
            "mcp",
            "--allow-control",
            "--dry-run",
            "--no-video",
            "--no-ice-servers",
            "--signaling-url",
            &server.signaling_url(),
            "--deny-hotkeys",
            "ctrl+q",
            "--mask-region",
            "0,0,0.25,1:CliZone",
        ])
        .env("OPENDYV_CONFIG_DIR", config_dir.path())
        .env("OPENDYV_ACCESS_TOKEN", TOKEN)
        .env("OPENDYV_ACCOUNT_ID", ACCOUNT)
        .env_remove("MYDIVE_ACCESS_TOKEN")
        .env_remove("MYDIVE_ACCOUNT_ID")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_SESSION_TYPE")
        .env("RUST_LOG", "warn")
        .env("OPENDYV_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let mut stdout_log = Vec::<String>::new();

    let send_msg = async |stdin: &mut tokio::process::ChildStdin, mut message: Value| {
        message["jsonrpc"] = json!("2.0");
        stdin.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    };
    let read_msg = async |lines: &mut Lines<BufReader<ChildStdout>>, log: &mut Vec<String>| -> Value {
        let line = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().expect("unexpected MCP EOF");
        assert!(!line.contains(TOKEN) && !line.contains(ACCOUNT), "{line}");
        assert!(!line.contains(r#""image""#) && !line.contains("image/png"), "--no-video emitted image: {line}");
        log.push(line.clone());
        serde_json::from_str(&line).unwrap()
    };

    {
        let stdin = child.stdin.as_mut().unwrap();
        send_msg(
            stdin,
            json!({"id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}),
        )
        .await;
        assert_eq!(read_msg(&mut lines, &mut stdout_log).await["id"], 1);
        send_msg(stdin, json!({"method":"notifications/initialized"})).await;

        // tools/list includes control alongside the six default tools.
        send_msg(stdin, json!({"id":2,"method":"tools/list"})).await;
        let list = read_msg(&mut lines, &mut stdout_log).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 7);
        assert!(tools.iter().any(|t| t["name"] == "control"));

        // Invalid steps are rejected before input.
        send_msg(stdin, json!({"id":3,"method":"tools/call","params":{"name":"control","arguments":{"steps":[]}}}))
            .await;
        assert_eq!(read_msg(&mut lines, &mut stdout_log).await["error"]["code"], -32602);

        // wait_still under --no-video refuses before executing step 0.
        send_msg(
            stdin,
            json!({"id":4,"method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"key","key":"a"},{"kind":"wait_still"}]}}}),
        )
        .await;
        let refused = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(refused["result"]["isError"], true);
        assert_eq!(refused["result"]["structuredContent"]["executed_steps"], 0);

        // Valid dry-run steps execute locally without touching Skydive.
        send_msg(
            stdin,
            json!({
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "control",
                    "arguments": {
                        "steps": [
                            {"kind": "key", "key": "ctrl+alt+t"},
                            {"kind": "type", "text": "SYNTHETIC_CONTROL_SECRET"},
                            {"kind": "click", "coordinates": "normalized", "x": 0.75, "y": 0.5},
                            {"kind": "wait", "ms": 5}
                        ]
                    }
                }
            }),
        )
        .await;
        let ok = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(ok["result"]["isError"], false, "{ok}");
        assert_eq!(ok["result"]["structuredContent"]["outcome"], "finished");
        assert_eq!(ok["result"]["structuredContent"]["executed_steps"], 4);
        assert_eq!(peer.observation().answered, 0, "control must not open a Skydive session");

        // First-error stop on CLI-locked denied hotkey.
        send_msg(
            stdin,
            json!({
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "control",
                    "arguments": {
                        "steps": [
                            {"kind": "key", "key": "Return"},
                            {"kind": "key", "key": "ctrl+q"},
                            {"kind": "key", "key": "a"}
                        ]
                    }
                }
            }),
        )
        .await;
        let denied = read_msg(&mut lines, &mut stdout_log).await;
        assert_eq!(denied["result"]["isError"], true);
        assert_eq!(denied["result"]["structuredContent"]["outcome"], "denied");
        assert_eq!(denied["result"]["structuredContent"]["executed_steps"], 2);
        assert_eq!(denied["result"]["structuredContent"]["steps"][1]["error"], "denied_hotkey");

        // Exclusivity with skydive_task and cancellation during wait.
        send_msg(
            stdin,
            json!({
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "control",
                    "arguments": {"steps": [{"kind": "wait", "ms": 30000}, {"kind": "key", "key": "a"}]},
                    "_meta": {"progressToken": "p"}
                }
            }),
        )
        .await;
        loop {
            let msg = read_msg(&mut lines, &mut stdout_log).await;
            if msg["method"] == "notifications/progress" {
                break;
            }
        }
        send_msg(
            stdin,
            json!({"id":8,"method":"tools/call","params":{"name":"skydive_task","arguments":{"prompt":"busy"}}}),
        )
        .await;
        assert_eq!(read_msg(&mut lines, &mut stdout_log).await["error"]["message"], "Session busy");
        send_msg(stdin, json!({"method":"notifications/cancelled","params":{"requestId":7}})).await;
        let cancelled = loop {
            let msg = read_msg(&mut lines, &mut stdout_log).await;
            if msg["id"] == 7 {
                break msg;
            }
        };
        assert_eq!(cancelled["result"]["structuredContent"]["outcome"], "cancelled");
        assert_eq!(cancelled["result"]["structuredContent"]["executed_steps"], 0);
        assert_eq!(peer.observation().answered, 0);
    }

    drop(child.stdin.take());
    assert!(timeout(WAIT, child.wait()).await.unwrap().unwrap().success());
    let stderr = stderr_task.await.unwrap();
    let stdout = stdout_log.join("\n");
    for forbidden in [TOKEN, ACCOUNT, "SYNTHETIC_CONTROL_SECRET", "CliZone"] {
        assert!(!stdout.contains(forbidden), "stdout leaked {forbidden:?}: {stdout}");
        assert!(!stderr.contains(forbidden), "stderr leaked {forbidden:?}: {stderr}");
    }
    assert!(stderr.contains("[privacy] refused hotkey: denied_hotkey\n"), "{stderr}");

    peer.shutdown().await;
    server.shutdown().await;
}
