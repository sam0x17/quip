use quip_types::{BlobRef, ContentBlock};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A model-visible result plus structured information for the runtime and UI.
/// `full_output` also appears as a Resource block when the display is truncated.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output: Option<BlobRef>,
    #[serde(default)]
    pub structured_content: Value,
}

impl ToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::text(text)],
            is_error: false,
            full_output: None,
            structured_content: Value::Null,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// Admission was refused before any external effect.
    #[error("{0}")]
    Refused(String),
    #[error("invalid tool input: {0}")]
    Invalid(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("tool was cancelled before completion")]
    Cancelled,
    #[error("tool output storage failed: {0}")]
    Artifact(String),
    #[error("tool effect requires reconciliation: {0}")]
    Uncertain(String),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    pub path: Option<String>,
    pub blob: Option<BlobRef>,
    pub offset: Option<u64>,
    pub limit: Option<usize>,
    /// Raw byte ranges are useful for giant lines and non-UTF-8 output.
    pub byte_offset: Option<u64>,
    pub byte_limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteArgs {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditArgs {
    pub path: String,
    pub edits: Vec<EditReplacement>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditReplacement {
    #[serde(rename = "oldText")]
    pub old_text: String,
    #[serde(rename = "newText")]
    pub new_text: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BashArgs {
    pub command: String,
    /// Seconds, including fractional seconds. Omit to wait until completion or cancellation.
    pub timeout: Option<f64>,
    /// Ask the runtime to supervise this call as a background job.
    #[serde(default)]
    pub background: bool,
    /// Label the command's output as monitor events. Requires a job host.
    pub monitor: Option<String>,
    /// Run the monitored check immediately and again on this cadence.
    pub every_seconds: Option<u32>,
    /// Request commentary on every monitor reading, including unchanged ones.
    #[serde(default)]
    pub report_each: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrepArgs {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
    #[serde(default, rename = "ignoreCase")]
    pub ignore_case: bool,
    #[serde(default)]
    pub literal: bool,
    pub context: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindArgs {
    pub pattern: String,
    pub path: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LsArgs {
    pub path: Option<String>,
    pub limit: Option<usize>,
}
