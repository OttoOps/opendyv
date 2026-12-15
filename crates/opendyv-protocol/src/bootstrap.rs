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
    pub computer: Option<ComputerConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_snapshot: Option<TaskStateSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<HistorySession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_checkpoint: Option<TaskStateCheckpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_telemetry: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComputerConfig {
    pub platform: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_extensions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timing: Option<ComputerTiming>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<ComputerKeyboard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drawing: Option<ComputerDrawing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previews: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inspect: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComputerTiming {
    pub sleep_mode: String,
    pub client_monotonic: bool,
    pub client_action_freshness: bool,
}

impl ComputerTiming {
    pub fn relative() -> Self {
        Self { sleep_mode: "relative".into(), client_monotonic: true, client_action_freshness: true }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComputerKeyboard {
    pub keys: Vec<String>,
    pub symbolic_hotkeys: Vec<String>,
}

impl ComputerKeyboard {
    pub fn standard(enable_symbolic_hotkeys: bool) -> Self {
        let mut keys: Vec<String> = (1..=20).map(|n| format!("f{n}")).collect();
        keys.push("help".into());
        let symbolic_hotkeys =
            if enable_symbolic_hotkeys { vec!["space_left".into(), "space_right".into()] } else { Vec::new() };
        Self { keys, symbolic_hotkeys }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComputerDrawing {
    pub supported: Vec<String>,
}

impl ComputerDrawing {
    pub fn from_flags(canvases: bool, ink: bool) -> Self {
        let mut supported = Vec::new();
        if canvases {
            supported.push("canvas".into());
            supported.push("canvas.list".into());
        }
        if ink {
            supported.push("ink".into());
            supported.push("annotations.clear".into());
        }
        Self { supported }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfferTransport {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dcid: Option<u16>,
    pub sdp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instant_connect: Option<bool>,
}

impl OfferTransport {
    pub fn offer(sdp: impl Into<String>) -> Self {
        Self::offer_with_dcid(sdp, Some(crate::DATACHANNEL_ID))
    }

    pub fn offer_with_dcid(sdp: impl Into<String>, dcid: Option<u16>) -> Self {
        Self { kind: "webrtc".to_string(), dcid, sdp: sdp.into(), instant_connect: None }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_request_matches_skydive_wire_schema() {
        let req = OfferRequest {
            session: SkydiveAppBootstrap {
                session_type: Some("skydive".into()),
                computer: Some(ComputerConfig {
                    platform: "macos".into(),
                    reasoning_effort: Some(ReasoningEffort::Medium),
                    command_extensions: Some(vec!["confirm".into(), "hangup".into()]),
                    timing: Some(ComputerTiming::relative()),
                    keyboard: Some(ComputerKeyboard::standard(false)),
                    drawing: Some(ComputerDrawing::from_flags(true, true)),
                    previews: Some(vec!["label_text".into()]),
                    inspect: Some(true),
                }),
                frame_telemetry: Some(true),
                ..Default::default()
            },
            transport: OfferTransport::offer("v=0\r\n"),
        };

        let wire = serde_json::to_value(&req).unwrap();
        assert_eq!(wire["session"]["type"], "skydive");
        assert_eq!(wire["session"]["frame_telemetry"], true);
        assert_eq!(wire["session"]["computer"]["platform"], "macos");
        assert_eq!(wire["session"]["computer"]["reasoning_effort"], "medium");
        assert_eq!(wire["session"]["computer"]["command_extensions"], serde_json::json!(["confirm", "hangup"]));
        assert_eq!(
            wire["session"]["computer"]["timing"],
            serde_json::json!({"sleep_mode": "relative", "client_monotonic": true, "client_action_freshness": true})
        );
        assert_eq!(
            wire["session"]["computer"]["drawing"]["supported"],
            serde_json::json!(["canvas", "canvas.list", "ink", "annotations.clear"])
        );
        assert_eq!(wire["session"]["computer"]["previews"], serde_json::json!(["label_text"]));
        assert_eq!(wire["session"]["computer"]["inspect"], true);
        assert_eq!(wire["session"]["computer"]["keyboard"]["keys"].as_array().unwrap().len(), 21);
        assert_eq!(wire["session"]["computer"]["keyboard"]["keys"][0], "f1");
        assert_eq!(wire["session"]["computer"]["keyboard"]["keys"][20], "help");
        assert_eq!(wire["session"]["computer"]["keyboard"]["symbolic_hotkeys"], serde_json::json!([]));
        assert_eq!(wire["transport"], serde_json::json!({"type": "webrtc", "dcid": 0, "sdp": "v=0\r\n"}));
        assert!(wire["session"].get("reasoning_effort").is_none());
        assert!(wire["session"].get("symbolic_hotkeys").is_none());
        assert!(wire["session"].get("previews").is_none());
        assert!(wire["session"].get("canvases").is_none());
        assert!(wire["session"].get("ink").is_none());
        assert!(wire["session"].get("inspect").is_none());
    }
}
