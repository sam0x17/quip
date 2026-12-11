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
pub use model::{ImageSizes, context_costs};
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
        self, CompactionError, CompactionPolicy, CompactionReason, ContextCosts, EstimateMethod,
    },
    context::{ContextEstimator, LocalEstimator, NativeProjection, ProjectionBuilder},
};
use quip_models::{
    AssistantResponse, CompletionRequest, ErrorKind, ModelError, ModelProvider, PartialResponse,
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
    /// The provider this chat's selected model uses for every request,
    /// summaries included.
    pub provider: ModelProvider,
    /// How this model's requests are sized for compaction. `None` uses
    /// [`LocalEstimator`] with the executor's thinking replay.
    pub estimator: Option<Arc<dyn ContextEstimator>>,
    pub permit: Arc<Semaphore>,
    pub gate: Option<Arc<dyn InferenceGate>>,
    pub reasoning: Option<ReasoningLevel>,
    /// Per-chat context ceiling, bounded by the backend generation profile.
    /// `None` uses the executor's configured maximum.
    pub context_tokens: Option<u64>,
    /// The whole compaction policy of a route whose model is not the
    /// executor's, such as an external model's
    /// [`CompactionPolicy::for_external`] at the chat's ceiling. It replaces
    /// the executor's policy and `context_tokens`.
    pub policy: Option<CompactionPolicy>,
    /// With `policy`, the policies at the model's larger context choices. A
    /// request whose system prompt and tool schemas do not fit below
    /// `policy`'s trigger blocks, naming the smallest of these that holds
    /// them ([`CompactionPolicy::choice_shortfall`]).
    pub larger_policies: Vec<CompactionPolicy>,
    pub revoked: Cancellation,
    pub assignment: Box<dyn Send>,
    /// One-time notices for the user, shown before the request goes out,
    /// such as the Codex pipe's first-use notice (CP §3.4). They never
    /// block the request.
    pub notices: Vec<String>,
}

/// What a router decided for one request.
pub enum Routing {
    Ready(Box<InferenceRoute>),
    /// No route: the run blocks with this reason, such as
    /// [`ENGINE_DISABLED_RUN_REASON`] or an external provider's
    /// `provider_unavailable: <code>` and its guidance. Never a fallback to
    /// another model.
    Blocked(String),
}

impl From<Option<InferenceRoute>> for Routing {
    /// `None` is a disabled engine.
    fn from(route: Option<InferenceRoute>) -> Self {
        match route {
            Some(route) => Self::Ready(Box::new(route)),
            None => Self::Blocked(ENGINE_DISABLED_RUN_REASON.into()),
        }
    }
}

