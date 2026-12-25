use crate::{PoolWait, RunLease, TokenUsage};
use serde::{Deserialize, Serialize};

/// Ephemeral progress only. Durable run state and journal history are authoritative.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnPreview {
    pub lease: RunLease,
    pub stream_id: String,
    /// Monotonic across the whole executor attempt, including stream changes.
    pub revision: u64,
    pub phase: TurnPhase,
    /// Whether this run accepts immediate steering while generating.
    /// Mail-only answer runs and older daemons leave Escape as pause.
    #[serde(default)]
    pub steerable: bool,
    /// Calls whose result was committed in this lease, across all streams.
    /// Absent on older daemons. A retry by itself advances no tool boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_tools: Option<u64>,
    /// Whether this request reports cached tokens separately from input.
    /// The next model preference can change while a reply is in flight.
    /// Absent before generation and on older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_apart: Option<bool>,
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
    /// What a turn in [`TurnPhase::WaitingForModel`] waits for, once it has
    /// waited a moment, or `None`. Any other phase clears it. Older daemons
    /// omit it, and older clients ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<TurnWait>,
    /// UTF-8 transcript bytes covered by accepted summary chunks during
    /// automatic compaction. Excludes rejected attempts. No total is implied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarized_bytes: Option<u64>,
    /// Live only, while the managed engine reads this stream's input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill: Option<PreviewPrefill>,
}

/// A snapshot before the first generated output. Counts include the
/// cached prefix and never contribute to the stream's usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewPrefill {
    pub processed: u64,
    pub total: u64,
    pub updated_at: crate::TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_seconds: Option<u64>,
}

/// What holds a turn before its model request is sent. A daemon names a
/// wait only after it has lasted [`TURN_WAIT_GRACE_MS`], so a request that
/// passes at once never shows one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnWait {
    /// The managed engine is starting, restarting or measuring, and the
    /// request waits for it to take requests again.
    Engine,
    /// `ahead` counts requests still waiting with an earlier queue rank.
    /// A pool may admit a later request first when only that one fits.
    Queued {
        ahead: u32,
        /// A constraint on this request, when the pool can identify one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waiting_for: Option<PoolWait>,
    },
    /// The engine loads the model, or waits for the GPU memory a load
    /// needs, before the request is sent. `EngineStatus::gpu_wait` says
    /// which while it waits for the GPU.
    Model,
    /// The pipe is checking the local Codex version, including any
    /// required offline calibration, before starting the turn.
    CodexCalibration,
    /// A wait from a newer daemon. Never written.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl TurnWait {
    /// Queue position when the route has no pool constraint to report.
    pub const fn queued(ahead: u32) -> Self {
        Self::Queued {
            ahead,
            waiting_for: None,
        }
    }
}

/// The attached turn's queue position and any known reason for waiting.
pub fn queue_wait_label(ahead: u32, waiting_for: Option<PoolWait>) -> String {
    let position = match ahead {
        0 => "Queued".to_owned(),
        _ => format!("Queued ({ahead} ahead)"),
    };
    match waiting_for {
        Some(reason) => format!("{position} · waiting for {}", reason.description()),
        None => position,
    }
}

/// How long a turn waits before its preview names the wait: shorter waits
/// pass unseen, so a request that is admitted at once publishes no
/// preview for it.
pub const TURN_WAIT_GRACE_MS: u64 = 250;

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
