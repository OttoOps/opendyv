use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::commands::{CommandBody, CommandPoint, deserialize_ink_points};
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
#[serde(untagged)]
pub enum CommandAppend {
    Text(String),
    Points(#[serde(deserialize_with = "deserialize_ink_points")] Vec<CommandPoint>),
}

impl From<&str> for CommandAppend {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandUpdate {
    pub op: CommandUpdateOp,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_video_capture_ntp_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append: Option<CommandAppend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_type: Option<String>,
}

impl<'de> Deserialize<'de> for CommandUpdate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireUpdate {
            op: CommandUpdateOp,
            #[serde(default, alias = "command_id")]
            id: String,
            #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
            input_video_capture_ntp_ms: Option<u64>,
            command: Option<CommandBody>,
            #[serde(default, deserialize_with = "deserialize_opt_string_or_json")]
            preview: Option<String>,
            #[serde(default, deserialize_with = "crate::deserialize_present")]
            append: Option<CommandAppend>,
            #[serde(default, deserialize_with = "crate::deserialize_present")]
            field: Option<String>,
            command_type: Option<String>,
        }

        let raw = WireUpdate::deserialize(deserializer)?;
        if let Some(append) = &raw.append {
            if matches!(append, CommandAppend::Points(_)) != (raw.field.as_deref() == Some("points")) {
                return Err(serde::de::Error::custom("append does not match field"));
            }
        } else if raw.op == CommandUpdateOp::Delta {
            return Err(serde::de::Error::missing_field("append"));
        }
        if raw.op == CommandUpdateOp::Ready && raw.command.is_none() {
            return Err(serde::de::Error::missing_field("command"));
        }
        Ok(Self {
            op: raw.op,
            id: raw.id,
            input_video_capture_ntp_ms: raw.input_video_capture_ntp_ms,
            command: raw.command,
            preview: raw.preview,
            append: raw.append,
            field: raw.field,
            command_type: raw.command_type,
        })
    }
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

#[derive(Debug, thiserror::Error)]
#[error("invalid JSON payload (event={event}, path={path}, category={category:?})")]
pub struct WireParseError {
    event: &'static str,
    path: &'static str,
    category: serde_json::error::Category,
}

const WIRE_EVENTS: &[&str] = &[
    "session.created",
    "input.accepted",
    "computer.commands",
    "computer.label.updated",
    "computer.safety.started",
    "computer.safety.finished",
    "computer.inspect.started",
    "tool.call",
    "telemetry.frame",
    "memory.update",
    "memory.update.chunk",
    "memory.history.request",
    "memory.attachment.request",
    "memory.attachment.chunk",
    "memory.attachment.unavailable",
    "audio_clear",
    "error",
    "session.closed",
];

impl WireParseError {
    fn diagnose(bytes: &[u8], error: serde_json::Error) -> Self {
        let mut diagnostic = Self { event: "unknown", path: "unknown", category: error.classify() };
        let mut parser = serde_json::Deserializer::from_slice(bytes);
        let _ = parser.deserialize_map(&mut diagnostic);
        diagnostic
    }
}

impl<'de> serde::de::Visitor<'de> for &mut WireParseError {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a server event")
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            self.path = match key.as_str() {
                "type" => "type",
                "updates" => "updates",
                "message" => "message",
                "reason" => "reason",
                _ => "unknown",
            };
            let value = map.next_value::<serde_json::Value>()?;
            if key == "type" {
                self.event =
                    WIRE_EVENTS.iter().copied().find(|&name| Some(name) == value.as_str()).unwrap_or("unknown");
            }
            fields.insert(key, value);
            self.path = "unknown";
        }
        if self.category == serde_json::error::Category::Data {
            self.path = data_error_path(self.event, &serde_json::Value::Object(fields));
        }
        Ok(())
    }
}

