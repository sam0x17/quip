use super::*;
use quip_agent::{
    bridge::LiveSummarizer,
    compaction::{self, CompactionReason},
    context::{ContextEstimator, LocalEstimator},
    executor::{
        ImageSizes, InferenceRouter, LoadedContext, PoolAdmission, RouteTurn, Routing, SystemCount,
        blocked_image_costs, context_costs, load_context, measure_system_costs_with_pool,
    },
};
use quip_store::{ManualCompactionFence, Store};
use std::collections::VecDeque;

const MAX_SUMMARY_RESULTS: usize = 64;
const MAX_INLINE_HISTORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_SOURCE_NODES: usize = 100_000;

pub(crate) type SummaryHistory = std::sync::Mutex<VecDeque<(SummaryRequest, ServerResult)>>;

#[derive(Default)]
pub(super) struct BranchSummaries {
    active: HashMap<CommandId, ActiveSummary>,
    finished: SummaryHistory,
    pub(super) tasks: JoinSet<SummaryResult>,
}

// Keep the same reader across retries and through the journal commit.
pub(super) type SummaryResult =
    std::result::Result<(PreparedSummary, Arc<quip_agent::redact::SecretRedactor>), ProtocolError>;
pub(crate) type SummaryCompletion = std::result::Result<(Id, SummaryResult), JoinError>;

pub(crate) enum PreparedSummary {
    Branch(Option<String>),
    Compaction(Option<Box<NodePayload>>, ManualCompactionFence),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SummaryRequest {
    Branch(BranchSummaryRequest),
    Compaction(CompactionRequest),
}

impl SummaryRequest {
    /// The root span of the summary's work in the performance trace.
    fn span_kind(&self) -> quip_agent::perf::Kind {
        match self {
            Self::Branch(_) => quip_agent::perf::Kind::BranchSummary,
            Self::Compaction(_) => quip_agent::perf::Kind::Compaction,
        }
    }

    fn id(&self) -> CommandId {
        match self {
            Self::Branch(request) => request.id,
            Self::Compaction(request) => request.id,
        }
    }

    fn session_id(&self) -> SessionId {
        match self {
            Self::Branch(request) => request.session_id,
            Self::Compaction(request) => request.session_id,
        }
    }

    fn instructions(&self) -> (Option<&str>, usize) {
        match self {
            Self::Branch(request) => (
                request.instructions.as_deref(),
                MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES,
            ),
            Self::Compaction(request) => (
                request.instructions.as_deref(),
                MAX_COMPACTION_INSTRUCTIONS_BYTES,
            ),
        }
    }

    fn terminal(&self, state: SummaryState) -> ServerResult {
        match (self, state) {
            (Self::Branch(_), SummaryState::Running) => {
                ServerResult::BranchSummary(BranchSummaryStatus::Running)
            }
            (Self::Branch(_), SummaryState::Cancelled) => {
                ServerResult::BranchSummary(BranchSummaryStatus::Cancelled)
            }
            (Self::Branch(_), SummaryState::Interrupted) => {
                ServerResult::BranchSummary(BranchSummaryStatus::Interrupted)
            }
            (Self::Branch(_), SummaryState::Failed(message)) => {
                ServerResult::BranchSummary(BranchSummaryStatus::Failed(message))
            }
            (Self::Compaction(_), SummaryState::Running) => {
                ServerResult::Compaction(CompactionStatus::Running)
            }
            (Self::Compaction(_), SummaryState::Cancelled) => {
                ServerResult::Compaction(CompactionStatus::Cancelled)
            }
            (Self::Compaction(_), SummaryState::Interrupted) => {
                ServerResult::Compaction(CompactionStatus::Interrupted)
            }
            (Self::Compaction(_), SummaryState::Failed(message)) => {
                ServerResult::Compaction(CompactionStatus::Failed(message))
            }
        }
    }

    fn replay(&self, store: &Store) -> quip_store::Result<Option<ServerResult>> {
        match self {
            Self::Branch(request) => Ok(store.replay_branch_summary(request)?.map(|session| {
                ServerResult::BranchSummary(BranchSummaryStatus::Completed(Box::new(session)))
            })),
            Self::Compaction(request) => Ok(store
                .replay_compaction(request)?
                .map(ServerResult::Compaction)),
        }
    }

