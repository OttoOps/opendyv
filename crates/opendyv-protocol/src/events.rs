use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::commands::CommandBody;
use crate::memory::{
    HistoryAttachmentChunk, HistoryAttachmentRequest, HistoryAttachmentUnavailable, HistoryPageRequest,
    TaskStateMutation, TaskStateMutationChunk,
};
use crate::telemetry::{CommandTiming, TelemetryReport};
use crate::{MAX_EVENT_BYTES, ProtocolError};

fn new_event_id() -> String {
    Uuid::new_v4().to_string()
}

fn default_text_source() -> String {
    "typed".into()
}

fn default_tool_result_status() -> String {
    "failed".into()
}

fn deserialize_opt_string_or_json<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?.map(|v| match v {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    }))
}

fn deserialize_opt_string_or_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Str(String),
        Uint(u64),
        Int(i64),
    }
    Ok(Option::<Value>::deserialize(deserializer)?.map(|v| match v {
        Value::Str(s) => s,
        Value::Uint(n) => n.to_string(),
        Value::Int(n) => n.to_string(),
    }))
}

fn deserialize_opt_u64_lenient<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Uint(u64),
        Int(i64),
    }
    Ok(Option::<Value>::deserialize(deserializer)?.and_then(|v| match v {
        Value::Uint(n) => Some(n),
        Value::Int(n) => u64::try_from(n).ok(),
    }))
}

