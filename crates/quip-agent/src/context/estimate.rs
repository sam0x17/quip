//! Token estimates of a request on one model.

use super::{NativeProjection, SystemState, counters};
use crate::compaction::{
    CompactionPolicy, ContextCosts, EstimateMethod, FixedContextCosts, TokenEstimate,
    estimate_messages_for_context,
};
use quip_models::wire::anthropic::memory::SealMemory;
use quip_types::{Message, Role, TokenCounter};
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::sync::{Arc, Mutex};

/// Estimates the tokens a request occupies on one model.
///
/// The executor's compaction trigger and capacity check, `plan_compaction`'s
/// threshold test, retention sizing and summary check, and the fixed prompt
/// costs all use the route's estimator, so a model whose tokenizer differs
/// from the local one is not compacted on another model's counts. An exact
/// count from the backend is not an estimate: when the provider counts
/// tokens, the executor uses its count instead of
/// [`request_tokens`](Self::request_tokens).
pub trait ContextEstimator: Send + Sync {
    /// Tokens the projection's request occupies before output: every message
    /// plus each cost in `costs`.
    fn request_tokens(&self, projection: &NativeProjection, costs: &ContextCosts) -> TokenEstimate;

    /// Tokens for one message on its own, without the images it carries,
    /// which [`ContextCosts::message_images`] charges.
    fn message_tokens(&self, message: &Message) -> u64;

    /// Tokens for several messages, each counted on its own.
    fn messages_tokens(&self, messages: &[Message]) -> u64 {
        messages
            .iter()
            .map(|message| self.message_tokens(message))
            .fold(0_u64, u64::saturating_add)
    }

    /// The system prompt and tool schemas of `system`. Image and other
    /// costs are zero.
    fn fixed_costs(&self, system: &SystemState) -> FixedContextCosts;
}

/// The local models' estimate: serialized UTF-8 bytes plus one eighth, with
/// thinking counted only when the request replays it. Sealed thinking is
/// never counted, because a local request leaves it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalEstimator {
    pub replay_thinking: bool,
}

impl LocalEstimator {
    /// Counts replayed thinking, as every policy does unless the request
    /// drops thinking from history.
    pub const REPLAY: Self = Self::new(true);
    pub const WITHOUT_THINKING: Self = Self::new(false);

    pub const fn new(replay_thinking: bool) -> Self {
        Self { replay_thinking }
    }

    /// The estimator a policy's thinking replay implies. It is borrowed from
    /// a constant, so a plan can keep it as long as it needs.
    pub fn for_policy(policy: CompactionPolicy) -> &'static Self {
        if policy.replay_thinking {
            &Self::REPLAY
        } else {
            &Self::WITHOUT_THINKING
        }
    }
}

impl ContextEstimator for LocalEstimator {
    fn request_tokens(&self, projection: &NativeProjection, costs: &ContextCosts) -> TokenEstimate {
        TokenEstimate::new(
            self.messages_tokens(&projection.messages)
                .saturating_add(costs.total()),
        )
    }

    fn message_tokens(&self, message: &Message) -> u64 {
        estimate_messages_for_context(std::slice::from_ref(message), self.replay_thinking).tokens
    }

    fn fixed_costs(&self, system: &SystemState) -> FixedContextCosts {
        FixedContextCosts::from_system(system, 0, 0)
    }
}

/// One chat's estimate state for its external models, kept in memory and
/// shared by every route the chat takes: the last request estimated and the
/// chat's rejected seals. A restarted daemon starts without it, so the first
/// request of each chat after a restart has no anchor (EP §5.5).
#[derive(Debug, Default)]
pub struct ExternalChatState {
    last_request: Mutex<Option<RequestPrint>>,
    seals: Arc<SealMemory>,
}

impl ExternalChatState {
    /// The seals this chat's endpoint rejected, which its Claude routes
    /// share.
    pub fn seals(&self) -> &Arc<SealMemory> {
        &self.seals
    }

