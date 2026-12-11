//! The engine's count of the system prompt and tool schemas, which no
//! compaction removes.
//!
//! Without a count they are estimated ([`FixedContextCosts::from_system`]).
//! Where the engine counts tokens, the executor counts them only when the
//! estimate matters: before it plans a compaction, and before it refuses a
//! chat whose estimate leaves no room for a summary. Each count is kept for
//! the daemon's lifetime, keyed by everything the count depends on, so a
//! fixed prompt is counted once, never once per request.
//!
//! Only a local engine counts here. A model a Claude or Codex endpoint serves
//! keeps its own estimate, from its route's estimator (EP §5.5).

use super::{browser::is_browser_tool, *};
use crate::context::SystemState;
use quip_models::{RequestMessage, UserContent};
use sha2::{Digest, Sha256};
use std::sync::{Mutex, PoisonError};

/// The engine's counts of fixed prompts, shared by the runs of one daemon.
#[derive(Clone, Debug, Default)]
pub struct FixedPromptCounts(Arc<Mutex<HashMap<[u8; 32], u64>>>);

impl FixedPromptCounts {
    /// Distinct fixed prompts kept at once. Past it the cache starts over.
    const LIMIT: usize = 256;

    pub(super) fn get(&self, prompt: &FixedPrompt) -> Option<u64> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&prompt.key)
            .copied()
    }

    fn insert(&self, prompt: &FixedPrompt, tokens: u64) {
        let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if counts.len() >= Self::LIMIT && !counts.contains_key(&prompt.key) {
            counts.clear();
        }
        counts.insert(prompt.key, tokens);
    }
}

/// What the engine counts for a projection's fixed costs: the system prompt
/// and tools as its next request sends them, beside a one-space user message.
pub(super) struct FixedPrompt {
    request: CompletionRequest,
    key: [u8; 32],
}

impl FixedPrompt {
    pub(super) fn new(
        provider: &ModelProvider,
        system: &SystemState,
        options: &RequestOptions,
    ) -> Self {
        // As `bridge::prepare_request` renders the system message.
        let prompt = system.render_prompt();
        let mut digest = Sha256::new();
        let mut field = |bytes: &[u8]| {
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        };
        field(provider.model().as_bytes());
        let protocol = match provider {
            ModelProvider::OpenAiChat(provider) => format!("{:?}", provider.profile().protocol),
            // Never counted (see `count_fixed`); the key only has to differ
            // from a local engine's.
            ModelProvider::Anthropic(_) => "anthropic".into(),
            ModelProvider::Responses(_) => "responses".into(),
        };
        field(protocol.as_bytes());
        field(format!("{:?}", options.reasoning).as_bytes());
        field(&options.max_output_tokens.unwrap_or(0).to_le_bytes());
        field(prompt.as_bytes());
        for tool in &system.tools {
            field(tool.name.as_bytes());
            field(tool.description.as_bytes());
            field(tool.parameters.to_string().as_bytes());
        }
        let key = digest.finalize().into();
        let mut messages = Vec::with_capacity(2);
        if !prompt.is_empty() {
            messages.push(RequestMessage::system(prompt));
        }
        // A request needs a user message with text; one space is about a
        // token, which only adds to the count.
        messages.push(RequestMessage::User {
            content: vec![UserContent::Text(" ".into())],
        });
        Self {
            request: CompletionRequest {
                messages,
                tools: system.tools.clone(),
                reasoning: options.reasoning,
                sampling: None,
                max_output_tokens: options.max_output_tokens,
            },
            key,
        }
    }
}

/// How counting a fixed prompt ended.
pub(super) enum FixedCount {
    Counted(u64),
    /// The engine does not count tokens, or this count failed. The estimate
    /// stays, so a failed count never fails the turn.
    Unavailable,
    Cancelled,
    Revoked,
}

impl Executor {
    /// The engine's count of `prompt`, from the cache or, when the provider
    /// counts tokens, from the engine. The caller holds the inference
    /// permit, which counting shares with generation. A hosted provider
    /// never counts every request, so its estimate stays.
    pub(super) async fn count_fixed(
        &self,
        provider: &ModelProvider,
        prompt: &FixedPrompt,
        (cancellation, revoked): (&Cancellation, Option<&Cancellation>),
    ) -> FixedCount {
        if let Some(tokens) = self.fixed_counts.get(prompt) {
            return FixedCount::Counted(tokens);
        }
        if !provider.supports_token_counting() {
            return FixedCount::Unavailable;
        }
        let count = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return FixedCount::Cancelled,
            _ = wait_for_engine_revoke(revoked) => return FixedCount::Revoked,
            count = perf::timed_with(
                perf::Kind::CountTokens,
                || provider.count_tokens(&prompt.request),
                |count| count.input_tokens,
            ) => count,
        };
        match count {
            Ok(count) => {
                self.fixed_counts.insert(prompt, count.input_tokens);
                FixedCount::Counted(count.input_tokens)
            }
            Err(_) => FixedCount::Unavailable,
        }
    }

    /// `reason`, from [`CompactionPolicy::ceiling_shortfall`] or
    /// [`CompactionPolicy::choice_shortfall`], with what else would let the
    /// chat run: turning off the browser when its tools are part of the
    /// cost, and, for the executor's own `local` model, a tokenizer when
    /// the costs are estimates. An external model's costs come from its
    /// route's estimator, which a tokenizer endpoint does not change.
    pub(super) fn fixed_shortfall_reason(
        &self,
        mut reason: String,
        system: &SystemState,
        fixed: FixedContextCosts,
        (counted, local): (bool, bool),
    ) -> String {
        let browser = system
            .tools
            .iter()
            .filter(|tool| is_browser_tool(&tool.name))
            .collect::<Vec<_>>();
        if !browser.is_empty() {
            let estimated = compaction::tool_schema_tokens(browser.iter().copied());
            let tokens = if counted || !local {
                // The count, or an external model's estimate, covers every
                // tool; the browser's part is its share of the local
                // estimate.
                compaction::share(
                    estimated,
                    compaction::tool_schema_tokens(&system.tools),
                    fixed.tool_schemas,
                )
            } else {
                estimated
            };
            reason.push_str(&format!(
                ", or turn off the Lightpanda browser in /settings or with `quip settings set \
                 lightpanda false`; its tool schemas take about {tokens} of those tokens"
            ));
        }
        if !counted && local {
            reason.push_str(
                ". These costs are estimates: with a tokenizer endpoint for the model \
                 (`tokenizer_endpoint` under [execution]), Quip counts them exactly",
            );
        }
        reason
    }
}
