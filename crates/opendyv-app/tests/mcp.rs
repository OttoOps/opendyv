use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandBody, CommandKind, CommandUpdate, CommandUpdateOp, MAX_EVENT_BYTES, SafetyOutcome,
    ServerEvent,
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
    assert_eq!(tools.len(), 5);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        match tool["name"].as_str().unwrap() {
            "skydive_task" => {
                assert_eq!(tool["inputSchema"]["required"], json!(["prompt"]));
                assert_eq!(tool["inputSchema"]["properties"]["prompt"]["maxLength"], MAX_EVENT_BYTES);
                assert_eq!(tool["inputSchema"]["properties"]["timeout_secs"]["exclusiveMinimum"], 0);
            }
            "opendyv_doctor" => assert_eq!(tool["inputSchema"]["properties"], json!({})),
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
            PeerAction::commands(1, vec![ready("ask", CommandKind::Confirm), ready(TOKEN, CommandKind::TaskFinish)]),
        ])
        .await
        .unwrap();
    let data = client.task_result("finished").await;
    assert_eq!(data["last_label"], "checking <redacted> <redacted>");
    assert_eq!(data["safety_outcomes"], json!(["allowed"]));
    assert_eq!(data["executed_commands"], 2);
    assert_eq!(data["failed_commands"], 0);
    assert!(data["close_reason"].is_null());
    for expected in [
        "connected",
        "checking <redacted> <redacted>",
        "safety: Allowed",
        "confirm succeeded",
        "task.finish succeeded",
        "task finished",
    ] {
        assert!(client.progress.iter().any(|s| s == expected), "{:?}", client.progress);
    }
    let ClientEvent::ComputerCommandResults { results, .. } = client.peer.wait_for_received(2, WAIT).await.unwrap()
    else {
        panic!()
    };
    assert!(results.len() == 2 && results.iter().all(|r| r.ok));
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