    fn commit(
        &self,
        store: &mut Store,
        prepared: PreparedSummary,
        step_ms: u64,
    ) -> quip_store::Result<ServerResult> {
        match (self, prepared) {
            (Self::Branch(request), PreparedSummary::Branch(summary)) => {
                let session =
                    store.commit_branch_summary(request, summary.as_deref(), crate::now_ms())?;
                Ok(ServerResult::BranchSummary(BranchSummaryStatus::Completed(
                    Box::new(session),
                )))
            }
            (Self::Compaction(request), PreparedSummary::Compaction(checkpoint, fence)) => {
                let state = store.commit_manual_compaction(
                    request,
                    checkpoint.map(|payload| *payload),
                    crate::now_ms(),
                    step_ms,
                    fence,
                )?;
                Ok(ServerResult::Compaction(state))
            }
            _ => Err(quip_store::StoreError::Corrupt(
                "summary work differs from its request".into(),
            )),
        }
    }
}

enum SummaryState {
    Running,
    Cancelled,
    Interrupted,
    Failed(String),
}

struct ActiveSummary {
    started: std::time::Instant,
    ephemeral: Option<Arc<EphemeralChat>>,
    request: SummaryRequest,
    cancel: Cancellation,
    task: Id,
}

impl BranchSummaries {
    pub(super) fn len(&self) -> usize {
        self.active.len()
    }

    pub(super) fn cancel_all(&self) {
        for active in self.active.values() {
            active.cancel.cancel();
        }
    }

    pub(super) fn owns_session(&self, id: SessionId) -> bool {
        self.active
            .values()
            .any(|active| active.request.session_id() == id)
    }
}

impl Supervisor {
    pub(super) async fn finish_branch_summary(&mut self, result: SummaryCompletion) {
        let (task_id, summary) = match result {
            Ok((task_id, result)) => (task_id, result),
            Err(error) => (
                error.id(),
                Err(protocol(
                    ErrorCode::Internal,
                    "branch summary worker stopped",
                )),
            ),
        };
        let id = self
            .branch_summaries
            .active
            .iter()
            .find_map(|(id, active)| (active.task == task_id).then_some(*id));
        let Some(active) = id.and_then(|id| self.branch_summaries.active.remove(&id)) else {
            return;
        };
        // The supervisor serializes cancel and commit. The task never mutates
        // the journal, so its completed text can still be discarded here.
        let status = if active.cancel.is_cancelled() {
            active.request.terminal(SummaryState::Cancelled)
        } else {
            match summary {
                Err(error) => active.request.terminal(SummaryState::Failed(error.message)),
                Ok((summary, reader)) => {
                    let request = active.request.clone();
                    let journal = active
                        .ephemeral
                        .as_ref()
                        .map_or(&self.journal, |chat| &chat.journal);
                    let step_ms = active.started.elapsed().as_millis() as u64;
                    match journal
                        .call(move |store| {
                            let _reader = reader;
                            request.commit(store, summary, step_ms)
                        })
                        .await
                    {
                        Ok(status) => status,
                        Err(error) => active
                            .request
                            .terminal(SummaryState::Failed(error.to_string())),
                    }
                }
            }
        };
        if let Some(chat) = &active.ephemeral {
            chat.set_active(false);
        }
        let history = active
            .ephemeral
            .as_ref()
            .map_or(&self.branch_summaries.finished, |chat| &chat.summaries);
        let mut history = history.lock().expect("branch summary history");
        if history.len() == MAX_SUMMARY_RESULTS {
            history.pop_front();
        }
        history.push_back((active.request, status));
    }

    pub(super) async fn branch_summary(
        &mut self,
        action: BranchSummaryAction,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let (request, start, cancel) = match action {
            BranchSummaryAction::Start(request) => (request, true, false),
            BranchSummaryAction::Inspect(request) => (request, false, false),
            BranchSummaryAction::Cancel(request) => (request, false, true),
        };
        self.summary(SummaryRequest::Branch(request), start, cancel, ephemeral)
            .await
    }

    pub(super) async fn compaction(
        &mut self,
        action: CompactionAction,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let (request, start, cancel) = match action {
            CompactionAction::Start(request) => (request, true, false),
            CompactionAction::Inspect(request) => (request, false, false),
            CompactionAction::Cancel(request) => (request, false, true),
        };
        self.summary(
            SummaryRequest::Compaction(request),
            start,
            cancel,
            ephemeral,
        )
        .await
    }

