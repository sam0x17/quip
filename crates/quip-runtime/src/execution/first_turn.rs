//! Commit the first prompt, goal or shell command and its saved chat as one operation.
//! The opening connection retains the draft until the receipt arrives.

use super::*;
use quip_store::Store;

type Reply<T> = std::result::Result<T, ProtocolError>;

#[derive(Clone, Copy)]
pub(crate) enum Work {
    Prompt(RunId),
    Shell(CommandId),
    Goal,
}

// Prompts and shell commands need an executor at acceptance. The goal
// scheduler claims an attempt separately when capacity becomes available.
pub(crate) trait Submission: Clone + Send + Sync + Sized + 'static {
    fn destination(&self, create: &Command) -> Reply<(SessionId, BranchId, Work)>;
    fn replay(
        store: &Store,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Option<ServerResult>>;
    fn apply(
        store: &mut Store,
        blobs: &BlobStore,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Receipt>;
}

type Receipt = (ServerResult, CommandDisposition);

impl Submission for CommandRequest {
    fn destination(&self, _: &Command) -> Reply<(SessionId, BranchId, Work)> {
        match self.command {
            Command::BeginTurn {
                id,
                session_id,
                branch_id,
                expected_revision: 0,
                supersede: None,
                from_queue: None,
                ..
            } => Ok((session_id, branch_id, Work::Prompt(id))),
            _ => Err(protocol(
                ErrorCode::InvalidRequest,
                "Expected the first prompt on an empty branch.",
            )),
        }
    }
    fn replay(
        store: &Store,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Option<ServerResult>> {
        Ok(store
            .replay_first_turn(first)?
            .map(|outcome| ServerResult::Command(Box::new(outcome))))
    }
    fn apply(
        store: &mut Store,
        _: &BlobStore,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Receipt> {
        let accepted = store.start_first_turn(first, crate::now_ms())?;
        Ok((
            ServerResult::Command(Box::new(accepted.outcome)),
            accepted.disposition,
        ))
    }
}

impl Submission for GoalRequest {
    fn destination(&self, create: &Command) -> Reply<(SessionId, BranchId, Work)> {
        let Command::CreateSession { branch_id, .. } = create else {
            return Err(stale());
        };
        match self.command {
            GoalUserCommand::Create { .. } | GoalUserCommand::Queue { .. } => {
                Ok((self.session_id, *branch_id, Work::Goal))
            }
            _ => Err(protocol(
                ErrorCode::InvalidRequest,
                "Expected a new goal for the draft.",
            )),
        }
    }
    fn replay(
        store: &Store,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Option<ServerResult>> {
        Ok(goals::control::replay_first(store, first)?.map(ServerResult::GoalCommand))
    }
    fn apply(
        store: &mut Store,
        blobs: &BlobStore,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Receipt> {
        let accepted = goals::control::apply_first(store, blobs, first, crate::now_ms())?;
        Ok((
            ServerResult::GoalCommand(accepted.outcome),
            accepted.disposition,
        ))
    }
}

impl Submission for UserShellRequest {
    fn destination(&self, _: &Command) -> Reply<(SessionId, BranchId, Work)> {
        Ok((self.session_id, self.branch_id, Work::Shell(self.id)))
    }

    fn replay(
        store: &Store,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Option<ServerResult>> {
        Ok(store
            .replay_first_shell(first)?
            .map(|record| ServerResult::UserShell(Some(Box::new(record)))))
    }

    fn apply(
        store: &mut Store,
        _: &BlobStore,
        first: &FirstTurnRequest<Self>,
    ) -> quip_store::Result<Receipt> {
        let (record, disposition) = store.start_first_shell(first, crate::now_ms())?;
        Ok((ServerResult::UserShell(Some(Box::new(record))), disposition))
    }
}

pub(crate) async fn journal_only<T: Submission>(
    journal: &JournalHandle,
    first: Box<FirstTurnRequest<T>>,
) -> Reply<ServerResult> {
    journal
        .call(move |store| T::replay(store, &first))
        .await
        .map_err(store_error)?
        .ok_or_else(|| {
            protocol(
                ErrorCode::InvalidRequest,
                "daemon has no configured inference endpoint",
            )
        })
}

/// Scan the project on the resource worker, while the connection is
/// waiting. This must never make the control loop wait on a scan or
/// exclude other clients from interrupting an active answer.
pub(crate) type Preparation = Reply<Option<Box<crate::trust::FirstTurnAdmission>>>;

pub(crate) async fn prepare<T: Submission>(
    resources: &crate::resources::SessionResources,
    draft: Option<&Arc<EphemeralChat>>,
    journal: &JournalHandle,
    first: &FirstTurnRequest<T>,
) -> Preparation {
    let lookup = first.clone();
    if journal
        .call(move |store| T::replay(store, &lookup))
        .await
        .map_err(store_error)?
        .is_some()
    {
        return Ok(None);
    }
    let (session_id, branch_id, _) = first.turn.destination(&first.create)?;
    let draft = draft
        .filter(|chat| !chat.promoted())
        .cloned()
        .ok_or_else(stale)?;
    idle(&draft)?;
    quip_types::fault::hit_async("first_turn.prepare", None, Some(&resources.paths().state)).await;
    let target = prospect(&draft, first, session_id, branch_id).await?;
    let launch = &resources.paths().launch;
    if !launch.skills.is_empty() || !launch.templates.is_empty() {
        resources.check_first_launch(&draft).await?;
    }
    let admission = resources
        .trust()
        .prepare_first_turn(
            draft,
            target,
            launch.extensions.clone(),
            first.trust.clone(),
        )
        .await?;
    Ok(Some(Box::new(admission)))
}

// A shell can still be running before it writes its first node.
// Retiring its draft would remove the owner's cancellation route.
fn idle(draft: &EphemeralChat) -> Reply<()> {
    if draft.active() {
        return Err(protocol(
            ErrorCode::Busy,
            "The draft still has work in progress.",
        ));
    }
    Ok(())
}

pub(crate) async fn shell_receipt(
    journal: &JournalHandle,
    request: Box<FirstTurnRequest<UserShellRequest>>,
) -> Reply<ServerResult> {
    journal
        .call(move |store| store.replay_first_shell(&request))
        .await
        .map(|record| ServerResult::UserShell(record.map(Box::new)))
        .map_err(store_error)
}

impl Supervisor {
    /// Serialize cancellation with acceptance, without waiting for the
    /// project scan. A start still in preparation will observe the fence.
    pub(super) async fn cancel_first_shell(
        &mut self,
        request: Box<FirstTurnRequest<UserShellRequest>>,
        launch: Arc<LaunchResources>,
    ) -> Reply<ServerResult> {
        let (draft, creation) = (request.draft, request.creation);
        let scope = request.turn.scope();
        let id = request.turn.id;
        let receipt = shell_receipt(&self.journal, request).await?;
        if matches!(receipt, ServerResult::UserShell(None)) {
            if let Some(chat) = self.ephemeral_chats.owned(draft, creation).await {
                chat.cancel_first_shell(id);
            }
            return Ok(receipt);
        }
        self.user_shell(UserShellAction::Cancel { scope, id }, None, launch)
            .await
    }

    pub(super) async fn start_first<T: Submission>(
        &mut self,
        request: Box<FirstTurnRequest<T>>,
        launch: Arc<LaunchResources>,
        first: Option<Preparation>,
    ) -> Result<ServerResult> {
        let request: Arc<FirstTurnRequest<T>> = request.into();
        let lookup = request.clone();
        if let Some(outcome) = self
            .journal
            .call(move |store| T::replay(store, &lookup))
            .await
            .map_err(store_error)?
        {
            return Ok(outcome);
        }
        // A concurrent request may have committed during preparation,
        // including when this connection saw a stale draft or a busy lock.
        let guard = first.ok_or_else(stale)??.ok_or_else(stale)?;
        let (session_id, branch_id, work) = request.turn.destination(&request.create)?;
        if matches!(work,Work::Prompt(id) if self.active.contains_key(&id))
            || self.user_shells.owns_session(session_id)
            || self.branch_summaries.owns_session(session_id)
        {
            return Err(protocol(
                ErrorCode::Conflict,
                "The new chat or run ID is already in use.",
            )
            .into());
        }
        match work {
            Work::Prompt(_) => self.check_turn_capacity()?,
            Work::Shell(_) if self.at_active_work_limit() => {
                return Err(
                    protocol(ErrorCode::Busy, "daemon is busy; retry the shell command").into(),
                );
            }
            Work::Shell(_) | Work::Goal => {}
        }
        let draft = self
            .ephemeral_chats
            .owned(request.draft, request.creation)
            .await
            .ok_or_else(stale)?;
        idle(&draft)?;
        if let Work::Shell(id) = work
            && draft.shell_cancelled(id)
        {
            return Err(protocol(ErrorCode::Conflict, "The shell command was cancelled.").into());
        }
        let session = prospect(&draft, &request, session_id, branch_id).await?;
        if !guard.owns(&draft) || draft.promoted() {
            return Err(stale().into());
        }
        let prepared = self.prepare_bound_execution(session, None, launch, Some(&draft))?;
        if !matches!(work, Work::Goal) && self.workspace_busy(&prepared) {
            return Err(protocol(
                ErrorCode::Busy,
                "a shared child is still working in this directory",
            )
            .into());
        }
        self.chat_inference_for(&self.journal, &prepared.turn)
            .with_external(prepared.external.clone())
            .validate_first(&request.preferences)?;
        // Enqueue the actual write under the same lock as OpenEphemeral,
        // then drop the lock before waiting for the journal's reply.
        let (reply, receive) = oneshot::channel();
        let database = self.quip_paths.database();
        let blobs = self.blobs.clone();
        let job: crate::journal::Job = Box::new(move |store| {
            let result = T::replay(store, &request).and_then(|receipt| {
                if let Some(outcome) = receipt {
                    return Ok(Some((outcome, CommandDisposition::Replayed)));
                }
                guard.commit(store, |store| accept(store, &request, &blobs, &database))
            });
            let _ = reply.send(result);
        });
        self.ephemeral_chats
            .enqueue(Some(session_id), || self.journal.0.try_send(job))
            .await?
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => protocol(
                    ErrorCode::Busy,
                    "journal queue is full; retry the same command ID",
                ),
                mpsc::error::TrySendError::Closed(_) => stopped(),
            })?;
        // The journal may have committed even if a receipt remains
        // unreadable. Stop admission so restart recovery fences that
        // lease before any subsequent replay or draft can run.
        let (receipt, disposition) = receive
            .await
            .map_err(|_| RuntimeError::WorkerStopped)?
            .map_err(store_error)?
            .ok_or_else(|| {
                RuntimeError::State(
                    "Cannot verify the first submission. The journal needs recovery.".into(),
                )
            })?;
        if disposition == CommandDisposition::Applied {
            draft
                .promoted
                .store(true, std::sync::atomic::Ordering::Release);
            match &receipt {
                ServerResult::Command(outcome) => {
                    let CommandResult::Run(run) = &outcome.result else {
                        return Err(RuntimeError::State(
                            "First prompt did not return a run.".into(),
                        ));
                    };
                    self.spawn_run(
                        run,
                        prepared,
                        None,
                        None,
                        super::RunOrigin::Interactive(None),
                        None,
                    );
                    self.notify_agent_scheduler();
                }
                ServerResult::UserShell(Some(record)) => {
                    return Ok(self.dispatch_shell(prepared, record.request.clone(), None));
                }
                ServerResult::GoalCommand(_) => {
                    // The scheduler alone claims the attempt and appends
                    // its objective, including when capacity is full.
                    self.goal_wake_at = Some(crate::now_ms());
                }
                _ => unreachable!("first submission receipt"),
            }
        }
        Ok(receipt)
    }
}

// The same journal job has just seen no receipt. A receipt which
// appears here can only be our own commit with a lost acknowledgement.
// After returning from this job, a replay is never launch authority.
fn accept<T: Submission>(
    store: &mut quip_store::Store,
    first: &FirstTurnRequest<T>,
    blobs: &BlobStore,
    database: &std::path::Path,
) -> quip_store::Result<Option<Receipt>> {
    let error = match T::apply(store, blobs, first) {
        Ok(accepted) => return Ok(Some(accepted)),
        Err(error) => error,
    };
    let resolve = || -> quip_store::Result<_> {
        if let Some(error) = quip_types::fault::io("first_turn.resolve", None, Some(database)) {
            return Err(error.into());
        }
        T::replay(store, first)
    };
    match resolve().or_else(|_| resolve()) {
        Ok(Some(outcome)) => Ok(Some((outcome, CommandDisposition::Applied))),
        Ok(None) => Err(error),
        // Leave the grant and reservation for startup recovery.
        Err(_) => Ok(None),
    }
}

fn stale() -> ProtocolError {
    protocol(
        ErrorCode::Conflict,
        "The draft changed. Review it before sending.",
    )
}

fn stopped() -> ProtocolError {
    protocol(
        ErrorCode::Internal,
        "The chat journal stopped. Reconnect to check your submission.",
    )
}

async fn prospect<T>(
    draft: &EphemeralChat,
    first: &FirstTurnRequest<T>,
    target: SessionId,
    branch: BranchId,
) -> Reply<Session> {
    let Command::CreateSession {
        id,
        branch_id,
        parent_id: None,
        environment: Some(environment),
        ref cwd,
        ref name,
        ref tools,
    } = first.create
    else {
        return Err(stale());
    };
    if id == draft.id
        || id != target
        || branch != branch_id
        || !environment::canonical_directory(cwd)
    {
        return Err(stale());
    }
    let source = draft.id;
    let (session, flags, models) = draft
        .journal
        .call(move |store| {
            let session = store.get_session(source)?;
            let branch = store.get_branch(session.active_branch)?;
            if branch.head.is_some()
                || branch.context_revision != 0
                || store.active_run(source)?.is_some()
            {
                return Err(quip_store::StoreError::Conflict(
                    "The draft is no longer empty.".into(),
                ));
            }
            Ok((
                session,
                store.chat_tool_flags(source)?.flags,
                store.chat_model_preferences(source)?,
            ))
        })
        .await
        .map_err(store_error)?;
    if session.parent_id.is_some()
        || session.archived
        || session.copied_from.is_some()
        || session.binding.is_some()
        || session.cwd != *cwd
        || session.name != *name
        || tools.as_ref().unwrap_or(&ToolFlags::default()) != &flags
        || models.agent_route.is_some()
        || models != first.preferences
    {
        return Err(stale());
    }
    let now = crate::now_ms();
    Ok(Session {
        id,
        root_id: id,
        environment: Some(environment),
        active_branch: branch,
        metadata_revision: 0,
        created_at: now,
        updated_at: now,
        ..session
    })
}
