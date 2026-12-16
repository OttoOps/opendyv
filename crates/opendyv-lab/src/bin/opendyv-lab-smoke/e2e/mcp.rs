use std::io::{self, BufRead, BufReader, Write};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use super::*;

const NAME: &str = "opendyv-e2e-mcp";
const ACCOUNT: &str = "synthetic-lab-account";
const PROMPT: &str = "Click the lab target and press a";
const VERSION: &str = "2025-06-18";
const PROGRESS: &[&str] = &[
    "connected",
    "starting confirm",
    "confirm succeeded",
    "starting move",
    "move succeeded",
    "starting click",
    "click succeeded",
    "starting press",
    "press succeeded",
    "starting task.finish",
    "task.finish succeeded",
    "task finished",
    "stopping",
];

struct Client<'a> {
    input: io::PipeWriter,
    lines: Receiver<io::Result<String>>,
    token: &'a str,
    progress: usize,
    wait: Duration,
}

fn check_redaction(text: &str, token: &str) -> Result<()> {
    ensure!(!text.contains(token) && !text.contains(ACCOUNT), "MCP exposed synthetic credentials");
    Ok(())
}

fn parse_message(line: &str, token: &str) -> Result<Value> {
    check_redaction(line, token)?;
    let message: Value = serde_json::from_str(line).context("invalid MCP stdout")?;
    ensure!(message["jsonrpc"] == "2.0", "expected JSON-RPC 2.0");
    let mut normalized = message.to_string();
    check_redaction(&normalized, token)?;
    normalized.make_ascii_lowercase();
    for marker in [r#""image""#, "image/", "data:image", r#""frame""#, r#""frames""#, r#""screenshot""#] {
        ensure!(!normalized.contains(marker), "unexpected image or frame in MCP output");
    }
    Ok(message)
}

impl Client<'_> {
    fn send(&mut self, mut message: Value) -> Result<()> {
        message["jsonrpc"] = json!("2.0");
        writeln!(self.input, "{message}")?;
        Ok(())
    }

    fn next(&mut self, supervisor: &mut Supervisor, what: &str) -> Result<Value> {
        supervisor.wait_for(self.wait, what, |_, _| {
            let line = match self.lines.try_recv() {
                Ok(line) => line?,
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => anyhow::bail!("unexpected MCP EOF waiting for {what}"),
            };
            let message = parse_message(&line, self.token)?;
            if message["method"] != "notifications/progress" {
                return Ok(Some(message));
            }
            let expected = PROGRESS.get(self.progress).context("extra MCP progress notification")?;
            let params = &message["params"];
            ensure!(
                params["progressToken"] == "lab-<redacted>-<redacted>"
                    && params["progress"] == self.progress + 1
                    && params["message"] == *expected,
                "expected MCP progress notification {}: {expected}",
                self.progress + 1
            );
            self.progress += 1;
            Ok(None)
        })
    }

    fn tool_result(&mut self, supervisor: &mut Supervisor, id: u32, tool: &str) -> Result<Value> {
        let message = self.next(supervisor, tool)?;
        let result = &message["result"];
        ensure!(message["id"] == id && result["isError"] == false, "expected successful {tool} response");
        let data = &result["structuredContent"];
        ensure!(
            result["content"] == json!([{"type":"text","text":data.to_string()}]),
            "expected only the {tool} result as text"
        );
        Ok(data.clone())
    }

    fn start_task(&mut self, supervisor: &mut Supervisor, context: &Context, display: DisplayServer) -> Result<()> {
        self.send(json!({"id":1,"method":"initialize","params":{
            "protocolVersion":VERSION,"capabilities":{"elicitation":{}},"clientInfo":{"name":"lab","version":"1"}
        }}))?;
        let init = self.next(supervisor, "MCP initialization")?;
        ensure!(
            init["id"] == 1
                && init["result"]["protocolVersion"] == VERSION
                && init["result"]["capabilities"]["tools"].is_object(),
            "MCP initialization failed"
        );
        self.send(json!({"method":"notifications/initialized"}))?;
        self.send(json!({"id":2,"method":"tools/call","params":{"name":"opendyv_doctor"}}))?;
        verify_doctor(context, display, &self.tool_result(supervisor, 2, "opendyv_doctor")?)?;
        ensure!(self.progress == 0, "received progress before starting the task");
        self.send(json!({"id":3,"method":"tools/call","params":{
            "name":"skydive_task","arguments":{"prompt":PROMPT},
            "_meta":{"progressToken":format!("lab-{ACCOUNT}-{}",self.token)}
        }}))
    }
}