    async fn summary(
        &mut self,
        request: SummaryRequest,
        start: bool,
        cancel: bool,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let session = request.session_id();
        let id = request.id();
        if ephemeral.as_ref().is_some_and(|chat| chat.id != session) {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "session binding does not match the summary request",
            ));
        }
        let (instructions, limit) = request.instructions();
        if instructions.is_some_and(|text| text.len() > limit || text.contains('\0')) {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "summary instructions exceed their byte limit or contain a NUL",
            ));
        }
        if let Some(active) = self.branch_summaries.active.get(&id) {
            if active.ephemeral.as_ref().map(|c| c.id) != ephemeral.as_ref().map(|c| c.id) {
                return Err(protocol(
                    ErrorCode::Conflict,
                    "summary command ID is already in use",
                ));
            }
            check_identity(&active.request, &request)?;
            if cancel {
                active.cancel.cancel();
            }
            return Ok(request.terminal(SummaryState::Running));
        }
        let history = ephemeral
            .as_ref()
            .map_or(&self.branch_summaries.finished, |chat| &chat.summaries);
        if let Some((existing, status)) = history
            .lock()
            .expect("branch summary history")
            .iter()
            .find(|(existing, _)| existing.id() == id)
        {
            check_identity(existing, &request)?;
            return Ok(status.clone());
        }
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal)
            .clone();
        let lookup = request.clone();
        if let Some(receipt) = journal
            .call(move |store| lookup.replay(store))
            .await
            .map_err(store_error)?
        {
            return Ok(receipt);
        }
        if !start {
            return Ok(request.terminal(SummaryState::Interrupted));
        }
        if let Some(hold) = self.probe_hold() {
            return Err(protocol(ErrorCode::Busy, hold));
        }
        if self.branch_summaries.owns_session(session)
            || self.active.values().any(|run| run.session_id == session)
            || self.at_active_work_limit()
        {
            return Err(protocol(
                ErrorCode::Busy,
                "active work prevents starting this summary",
            ));
        }

        let blobs = ephemeral
            .as_ref()
            .map_or(&self.blobs, |chat| &chat.blobs)
            .clone();
        let private = ephemeral.is_some();
        let options = self.config.request_options.clone();
        // A manual compaction takes the `[context]` settings a turn starting
        // now would, so it keeps the same recent tail.
        let turn = self.turn_settings();
        let mut policy = turn.policy;
        policy.replay_thinking = options.replay_thinking;
        // It also charges images as the next request would send them.
        let block_images = self.images_blocked();
        // A Claude chat summarizes on its Claude model, with that route's
        // policy and estimator.
        let external = self
            .external_chat(&journal, session, ephemeral.as_ref())
            .await;
        let observation = external.clone();
        let coordination = self.coordination.clone();
        let inference = self
            .chat_inference_for(&journal, &turn)
            .with_external(external);
        let system_tokens = self.config.system_tokens.clone();
        let security = self.security_sampler();
        let retry_policy = self.retry_sampler();
        let cancellation = EphemeralChat::cancellation(ephemeral.as_ref());
        let token = cancellation.clone();
        let candidate = request.clone();
        let kind = request.span_kind();
        let started = std::time::Instant::now();
        let task = self.branch_summaries.tasks.spawn(quip_agent::perf::run(kind, move || async move {
            let root = journal.call(move |store| store.get_session(session).map(|session| session.root_id))
                .await.map_err(store_error)?;
            let redactor = observation.as_ref().map_or_else(
                quip_agent::redact::SecretRedactor::default,
                |chat| {
                    let (_, environment) = chat.environment.checkpoint_environment();
                    chat_models::secret_redactor(environment, Some(chat))
                },
            );
            let secrets = coordination.reader_secrets(root, redactor)?;
            let mut priority = None;
            let mut turn = None;
            let mut pool_retries = 0;
            let mut pool_retry = None;
            let mut backoff: Option<(std::time::Duration, Cancellation)> = None;
            loop {
                // Drop the previous route, writer and row before waiting.
                if let Some((delay, revoked)) = backoff.take() {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => return Err(summary_cancelled()),
                        _ = revoked.cancelled() => return Err(engine_disabled()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                // Summaries respect the generation's and the chat's own context
                // ceilings, like its turns.
                let base = policy;
                let (limit, ceiling) = inference
                    .context_ceilings(session)
                    .await
                    .map_err(store_error)?;
                let (maximum, policy) = base
                    .with_ceilings(Some(limit), Some(ceiling))
                    .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?;
                let source = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(protocol(ErrorCode::Busy, "summary cancelled")),
                    result = load_source(&journal, &candidate, &options, policy) => result?,
                };
                if let SummarySource::Unchanged(result) = source {
                    return Ok((result, secrets));
                }
                // The previous ticket owns a position in the same queue. A
                // new request behind it would wait for itself indefinitely.
                let turn = RouteTurn::for_request(&mut turn, priority.is_some(), root, pool_retry.is_some());
                let route = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(summary_cancelled()),
                    route = inference.route_turn(session, None, private, turn) => match route.map_err(store_error)? {
                        Routing::Ready(route) => *route,
                        Routing::Blocked(reason) => return Err(protocol(ErrorCode::Busy, reason)),
                    },
                };
                drop(priority.take());
                // An external model's route carries its own policy (EP §5.7),
                // and its shortfall names one of its model's context choices.
                let routed = route.policy.is_some();
                let (maximum, policy) = match route.policy {
                    Some(mut routed) => {
                        routed.replay_thinking = policy.replay_thinking;
                        (maximum, routed)
                    }
                    // An engine restart since the ceilings were read can route
                    // to a generation with another limit; its requests follow
                    // that one.
                    None => base
                        .with_ceilings(route.context_limit, route.context_tokens)
                        .unwrap_or((maximum, policy)),
                };
                let model = route
                    .model
                    .unwrap_or_else(|| route.provider.model().to_owned());
                let (provider, estimator, larger_policies, permit, gate, revoked, _assignment) = (
                    route.provider,
                    route.estimator,
                    route.larger_policies,
                    route.permit,
                    route.gate,
                    route.revoked,
                    route.assignment,
                );
                // A large system prompt is counted as the chat's turn counts it.
                let mut count_options = options.clone();
                let block_images = block_images || !provider.supports_images();
                count_options.block_images = block_images;
                count_options.reasoning = route.reasoning;
                count_options.max_output_tokens =
                    Some(u32::try_from(policy.output_tokens).unwrap_or(u32::MAX));
                let admission = quip_agent::executor::RouteAdmission::new(&permit, gate.as_deref());
                let pool = admission.pool();
                if let Some(pool) = pool {
                    if let Some(prior) = &pool_retry {
                        pool.prepare_retry(root, prior);
                    } else {
                        pool.prepare(root, false);
                    }
                }
                let _engine = gate.as_ref().map(|gate| gate.acquire()).transpose().map_err(|message| {
                    if revoked.is_cancelled() { engine_disabled() } else { protocol(ErrorCode::Busy, message) }
                })?;
                // A turn queued for the same slots counts this summary among
                // the work ahead of it while it waits.
                let _permit = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(summary_cancelled()),
                    _ = revoked.cancelled() => return Err(engine_disabled()),
                    ticket = quip_agent::executor::wait_for_reroute(gate.as_deref()) => {
                        priority = Some(ticket);
                        continue;
                    }
                    result = admission.acquire() => result.map_err(|_| protocol(ErrorCode::Busy, "inference admission closed"))?,
                };
                if let Some(gate) = &gate {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => return Err(summary_cancelled()),
                        _ = revoked.cancelled() => return Err(engine_disabled()),
                        ticket = gate.reroute() => {
                            priority = Some(ticket);
                            continue;
                        }
                        result = gate.check_dispatch() => {
                            if let Err(message) = result {
                                if let Some(ticket) = gate.reassign_before_send() {
                                    priority = Some(ticket);
                                    continue;
                                }
                                return Err(protocol(ErrorCode::Busy, message));
                            }
                        }
                    }
                }
                let summarization_cancel = compaction::Cancellation::default();
                let cancelled = || token.is_cancelled() || revoked.is_cancelled();
                let mut summarizer =
                    LiveSummarizer::new(&provider, pool, security.as_ref(), &cancelled)
                        .with_secrets(Some(&secrets));
                let estimator = estimator
                    .as_deref()
                    .unwrap_or(LocalEstimator::for_policy(policy));
                let costs = CompactionCosts {
                    journal: &journal,
                    coordination: &coordination,
                    external: observation.as_ref(),
                    private,
                    secrets: &secrets,
                    maximum,
                    larger_policies: routed.then_some(larger_policies.as_slice()),
                    block_images,
                    pool,
                    count: SystemCount {
                        cache: &system_tokens,
                        provider: &provider,
                        model: &model,
                        options: &count_options,
                        blobs: &blobs,
                    },
                };
                let summary = summarize_source(
                    source,
                    &blobs,
                    (policy, estimator),
                    candidate.instructions().0,
                    &mut summarizer,
                    &summarization_cancel,
                    costs,
                );
                // The inner cancellation only stops summary requests. Drop
                // the whole operation to also interrupt a pending system
                // count or checkout observation. Only the supervisor commits.
                let result = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(summary_cancelled()),
                    _ = revoked.cancelled() => return Err(engine_disabled()),
                    result = summary => result,
                };
                if token.is_cancelled() {
                    return Err(summary_cancelled());
                }
                if revoked.is_cancelled() {
                    return Err(engine_disabled());
                }
                // The final observation and controller notes are outside
                // the provider stream's own revocation checks.
                verify_summary_filter(&summarizer)?;
                if summarizer.marking_changed() {
                    // The transcript and prompt must agree on marking. Drop
                    // the lease and prepare both anew without using a retry.
                    continue;
                }
                if result.is_err()
                    && !token.is_cancelled()
                    && let Some(ticket) = gate.as_ref().and_then(|gate| gate.reassign_refused())
                {
                    priority = Some(ticket);
                    continue;
                }
                if pool.is_some()
                    && let Err(compaction::CompactionError::Provider(
                        compaction::SummaryFailure::PoolExhausted { message, retry_after_ms },
                    )) = &result
                {
                    let Some(delay) = pool_retry_delay(retry_policy(), pool_retries, *retry_after_ms) else {
                        return Err(protocol(ErrorCode::Busy, message.clone()));
                    };
                    // No result has been committed. Reload the branch
                    // after the backoff and request a row alone.
                    backoff = Some((delay, revoked));
                    pool_retry = pool.map(|gate| gate.retry_position());
                    pool_retries += 1;
                    continue;
                }
                return result
                    .map(|summary| (summary, secrets.clone()))
                    .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()));
            }
        }));
        if let Some(chat) = &ephemeral {
            chat.set_active(true);
        }
        let running = request.terminal(SummaryState::Running);
        self.branch_summaries.active.insert(
            id,
            ActiveSummary {
                started,
                ephemeral,
                request,
                cancel: cancellation,
                task: task.id(),
            },
        );
        Ok(running)
    }
}

