use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartupTiming {
    pub offer_to_data_channel_open_ms: u64,
    pub data_channel_open_to_session_created_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandTiming {
    pub command_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_video_capture_ntp_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_to_ready_ms: Option<u64>,
    pub ready_to_start_ms: u64,
    pub execution_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardianWait {
    pub check_id: String,
    pub client_wait_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryRecord {
    #[serde(rename = "type")]
    pub kind: String,
    pub observed_at_ntp_ms: u64,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryReport {
    pub event_id: String,
    pub records: Vec<TelemetryRecord>,
}
