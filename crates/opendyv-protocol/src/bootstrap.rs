use serde::{Deserialize, Serialize};

use crate::memory::{HistorySession, TaskStateCheckpoint, TaskStateSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Xlow,
    Low,
    Medium,
    High,
    Xhigh,
    #[serde(rename = "2xhigh")]
    TwoXHigh,
    #[serde(rename = "3xhigh")]
    ThreeXHigh,
    Max,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkydiveAppBootstrap {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub session_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub computer: Option<Computer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_credit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbolic_hotkeys: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previews: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canvases: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ink: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_snapshot: Option<TaskStateSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<HistorySession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_checkpoint: Option<TaskStateCheckpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_telemetry: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inspect: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserving: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Computer {
    pub platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfferTransport {
    #[serde(rename = "type")]
    pub kind: String,
    pub sdp: String,
}

impl OfferTransport {
    pub fn offer(sdp: impl Into<String>) -> Self {
        Self { kind: "webrtc".to_string(), sdp: sdp.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfferRequest {
    pub session: SkydiveAppBootstrap,
    pub transport: OfferTransport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerSession {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerTransport {
    #[serde(rename = "type")]
    pub kind: String,
    pub sdp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerResponse {
    pub session: AnswerSession,
    pub transport: AnswerTransport,
}