/// Manual summaries share the turn's live retry settings. A server
/// delay beyond the policy limit is a refusal to retry early.
fn pool_retry_delay(
    policy: RetryPolicy,
    used: u32,
    retry_after_ms: Option<u64>,
) -> Option<std::time::Duration> {
    if used >= policy.ceiling().min(2)
        || retry_after_ms.is_some_and(|delay| delay > policy.max_delay_ms)
    {
        return None;
    }
    Some(std::time::Duration::from_millis(
        policy.delay_ms(used + 1, retry_after_ms),
    ))
}

#[test]
fn manual_pool_retry_respects_lower_limits_and_provider_backoff() {
    use std::time::Duration;
    let mut policy = RetryPolicy {
        enabled: false,
        max_retries: 1,
        ..RetryPolicy::BASELINE
    };
    assert_eq!(pool_retry_delay(policy, 0, None), None);
    policy.enabled = true;
    assert_eq!(
        pool_retry_delay(policy, 0, None),
        Some(Duration::from_secs(2))
    );
    assert_eq!(pool_retry_delay(policy, 1, None), None);
    policy.max_retries = 4;
    assert_eq!(
        pool_retry_delay(policy, 1, None),
        Some(Duration::from_secs(4))
    );
    assert_eq!(
        pool_retry_delay(policy, 1, Some(7000)),
        Some(Duration::from_secs(7))
    );
    assert_eq!(pool_retry_delay(policy, 1, Some(10001)), None);
    assert_eq!(pool_retry_delay(policy, 2, None), None);
}

