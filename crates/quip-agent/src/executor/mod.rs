//! Journal-backed turns. A successful StartTool receipt is the only authority
//! to dispatch an effect; a historical receipt never launches it again.

mod browser;
mod coordinated;
mod journal;
mod mail;
mod model;
mod output;
mod preview;
mod retry;
mod skills;
mod tools;

pub use browser::{
    ExternalToolFuture, ExternalToolFuture as BrowserFuture, ExternalTools,
    ExternalTools as BrowserTools,
};
pub use coordinated::{
    AgentFollowUpArgs, AgentListArgs, AgentTargetArgs, CoordinatedCall, CoordinatedFuture,
    CoordinatedResult, CoordinatedTools, coordinated_tool_definitions,
};
pub use journal::load_context;
use model::{Compacted, has_partial, is_capacity};
pub use model::{
    ImageSizes, SystemCount, blocked_image_costs, context_costs, measure_system_costs,
};
use preview::Progress;
pub use preview::{
    MAX_PREVIEW_TOOLS, PREVIEW_ARGUMENT_BYTES, PREVIEW_TEXT_BYTES, PREVIEW_THINKING_BYTES,
    TurnObserver,
};
use retry::{Decision, ModelFailure, RequestRetry, decide};
pub use retry::{RETRY_CANCELLED_REASON, RetryClock, RetryPolicy};
use tools::pending_calls;

use crate::{
    bridge::{self, InTurnSummarizer, RequestOptions, StoredArtifacts},
    compaction::{
        self, CompactionError, CompactionPolicy, CompactionReason, ContextCosts, FixedContextCosts,
        SystemTokenCache,
    },
    context::{
        CUSTOM_PROMPT_SECTION, NativeProjection, ProjectionBuilder, SYSTEM_OVERRIDE_SECTION,
    },
};
use quip_models::{
    AssistantResponse, CompletionRequest, ErrorKind, ModelError, OpenAiProvider, PartialResponse,
    vision::{ImageDimensions, ImageTokenProfile},
};
use quip_store::{BlobStore, CommandDisposition, CommandExecution, StoreError};
use quip_tools::{
    ToolError, ToolResult,
    native::{Cancellation, NativeTools, ObserverFuture, ProcessObserver, ToolContext},
};
use quip_types::*;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::Arc,
};
use tokio::sync::Semaphore;

/// The reason a run blocks when its context needs compaction and automatic
/// compaction is off, as Pi stops with `compaction.enabled = false`.
pub const AUTO_COMPACTION_OFF_REASON: &str = "Context exceeds the model's capacity and auto-compaction is off. Run /compact, or turn on Auto-compact in /pi-settings.";

pub type JournalFuture<'a, T> = Pin<Box<dyn Future<Output = quip_store::Result<T>> + Send + 'a>>;

/// Implemented by the daemon's journal worker; no SQLite guard crosses an await.
pub trait Journal: Send + Sync {
    fn advance_input(
        &self,
        lease: RunLease,
        final_response: bool,
    ) -> JournalFuture<'_, quip_store::InputAdvance>;
    fn execute_with_disposition(
        &self,
        request: CommandRequest,
    ) -> JournalFuture<'_, CommandExecution>;
    fn get_session(&self, id: SessionId) -> JournalFuture<'_, Session>;
    fn get_branch(&self, id: BranchId) -> JournalFuture<'_, Branch>;
    fn get_run(&self, id: RunId) -> JournalFuture<'_, Run>;
    fn get_tool(&self, id: ToolInvocationId) -> JournalFuture<'_, ToolInvocation>;
    fn read_branch(
        &self,
        id: BranchId,
        before: Option<NodeId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ConversationNode>>;
    fn list_run_tools(
        &self,
        id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ToolInvocation>>;
    fn pending_agent_context(
        &self,
        _id: SessionId,
        _limit: u32,
    ) -> JournalFuture<'_, (MailboxCursor, Vec<AgentInboxItem>)> {
        Box::pin(async { Ok((MailboxCursor::default(), Vec::new())) })
    }
}

/// Lets the engine track work from the moment an executor enters its inference
/// queue until the current model operation settles. Rejections are journaled.
pub trait InferenceGate: Send + Sync {
    fn acquire(&self) -> Result<Box<dyn Send>, String>;

