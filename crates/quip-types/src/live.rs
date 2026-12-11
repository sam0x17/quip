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
    /// Bytes dropped from the front of `text` since this stream began, so
    /// `text` covers bytes `text_offset..text_offset + text.len()` of the
    /// stream's text. A new `stream_id` starts at 0. Older daemons omit it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub text_offset: u64,
    /// As `text_offset`, for `thinking`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub thinking_offset: u64,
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
    /// As [`TurnPreview::text_offset`], for `arguments` as the model streams
    /// them in [`TurnPhase::Generating`]. Once a call starts, `tools` holds
    /// only that call, as index 0 with a prefix of its parsed arguments
    /// re-encoded and offset 0, until the next call starts or the stream
    /// ends. That entry continues no streamed tail, so take no deltas from it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub arguments_offset: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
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