fn engine_disabled() -> ProtocolError {
    protocol(ErrorCode::Busy, ENGINE_DISABLED_RUN_REASON)
}

fn verify_summary_filter(
    summarizer: &LiveSummarizer<'_>,
) -> std::result::Result<(), ProtocolError> {
    if summarizer.lost_filter() {
        return Err(protocol(
            ErrorCode::Conflict,
            "Private entry ended during compaction. Quip withheld the summary.",
        ));
    }
    Ok(())
}

fn summary_cancelled() -> ProtocolError {
    protocol(ErrorCode::Busy, "summary cancelled")
}

fn check_identity(
    existing: &SummaryRequest,
    request: &SummaryRequest,
) -> std::result::Result<(), ProtocolError> {
    if existing == request {
        Ok(())
    } else {
        Err(protocol(
            ErrorCode::Conflict,
            "summary command ID was used with different arguments",
        ))
    }
}

enum SummarySource {
    Branch(AbandonedEntries),
    /// The context to compact and the notes its checkpoint restates.
    Compaction(Box<LoadedContext>, String, ManualCompactionFence),
    Unchanged(PreparedSummary),
}

async fn load_source(
    journal: &JournalHandle,
    candidate: &SummaryRequest,
    options: &RequestOptions,
    policy: CompactionPolicy,
) -> std::result::Result<SummarySource, ProtocolError> {
    Ok(match candidate {
        SummaryRequest::Branch(request) => {
            let entries = load_entries(journal, request).await?;
            if entries.nodes.is_empty() {
                SummarySource::Unchanged(PreparedSummary::Branch(None))
            } else {
                SummarySource::Branch(entries)
            }
        }
        SummaryRequest::Compaction(request) => {
            let lookup = request.clone();
            let (branch, already_compacted, fence) = journal
                .call(move |store| store.prepare_manual_compaction(&lookup))
                .await
                .map_err(store_error)?;
            if already_compacted || branch.head.is_none() {
                return Ok(SummarySource::Unchanged(PreparedSummary::Compaction(
                    None, fence,
                )));
            }
            let loaded = load_context(journal, branch.id, options)
                .await
                .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?;
            if loaded.branch != branch {
                return Err(protocol(
                    ErrorCode::Conflict,
                    "branch changed before compaction",
                ));
            }
            // Checked before routing, so with the local estimate, which is
            // higher than the external counters; planning uses the route's.
            if loaded.projection.issues.is_empty()
                && LocalEstimator::for_policy(policy).messages_tokens(&loaded.projection.messages)
                    <= policy.keep_recent_tokens
            {
                SummarySource::Unchanged(PreparedSummary::Compaction(None, fence))
            } else {
                let session = loaded.branch.session_id;
                let notes = journal
                    .call(move |store| store.checkpoint_notes(session))
                    .await
                    .map_err(store_error)?
                    .unwrap_or_default();
                SummarySource::Compaction(Box::new(loaded), notes, fence)
            }
        }
    })
}

