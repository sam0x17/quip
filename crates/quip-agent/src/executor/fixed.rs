//! The engine's count of the system prompt and tool schemas, which no
//! compaction removes.
//!
//! Without a count they are estimated ([`FixedContextCosts::from_system`]).
//! Where the engine counts tokens, they are counted only when the estimate
//! matters: before a request whose estimate is above
//! [`MEASURED_SYSTEM_TOKENS`](crate::compaction::MEASURED_SYSTEM_TOKENS),
//! before the executor or `/compact` plans a compaction, and before the
//! executor refuses a chat whose estimate leaves no room for a summary. Each
//! count is kept in the daemon's [`SystemTokenCache`], keyed by everything
//! the count depends on, so a fixed prompt is counted once, never once per
//! request. A failed count is not sent again for
//! [`SYSTEM_COUNT_RETRY_AFTER`](crate::compaction::SYSTEM_COUNT_RETRY_AFTER);
//! the requests meanwhile charge the estimate.
//!
//! Only a local engine counts here. A model a Claude or Codex endpoint serves
//! keeps its own estimate, from its route's estimator (EP §5.5).

use super::{browser::is_browser_tool, *};
use crate::compaction::{ConfiguredPrompt, SYSTEM_COUNT_USER_MESSAGE, SystemKey};
use crate::context::{SectionUnavailable, SystemState};
use quip_models::{RequestMessage, UserContent};
use std::time::Instant;

/// What the engine counts for a projection's fixed costs: the system prompt
/// and tools as its next request sends them, beside the one-space user
/// message [`SYSTEM_COUNT_USER_MESSAGE`].
pub(super) struct FixedPrompt {
    request: CompletionRequest,
    key: SystemKey,
    configured: ConfiguredPrompt,
}

impl FixedPrompt {
    /// `model` is the chat model the request serves. It keys the count with
    /// the prompt, the tools, the provider's protocol and the request's
    /// reasoning level and output limit. A blob section whose text `system`
    /// has not read is read from `blobs`.
    pub(super) fn new(
        provider: &ModelProvider,
        model: &str,
        system: &SystemState,
        options: &RequestOptions,
        blobs: &BlobStore,
    ) -> Result<Self, SectionUnavailable> {
        // As `bridge::prepare_request` renders the system message.
        let prompt = system.render_prompt(blobs)?;
        let protocol = match provider {
            ModelProvider::OpenAiChat(provider) => format!("{:?}", provider.profile().protocol),
            // Never counted (see `count_fixed`); the key only has to differ
            // from a local engine's.
            ModelProvider::Anthropic(_) => "anthropic".into(),
            ModelProvider::Responses(_) => "responses".into(),
            ModelProvider::CodexPipe(_) => "codex_pipe".into(),
            ModelProvider::ClaudeSession(_) => "claude_session".into(),
        };
        let settings = format!(
            "{protocol}\n{:?}\n{}",
            options.reasoning,
            options.max_output_tokens.unwrap_or(0)
        );
        let key = SystemKey::with_settings(model, system, &settings);
        let mut messages = Vec::with_capacity(2);
        if !prompt.is_empty() {
            messages.push(RequestMessage::system(prompt));
        }
        // A request needs a user message with text; one space is about a
        // token, which only adds to the count.
        messages.push(RequestMessage::User {
            content: vec![UserContent::Text(SYSTEM_COUNT_USER_MESSAGE.into())],
        });
        Ok(Self {
            request: CompletionRequest {
                messages,
                tools: system.tools.clone(),
                reasoning: options.reasoning,
                sampling: None,
                max_output_tokens: options.max_output_tokens,
                id_slot: None,
                ignore_eos: false,
            },
            key,
            configured: ConfiguredPrompt::of(system),
        })
    }

    /// The count `cache` keeps for this prompt.
    pub(super) fn cached(&self, cache: &SystemTokenCache) -> Option<u64> {
        cache.get(&self.key)
    }

    /// Whether counting this prompt can be tried now: the provider counts
    /// tokens and no count of it failed recently.
    fn countable(&self, cache: &SystemTokenCache, provider: &ModelProvider) -> bool {
        provider.supports_token_counting() && !cache.failed_recently(&self.key, Instant::now())
    }