pub type InferenceFuture<'a> =
    Pin<Box<dyn Future<Output = quip_store::Result<Routing>> + Send + 'a>>;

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
    /// Used when there is no router. A route's provider replaces it for
    /// every request and names the model of the output it keeps.
    pub provider: ModelProvider,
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
    /// Sampled at each model failure, so a changed setting applies to the next
    /// one. `None` uses [`RetryPolicy::DISABLED`].
    pub retry_policy: Option<Arc<dyn Fn() -> RetryPolicy + Send + Sync>>,
    /// Waits out retry backoffs. `None` sleeps on Tokio's monotonic clock.
    pub retry_clock: Option<Arc<dyn RetryClock>>,
    /// Removes the chat's credential values from tool results before they
    /// are journaled (EP §10.3). `None` removes nothing.
    pub secrets: Option<Arc<crate::redact::SecretRedactor>>,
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
        status: error.status,
        provider_code: error.provider_code.clone(),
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
                self.custom_prompt_patch(&loaded.projection, &mut patch);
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
                            Routing::Ready(route) => Some(route),
                            Routing::Blocked(reason) => return self.block(lease, reason).await,
                        }
                    }
                },
                None => None,
            };
            if let Some(route) = &route {
                progress.notices(route.notices.iter().map(String::as_str));
            }
            let provider = route
                .as_ref()
                .map_or(&self.provider, |route| &route.provider);
            let local_estimator = LocalEstimator::new(self.request_options.replay_thinking);
            let estimator = route
                .as_ref()
                .and_then(|route| route.estimator.as_deref())
                .unwrap_or(&local_estimator);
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
                let mut policy = match route.as_ref().and_then(|route| route.policy) {
                    Some(policy) => policy,
                    None => match self
                        .policy
                        .with_ceiling(route.as_ref().and_then(|route| route.context_tokens))
                    {
                        Ok(policy) => policy,
                        Err(error) => {
                            drop(permit);
                            return self.block(lease, error.to_string()).await;
                        }
                    },
                };
                policy.replay_thinking = self.request_options.replay_thinking;
                let costs = context_costs(
                    &loaded.projection,
                    &self.blobs,
                    provider.image_tokens(),
                    estimator,
                    &mut image_sizes,
                );
                // A route with its own policy suggests among its model's
                // choices; a local ceiling among powers of two up to the
                // executor's window.
                let shortfall = match route.as_ref().filter(|route| route.policy.is_some()) {
                    Some(route) => policy.choice_shortfall(&route.larger_policies, costs.fixed),
                    None => policy.ceiling_shortfall(self.policy, costs.fixed),
                };
                if let Some(reason) = shortfall {
                    drop(permit);
                    return self.block(lease, reason).await;
                }
                if retry.compact_first && !retry.recovered_capacity {
                    retry.compact_first = false;
                    progress.phase(TurnPhase::Compacting);
                    match self
                        .compact(
                            (lease, provider, estimator),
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
                let mut options = self.request_options.clone();
                if let Some(route) = &route {
                    options.reasoning = route.reasoning;
                }
                options.max_output_tokens =
                    Some(u32::try_from(policy.output_tokens).unwrap_or(u32::MAX));
                let request =
                    match bridge::prepare_request(&loaded.projection, &self.blobs, &options) {
                        Ok(request) => request,
                        Err(error) => {
                            if matches!(error, bridge::BridgeError::Limit(_))
                                && !retry.recovered_capacity
                            {
                                progress.phase(TurnPhase::Compacting);
                                match self
                                    .compact(
                                        (lease, provider, estimator),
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
                let estimate = estimator.request_tokens(&loaded.projection, &costs);
                let fallback = estimate.tokens;
                let mut input_tokens = fallback;
                // An external model is counted only without a usage anchor,
                // and a failed count falls back to the estimate (EP §5.5).
                let on_demand = !provider.supports_token_counting()
                    && estimate.method != EstimateMethod::Anchored
                    && provider.counts_unanchored();
                if provider.supports_token_counting() || on_demand {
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
                            if let Some(capacity) = count
                                .backend_max_model_len
                                .filter(|limit| *limit < policy.context_window)
                            {
                                policy = match CompactionPolicy::for_capacity(
                                    capacity,
                                    policy.provider_max_output_tokens,
                                ) {
                                    Ok(policy) => policy,
                                    Err(error) => {
                                        drop(permit);
                                        return self.block(lease, error.to_string()).await;
                                    }
                                };
                                policy.replay_thinking = self.request_options.replay_thinking;
                            }
                        }
                        // A count that finds the request over the window
                        // compacts at once, also for an external model,
                        // rather than sending a request that must fail.
                        Err(error) if is_capacity(&error) && !retry.recovered_capacity => {
                            progress.phase(TurnPhase::Compacting);
                            match self
                                .compact(
                                    (lease, provider, estimator),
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
                        // A credential command that failed would fail the
                        // request too, after running again: the turn ends
                        // here, after the command's own attempts (EP §4.2.5).
                        Err(error) if on_demand && error.is_credential_command_failure() => {
                            break Attempt::Generated(Generation::Interrupted {
                                partial: PartialResponse::default(),
                                error,
                            });
                        }
                        // Otherwise an external model's failed count falls
                        // back to the estimate (EP §5.5).
                        Err(error) if error.kind == ErrorKind::Unsupported || on_demand => {}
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
                // A Responses chat also compacts at its item trigger, well
                // below the API's item cap (EP §7.4), summarizing all but
                // the newest message or tool group, as for any other bound
                // that is not a token count.
                let over_items = provider.reaches_item_trigger(&request);
                if (input_tokens > policy.trigger_tokens() || over_items)
                    && !retry.recovered_capacity
                {
                    let reason = if over_items {
                        CompactionReason::RequestLimit
                    } else if fallback > policy.trigger_tokens() {
                        CompactionReason::Threshold
                    } else {
                        CompactionReason::CapacityRecovery
                    };
                    progress.phase(TurnPhase::Compacting);
                    match self
                        .compact(
                            (lease, provider, estimator),
                            &loaded,
                            policy,
                            &costs,
                            reason,
                            signals,
                        )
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
                    return self
                        .block(
                            lease,
                            "context still exceeds model capacity after compaction",
                        )
                        .await;
                }
                let mut request = request;
                request.max_output_tokens = provider
                    .request_output_tokens(policy.output_tokens, input_tokens)
                    .map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX));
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
                            (partial, provider.model()),
                            &error.to_string(),
                            Some(attempt_failure(error, None)),
                        )
                        .await?;
                    }
                    progress.phase(TurnPhase::Compacting);
                    match self
                        .compact(
                            (lease, provider, estimator),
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
                        match bridge::assistant_message(response, provider.model().to_owned()) {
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
                        self.persist_partial(
                            lease,
                            &mut loaded.branch,
                            (&partial, provider.model()),
                            &reason,
                            None,
                        )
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
                            (partial, provider.model()),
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
                    (partial, provider.model()),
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

    fn custom_prompt_patch(&self, projection: &NativeProjection, patch: &mut SystemPatch) {
        let previous = projection
            .system
            .sections
            .iter()
            .find(|(name, _)| name == "custom_prompt")
            .map(|(_, value)| value);
        let desired = (!self.custom_system_prompt.is_empty()).then_some(&self.custom_system_prompt);
        if previous != desired {
            patch
                .sections
                .push(("custom_prompt".into(), desired.cloned()));
        }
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
