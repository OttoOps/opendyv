pub mod bootstrap;
pub mod commands;
pub mod events;
pub mod memory;
pub mod telemetry;

pub use bootstrap::{
    AnswerResponse, AnswerSession, AnswerTransport, ComputerConfig, ComputerDrawing, ComputerKeyboard, ComputerTiming,
    OfferRequest, OfferTransport, ReasoningEffort, SkydiveAppBootstrap,
};
pub use commands::{
    CommandBody, CommandKind, CommandPoint, CommandStyle, InkCommand, InkGesture, InkTool, Placement, parse_dsl_line,
};
pub use events::{
    ClientEvent, CloseReason, CommandAppend, CommandExecutionResult, CommandUpdate, CommandUpdateOp, FrameTelemetry,
    FrameTokenTotals, SafetyOutcome, ServerEvent,
};
pub use memory::{
    HistoryAttachment, HistoryAttachmentMediaType, HistoryItem, HistoryItemKind, HistorySession, TaskStateCheckpoint,
    TaskStateFile, TaskStateMutation, TaskStateSnapshot, TaskStateTask,
};
pub use telemetry::{CommandTiming, GuardianWait, StartupTiming, TelemetryRecord, TelemetryReport};

/// Default production signaling endpoint (`https+skydive-v1://chatgpt.com/realtime/sd`).
pub const DEFAULT_SIGNALING_URL: &str = "https://chatgpt.com/realtime/sd";
/// Primary TBO engine/access discovery endpoint.
pub const DEFAULT_TBO_PRIMARY_URL: &str = "https://chatgpt.com/backend-api/tbo/primary";
/// ChatGPT/Codex usage endpoint.
pub const DEFAULT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// Maximum DataChannel event payload size enforced by Skydive v1.
pub const MAX_EVENT_BYTES: usize = 65_536;
/// Maximum HTTP offer request payload size (10 MiB).
pub const MAX_OFFER_BYTES: usize = 10 * 1024 * 1024;
/// Maximum bootstrap session payload size (8 MiB).
pub const MAX_BOOTSTRAP_BYTES: usize = 8 * 1024 * 1024;

/// WebRTC DataChannel configuration extracted from SkydiveTransceiver.LocalPeer.
pub const DATACHANNEL_LABEL: &str = "";
pub const DATACHANNEL_ID: u16 = 0;
pub const DATACHANNEL_NEGOTIATED: bool = true;
pub const VIDEO_TRACK_ID: &str = "screen";

fn deserialize_present<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("event exceeds maximum 64 KiB wire limit ({size} bytes)")]
    EventTooLarge { size: usize },
    #[error("bootstrap session payload exceeds 8 MiB limit ({size} bytes)")]
    BootstrapTooLarge { size: usize },
    #[error("offer payload exceeds 10 MiB limit ({size} bytes)")]
    OfferTooLarge { size: usize },
    #[error(transparent)]
    InvalidWire(#[from] events::WireParseError),
    #[error("invalid JSON payload: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("invalid Skydive command: {0}")]
    InvalidCommand(String),
}
