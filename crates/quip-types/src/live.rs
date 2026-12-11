use crate::{RunLease, TokenUsage};
use serde::{Deserialize, Serialize};

/// Ephemeral progress only. Durable run state and journal history are authoritative.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnPreview {
    pub lease: RunLease,
    pub stream_id: String,
    /// Monotonic across the whole executor attempt, including stream changes.
    pub revision: u64,
    pub phase: TurnPhase,
    pub text: String,
    pub thinking: String,
    pub tools: Vec<PreviewToolCall>,
    pub usage: TokenUsage,
    pub truncated: bool,
    /// One-time notices for the user, such as the Codex pipe's first-use
    /// notice (CP §3.4), in order, kept for the whole attempt. Clients show
    /// each once; none blocks the turn. Older daemons omit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewToolCall {
    pub index: u32,
    pub call_id: String,
    pub name: String,
    /// A partial argument string; never executable tool-call arguments.
    pub arguments: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    WaitingForModel,
    CountingTokens,
    Generating,
    Compacting,
    ExecutingTool,
    Completed,
    Paused,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCursor {
    pub stream_id: String,
    pub revision: u64,
}
