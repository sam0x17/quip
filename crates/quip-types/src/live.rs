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
    /// While `phase` is `WaitingForSettings`: what in `settings.toml`
    /// cannot be read, by key or line, never a value. In another phase:
    /// what this build cannot read in it, so the turn works with what the
    /// rest allows and a widening waits until it is fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_keys: Option<String>,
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
    /// The turn waits, holding no inference slot, until `settings.toml`
    /// can be read again.
    WaitingForSettings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewCursor {
    pub stream_id: String,
    pub revision: u64,
}
