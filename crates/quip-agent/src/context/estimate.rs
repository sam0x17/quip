//! Token estimates of a request on one model.

use super::{NativeProjection, SystemState};
use crate::compaction::{
    CompactionPolicy, ContextCosts, FixedContextCosts, TokenEstimate, estimate_messages_for_context,
};
use quip_types::Message;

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