fn data_error_path(event: &str, fields: &serde_json::Value) -> &'static str {
    let invalid_string = |keys: &[&'static str]| {
        keys.iter().copied().find(|key| Option::<String>::deserialize(&fields[*key]).is_err()).unwrap_or("unknown")
    };
    match event {
        "unknown" => "type",
        "session.created" => "state_revision",
        "input.accepted" => invalid_string(&["client_event_id", "submission_id"]),
        "computer.commands" => commands_error_path(fields),
        "computer.label.updated" => invalid_string(&["label_id", "title"]),
        "computer.safety.started" => "check_id",
        "computer.safety.finished" if SafetyOutcome::deserialize(&fields["outcome"]).is_err() => "outcome",
        "computer.safety.finished" => invalid_string(&["check_id", "explanation"]),
        "computer.inspect.started" => "id",
        "tool.call" => "call_id",
        "telemetry.frame" if deserialize_opt_string_or_u64(&fields["frame_id"]).is_err() => "frame_id",
        "telemetry.frame" if Option::<FrameTokenTotals>::deserialize(&fields["frame_token_totals"]).is_err() => {
            "frame_token_totals"
        }
        "telemetry.frame" if deserialize_opt_u64_lenient(&fields["input_video_capture_ntp_ms"]).is_err() => {
            "input_video_capture_ntp_ms"
        }
        "telemetry.frame" => invalid_string(&["event_id"]),
        "memory.update" if Option::<TaskStateMutation>::deserialize(&fields["update"]).is_err() => "update",
        "memory.update" | "memory.update.chunk" => "chunk",
        "session.closed" if Option::<CloseReason>::deserialize(&fields["reason"]).is_err() => "reason",
        "session.closed" => invalid_string(&["message"]),
        "error" => invalid_string(&["message", "code"]),
        _ => "unknown",
    }
}

fn commands_error_path(fields: &serde_json::Value) -> &'static str {
    if Option::<u64>::deserialize(&fields["batch_seq"]).is_err() {
        return "batch_seq";
    }
    let Some(updates) = fields["updates"].as_array() else {
        return "updates";
    };
    let Some(update) = updates.iter().find(|v| CommandUpdate::deserialize(*v).is_err()) else {
        return "unknown";
    };
    if CommandUpdateOp::deserialize(&update["op"]).is_err() {
        return "updates[].op";
    }
    if ["id", "command_id"].iter().any(|key| update.get(*key).is_some_and(|v| !v.is_string())) {
        return "updates[].command_id";
    }
    if deserialize_opt_u64_lenient(&update["input_video_capture_ntp_ms"]).is_err() {
        return "updates[].input_video_capture_ntp_ms";
    }
    if update.get("field").is_some_and(|v| !v.is_string()) {
        return "updates[].field";
    }
    if Option::<String>::deserialize(&update["command_type"]).is_err() {
        return "updates[].command_type";
    }
    let command = &update["command"];
    if (update["op"] == "ready" || !command.is_null()) && CommandBody::deserialize(command).is_err() {
        return command_error_path(command);
    }
    if update["op"] == "delta" || update.get("append").is_some() {
        return "updates[].append";
    }
    "updates[].unknown"
}

fn command_error_path(command: &serde_json::Value) -> &'static str {
    if !command.is_object() {
        return "updates[].command";
    }
    if !command["type"].is_string() {
        return "updates[].command.type";
    }
    let ink = matches!(command["type"].as_str(), Some("computer.ink" | "ink"));
    if let Some(points) = command.get("points") {
        let invalid = if ink {
            deserialize_ink_points(points).is_err()
        } else {
            Vec::<CommandPoint>::deserialize(points).is_err()
        };
        if invalid {
            return "updates[].command.points";
        }
    }
    if command["ink"].get("points").is_some_and(|v| deserialize_ink_points(v).is_err()) {
        return "updates[].command.ink.points";
    }
    if ink && command["ink"].is_null() {
        if crate::InkTool::deserialize(&command["tool"]).is_err() {
            return "updates[].command.tool";
        }
        if command.get("gesture").is_some_and(|v| crate::InkGesture::deserialize(v).is_err()) {
            return "updates[].command.gesture";
        }
    }
    if Option::<String>::deserialize(&command["text"]).is_err() {
        return "updates[].command.text";
    }
    "updates[].command"
}