/// How a manual compaction charges a chat's fixed costs, as its turn does.
struct CompactionCosts<'a> {
    journal: &'a JournalHandle,
    coordination: &'a agents::Coordination,
    external: Option<&'a chat_models::ExternalChat>,
    private: bool,
    secrets: &'a Arc<quip_agent::redact::SecretRedactor>,
    /// The daemon's policy, which a chat's lowered ceiling must leave room
    /// for the system prompt and tool schemas below.
    maximum: CompactionPolicy,
    /// For a route with its own policy, such as an external model's, the
    /// policies at its model's larger context choices, which a shortfall
    /// suggests from instead of `maximum`.
    larger_policies: Option<&'a [CompactionPolicy]>,
    /// Images are sent as their placeholder text.
    block_images: bool,
    /// Where a large system prompt is counted.
    count: SystemCount<'a>,
    pool: Option<&'a dyn PoolAdmission>,
}

async fn summarize_source(
    source: SummarySource,
    blobs: &BlobStore,
    (policy, estimator): (CompactionPolicy, &dyn ContextEstimator),
    instructions: Option<&str>,
    provider: &mut LiveSummarizer<'_>,
    cancellation: &compaction::Cancellation,
    charges: CompactionCosts<'_>,
) -> std::result::Result<PreparedSummary, compaction::CompactionError> {
    match source {
        SummarySource::Branch(entries) => {
            let marks = provider.marks();
            let mut result = compaction::summarize_abandoned_branch_marked(
                &entries.nodes,
                blobs,
                policy,
                instructions,
                provider,
                cancellation,
                marks,
            )
            .await?;
            if entries.omitted_older
                && let Some(summary) = &mut result
            {
                summary.push_str("\n\nEarlier entries from the abandoned branch fell outside the summary window.");
            }
            if let Some(summary) = &mut result {
                charges.secrets.scrub_active(summary);
            }
            Ok(PreparedSummary::Branch(result))
        }
        SummarySource::Compaction(mut loaded, notes, fence) => {
            // The fixed costs, the count and the checkpoint read the text of
            // sections stored as blobs, as a turn does.
            loaded.projection.system.resolve(blobs, None)?;
            // Blocked images cost the placeholder text that replaces them.
            let mut costs = if charges.block_images {
                blocked_image_costs(&loaded.projection, estimator)
            } else {
                context_costs(
                    &loaded.projection,
                    blobs,
                    charges.count.provider.image_tokens(),
                    estimator,
                    &mut ImageSizes::default(),
                )
            };
            // The notes follow the summary in every later request, so the
            // plan makes room for them as it does for the system prompt.
            costs.fixed.other = costs
                .fixed
                .other
                .saturating_add(compaction::notes_tokens(&notes));
            costs.reserve_request_clock();
            // As a turn does before it compacts, the system prompt and tools
            // are counted first where the backend counts tokens.
            // While values are live, keep the conservative local estimate.
            // A separate count request would send unfiltered history.
            if !charges.secrets.has_active() {
                measure_system_costs_with_pool(
                    &mut costs,
                    &loaded.projection.system,
                    charges.count,
                    charges.pool,
                )
                .await?;
            }
            // The shortfall compares the system prompt, tool schemas and
            // notes; images belong to messages that compaction frees. As
            // for a turn, a route with its own policy is checked with its
            // estimator against its model's context choices, and a local
            // chat against the daemon's window.
            let shortfall = match charges.larger_policies {
                Some(larger) => policy.choice_shortfall(larger, costs.fixed),
                None => policy.ceiling_shortfall(charges.maximum, costs.fixed),
            };
            if let Some(reason) = shortfall {
                return Err(compaction::CompactionError::CeilingTooSmall(reason));
            }
            // As a turn's request does, a configured reserve that crowds out
            // the fixed costs gives way to the automatic one.
            let policy = policy.with_fixed_costs(costs.fixed);
            policy.check_fixed_fit(&costs)?;
            let Some(plan) = compaction::plan_checkpoint(
                &loaded.projection,
                loaded.branch.context_revision,
                policy,
                costs,
                estimator,
                if fence.stopped() {
                    compaction::CheckpointSource::Stopped(fence.final_response())
                } else {
                    compaction::CheckpointSource::Model(CompactionReason::Manual)
                },
                notes,
            )?
            else {
                return Ok(PreparedSummary::Compaction(None, fence));
            };
            let marks = provider.marks();
            let maximum = plan.maximum_summary_tokens;
            let session = loaded.branch.session_id;
            let observer = charges
                .journal
                .call(move |store| store.observer_settings(session))
                .await
                .unwrap_or_default();
            let memory = || -> compaction::MemoryRead<'_> {
                Box::pin(read_memory(
                    charges.journal,
                    charges.coordination,
                    session,
                    charges.secrets,
                    instructions,
                ))
            };
            let allowed = || -> compaction::SummaryConsent<'_> {
                Box::pin(async {
                    memory_access(charges.journal, charges.coordination, session)
                        .await
                        .is_some()
                        && matches!(charges.secrets.active_protection(), Some((_, false)))
                })
            };
            let plan = if charges.private {
                plan
            } else {
                plan.with_memory_preview(None, &memory, &allowed)
            };
            let mut checkpoint = compaction::prepare_checkpoint(
                plan.with_blob_store(blobs)
                    .with_instructions(instructions)
                    .with_observer(observer)
                    .with_observer_journal(charges.journal, session)
                    .with_data_marking(marks),
                provider,
                cancellation,
            )
            .await?;
            if cancellation.is_cancelled() {
                return Err(compaction::CompactionError::Cancelled);
            }
            let access = if let Some(chat) = charges.external
                && allow_observation(
                    charges.journal,
                    charges.coordination,
                    loaded.branch.session_id,
                )
                .await
            {
                let (cwd, environment) = chat.environment.checkpoint_environment();
                Some(compaction::Observation {
                    journal: charges.journal,
                    cwd,
                    environment,
                    secrets: charges.secrets,
                })
            } else {
                None
            };
            checkpoint.observe(maximum, &loaded, access).await;
            checkpoint.scrub_active(charges.secrets);
            Ok(PreparedSummary::Compaction(
                Some(Box::new(checkpoint.into_checked_payload(estimator)?)),
                fence,
            ))
        }
        SummarySource::Unchanged(result) => Ok(result),
    }
}

