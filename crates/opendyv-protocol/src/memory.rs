use serde::{Deserialize, Deserializer, Serialize};

fn deserialize_string_or_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Str(String),
        Int(i64),
        Uint(u64),
        Float(f64),
    }
    Ok(match Value::deserialize(deserializer)? {
        Value::Str(s) => s,
        Value::Int(n) => n.to_string(),
        Value::Uint(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
    })
}

fn deserialize_opt_string_or_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Str(String),
        Int(i64),
        Uint(u64),
        Float(f64),
    }
    Ok(Option::<Value>::deserialize(deserializer)?.map(|v| match v {
        Value::Str(s) => s,
        Value::Int(n) => n.to_string(),
        Value::Uint(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
    }))
}

fn deserialize_vec_string_or_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Str(String),
        Int(i64),
        Uint(u64),
    }
    Ok(Vec::<Value>::deserialize(deserializer)?
        .into_iter()
        .map(|v| match v {
            Value::Str(s) => s,
            Value::Int(n) => n.to_string(),
            Value::Uint(n) => n.to_string(),
        })
        .collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStateCheckpoint {
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_update_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistorySession {
    pub id: String,
    pub number: u64,
    #[serde(default)]
    pub resume: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_item_sequence: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryAttachmentMediaType {
    Jpeg,
    Wav,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryAttachment {
    #[serde(default, deserialize_with = "deserialize_string_or_number")]
    pub id: String,
    pub media_type: HistoryAttachmentMediaType,
    #[serde(default)]
    pub byte_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryItemKind {
    UserText,
    AssistantText,
    Reasoning,
    Command,
    CommandResult,
    Observation,
    ImageHeader,
    SystemPrompt,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryItem {
    #[serde(default, deserialize_with = "deserialize_string_or_number")]
    pub id: String,
    pub kind: HistoryItemKind,
    #[serde(default, deserialize_with = "deserialize_vec_string_or_number")]
    pub task_ids: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_number")]
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_number")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ciphertext: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<HistoryAttachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryAttachmentRequest {
    pub transfer_id: String,
    pub attachment_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryAttachmentUnavailable {
    pub transfer_id: String,
    pub attachment_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryAttachmentChunk {
    pub transfer_id: String,
    pub attachment_id: String,
    pub index: u32,
    pub count: u32,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryPageRequest {
    pub origin_revision: u64,
    pub page_index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStateTask {
    #[serde(default, deserialize_with = "deserialize_string_or_number")]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub request: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStateFile {
    #[serde(default, deserialize_with = "deserialize_string_or_number")]
    pub id: String,
    #[serde(default)]
    pub ciphertext: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_number")]
    pub owner_task_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_vec_string_or_number")]
    pub referenced_task_ids: Vec<String>,
    #[serde(default)]
    pub referenced_item_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskStateSnapshot {
    pub version: u32,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_update_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_task_id: Option<u64>,
    #[serde(default)]
    pub tasks: Vec<TaskStateTask>,
    #[serde(default)]
    pub files: Vec<TaskStateFile>,
    #[serde(default)]
    pub items: Vec<HistoryItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStateMutation {
    #[serde(default)]
    pub update_id: String,
    #[serde(default)]
    pub base_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_task_id: Option<u64>,
    #[serde(default)]
    pub upsert_tasks: Vec<TaskStateTask>,
    #[serde(default, deserialize_with = "deserialize_vec_string_or_number")]
    pub delete_task_ids: Vec<String>,
    #[serde(default)]
    pub upsert_files: Vec<TaskStateFile>,
    #[serde(default)]
    pub delete_file_ids: Vec<String>,
    #[serde(default)]
    pub upsert_items: Vec<HistoryItem>,
    #[serde(default)]
    pub delete_item_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStateMutationChunk {
    pub update_id: String,
    pub index: u32,
    pub count: u32,
    pub data: String,
}