impl ServerEvent {
    pub fn parse_wire(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() > MAX_EVENT_BYTES {
            return Err(ProtocolError::EventTooLarge { size: bytes.len() });
        }
        let mut event = serde_json::from_slice(bytes).map_err(|err| WireParseError::diagnose(bytes, err))?;
        if matches!(event, Self::Unknown) {
            return Err(
                WireParseError { event: "unknown", path: "type", category: serde_json::error::Category::Data }.into()
            );
        }
        if let Self::Error { code, message } = &mut event {
            let value: serde_json::Value =
                serde_json::from_slice(bytes).map_err(|err| WireParseError::diagnose(bytes, err))?;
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

/// Wire `output` JSON for an accepted Skydive `confirm` command (`{"review":"continued"}`).
///
/// Verified statically against `Skydive.app` (`com.openai.sky.dive` 26.1222.1002638).
pub const CONFIRM_CONTINUED_OUTPUT: &str = r#"{"review":"continued"}"#;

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

    const MAX_WIRE_CODE_LEN: usize = 32;

    pub(super) fn is_valid_wire_code(code: &str) -> bool {
        let bytes = code.as_bytes();
        (1..=MAX_WIRE_CODE_LEN).contains(&bytes.len())
            && bytes[0].is_ascii_lowercase()
            && bytes[1..]
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.'))
    }

    fn wire_failure_code(result: &CommandExecutionResult) -> &str {
        // The live endpoint requires `code` on every failed result and rejects anything
        // outside `^[a-z][a-z0-9._-]{0,31}$` with `invalid_event`. Keep local diagnostic
        // prose off the wire by mapping structured markers and known failure messages to
        // stable codes.
        match result.output.as_deref() {
            Some("denied") => return "confirmation_denied",
            Some("confirmation_cancelled") => return "confirmation_cancelled",
            Some("unsupported_drawing") => return "unsupported_drawing",
            Some("malformed_drawing") => return "malformed_drawing",
            _ => {}
        }

        if let Some(error) = result.error.as_deref() {
            if is_valid_wire_code(error) {
                return error;
            }
            if let Some(code) = error.strip_prefix("blocked_by_privacy_policy:")
                && is_valid_wire_code(code)
            {
                return code;
            }
            return match error {
                "skipped after task finish" => "skipped_after_task_finish",
                "skipped after earlier command failure" => "skipped_after_failure",
                "skipped after failed confirmation" => "skipped_after_confirmation",
                "command cancelled by safety outcome" => "safety_cancelled",
                "command cancelled"
                | "input execution error: input command cancelled"
                | "input execution error: pf command cancelled"
                | "input execution error: pf script cancelled"
                | "input execution error: input session interrupted" => "command_cancelled",
                "failed to release held inputs" => "release_failed",
                "no display found" => "no_display",
                _ if error.starts_with("input execution error:") => "input_failed",
                _ if error.starts_with("screen capture error:") => "capture_failed",
                _ if error.starts_with("audio device error:") || error.starts_with("audio unavailable:") => {
                    "audio_failed"
                }
                _ if error.starts_with("ghost desktop:") => "ghost_failed",
                _ if error.starts_with("H.264 encoding error:") => "encode_failed",
                _ => "execution_failed",
            };
        }

        "execution_failed"
    }

    fn is_valid_wire_output(value: &serde_json::Value) -> bool {
        let Some(map) = value.as_object() else {
            return false;
        };
        if map.len() != 1 {
            return false;
        }
        if let Some(review) = map.get("review") {
            return matches!(review.as_str(), Some("continued" | "elapsed"));
        }
        if let Some(canvases) = map.get("canvases").and_then(serde_json::Value::as_array) {
            return canvases.iter().all(|canvas| {
                canvas.as_object().is_some_and(|entry| {
                    entry.len() == 2
                        && entry.get("canvas_id").is_some_and(serde_json::Value::is_string)
                        && matches!(entry.get("status").and_then(serde_json::Value::as_str), Some("open" | "closed"))
                })
            });
        }
        false
    }

    pub fn serialize<S: Serializer>(results: &[CommandExecutionResult], serializer: S) -> Result<S::Ok, S::Error> {
        let wire: Vec<OutgoingResult<'_>> = results
            .iter()
            .map(|r| {
                // Only succeeded results carry wire `output`, and only the shapes Skydive's
                // computer-profile schema accepts (`{"review":"continued"|"elapsed"}` or
                // `{"canvases":[{"canvas_id":...,"status":"open"|"closed"}]}`). Plain local
                // diagnostics (`"dry-run"`, `"confirmed"`, inspect strings) and other JSON
                // objects stay off the wire so the service never rejects them with `invalid_event`.
                let output =
                    r.ok.then(|| {
                        r.output
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                            .filter(is_valid_wire_output)
                    })
                    .flatten();
                let code = (!r.ok).then(|| wire_failure_code(r));
                debug_assert!(code.is_none_or(is_valid_wire_code));
                OutgoingResult {
                    command_id: &r.command_id,
                    status: if r.ok { "succeeded" } else { "failed" },
                    code,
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

    fn parse_updates(updates: serde_json::Value) -> Result<Vec<CommandUpdate>, ProtocolError> {
        let wire = serde_json::json!({"type":"computer.commands","batch_seq":1,"updates":updates});
        let ServerEvent::ComputerCommands { batch_seq: Some(1), updates } =
            ServerEvent::parse_wire(&serde_json::to_vec(&wire).unwrap())?
        else {
            panic!("wrong event");
        };
        Ok(updates)
    }

    #[test]
    fn ink_deltas_and_ready_commands_decode_independently_and_together() {
        use serde_json::json;
        let delta = json!({"command_id":"c","op":"delta","field":"points","append":["10,20"]});
        let ready = json!({"command_id":"c","op":"ready","command":{"type":"computer.ink","tool":"text1","points":["10,20"],"text":"test"}});
        let updates = parse_updates(json!([delta, ready])).unwrap();
        assert_eq!(parse_updates(json!([delta])).unwrap(), updates[..1]);
        assert_eq!(parse_updates(json!([ready])).unwrap(), updates[1..]);
        let ink = updates[1].command.as_ref().unwrap().ink.as_ref().unwrap();
        assert_eq!(ink.tool, crate::InkTool::Text1);
        assert_eq!(ink.gesture, crate::InkGesture::Stroke);
        assert_eq!(ink.text.as_deref(), Some("test"));
        assert_eq!(ink.points, [CommandPoint { x: 10., y: 20. }]);
        assert_eq!(updates[0].append, Some(CommandAppend::Points(ink.points.clone())));
    }

    #[test]
    fn mixed_stream_round_trips_without_changing_point_order() {
        use serde_json::json;
        let points = json!(["-1.25,2e1",[3,4],{"x":5,"y":6}]);
        let updates = parse_updates(json!([
            {"command_id":"c","op":"begin"},
            {"command_id":"c","op":"delta","field":"points","append":points},
            {"command_id":"t","op":"delta","field":"text","append":"a"},
            {"command_id":"t","op":"delta","append":"b"},
            {"command_id":"c","op":"ready","command":{"type":"computer.ink","tool":"pen","points":points}},
            {"command_id":"n","op":"ready","command":{"type":"ink","ink":{"tool":"pen","gesture":"hold","points":points}}},
            {"command_id":"t","op":"cancelled"}
        ])).unwrap();
        let expected =
            vec![CommandPoint { x: -1.25, y: 20. }, CommandPoint { x: 3., y: 4. }, CommandPoint { x: 5., y: 6. }];
        assert_eq!(updates[1].append, Some(CommandAppend::Points(expected.clone())));
        assert_eq!(updates[2].append, Some(CommandAppend::Text("a".into())));
        assert_eq!(updates[3].append, Some(CommandAppend::Text("b".into())));
        for update in &updates[4..6] {
            assert_eq!(update.command.as_ref().unwrap().ink.as_ref().unwrap().points, expected);
        }
        let serialized = serde_json::to_value(&updates).unwrap();
        assert!(serialized[1]["append"].is_array());
        assert_eq!(serialized[2]["append"], "a");
        assert_eq!(parse_updates(serialized).unwrap(), updates);
    }

    #[test]
    fn malformed_ink_points_reject_the_entire_batch() {
        use serde_json::json;
        let valid = json!({"command_id":"ok","op":"ready","command":{"type":"click"}});
        for point in [
            json!("10"),
            json!("10,20,30"),
            json!("10,20,"),
            json!("10,"),
            json!(",1"),
            json!(""),
            json!("NaN,1"),
            json!("inf,2"),
            json!("1,-inf"),
            json!("1,1e999"),
            json!("bad,coord"),
            json!([1]),
            json!([1, 2, 3]),
            json!({"x":"1","y":2}),
            json!(2),
            json!(null),
        ] {
            let points = json!(["1,2", point]);
            for update in [
                json!({"command_id":"c","op":"delta","field":"points","append":points}),
                json!({"command_id":"c","op":"ready","command":{"type":"computer.ink","tool":"pen","points":points}}),
                json!({"command_id":"c","op":"ready","command":{"type":"ink","ink":{"tool":"pen","gesture":"stroke","points":points}}}),
            ] {
                assert!(parse_updates(json!([valid, update])).is_err(), "{update}");
            }
        }
    }

    #[test]
    fn append_shape_depends_on_the_field() {
        use serde_json::json;
        for delta in [
            json!({"field":"text","append":["1,2"]}),
            json!({"append":["1,2"]}),
            json!({"field":"x","append":[[1,2]]}),
            json!({"field":"text","append":7}),
            json!({"field":"points","append":"1,2"}),
            json!({"field":"points","append":7}),
            json!({"field":"points","append":null}),
            json!({"field":"points","append":[1,2]}),
            json!({"field":{},"append":"ok"}),
            json!({}),
        ] {
            let mut update = delta;
            update["op"] = json!("delta");
            update["command_id"] = json!("c");
            assert!(parse_updates(json!([update])).is_err(), "{update}");
        }
        assert!(parse_updates(json!([{"op":"ready","command_id":"c"}])).is_err());
    }

    #[test]
    fn ink_rejects_invalid_metadata_and_non_array_geometry() {
        use serde_json::json;
        for command in [
            json!({"type":"computer.ink","points":["1,2"]}),
            json!({"type":"computer.ink","tool":"unknown","points":["1,2"]}),
            json!({"type":"computer.ink","tool":"pen","gesture":null,"points":["1,2"]}),
            json!({"type":"computer.ink","tool":"pen","gesture":"unknown","points":["1,2"]}),
            json!({"type":"computer.ink","tool":"pen","points":null}),
            json!({"type":"computer.ink","tool":"pen","points":"1,2"}),
        ] {
            assert!(parse_updates(json!([{"command_id":"c","op":"ready","command":command}])).is_err(), "{command}");
        }
    }

    #[test]
    fn coordinate_strings_are_exclusive_to_ink() {
        use serde_json::json;
        for kind in ["computer.move", "click", "drag", "scroll", "polyline"] {
            for field in ["at", "from", "to", "origin", "center", "x", "y", "points"] {
                let value = if field == "points" { json!(["1,2"]) } else { json!("1,2") };
                let command = json!({"type":kind,(field):value});
                assert!(
                    parse_updates(json!([{"command_id":"c","op":"ready","command":command}])).is_err(),
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn confirmation_failures_keep_local_reasons_out_of_wire_codes() {
        for (output, reason, code) in [
            ("denied", "confirmation denied by user", "confirmation_denied"),
            ("denied", "confirmation denied: non-interactive stdin", "confirmation_denied"),
            ("confirmation_cancelled", "confirmation cancelled", "confirmation_cancelled"),
        ] {
            let result = CommandExecutionResult {
                command_id: "cf".into(),
                ok: false,
                error: Some(reason.into()),
                output: Some(output.into()),
                timing: None,
            };
            let wire = serde_json::to_value(ClientEvent::command_results(vec![result])).unwrap();
            assert_eq!(wire["results"][0], serde_json::json!({"command_id":"cf","status":"failed","code":code}));
        }
    }

    #[test]
    fn failed_results_always_serialize_valid_wire_codes() {
        let cases: &[(&str, Option<&str>, Option<&str>, &str)] = &[
            (
                "overlay_unsupported_tool",
                Some("unsupported_drawing"),
                Some("unsupported ink tool"),
                "unsupported_drawing",
            ),
            (
                "overlay_unsupported_gesture",
                Some("unsupported_drawing"),
                Some("unsupported ink gesture"),
                "unsupported_drawing",
            ),
            (
                "overlay_unsupported_kind",
                Some("unsupported_drawing"),
                Some("unsupported drawing kind"),
                "unsupported_drawing",
            ),
            ("overlay_malformed", Some("malformed_drawing"), Some("missing drawing points"), "malformed_drawing"),
            ("skip_task", None, Some("skipped after task finish"), "skipped_after_task_finish"),
            ("skip_fail", None, Some("skipped after earlier command failure"), "skipped_after_failure"),
            ("skip_confirm", None, Some("skipped after failed confirmation"), "skipped_after_confirmation"),
            ("safety_cancel", None, Some("command cancelled by safety outcome"), "safety_cancelled"),
            (
                "privacy_block",
                None,
                Some("blocked_by_privacy_policy:window_tracking_unavailable"),
                "window_tracking_unavailable",
            ),
            ("privacy_prose", None, Some("blocked_by_privacy_policy:Bank statement"), "execution_failed"),
            ("cmd_cancel", None, Some("command cancelled"), "command_cancelled"),
            ("input_cancel", None, Some("input execution error: input command cancelled"), "command_cancelled"),
            ("pf_cancel", None, Some("input execution error: pf script cancelled"), "command_cancelled"),
            ("release_fail", None, Some("failed to release held inputs"), "release_failed"),
            ("no_display", None, Some("no display found"), "no_display"),
            ("input_err", None, Some("input execution error: unsupported Linux evdev key: F99"), "input_failed"),
            ("capture_err", None, Some("screen capture error: pipewire stream closed"), "capture_failed"),
            ("audio_err", None, Some("audio device error: device lost"), "audio_failed"),
            ("audio_unavail", None, Some("audio unavailable: no default sink"), "audio_failed"),
            ("ghost_err", None, Some("ghost desktop: compositor exited"), "ghost_failed"),
            ("encode_err", None, Some("H.264 encoding error: invalid dimensions"), "encode_failed"),
            ("missing_error", None, None, "execution_failed"),
            ("empty_error", None, Some(""), "execution_failed"),
            ("uppercase_code", None, Some("UNSUPPORTED_DRAWING"), "execution_failed"),
            ("leading_digit", None, Some("1_error"), "execution_failed"),
            ("leading_underscore", None, Some("_error"), "execution_failed"),
            ("too_long", None, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), "execution_failed"),
            ("arbitrary_prose", None, Some("something went wrong: /home/user/secret"), "execution_failed"),
            ("valid_snake", None, Some("inspection_timeout"), "inspection_timeout"),
            ("valid_dot", None, Some("drawing.unsupported"), "drawing.unsupported"),
            ("valid_hyphen", None, Some("unsupported-drawing"), "unsupported-drawing"),
            ("valid_max_len", None, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        ];

        for &(id, output, error, expected_code) in cases {
            assert!(
                wire_command_results::is_valid_wire_code(expected_code),
                "expected code {expected_code:?} must itself be valid"
            );
            let result = CommandExecutionResult {
                command_id: id.into(),
                ok: false,
                error: error.map(str::to_string),
                output: output.map(str::to_string),
                timing: None,
            };
            let wire = serde_json::to_value(ClientEvent::command_results(vec![result])).unwrap();
            let entry = &wire["results"][0];
            assert_eq!(entry["command_id"], id);
            assert_eq!(entry["status"], "failed");
            assert_eq!(entry["code"], expected_code, "case {id}");
            assert!(wire_command_results::is_valid_wire_code(entry["code"].as_str().unwrap()), "case {id}");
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
    fn windows_inspect_keeps_local_display_diagnostics_off_the_wire() {
        let result = CommandExecutionResult {
            command_id: "inspect-1".into(),
            ok: true,
            error: None,
            output: Some("display=2560x1440 os=windows".into()),
            timing: None,
        };
        let bytes = ClientEvent::command_results(vec![result]).to_wire_bytes().unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wire["results"][0], serde_json::json!({"command_id":"inspect-1", "status":"succeeded"}));
    }

    #[test]
    fn confirm_review_and_canvas_outputs_match_skydive_wire_schema() {
        let approved = CommandExecutionResult {
            command_id: "cf-ok".into(),
            ok: true,
            error: None,
            output: Some(CONFIRM_CONTINUED_OUTPUT.into()),
            timing: None,
        };
        let elapsed = CommandExecutionResult {
            command_id: "cf-elapsed".into(),
            ok: true,
            error: None,
            output: Some(r#"{"review":"elapsed"}"#.into()),
            timing: None,
        };
        let canvases = CommandExecutionResult {
            command_id: "cv-list".into(),
            ok: true,
            error: None,
            output: Some(
                r#"{"canvases":[{"canvas_id":"c1","status":"open"},{"canvas_id":"c2","status":"closed"}]}"#.into(),
            ),
            timing: None,
        };
        let bytes = ClientEvent::command_results(vec![approved, elapsed, canvases]).to_wire_bytes().unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            wire["results"][0],
            serde_json::json!({"command_id": "cf-ok", "status": "succeeded", "output": {"review": "continued"}})
        );
        assert_eq!(
            wire["results"][1],
            serde_json::json!({"command_id": "cf-elapsed", "status": "succeeded", "output": {"review": "elapsed"}})
        );
        assert_eq!(
            wire["results"][2],
            serde_json::json!({
                "command_id": "cv-list",
                "status": "succeeded",
                "output": {"canvases": [{"canvas_id": "c1", "status": "open"}, {"canvas_id": "c2", "status": "closed"}]}
            })
        );

        let ClientEvent::ComputerCommandResults { results, .. } = serde_json::from_slice(&bytes).unwrap() else {
            panic!("expected command results");
        };
        assert_eq!(results[0].output.as_deref(), Some(CONFIRM_CONTINUED_OUTPUT));
        assert_eq!(results[1].output.as_deref(), Some(r#"{"review":"elapsed"}"#));
        assert!(results[0].ok && results[1].ok && results[2].ok);
    }

    #[test]
    fn wire_results_omit_invalid_and_failed_outputs() {
        for (id, output) in [
            ("plain-confirmed", "confirmed"),
            ("plain-dry-run", "dry-run"),
            ("guessed-approved", r#"{"approved":true}"#),
            ("guessed-confirmed", r#"{"confirmed":true}"#),
            ("guessed-decision", r#"{"decision":"approved"}"#),
            ("guessed-inspect", r#"{"display":"1920x1080","width":1920,"height":1080,"os":"linux"}"#),
            ("invalid-review-value", r#"{"review":"approved"}"#),
            ("extra-review-key", r#"{"review":"continued","extra":true}"#),
            ("invalid-canvas-status", r#"{"canvases":[{"canvas_id":"c1","status":"paused"}]}"#),
            ("invalid-canvas-extra", r#"{"canvases":[{"canvas_id":"c1","status":"open","extra":1}]}"#),
            ("invalid-canvas-type", r#"{"canvases":[{"canvas_id":1,"status":"open"}]}"#),
        ] {
            let result = CommandExecutionResult {
                command_id: id.into(),
                ok: true,
                error: None,
                output: Some(output.into()),
                timing: None,
            };
            let wire = serde_json::to_value(ClientEvent::command_results(vec![result])).unwrap();
            assert_eq!(wire["results"][0], serde_json::json!({"command_id": id, "status": "succeeded"}), "{id}");
        }

        let failed = CommandExecutionResult {
            command_id: "cf-fail".into(),
            ok: false,
            error: Some("confirmation_denied".into()),
            output: Some(CONFIRM_CONTINUED_OUTPUT.into()),
            timing: None,
        };
        let wire = serde_json::to_value(ClientEvent::command_results(vec![failed])).unwrap();
        assert_eq!(
            wire["results"][0],
            serde_json::json!({"command_id": "cf-fail", "status": "failed", "code": "confirmation_denied"})
        );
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
        assert_eq!(wire["results"][3], serde_json::json!({"command_id": "c4", "status": "succeeded"}));

        let nack_bytes = ClientEvent::input_nack("stale batch").to_wire_bytes().unwrap();
        let nack: serde_json::Value = serde_json::from_slice(&nack_bytes).unwrap();
        assert_eq!(nack["type"], "computer.input.nack");
        assert!(nack["event_id"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(nack["nack"], "stale batch");
        assert!(nack.get("batch_seq").is_none());
    }
}