    /// Recheck host conditions after waiting for an inference slot.
    fn check_dispatch(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

/// Managed routes are selected again when execution returns from a tool group.
/// Any leases retained by the route belong to one backend generation.
pub struct InferenceRoute {
    pub provider: OpenAiProvider,
    pub permit: Arc<Semaphore>,
    pub gate: Option<Arc<dyn InferenceGate>>,
    pub reasoning: Option<ReasoningLevel>,
    /// Per-chat context ceiling, bounded by the backend generation profile.
    /// `None` uses the executor's configured maximum.
    pub context_tokens: Option<u64>,
    /// The chat model this route serves, which keys counted system prompt
    /// costs. `None` uses the provider's model name.
    pub model: Option<String>,
    pub revoked: Cancellation,
    pub assignment: Box<dyn Send>,
}

pub type InferenceFuture<'a> =
    Pin<Box<dyn Future<Output = quip_store::Result<Option<InferenceRoute>>> + Send + 'a>>;

pub trait InferenceRouter: Send + Sync {
    fn route(&self, session: SessionId, run: Option<RunId>, private: bool) -> InferenceFuture<'_>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Paused { reason: String },
    Blocked { reason: String },
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error(transparent)]
    Journal(#[from] StoreError),
    #[error("executor invariant: {0}")]
    Invariant(String),
    /// The request cannot fit the model context; the message says what to change.
    #[error("{0}")]
    Context(String),
    #[error("the managed engine was stopped")]
    EngineDisabled,
    #[error("tool worker failed: {0}")]
    Worker(String),
}

/// Assets are shared by all sessions. `tool_context.environment` is a captured
/// environment snapshot, never the daemon's ambient environment at dispatch.
#[derive(Clone)]
pub struct Executor {
    pub journal: Arc<dyn Journal>,
    pub provider: OpenAiProvider,
    pub tools: Arc<NativeTools>,
    pub blobs: Arc<BlobStore>,
    pub admission: Arc<Semaphore>,
    pub inference_gate: Option<Arc<dyn InferenceGate>>,
    pub inference_router: Option<Arc<dyn InferenceRouter>>,
    pub private: bool,
    pub tool_context: ToolContext,
    pub policy: CompactionPolicy,
    pub request_options: RequestOptions,
    pub base_system_prompt: String,
    /// Reconciled as a named section at the start of each accepted execution.
    /// An empty value removes the prior section without changing the base text.
    pub custom_system_prompt: String,
    /// The user's global `SYSTEM.md`, which replaces the chat's base text
    /// through the [`SYSTEM_OVERRIDE_SECTION`] section. Reconciled with the
    /// custom prompt; `None` removes the section and restores the base text.
    pub system_override: Option<String>,
    pub observer: Option<Arc<dyn TurnObserver>>,
    pub skill_catalog: Option<Arc<quip_tools::skills::SkillCatalog>>,
    pub browser: Option<Arc<dyn BrowserTools>>,
    pub mcp: Option<Arc<dyn ExternalTools>>,
    /// Globally configured native extensions, named `ext__<extension>__<tool>`.
    pub extensions: Option<Arc<dyn ExternalTools>>,
    /// Durable upper bound assigned to this chat.
    pub permissions: Option<AgentPermissions>,
    /// Current global ceiling, sampled again immediately before tool dispatch.
    pub permission_ceiling: Option<Arc<dyn Fn() -> AgentPermissions + Send + Sync>>,
    pub coordinated: Option<Arc<dyn CoordinatedTools>>,
    /// Whether to block images, sampled before each model request, so a
    /// changed setting applies to the next one, even within a turn. `true`
    /// sends each image as [`bridge::BLOCKED_IMAGE_TEXT`]. `None` uses
    /// `request_options.block_images`.
    pub image_policy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Sampled at each model failure, so a changed setting applies to the next
    /// one. `None` uses [`RetryPolicy::DISABLED`].
    pub retry_policy: Option<Arc<dyn Fn() -> RetryPolicy + Send + Sync>>,
    /// Waits out retry backoffs. `None` sleeps on Tokio's monotonic clock.
    pub retry_clock: Option<Arc<dyn RetryClock>>,
    /// Counts of large system prompts by the backend's tokenizer, which a
    /// daemon shares between its runs so each prompt is counted once per
    /// model. See [`measure_system_costs`].
    pub system_tokens: SystemTokenCache,
}

pub struct LoadedContext {
    pub branch: Branch,
    pub projection: NativeProjection,
    initialized: bool,
}

enum Generation {
    Complete(AssistantResponse),
    Interrupted {
        partial: PartialResponse,
        error: ModelError,
    },
}

/// How one pass of the generation loop ended.
enum Attempt {
    Generated(Generation),
    /// A summary request of in-turn compaction failed transiently. It leaves
    /// no history node; the retried request plans compaction again.
    Summary(ModelFailure),
}

/// The typed record of a failed model attempt kept as history.
fn attempt_failure(error: &ModelError, retry_attempt: Option<u32>) -> AttemptFailure {
    AttemptFailure {
        message: bound_retry_error(&error.message),
        cause: error.transient,
        retry_attempt,
    }
}

impl Executor {
    pub async fn execute(
        &self,
        lease: RunLease,
        cancellation: Cancellation,
    ) -> Result<TurnOutcome, ExecutorError> {
        self.execute_with_goal_prompt(lease, cancellation, None)
            .await
    }

    pub async fn execute_with_goal_prompt(
        &self,
        lease: RunLease,
        cancellation: Cancellation,
        goal_prompt: Option<&str>,
    ) -> Result<TurnOutcome, ExecutorError> {
        let mut progress = Progress::new(lease, self.observer.clone());
        let result = self
            .execute_inner(lease, cancellation, goal_prompt, &mut progress)
            .await;
        progress.finish(&result);
        result
    }

    async fn execute_inner(
        &self,
        lease: RunLease,
        cancellation: Cancellation,
        goal_prompt: Option<&str>,
        progress: &mut Progress,
    ) -> Result<TurnOutcome, ExecutorError> {
        let run = self.journal.get_run(lease.run_id).await?;
        if run.lease() != lease || run.state != RunState::Running {
            return Err(ExecutorError::Invariant(
                "run is not running under this lease".into(),
            ));
        }
        if run.pause_requested {
            return self.pause(lease, "user requested pause").await;
        }
        let session = self.journal.get_session(run.session_id).await?;
        if session.active_branch != run.branch_id
            || self.tool_context.cwd != std::path::Path::new(&session.cwd)
        {
            return self
                .block(
                    lease,
                    "session branch or captured working directory changed",
                )
                .await;
        }
        if let Err(error) = self.tool_context.validate() {
            return self.block(lease, error.to_string()).await;
        }
        let mut image_sizes = ImageSizes::default();
        let mut initialized_permissions = None;
        let mut skills_refreshed = false;
        let mut mail_staged = false;
        let mut steering_checked = false;
        let mut retry = RequestRetry::default();
        loop {
            if cancellation.is_cancelled() {
                return self.pause(lease, "turn cancelled").await;
            }
            let mut loaded = match self.load_context(run.branch_id).await {
                Ok(context) => context,
                Err(ExecutorError::Invariant(reason)) => return self.block(lease, reason).await,
                Err(error) => return Err(error),
            };
            let permissions = self.current_permissions();
            if !skills_refreshed {
                skills_refreshed = true;
                match self
                    .refresh_loaded_skills(
                        lease,
                        &mut loaded.branch,
                        &loaded.projection,
                        &cancellation,
                    )
                    .await
                {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(ExecutorError::Invariant(reason)) => {
                        return self.block(lease, reason).await;
                    }
                    Err(error) => return Err(error),
                }
                if cancellation.is_cancelled() {
                    return self
                        .pause(lease, "turn cancelled while refreshing skills")
                        .await;
                }
            }
            if initialized_permissions != Some(permissions) {
                let mut patch = if loaded.initialized {
                    SystemPatch::default()
                } else {
                    SystemPatch {
                        text: Some(self.base_system_prompt.clone()),
                        tools_added: self.tools.definitions(),
                        ..SystemPatch::default()
                    }
                };
                self.system_override_patch(&loaded.projection, &mut patch);
                self.custom_prompt_patch(&loaded.projection, &mut patch);
                if serialized_size(&patch, quip_store::MAX_RECORD_BYTES / 2).is_none() {
                    return self
                        .block(
                            lease,
                            "the system prompt exceeds the journal record limit; shorten SYSTEM.md, APPEND_SYSTEM.md, the project instructions or the custom prompt",
                        )
                        .await;
                }
                let previous_goal = loaded
                    .projection
                    .system
                    .sections
                    .iter()
                    .find(|(name, _)| name == "active_goal")
                    .map(|(_, value)| value.as_str());
                if previous_goal != goal_prompt {
                    patch
                        .sections
                        .push(("active_goal".into(), goal_prompt.map(str::to_owned)));
                }
                if let Err(error) =
                    self.skill_index_patch(&loaded.projection, &mut patch, permissions)
                {
                    return self.block(lease, error.to_string()).await;
                }
                self.tool_scope_patch(&loaded.projection, &mut patch, permissions);
                initialized_permissions = Some(permissions);
                if patch != SystemPatch::default() {
                    self.append(lease, &loaded.branch, NodePayload::SystemPatch(patch))
                        .await?;
                    continue;
                }
            }
            let pending = match pending_calls(&loaded.projection) {
                Ok(pending) => pending,
                Err(reason) => return self.block(lease, reason).await,
            };
            let prior_tools = self.inspect_tools(run.id, &pending).await?;
            if let Some(reason) = prior_tools.blocker {
                return self.block(lease, reason).await;
            }
            if !pending.is_empty() {
                for (call_id, name, arguments) in pending {
                    if cancellation.is_cancelled() {
                        return self
                            .pause(lease, "turn cancelled before tool dispatch")
                            .await;
                    }
                    if let Some(outcome) = self
                        .execute_tool(
                            lease,
                            &mut loaded.branch,
                            (call_id.clone(), name, arguments),
                            prior_tools.pending.get(&call_id),
                            cancellation.clone(),
                            progress,
                        )
                        .await?
                    {
                        return Ok(outcome);
                    }
                }
                continue;
            }
            if prior_tools.waiting {
                return self.complete(lease).await;
            }
            if !loaded.projection.issues.is_empty() {
                return self
                    .block(lease, "context contains unresolved projection issues")
                    .await;
            }
            let external_patch = self
                .external_tools_patch(&loaded.projection, &cancellation, permissions)
                .await;
            if cancellation.is_cancelled() {
                return self
                    .pause(lease, "turn cancelled before model dispatch")
                    .await;
            }
            if let Some(patch) = external_patch {
                self.append(lease, &loaded.branch, NodePayload::SystemPatch(patch))
                    .await?;
                continue;
            }
            if !steering_checked {
                steering_checked = true;
                // A user message at the tail may be a queued message appended
                // just before a pause or crash. Give it a response first.
                if loaded
                    .projection
                    .messages
                    .last()
                    .is_some_and(|message| message.role != Role::User)
                    && matches!(
                        self.journal.advance_input(lease, false).await?,
                        quip_store::InputAdvance::Appended
                    )
                {
                    continue;
                }
            }
            if !mail_staged {
                mail_staged = true;
                if self.stage_pending_mail(lease, &loaded.branch).await? {
                    continue;
                }
            }
            progress.phase(TurnPhase::WaitingForModel);
            let route = match &self.inference_router {
                Some(router) => tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        return self.pause(lease, "turn cancelled while waiting for the engine").await;
                    }
                    route = router.route(run.session_id, Some(run.id), self.private) => {
                        match route? {
                            Some(route) => Some(route),
                            None => return self.block(lease, ENGINE_DISABLED_RUN_REASON).await,
                        }
                    }
                },
                None => None,
            };
            let provider = route
                .as_ref()
                .map_or(&self.provider, |route| &route.provider);
            let admission = route
                .as_ref()
                .map_or(&self.admission, |route| &route.permit);
            let gate = route
                .as_ref()
                .map_or(self.inference_gate.as_deref(), |route| {
                    route.gate.as_deref()
                });
            let revoked = route.as_ref().map(|route| &route.revoked);
            let signals = (&cancellation, revoked);
            let inference_lease = match gate.map(|gate| gate.acquire()).transpose() {
                Ok(lease) => lease,
                Err(_) if cancellation.is_cancelled() => {
                    return self
                        .pause(lease, "turn cancelled while waiting for model admission")
                        .await;
                }
                Err(_) if revoked.is_some_and(Cancellation::is_cancelled) => {
                    return self.block(lease, ENGINE_DISABLED_RUN_REASON).await;
                }
                Err(reason) => return self.block(lease, reason).await,
            };
            let slot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    drop(inference_lease);
                    return self.pause(lease, "turn cancelled while waiting for model admission").await;
                }
                _ = wait_for_engine_revoke(revoked) => {
                    return self.block(lease, ENGINE_DISABLED_RUN_REASON).await;
                }
                permit = admission.acquire() => permit.map_err(|_| ExecutorError::Invariant("model admission closed".into()))?,
            };
            let permit = (slot, inference_lease);
            if let Some(gate) = gate {
                let dispatch = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() =>
                        return self.pause(lease, "turn cancelled before model dispatch").await,
                    _ = wait_for_engine_revoke(revoked) =>
                        return self.block(lease, ENGINE_DISABLED_RUN_REASON).await,
                    result = gate.check_dispatch() => result,
                };
                if let Err(reason) = dispatch {
                    return self.block(lease, reason).await;
                }
            }
            let attempt = loop {
                if revoked.is_some_and(Cancellation::is_cancelled) {
                    return self.block(lease, ENGINE_DISABLED_RUN_REASON).await;
                }
                // The route can change between retries, so the ceiling and
                // the fixed prompt costs are recomputed on every pass.
                let mut policy = self.policy;
                policy.replay_thinking = self.request_options.replay_thinking;
                policy = match policy
                    .with_ceiling(route.as_ref().and_then(|route| route.context_tokens))
                {
                    Ok(policy) => policy,
                    Err(error) => {
                        drop(permit);
                        return self.block(lease, error.to_string()).await;
                    }
                };
                // The request and its costs read the setting once per pass.
                let block_images = self.images_blocked();
                let mut costs = if block_images {
                    blocked_image_costs(&loaded.projection)
                } else {
                    context_costs(
                        &loaded.projection,
                        &self.blobs,
                        provider.profile().image_tokens,
                        &mut image_sizes,
                    )
                };
                let mut options = self.request_options.clone();
                options.block_images = block_images;
                if let Some(route) = &route {
                    options.reasoning = route.reasoning;
                }
                options.max_output_tokens =
                    Some(u32::try_from(policy.output_tokens).unwrap_or(u32::MAX));
                // A large system prompt is counted once, under this permit,
                // so compaction plans with what it really costs.
                if costs.fixed.system() > compaction::MEASURED_SYSTEM_TOKENS
                    && provider.supports_token_counting()
                {
                    progress.phase(TurnPhase::CountingTokens);
                    let count = SystemCount {
                        cache: &self.system_tokens,
                        provider,
                        model: route
                            .as_ref()
                            .and_then(|route| route.model.as_deref())
                            .unwrap_or(&provider.profile().model),
                        options: &options,
                    };
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => { drop(permit); return self.pause(lease, "turn cancelled during token counting").await; }
                        _ = wait_for_engine_revoke(revoked) => return self.block(lease, ENGINE_DISABLED_RUN_REASON).await,
                        () = measure_system_costs(&mut costs, &loaded.projection, &self.blobs, count) => {}
                    }
                }
                policy = policy.with_fixed_costs(costs.fixed);
                if let Some(reason) = policy.ceiling_shortfall(self.policy, costs.fixed) {
                    drop(permit);
                    return self.block(lease, reason).await;
                }
                // Only a compaction started this; without automatic
                // compaction an overflow blocks before one begins. The
                // policy is fixed for the whole run, so the last check is
                // defensive: it keeps a policy that turned automatic
                // compaction off between passes from compacting here.
                if retry.compact_first && !retry.recovered_capacity && policy.automatic() {
                    retry.compact_first = false;
                    progress.phase(TurnPhase::Compacting);
                    match self
                        .compact(
                            (lease, provider),
                            &loaded,
                            policy,
                            &costs,
                            CompactionReason::CapacityRecovery,
                            signals,
                        )
                        .await
                    {
                        Ok(Compacted::Committed) => {
                            retry.recovered_capacity = true;
                            loaded = self.load_context(run.branch_id).await?;
                            continue;
                        }
                        // Nothing to remove under this route's ceiling: send
                        // the request, and treat an overflow as usual.
                        Ok(Compacted::Skipped) => {}
                        Ok(Compacted::Transient(failure)) => {
                            retry.compact_first = true;
                            break Attempt::Summary(failure);
                        }
                        Err(error) => {
                            drop(permit);
                            return self.compaction_failure(lease, error, &cancellation).await;
                        }
                    }
                }
                let request =
                    match bridge::prepare_request(&loaded.projection, &self.blobs, &options) {
                        Ok(request) => request,
                        Err(error) => {
                            if matches!(error, bridge::BridgeError::Limit(_))
                                && !retry.recovered_capacity
                            {
                                if !policy.automatic() {
                                    drop(permit);
                                    // Compaction is the advice only where it
                                    // would remove the excess; a newest
                                    // message over the limit blocks with the
                                    // limit, as it does after compaction.
                                    let reason = if self
                                        .compaction_clears_limit(&loaded, policy, &costs, &options)
                                    {
                                        AUTO_COMPACTION_OFF_REASON.to_owned()
                                    } else {
                                        error.to_string()
                                    };
                                    return self.block(lease, reason).await;
                                }
                                progress.phase(TurnPhase::Compacting);
                                match self
                                    .compact(
                                        (lease, provider),
                                        &loaded,
                                        policy,
                                        &costs,
                                        CompactionReason::RequestLimit,
                                        signals,
                                    )
                                    .await
                                {
                                    Ok(Compacted::Committed) => {
                                        retry.recovered_capacity = true;
                                        loaded = self.load_context(run.branch_id).await?;
                                        continue;
                                    }
                                    // Nothing to remove: the request blocks below.
                                    Ok(Compacted::Skipped) => {}
                                    Ok(Compacted::Transient(failure)) => {
                                        break Attempt::Summary(failure);
                                    }
                                    Err(error) => {
                                        drop(permit);
                                        return self
                                            .compaction_failure(lease, error, &cancellation)
                                            .await;
                                    }
                                }
                            }
                            drop(permit);
                            return self.block(lease, error.to_string()).await;
                        }
                    };
                let fallback = compaction::estimate_messages_for_context(
                    &loaded.projection.messages,
                    policy.replay_thinking,
                )
                .tokens
                .saturating_add(costs.total());
                let mut input_tokens = fallback;
                if provider.supports_token_counting() {
                    progress.phase(TurnPhase::CountingTokens);
                    let count = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => { drop(permit); return self.pause(lease, "turn cancelled during token counting").await; }
                        _ = wait_for_engine_revoke(revoked) => return self.block(lease, ENGINE_DISABLED_RUN_REASON).await,
                        count = provider.count_tokens(&request) => count,
                    };
                    match count {
                        Ok(count) => {
                            input_tokens = count.input_tokens;
                            // A smaller real window keeps the overrides.
                            policy = match policy.with_ceiling(count.backend_max_model_len) {
                                Ok(policy) => policy.with_fixed_costs(costs.fixed),
                                Err(error) => {
                                    drop(permit);
                                    return self.block(lease, error.to_string()).await;
                                }
                            };
                        }
                        Err(error) if error.kind == ErrorKind::Unsupported => {}
                        Err(error) if is_capacity(&error) && !retry.recovered_capacity => {
                            if !policy.automatic() {
                                drop(permit);
                                return self
                                    .block(lease, compaction_off_reason(policy, &costs))
                                    .await;
                            }
                            progress.phase(TurnPhase::Compacting);
                            match self
                                .compact(
                                    (lease, provider),
                                    &loaded,
                                    policy,
                                    &costs,
                                    CompactionReason::CapacityRecovery,
                                    signals,
                                )
                                .await
                            {
                                Ok(Compacted::Committed) => {
                                    retry.recovered_capacity = true;
                                    loaded = self.load_context(run.branch_id).await?;
                                    continue;
                                }
                                Ok(Compacted::Skipped) => {}
                                Ok(Compacted::Transient(failure)) => {
                                    break Attempt::Summary(failure);
                                }
                                Err(error) => {
                                    drop(permit);
                                    return self
                                        .compaction_failure(lease, error, &cancellation)
                                        .await;
                                }
                            }
                            drop(permit);
                            return self.block(lease, error.to_string()).await;
                        }
                        // Counting belongs to the request, so any other
                        // failure is a failed attempt without output, kept
                        // and retried or finished as a generation's would be.
                        Err(error) => {
                            break Attempt::Generated(Generation::Interrupted {
                                partial: PartialResponse::default(),
                                error,
                            });
                        }
                    }
                }
                if input_tokens > policy.trigger_tokens()
                    && !retry.recovered_capacity
                    && policy.automatic()
                {
                    let reason = if fallback > policy.trigger_tokens() {
                        CompactionReason::Threshold
                    } else {
                        CompactionReason::CapacityRecovery
                    };
                    progress.phase(TurnPhase::Compacting);
                    match self
                        .compact((lease, provider), &loaded, policy, &costs, reason, signals)
                        .await
                    {
                        Ok(Compacted::Committed) => {
                            retry.recovered_capacity = true;
                            loaded = self.load_context(run.branch_id).await?;
                            continue;
                        }
                        Ok(Compacted::Skipped) => retry.recovered_capacity = true,
                        Ok(Compacted::Transient(failure)) => break Attempt::Summary(failure),
                        Err(error) => {
                            drop(permit);
                            return self.compaction_failure(lease, error, &cancellation).await;
                        }
                    }
                }
                if input_tokens.saturating_add(policy.output_tokens) > policy.context_window {
                    drop(permit);
                    let reason = if policy.automatic() {
                        "context still exceeds model capacity after compaction".to_owned()
                    } else {
                        compaction_off_reason(policy, &costs)
                    };
                    return self.block(lease, reason).await;
                }
                let mut request = request;
                request.max_output_tokens =
                    Some(u32::try_from(policy.output_tokens).unwrap_or(u32::MAX));
                let generation = self
                    .generate(provider, request, &cancellation, revoked, progress)
                    .await;
                if let Generation::Interrupted { partial, error } = &generation
                    && is_capacity(error)
                    && !retry.recovered_capacity
                {
                    if has_partial(partial) {
                        self.persist_partial(
                            lease,
                            &mut loaded.branch,
                            partial,
                            &error.to_string(),
                            Some(attempt_failure(error, None)),
                        )
                        .await?;
                    }
                    if !policy.automatic() {
                        drop(permit);
                        return self
                            .block(lease, compaction_off_reason(policy, &costs))
                            .await;
                    }
                    progress.phase(TurnPhase::Compacting);
                    match self
                        .compact(
                            (lease, provider),
                            &loaded,
                            policy,
                            &costs,
                            CompactionReason::CapacityRecovery,
                            signals,
                        )
                        .await
                    {
                        Ok(Compacted::Committed) => {
                            retry.recovered_capacity = true;
                            loaded = self.load_context(run.branch_id).await?;
                            continue;
                        }
                        Ok(Compacted::Skipped) => {
                            drop(permit);
                            return self.block(lease, error.to_string()).await;
                        }
                        Ok(Compacted::Transient(failure)) => {
                            retry.compact_first = true;
                            break Attempt::Summary(failure);
                        }
                        Err(error) => {
                            drop(permit);
                            return self.compaction_failure(lease, error, &cancellation).await;
                        }
                    }
                }
                break Attempt::Generated(generation);
            };
            drop(permit);
            let (partial, failure) = match attempt {
                Attempt::Generated(Generation::Complete(response)) => {
                    if revoked.is_some_and(Cancellation::is_cancelled) {
                        return self.block(lease, ENGINE_DISABLED_RUN_REASON).await;
                    }
                    let has_tools = !response.tool_calls.is_empty();
                    let mut message =
                        match bridge::assistant_message(response, provider.profile().model.clone())
                        {
                            Ok(message) => message,
                            Err(error) => return self.block(lease, error.to_string()).await,
                        };
                    // Backend call IDs can repeat in later generations. Give
                    // every accepted call a durable identity before execution.
                    for block in &mut message.content {
                        if let ContentBlock::ToolCall { call_id, .. } = block {
                            *call_id = format!("call_{}", ToolInvocationId::new());
                        }
                    }
                    if let Err(error) = self.bound_message(&mut message) {
                        self.persist_rejected_message(
                            lease,
                            &mut loaded.branch,
                            &message,
                            &error.to_string(),
                        )
                        .await?;
                        return self.block(lease, error.to_string()).await;
                    }
                    self.append(lease, &loaded.branch, NodePayload::Message(message))
                        .await?;
                    if retry.live {
                        self.command(Command::RecordModelRetry {
                            lease,
                            update: ModelRetryUpdate::Succeeded,
                        })
                        .await?;
                    }
                    retry = RequestRetry::default();
                    mail_staged = false;
                    steering_checked = false;
                    if !has_tools {
                        match self.journal.advance_input(lease, true).await? {
                            quip_store::InputAdvance::Appended => steering_checked = true,
                            quip_store::InputAdvance::Finished(run) => return Self::completed(run),
                            quip_store::InputAdvance::Empty => {
                                return Err(ExecutorError::Invariant(
                                    "final input boundary returned no run".into(),
                                ));
                            }
                        }
                    }
                    continue;
                }
                Attempt::Generated(Generation::Interrupted { partial, error }) => {
                    let cancelled = cancellation.is_cancelled();
                    let engine_stopped =
                        !cancelled && revoked.is_some_and(Cancellation::is_cancelled);
                    if cancelled || engine_stopped || error.kind == ErrorKind::Cancelled {
                        let reason = if engine_stopped {
                            ENGINE_DISABLED_RUN_REASON.into()
                        } else {
                            error.to_string()
                        };
                        self.persist_partial(lease, &mut loaded.branch, &partial, &reason, None)
                            .await?;
                        return if engine_stopped {
                            self.block(lease, reason).await
                        } else {
                            self.pause(lease, reason).await
                        };
                    }
                    let reason = error.to_string();
                    (Some(partial), ModelFailure { error, reason })
                }
                Attempt::Summary(failure) => {
                    if cancellation.is_cancelled() {
                        return self.pause(lease, "compaction cancelled").await;
                    }
                    if revoked.is_some_and(Cancellation::is_cancelled) {
                        return self.block(lease, ENGINE_DISABLED_RUN_REASON).await;
                    }
                    (None, failure)
                }
            };
            let decision = decide(self.sample_retry_policy(), &retry, &failure.error);
            let (attempt, max_attempts, delay_ms) = match decision {
                Decision::Final { max_attempts } => {
                    if let Some(partial) = &partial {
                        self.persist_partial(
                            lease,
                            &mut loaded.branch,
                            partial,
                            &failure.reason,
                            Some(attempt_failure(&failure.error, None)),
                        )
                        .await?;
                    }
                    return self
                        .fail_request(lease, &retry, max_attempts, failure)
                        .await;
                }
                Decision::Retry {
                    attempt,
                    max_attempts,
                    delay_ms,
                } => (attempt, max_attempts, delay_ms),
            };
            // Journal the schedule first, so the failed attempt names only a
            // retry that the journal accepted.
            let scheduled = self
                .schedule_retry(lease, (attempt, max_attempts, delay_ms), &failure)
                .await;
            if let Some(partial) = &partial {
                let retry_attempt = matches!(scheduled, Ok(None)).then_some(attempt);
                self.persist_partial(
                    lease,
                    &mut loaded.branch,
                    partial,
                    &failure.reason,
                    Some(attempt_failure(&failure.error, retry_attempt)),
                )
                .await?;
            }
            // The failed attempt is durable history now; never draw it twice.
            progress.clear_stream();
            if let Some(refusal) = scheduled? {
                return refusal.stop(self, lease).await;
            }
            let revoked = revoked.cloned();
            // Release the engine assignment for the backoff.
            drop(route);
            if let Some(outcome) = self
                .back_off(lease, delay_ms, (&cancellation, revoked), progress)
                .await?
            {
                return Ok(outcome);
            }
            retry.attempt = attempt;
            retry.live = true;
        }
    }

    async fn complete(&self, lease: RunLease) -> Result<TurnOutcome, ExecutorError> {
        let finished = self.transition(lease, RunState::Completed, None).await?;
        Self::completed(finished)
    }

    fn completed(finished: Run) -> Result<TurnOutcome, ExecutorError> {
        match finished.state {
            RunState::Completed => Ok(TurnOutcome::Completed),
            RunState::Paused => Ok(TurnOutcome::Paused {
                reason: finished
                    .reason
                    .unwrap_or_else(|| "user requested pause".into()),
            }),
            _ => Err(ExecutorError::Invariant(
                "completion returned an unexpected run state".into(),
            )),
        }
    }

    fn system_override_patch(&self, projection: &NativeProjection, patch: &mut SystemPatch) {
        let previous = projection
            .system
            .sections
            .iter()
            .find(|(name, _)| name == SYSTEM_OVERRIDE_SECTION)
            .map(|(_, value)| value);
        let desired = self
            .system_override
            .as_ref()
            .filter(|text| !text.is_empty());
        if previous != desired {
            patch
                .sections
                .push((SYSTEM_OVERRIDE_SECTION.into(), desired.cloned()));
        }
    }

    fn custom_prompt_patch(&self, projection: &NativeProjection, patch: &mut SystemPatch) {
        let previous = projection
            .system
            .sections
            .iter()
            .find(|(name, _)| name == CUSTOM_PROMPT_SECTION)
            .map(|(_, value)| value);
        let desired = (!self.custom_system_prompt.is_empty()).then_some(&self.custom_system_prompt);
        if previous != desired {
            patch
                .sections
                .push((CUSTOM_PROMPT_SECTION.into(), desired.cloned()));
        }
    }
}

/// Why a request that needs compaction blocks while automatic compaction is
/// off: the system prompt and tools, when no compaction could make room for
/// them, else the setting.
fn compaction_off_reason(policy: CompactionPolicy, costs: &ContextCosts) -> String {
    match policy.check_fixed_fit(costs) {
        Ok(()) => AUTO_COMPACTION_OFF_REASON.to_owned(),
        Err(error) => error.to_string(),
    }
}

async fn wait_for_engine_revoke(revoked: Option<&Cancellation>) {
    match revoked {
        Some(signal) => signal.cancelled().await,
        None => std::future::pending().await,
    }
}

fn serialized_size(value: &impl Serialize, limit: usize) -> Option<usize> {
    struct Count {
        length: usize,
        limit: usize,
    }
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.length = self
                .length
                .checked_add(bytes.len())
                .filter(|length| *length <= self.limit)
                .ok_or_else(|| std::io::Error::other("record too large"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Count { length: 0, limit };
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.length)
}