    /// Count this prompt with `provider` and keep the count in `cache`, or
    /// remember that counting it failed. The count is a
    /// [`CountTokens`](perf::Kind::CountTokens) span.
    async fn count(
        &self,
        cache: &SystemTokenCache,
        provider: &ModelProvider,
        pool: Option<&dyn PoolAdmission>,
    ) -> FixedCount {
        // Only an actual tokenizer call owns a count. A stop or revocation
        // drops the pending future and the lease, as for a whole request.
        if let Some(pool) = pool {
            pool.begin_count();
        }
        let mut counted = perf::timed_with(
            perf::Kind::CountTokens,
            || provider.count_tokens(&self.request),
            |count| count.input_tokens,
        )
        .await;
        if let Some(pool) = pool {
            pool.end_count(counted.as_mut().err());
        }
        match counted {
            Ok(count) => {
                cache.insert(self.key.clone(), self.configured, count.input_tokens);
                FixedCount::Counted(count.input_tokens)
            }
            // Leave the replacement route free to count immediately.
            // Only the gate can prove that reassignment is safe.
            Err(error) if error.kind == ErrorKind::Cancelled => {
                if pool.is_some() {
                    FixedCount::Refused
                } else {
                    FixedCount::Unavailable
                }
            }
            Err(_) => {
                cache.insert_failure(self.key.clone(), Instant::now());
                FixedCount::Unavailable
            }
        }
    }
}

/// What counting a request's system prompt and tools needs outside a turn,
/// such as for a manual compaction.
#[derive(Clone, Copy)]
pub struct SystemCount<'a> {
    pub cache: &'a SystemTokenCache,
    pub provider: &'a ModelProvider,
    /// The chat model of the request, which keys the count.
    pub model: &'a str,
    /// The request's options, so the count uses its reasoning level and
    /// output limit.
    pub options: &'a RequestOptions,
    /// Where the prompt's blob sections are stored.
    pub blobs: &'a BlobStore,
}

/// Replace the estimated system prompt and tool schemas in `costs` with the
/// engine's count before a compaction outside a turn, such as `/compact`,
/// as a turn counts them before it compacts: the cached count when there is
/// one, otherwise a new count where the provider counts tokens and no count
/// of this prompt failed recently. A failed count keeps the estimate.
pub async fn measure_system_costs(
    costs: &mut ContextCosts,
    system: &SystemState,
    count: SystemCount<'_>,
) {
    // Without a pooled assignment a failed count always keeps the estimate.
    let _ = measure_system_costs_with_pool(costs, system, count, None).await;
}

/// Count the fixed prompt under the manual summary's existing admission.
/// Return a cancelled count to the route owner before planning a checkpoint.
pub async fn measure_system_costs_with_pool(
    costs: &mut ContextCosts,
    system: &SystemState,
    count: SystemCount<'_>,
    pool: Option<&dyn PoolAdmission>,
) -> Result<(), compaction::CompactionError> {
    // A manual summary has no turn or terminal review. Its saved catalog
    // can still contain definitions offered during an earlier turn.
    let selected = secret::RequestSystem::new(system, None);
    // A prompt whose blob sections cannot be read is not counted; the
    // caller reads them first and reports that.
    let Ok(prompt) = FixedPrompt::new(
        count.provider,
        count.model,
        selected.get(system),
        count.options,
        count.blobs,
    ) else {
        return Ok(());
    };
    if let Some(tokens) = prompt.cached(count.cache) {
        costs.count_system(tokens);
    } else if prompt.countable(count.cache, count.provider) {
        match prompt.count(count.cache, count.provider, pool).await {
            FixedCount::Counted(tokens) => costs.count_system(tokens),
            FixedCount::Unavailable => {}
            FixedCount::Refused | FixedCount::Cancelled | FixedCount::Revoked => {
                return Err(compaction::CompactionError::Cancelled);
            }
        }
    }
    Ok(())
}

/// How counting a fixed prompt ended.
pub(super) enum FixedCount {
    Counted(u64),
    /// The engine does not count tokens, or this count failed now or
    /// recently. The estimate stays, so a failed count never fails the turn.
    Unavailable,
    /// The provider cancelled an admitted count. Check for a route ticket.
    Refused,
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
        pool: Option<&dyn PoolAdmission>,
        (cancellation, revoked): (&Cancellation, Option<&Cancellation>),
    ) -> FixedCount {
        // A registration can change what this chat is allowed to send.
        // Neither count nor cache that variant under the public system key.
        if crate::redact::ActiveRevision::read(self.secrets.as_deref())
            .is_none_or(|revision| revision.entries != 0)
        {
            return FixedCount::Unavailable;
        }
        if let Some(tokens) = prompt.cached(&self.system_tokens) {
            return FixedCount::Counted(tokens);
        }
        if !prompt.countable(&self.system_tokens, provider) {
            return FixedCount::Unavailable;
        }
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => FixedCount::Cancelled,
            _ = wait_for_engine_revoke(revoked) => FixedCount::Revoked,
            count = prompt.count(&self.system_tokens, provider, pool) => count,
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