async fn memory_access(
    journal: &JournalHandle,
    coordination: &agents::Coordination,
    id: SessionId,
) -> Option<()> {
    let chain = journal
        .call(move |store| {
            let chat = store.get_session(id)?;
            if chat.parent_id.is_some() || chat.archived {
                return Ok(None);
            }
            store.tool_flag_chain(id).map(Some)
        })
        .await
        .ok()??;
    let quip_agent::executor::Ceiling::Ready(limit) = coordination.ceiling() else {
        return None;
    };
    (limit.files != AgentFileAccess::None
        && ToolFilter::resolve(&coordination.tools(), &chain).enables("read"))
    .then_some(())
}

// A manual compaction has no working copy. Resolve only the saved parent
// chat's notes by session ID, with no model-supplied path or child grants.
async fn read_memory(
    journal: &JournalHandle,
    coordination: &agents::Coordination,
    id: SessionId,
    secrets: &Arc<quip_agent::redact::SecretRedactor>,
    focus: Option<&str>,
) -> Option<String> {
    let (generation, false) = secrets.active_protection()? else {
        return None;
    };
    let permitted = || async {
        memory_access(journal, coordination, id).await?;
        (secrets.active_protection() == Some((generation, false))).then_some(())
    };
    permitted().await?;
    let memory = coordination.memory.clone().with_secrets(secrets.clone());
    let queries: Vec<String> = focus
        .into_iter()
        .map(|s| s.chars().take(1024).collect())
        .collect();
    let preview = tokio::task::spawn_blocking(move || {
        let notes = memory.read(id).ok()?;
        (!notes.trim().is_empty()).then(|| crate::chat_memory::preview(notes, &queries))
    })
    .await
    .ok()??;
    permitted().await?;
    Some(preview)
}