pub fn verify(
    supervisor: &mut Supervisor,
    context: &Context,
    display: DisplayServer,
    log: &mut LogTail,
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
    after_exit: impl FnOnce(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    with_mock(wait, MockPeer::new(), Some(ACCOUNT), |runtime, server, peer, token| {
        let (pid, input, output) = supervisor.start_piped(
            NAME,
            context.app_bin,
            &["mcp", "--no-ice-servers", "--backend-url", &server.backend_base_url()],
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_ACCOUNT_ID", ACCOUNT)],
        )?;
        let (tx, lines) = mpsc::sync_channel(32);
        std::thread::Builder::new().name("mcp-stdout".into()).spawn(move || {
            for line in BufReader::new(output).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })?;
        let mut client = Client { input, lines, token, progress: 0, wait };
        client.start_task(supervisor, context, display)?;
        supervisor.wait_for(wait, "MCP task prompt on the DataChannel", |_, _| {
            let seen = peer.observation();
            let Some(event) = seen.received.first() else { return Ok(None) };
            ensure!(
                seen.channel_opened && matches!(event, ClientEvent::InputTextAppend { text, .. } if text == PROMPT),
                "unexpected MCP task prompt"
            );
            Ok(Some(()))
        })?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;
        verify_frame(supervisor, context, peer)?;

        let mut session = LiveSession { runtime, peer, wait, batch: 0, ids: Vec::new() };
        let mut confirm = CommandBody::empty(CommandKind::Confirm);
        confirm.title = Some(PROMPT.into());
        session.send_commands(vec![ready("ask", confirm), ready("move", parse_dsl_line("move 480,270")?)])?;
        let ask = client.next(supervisor, "MCP confirmation")?;
        ensure!(
            ask["method"] == "elicitation/create"
                && ask["id"].is_string()
                && ask["params"]["message"] == PROMPT
                && ask["params"]["requestedSchema"]["properties"]["approve"]["type"] == "boolean",
            "expected an approval request for the lab task"
        );
        assert_no_trailing_events_via_barrier(supervisor, log, wait, "before MCP approval", request_marker)?;
        client.send(json!({"id":ask["id"],"result":{"action":"accept","content":{"approve":true}}}))?;
        session.wait_results(supervisor)?;
        input_verify::expect_move(supervisor, log, wait, 480.0, 270.0)?;
        session.execute_dsl_ok(supervisor, "click", "click")?;
        input_verify::expect_click(supervisor, log, wait, Button::Left, 480.0, 270.0, 1)?;
        session.execute_dsl_ok(supervisor, "key", "press a")?;
        input_verify::expect_key_tap(supervisor, log, wait, "KeyA", "a", Some("a"))?;
        verify_frame(supervisor, context, peer)?;
        assert_no_trailing_events_via_barrier(supervisor, log, wait, "before MCP finish", request_marker)?;
        session.execute_ok(supervisor, "finish", CommandBody::empty(CommandKind::TaskFinish))?;
        let data = client.tool_result(supervisor, 3, "skydive_task")?;
        ensure!(
            client.progress == PROGRESS.len()
                && data["outcome"] == "finished"
                && data["executed_commands"] == session.ids.len()
                && data["failed_commands"] == 0,
            "unexpected MCP progress or task summary"
        );

        supervisor.check_daemons()?;
        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        drop(client.input);
        supervisor.finish_expected_daemon(child, until)?;
        check_redaction(&fs::read_to_string(supervisor.dir().join("logs").join(format!("{NAME}.log")))?, token)?;
        let remaining = || until.saturating_duration_since(Instant::now());
        supervisor.wait_for(remaining(), "MCP stdout EOF", |_, _| match client.lines.try_recv() {
            Err(TryRecvError::Disconnected) => Ok(Some(())),
            Err(TryRecvError::Empty) => Ok(None),
            Ok(line) => {
                parse_message(&line?, token)?;
                anyhow::bail!("unexpected MCP output after task result")
            }
        })?;
        expect_closed(supervisor, peer, pid, until)?;
        let seen = peer.observation();
        ensure!(seen.offered_audio == [false] && seen.video.len() == 1, "unexpected MCP media negotiation");
        ensure!(results_complete(&seen, 0, &session.ids)?, "missing MCP command result");
        after_exit(supervisor, until)?;
        assert_no_trailing_events_via_barrier(supervisor, log, remaining(), "after MCP exit", request_marker)?;
        ensure!(Instant::now() < until, "timed out checking MCP shutdown");
        (context.say)(&format!(
            "e2e MCP: approved, {} commands, {} progress notifications, clean exit",
            session.ids.len(),
            client.progress
        ));
        Ok(())
    })
    .context("live MCP scenario")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_credentials_and_screen_content_in_notifications() {
        for value in [
            json!("synthetic-token"),
            json!(ACCOUNT),
            json!({"type":"image","data":"pixels"}),
            json!("data:image/png;base64,pixels"),
            json!({"frames":["pixels"]}),
        ] {
            let msg = json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"message":value}});
            assert!(parse_message(&msg.to_string(), "synthetic-token").is_err());
        }
    }
}