    fn last_request(&self) -> std::sync::MutexGuard<'_, Option<RequestPrint>> {
        self.last_request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// What a usage anchor must match: the request this chat last estimated.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RequestPrint {
    model: String,
    seal_epoch: u64,
    messages: usize,
    // The clock and optional request hints live outside the projection.
    suffix_budget: u64,
    digest: u64,
}

/// The estimate for a model an external provider serves (EP §5.5).
///
/// The anchor is the reply to the last request this chat estimated: the
/// assistant message right after that request's messages, from the same
/// model, with usage. It counts only while the system prompt, the tools and
/// every earlier message are unchanged (no compaction, branch move or
/// context edit since) and no seal was rejected in between. The estimate is
/// then that usage (input, cache reads and writes, and output) plus the
/// counter over the messages after it. Without an anchor it is the counter
/// over the whole request, and the executor asks the endpoint for a count
/// when it offers one. Interrupted replies are never projected, so never
/// anchor.
#[derive(Clone, Debug)]
pub struct ExternalEstimator {
    model: String,
    counter: TokenCounter,
    state: Arc<ExternalChatState>,
}

impl ExternalEstimator {
    /// `model` is the id the route's messages carry, such as
    /// `claude/claude-opus-5-5`.
    pub fn new(
        model: impl Into<String>,
        counter: TokenCounter,
        state: Arc<ExternalChatState>,
    ) -> Self {
        Self {
            model: model.into(),
            counter,
            state,
        }
    }

    fn print(
        &self,
        projection: &NativeProjection,
        messages: usize,
        costs: &ContextCosts,
    ) -> RequestPrint {
        let mut hasher = DigestWriter(DefaultHasher::new());
        // Serializing to a hasher cannot fail for these types; a failure
        // only makes the digest differ, which drops the anchor.
        let _ = serde_json::to_writer(&mut hasher, &projection.system);
        let _ = serde_json::to_writer(&mut hasher, &projection.messages[..messages]);
        RequestPrint {
            model: self.model.clone(),
            seal_epoch: self.state.seals.epoch(),
            messages,
            suffix_budget: costs.fixed.other,
            digest: hasher.0.finish(),
        }
    }

    fn anchored(&self, projection: &NativeProjection, costs: &ContextCosts) -> Option<u64> {
        let last = self.state.last_request().clone()?;
        let reply = projection.messages.get(last.messages)?;
        let usage = reply.usage.as_ref()?;
        let total = usage
            .input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
            .saturating_add(usage.output);
        if reply.role != Role::Assistant
            || reply.model.as_deref() != Some(self.model.as_str())
            || total == 0
            || last != self.print(projection, last.messages, costs)
        {
            return None;
        }
        let after = last.messages + 1;
        let images = costs
            .message_images
            .get(after..)
            .unwrap_or_default()
            .iter()
            .fold(0_u64, |sum, tokens| sum.saturating_add(*tokens));
        Some(
            total
                .saturating_add(self.messages_tokens(&projection.messages[after..]))
                .saturating_add(images),
        )
    }
}

impl ContextEstimator for ExternalEstimator {
    fn request_tokens(&self, projection: &NativeProjection, costs: &ContextCosts) -> TokenEstimate {
        let anchored = self.anchored(projection, costs);
        // The last estimate before a request is sent is that request's, so
        // its reply anchors the next one.
        *self.state.last_request() = Some(self.print(projection, projection.messages.len(), costs));
        match anchored {
            Some(tokens) => TokenEstimate::with_method(tokens, EstimateMethod::Anchored),
            None => TokenEstimate::with_method(
                self.messages_tokens(&projection.messages)
                    .saturating_add(costs.total()),
                EstimateMethod::Counter,
            ),
        }
    }

    fn message_tokens(&self, message: &Message) -> u64 {
        counters::count_message(self.counter, message)
    }

    fn fixed_costs(&self, system: &SystemState) -> FixedContextCosts {
        FixedContextCosts::from_system_counted(system, self.counter)
    }
}

struct DigestWriter(DefaultHasher);

impl std::io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