/// Manual compaction runs outside the turn executor. Re-read the same
/// permissions and chat tool selection before looking at the worktree.
async fn allow_observation(
    journal: &JournalHandle,
    coordination: &agents::Coordination,
    id: SessionId,
) -> bool {
    let Ok((cap, chain)) = journal
        .call(move |store| {
            let cap = if store.get_session(id)?.parent_id.is_some() {
                let agent = store.get_agent(id)?;
                if agent.workspace == AgentWorkspace::Research {
                    return Ok((AgentPermissions::RESEARCH, vec![]));
                }
                agent.permissions
            } else {
                AgentPermissions::FULL
            };
            Ok((cap, store.tool_flag_chain(id)?))
        })
        .await
    else {
        return false;
    };
    let quip_agent::executor::Ceiling::Ready(limit) = coordination.ceiling() else {
        return false;
    };
    let filter = ToolFilter::resolve(&coordination.tools(), &chain);
    compaction::Observation::permitted(cap.intersect(limit), &filter, None)
}

struct AbandonedEntries {
    nodes: Vec<ConversationNode>,
    omitted_older: bool,
}

async fn load_entries(
    journal: &JournalHandle,
    request: &BranchSummaryRequest,
) -> std::result::Result<AbandonedEntries, ProtocolError> {
    let candidate = request.clone();
    let plan = journal
        .call(move |store| store.prepare_branch_summary(&candidate))
        .await
        .map_err(store_error)?;
    let mut entries = Vec::new();
    let mut inline_bytes = 0usize;
    let mut cursor = plan.from;
    let session_id = request.session_id;
    while cursor.is_some() && cursor != plan.common_ancestor {
        let page = journal
            .call(move |store| {
                store.read_branch_summary_entries(session_id, cursor, plan.common_ancestor, 128)
            })
            .await
            .map_err(store_error)?;
        cursor = page.last().and_then(|last| last.parent);
        for node in page {
            if node.payload.is_excluded_user_shell() {
                continue;
            }
            let node_bytes = serde_json::to_vec(&node)
                .map_err(|error| protocol(ErrorCode::Internal, error.to_string()))?
                .len();
            inline_bytes = inline_bytes.saturating_add(node_bytes);
            // The summary fits the recent end of a divergent path when the entire branch
            // cannot fit. Keep bounded records here and expand verified blobs
            // incrementally inside the summarizer.
            if inline_bytes > MAX_INLINE_HISTORY_BYTES || entries.len() >= MAX_SOURCE_NODES {
                entries.reverse();
                return Ok(AbandonedEntries {
                    nodes: entries,
                    omitted_older: true,
                });
            }
            entries.push(node);
        }
    }
    entries.reverse();
    Ok(AbandonedEntries {
        nodes: entries,
        omitted_older: false,
    })
}

#[cfg(test)]
mod tests;
