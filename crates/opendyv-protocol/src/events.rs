use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::commands::CommandBody;
use crate::memory::{
    HistoryAttachmentChunk, HistoryAttachmentRequest, HistoryAttachmentUnavailable, HistoryPageRequest,
    TaskStateMutation, TaskStateMutationChunk,
};
use crate::telemetry::{CommandTiming, TelemetryReport};
use crate::{MAX_EVENT_BYTES, ProtocolError};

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
    #[serde(default)]
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_video_capture_ntp_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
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
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameTelemetry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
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
    MemoryUpdate { update: TaskStateMutation },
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

fn default_text_source() -> String {
    "typed".into()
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
        #[serde(skip_serializing_if = "Option::is_none")]
        batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    },
    #[serde(rename = "computer.input.nack")]
    ComputerInputNack {
        #[serde(skip_serializing_if = "Option::is_none")]
        batch_seq: Option<u64>,
        reason: String,
    },
    #[serde(rename = "tool.result.submit")]
    ToolResultSubmit { call_id: String, output: serde_json::Value },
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
            event_id: Uuid::new_v4().to_string(),
            source: default_text_source(),
            submission_id: Some(Uuid::new_v4().to_string()),
            text: text.into(),
        }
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
}