fn deserialize_u64_or_null<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or(0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyOutcome {
    Allowed,
    Blocked,
    Cancelled,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    ClientClosed,
    Expired,
    ProtocolError,
    ServerClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandUpdateOp {
    Begin,
    Delta,
    Ready,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandUpdate {
    pub op: CommandUpdateOp,
    #[serde(default, alias = "command_id")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_u64_lenient")]
    pub input_video_capture_ntp_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandBody>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_json")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameTokenTotals {
    #[serde(default, deserialize_with = "deserialize_u64_or_null")]
    pub input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_u64_or_null")]
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameTelemetry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_u64")]
    pub frame_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_u64_lenient")]
    pub input_video_capture_ntp_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_token_totals: Option<FrameTokenTotals>,
}

/// Inbound JSON events delivered over the Skydive WebRTC DataChannel (`SkydiveAppEvent`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerEvent {
    #[serde(rename = "session.created")]
    SessionCreated {
        #[serde(default)]
        session: serde_json::Value,
        #[serde(default)]
        history: Option<serde_json::Value>,
        #[serde(default)]
        state_revision: Option<u64>,
    },
    #[serde(rename = "input.accepted")]
    InputAccepted {
        #[serde(default)]
        client_event_id: Option<String>,
        #[serde(default)]
        submission_id: Option<String>,
    },
    #[serde(rename = "computer.commands")]
    ComputerCommands {
        #[serde(default)]
        batch_seq: Option<u64>,
        #[serde(default)]
        updates: Vec<CommandUpdate>,
    },
    #[serde(rename = "computer.label.updated")]
    ComputerLabelUpdated {
        #[serde(default)]
        label_id: Option<String>,
        #[serde(default)]
        title: Option<String>,
    },
    #[serde(rename = "computer.safety.started")]
    ComputerSafetyStarted {
        #[serde(default)]
        check_id: Option<String>,
    },
    #[serde(rename = "computer.safety.finished")]
    ComputerSafetyFinished {
        #[serde(default)]
        check_id: Option<String>,
        outcome: SafetyOutcome,
        #[serde(default)]
        explanation: Option<String>,
    },
    #[serde(rename = "computer.inspect.started")]
    ComputerInspectStarted {
        #[serde(default)]
        id: Option<String>,
    },
    #[serde(rename = "tool.call")]
    ToolCall {
        call_id: String,
        #[serde(flatten)]
        payload: serde_json::Value,
    },
    #[serde(rename = "telemetry.frame")]
    TelemetryFrame(FrameTelemetry),
    #[serde(rename = "memory.update")]
    MemoryUpdate {
        #[serde(default)]
        update: Option<Box<TaskStateMutation>>,
        #[serde(default)]
        chunk: Option<TaskStateMutationChunk>,
    },
    #[serde(rename = "memory.update.chunk")]
    MemoryUpdateChunk { chunk: TaskStateMutationChunk },
    #[serde(rename = "memory.history.request")]
    MemoryHistoryRequest(HistoryPageRequest),
    #[serde(rename = "memory.attachment.request")]
    MemoryAttachmentRequest(HistoryAttachmentRequest),
    #[serde(rename = "memory.attachment.chunk")]
    MemoryAttachmentChunk(HistoryAttachmentChunk),
    #[serde(rename = "memory.attachment.unavailable")]
    MemoryAttachmentUnavailable(HistoryAttachmentUnavailable),
    #[serde(rename = "audio_clear")]
    AudioClear {},
    #[serde(rename = "error")]
    Error {
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    #[serde(rename = "session.closed")]
    SessionClosed {
        #[serde(default)]
        reason: Option<CloseReason>,
        #[serde(default)]
        message: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

impl ServerEvent {
    pub fn parse_wire(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() > MAX_EVENT_BYTES {
            return Err(ProtocolError::EventTooLarge { size: bytes.len() });
        }
        let mut event = serde_json::from_slice(bytes)?;
        if let Self::Error { code, message } = &mut event {
            let value: serde_json::Value = serde_json::from_slice(bytes)?;
            let nested = &value["error"];
            *code = code.take().or_else(|| nested["code"].as_str().map(str::to_owned));
            *message = message.take().or_else(|| nested["message"].as_str().map(str::to_owned));
            let param =
                value["param"].as_str().or_else(|| nested["param"].as_str()).map(str::trim).filter(|p| !p.is_empty());
            if let Some(param) = param {
                *message = Some(match message.take() {
                    Some(msg) if !msg.is_empty() => format!("{msg} (param: {param})"),
                    _ => format!("param: {param}"),
                });
            }
        }
        Ok(event)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandExecutionResult {
    pub command_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timing: Option<CommandTiming>,
}

mod wire_command_results {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::CommandExecutionResult;

    #[derive(Serialize)]
    struct OutgoingResult<'a> {
        command_id: &'a str,
        status: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<serde_json::Value>,
    }

    #[derive(Deserialize)]
    struct IncomingResult {
        command_id: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        ok: Option<bool>,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        output: Option<serde_json::Value>,
        #[serde(default)]
        timing: Option<crate::telemetry::CommandTiming>,
    }

    fn parse_inspect_output(text: &str) -> Option<serde_json::Value> {
        let mut display: Option<&str> = None;
        let mut os: Option<&str> = None;
        for token in text.split_whitespace() {
            if let Some(val) = token.strip_prefix("display=") {
                display = Some(val);
            } else if let Some(val) = token.strip_prefix("os=") {
                os = Some(val);
            }
        }
        let (display, os) = (display?, os?);
        let (w_str, h_str) = display.split_once('x')?;
        let width: u32 = w_str.parse().ok()?;
        let height: u32 = h_str.parse().ok()?;
        Some(serde_json::json!({
            "display": display,
            "width": width,
            "height": height,
            "os": os,
        }))
    }

    pub fn serialize<S: Serializer>(results: &[CommandExecutionResult], serializer: S) -> Result<S::Ok, S::Error> {
        let wire: Vec<OutgoingResult<'_>> = results
            .iter()
            .map(|r| {
                // Skydive expects `output` to be an optional JSON object (e.g. `{"canvases":[...]}`).
                // Preserve JSON-object outputs and structured `inspect` results; omit plain diagnostic
                // strings such as `"dry-run"` or `"Hangup"` on the wire.
                let output = r.output.as_deref().and_then(|s| {
                    serde_json::from_str::<serde_json::Value>(s)
                        .ok()
                        .filter(|v| v.is_object())
                        .or_else(|| parse_inspect_output(s))
                });
                OutgoingResult {
                    command_id: &r.command_id,
                    status: if r.ok { "succeeded" } else { "failed" },
                    code: (!r.ok).then_some(r.error.as_deref()).flatten().filter(|s| !s.is_empty()),
                    output,
                }
            })
            .collect();
        wire.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<CommandExecutionResult>, D::Error> {
        let incoming = Vec::<IncomingResult>::deserialize(deserializer)?;
        Ok(incoming
            .into_iter()
            .map(|r| {
                let ok = r.ok.or_else(|| r.status.as_deref().map(|s| s == "succeeded")).unwrap_or(false);
                let error = r.error.or(r.code);
                let output = r.output.map(|v| match v {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                });
                CommandExecutionResult { command_id: r.command_id, ok, error, output, timing: r.timing }
            })
            .collect())
    }
}

/// Outbound JSON events sent from the client over the Skydive WebRTC DataChannel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientEvent {
    #[serde(rename = "input.text.append")]
    InputTextAppend {
        #[serde(rename = "event_id", alias = "client_event_id")]
        event_id: String,
        #[serde(default = "default_text_source")]
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        submission_id: Option<String>,
        text: String,
    },
    #[serde(rename = "computer.command.results")]
    ComputerCommandResults {
        #[serde(default = "new_event_id")]
        event_id: String,
        #[serde(with = "wire_command_results")]
        results: Vec<CommandExecutionResult>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        held_modifiers: Vec<String>,
    },
    #[serde(rename = "computer.input.nack")]
    ComputerInputNack {
        #[serde(default = "new_event_id")]
        event_id: String,
        #[serde(rename = "nack", alias = "reason")]
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        held_modifiers: Vec<String>,
    },
    #[serde(rename = "tool.result.submit")]
    ToolResultSubmit {
        #[serde(default = "new_event_id")]
        event_id: String,
        call_id: String,
        #[serde(default = "default_tool_result_status")]
        status: String,
        output: serde_json::Value,
    },
    #[serde(rename = "annotations.clear")]
    AnnotationsClear {},
    #[serde(rename = "audio_clear")]
    AudioClear {},
    #[serde(rename = "telemetry.report")]
    TelemetryReport(TelemetryReport),
}

impl ClientEvent {
    pub fn text_prompt(text: impl Into<String>) -> Self {
        Self::InputTextAppend {
            event_id: new_event_id(),
            source: default_text_source(),
            submission_id: Some(Uuid::new_v4().to_string()),
            text: text.into(),
        }
    }

    pub fn command_results(results: Vec<CommandExecutionResult>) -> Self {
        Self::ComputerCommandResults { event_id: new_event_id(), results, held_modifiers: Vec::new() }
    }

    pub fn input_nack(reason: impl Into<String>) -> Self {
        Self::ComputerInputNack { event_id: new_event_id(), reason: reason.into(), held_modifiers: Vec::new() }
    }

    pub fn to_wire_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_EVENT_BYTES {
            return Err(ProtocolError::EventTooLarge { size: bytes.len() });
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_prompt_serializes_skydive_event_id_and_typed_source() {
        let bytes = ClientEvent::text_prompt("hello").to_wire_bytes().unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wire["type"], "input.text.append");
        assert_eq!(wire["source"], "typed");
        assert_eq!(wire["text"], "hello");
        assert!(wire["event_id"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(wire["submission_id"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(wire.get("client_event_id").is_none());
    }

    #[test]
    fn roundtrips_audio_clear_exact_wire_string() {
        let bytes = ClientEvent::AudioClear {}.to_wire_bytes().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), r#"{"type":"audio_clear"}"#);

        let server_ev = ServerEvent::parse_wire(br#"{"type":"audio_clear"}"#).unwrap();
        assert!(matches!(server_ev, ServerEvent::AudioClear {}));
        assert_eq!(serde_json::to_string(&server_ev).unwrap(), r#"{"type":"audio_clear"}"#);

        let server_ev_extra = ServerEvent::parse_wire(br#"{"type":"audio_clear","event_id":"evt_1"}"#).unwrap();
        assert!(matches!(server_ev_extra, ServerEvent::AudioClear {}));
    }

    #[test]
    fn reads_nested_realtime_errors_and_preserves_flat_fields() {
        let nested = br#"{"type":"error","error":{"type":"invalid_request_error","code":"invalid_value","message":"Unsupported platform","param":"session.computer.platform"}}"#;
        let flat = br#"{"type":"error","code":"invalid_value","message":"Unsupported platform"}"#;
        assert!(matches!(
            ServerEvent::parse_wire(nested).unwrap(),
            ServerEvent::Error { code: Some(code), message: Some(message) }
            if code == "invalid_value" && message == "Unsupported platform (param: session.computer.platform)"
        ));
        assert!(matches!(
            ServerEvent::parse_wire(flat).unwrap(),
            ServerEvent::Error { code: Some(code), message: Some(message) }
            if code == "invalid_value" && message == "Unsupported platform"
        ));
    }

    #[test]
    fn parses_session_created_and_commands() {
        let ev = ServerEvent::parse_wire(br#"{"type":"session.created","session":{"id":"sess_123"}}"#).unwrap();
        match ev {
            ServerEvent::SessionCreated { session, .. } => {
                assert_eq!(session["id"], "sess_123");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let cmd_json = br#"{"type":"computer.commands","batch_seq":1,"updates":[{"op":"ready","id":"c1","command":{"type":"move","x":10,"y":20}}]}"#;
        let ev2 = ServerEvent::parse_wire(cmd_json).unwrap();
        match ev2 {
            ServerEvent::ComputerCommands { batch_seq, updates } => {
                assert_eq!(batch_seq, Some(1));
                assert_eq!(updates.len(), 1);
                assert_eq!(updates[0].op, CommandUpdateOp::Ready);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_live_skydive_command_updates_telemetry_and_memory_events() {
        let cmd_json = br#"{"type":"computer.commands","batch_seq":2,"updates":[{"op":"begin","command_id":"cmd_1","command_type":"computer.label","preview":{"at":[100,200]}},{"op":"delta","command_id":"cmd_1","field":"text","append":"hi"},{"op":"ready","command_id":"cmd_2","command":{"type":"computer.hangup"}}]}"#;
        match ServerEvent::parse_wire(cmd_json).unwrap() {
            ServerEvent::ComputerCommands { batch_seq: Some(2), updates } => {
                assert_eq!(updates.len(), 3);
                assert_eq!(updates[0].id, "cmd_1");
                assert!(updates[0].preview.as_deref().is_some_and(|p| p.contains("100")));
                assert_eq!(updates[1].id, "cmd_1");
                assert_eq!(updates[2].id, "cmd_2");
                assert_eq!(updates[2].command.as_ref().unwrap().kind, crate::CommandKind::Hangup);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let telem_json = br#"{"type":"telemetry.frame","frame_id":42,"input_video_capture_ntp_ms":1700000000000,"metrics":{"service":{"encode_ms":2.5}},"frame_token_totals":{"input_tokens":100,"output_tokens":null}}"#;
        match ServerEvent::parse_wire(telem_json).unwrap() {
            ServerEvent::TelemetryFrame(t) => {
                assert_eq!(t.frame_id.as_deref(), Some("42"));
                assert_eq!(t.frame_token_totals.unwrap().input_tokens, 100);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let mem_chunk = br#"{"type":"memory.update","chunk":{"update_id":"u1","index":0,"count":2,"data":"YWJj"}}"#;
        assert!(matches!(
            ServerEvent::parse_wire(mem_chunk).unwrap(),
            ServerEvent::MemoryUpdate { update: None, chunk: Some(_) }
        ));

        let mem_inline = br#"{"type":"memory.update","update":{"update_id":"u2","base_revision":1,"next_task_id":2,"upsert_tasks":[{"id":1,"title":"t","request":"r","source":"typed","state":"active","hidden":false,"created":1700000000.5}],"delete_task_ids":[3],"upsert_files":[],"delete_file_ids":[]}}"#;
        assert!(matches!(
            ServerEvent::parse_wire(mem_inline).unwrap(),
            ServerEvent::MemoryUpdate { update: Some(_), chunk: None }
        ));
    }

    #[test]
    fn command_results_and_nack_serialize_skydive_wire_format() {
        let ok_res = CommandExecutionResult {
            command_id: "c1".into(),
            ok: true,
            error: None,
            output: Some("dry-run".into()),
            timing: None,
        };
        let obj_res = CommandExecutionResult {
            command_id: "c2".into(),
            ok: true,
            error: None,
            output: Some(r#"{"canvases":[]}"#.into()),
            timing: None,
        };
        let err_res = CommandExecutionResult {
            command_id: "c3".into(),
            ok: false,
            error: Some("inspection_timeout".into()),
            output: None,
            timing: None,
        };
        let inspect_res = CommandExecutionResult {
            command_id: "c4".into(),
            ok: true,
            error: None,
            output: Some("display=1920x1080 os=linux".into()),
            timing: None,
        };
        let bytes = ClientEvent::command_results(vec![ok_res, obj_res, err_res, inspect_res]).to_wire_bytes().unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wire["type"], "computer.command.results");
        assert!(wire["event_id"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(wire.get("batch_seq").is_none());
        assert_eq!(wire["results"][0], serde_json::json!({"command_id": "c1", "status": "succeeded"}));
        assert_eq!(
            wire["results"][1],
            serde_json::json!({"command_id": "c2", "status": "succeeded", "output": {"canvases": []}})
        );
        assert_eq!(
            wire["results"][2],
            serde_json::json!({"command_id": "c3", "status": "failed", "code": "inspection_timeout"})
        );
        assert_eq!(
            wire["results"][3],
            serde_json::json!({
                "command_id": "c4",
                "status": "succeeded",
                "output": {"display": "1920x1080", "width": 1920, "height": 1080, "os": "linux"}
            })
        );

        let nack_bytes = ClientEvent::input_nack("stale batch").to_wire_bytes().unwrap();
        let nack: serde_json::Value = serde_json::from_slice(&nack_bytes).unwrap();
        assert_eq!(nack["type"], "computer.input.nack");
        assert!(nack["event_id"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(nack["nack"], "stale batch");
        assert!(nack.get("batch_seq").is_none());
    }
}
