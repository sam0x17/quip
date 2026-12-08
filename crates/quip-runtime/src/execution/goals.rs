//! Daemon admission and user controls for persistent goal loops.

use super::*;
use quip_agent::goals::{
    AttemptDirective, Authority, BlockReason, Criterion, CriterionId, DependencyId, Digest, Goal,
    GoalCommand, GoalCriteria, GoalError, GoalOwner, GoalStatus, PauseReason, ProgressSnapshot,
    WaitReason, WorkAvailability, WorkItemId, WorkRegistration,
};
use quip_store::{
    GOAL_EVENT_MEDIA_TYPE, GOAL_STATE_MEDIA_TYPE, GoalTransaction, Store, StoreError,
};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use std::time::Duration;

type StoreResult<T> = quip_store::Result<T>;
type ControlResult = std::result::Result<ServerResult, ProtocolError>;

impl Supervisor {
    pub async fn recover_goals(&mut self) -> Result<()> {
        let mut cursor = None;
        loop {
            let page = self
                .journal
                .call(move |store| store.goal_attempts(cursor, 64))
                .await
                .map_err(runtime_error)?;
            if page.is_empty() {
                break;
            }
            for goal in page {
                cursor = Some(goal.id);
                let attempt = goal.checkpoint.attempt.ok_or_else(|| {
                    RuntimeError::State("outstanding goal attempt has no lease".into())
                })?;
                self.settle_goal(goal.id, attempt.lease).await?;
            }
        }
        self.refresh_goal_wake().await.map_err(runtime_error)
    }

    pub fn goal_deadline(&self) -> Option<TimestampMs> {
        if self.active.len() < self.config.max_active_runs {
            self.goal_wake_at
        } else {
            None
        }
    }

    pub async fn schedule_goals(&mut self) -> Result<()> {
        let page = self
            .journal
            .call(|store| store.ready_goals(crate::now_ms(), None, 1))
            .await
            .map_err(runtime_error)?;
        let Some(record) = page.into_iter().next() else {
            return self.refresh_goal_wake().await.map_err(runtime_error);
        };
        let session = self
            .journal
            .get_session(record.session_id)
            .await
            .map_err(runtime_error)?;
        let prepared = match self.prepare_execution(session) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.block_before_claim(record, error.message)
                    .await
                    .map_err(runtime_error)?;
                return self.refresh_goal_wake().await.map_err(runtime_error);
            }
        };
        let blobs = self.blobs.clone();
        let lookup = record.clone();
        let claimed = self
            .journal
            .call(move |store| claim(store, &blobs, &lookup))
            .await;
        match claimed {
            Ok(Some((run, prompt))) => {
                self.spawn_execution(&run, prepared, Some((record.id, prompt)));
            }
            Ok(None) => {}
            Err(
                StoreError::Conflict(reason)
                | StoreError::Busy(reason)
                | StoreError::Invalid(reason),
            ) => {
                self.block_before_claim(record, reason)
                    .await
                    .map_err(runtime_error)?;
            }
            Err(error) => return Err(runtime_error(error)),
        }
        self.refresh_goal_wake().await.map_err(runtime_error)
    }

    async fn block_before_claim(&self, previous: GoalRecord, reason: String) -> StoreResult<()> {
        let blobs = self.blobs.clone();
        self.journal
            .call(move |store| {
                let now = crate::now_ms();
                store
                    .execute_goal_operation(
                        &blobs,
                        CommandId::new(),
                        &(previous.id, previous.revision, "admission_blocked"),
                        now,
                        |tx| {
                            let record = tx.get_goal(previous.id)?;
                            if record.revision != previous.revision {
                                return Err(StoreError::Conflict(
                                    "goal changed before admission".into(),
                                ));
                            }
                            let mut goal = read_goal(&blobs, &record)?;
                            let item = goal.next_runnable(now).ok_or_else(|| {
                                StoreError::Conflict("goal is no longer runnable".into())
                            })?;
                            let progress = goal.work()[&item].progress.clone();
                            mutate(
                                tx,
                                &blobs,
                                &record,
                                &mut goal,
                                Authority::Controller,
                                GoalCommand::Observe {
                                    item,
                                    progress,
                                    availability: WorkAvailability::Blocked {
                                        reason: dependency(reason),
                                    },
                                },
                                now,
                            )?;
                            Ok(())
                        },
                    )
                    .map(|_| ())
            })
            .await
    }

    pub(super) async fn control_goal(&mut self, request: GoalRequest) -> ControlResult {
        let blobs = self.blobs.clone();
        let (outcome, cancel) = self
            .journal
            .call(move |store| control(store, &blobs, &request))
            .await
            .map_err(store_error)?;
        if let Some(lease) = cancel
            && let Some(active) = self
                .active
                .get(&lease.run_id)
                .filter(|active| active.lease == lease)
        {
            active.cancellation.cancel();
        }
        self.refresh_goal_wake().await.map_err(store_error)?;
        Ok(ServerResult::GoalCommand(outcome))
    }

    pub(super) async fn settle_goal(&mut self, id: GoalId, lease: RunLease) -> Result<()> {
        let blobs = self.blobs.clone();
        self.journal
            .call(move |store| settle(store, &blobs, id, lease))
            .await
            .map_err(runtime_error)?;
        self.refresh_goal_wake().await.map_err(runtime_error)
    }

    async fn refresh_goal_wake(&mut self) -> StoreResult<()> {
        self.goal_wake_at = self.journal.call(|store| store.next_goal_wake()).await?;
        Ok(())
    }
}

pub(crate) async fn wait_for_deadline(deadline: Option<TimestampMs>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep(Duration::from_millis(
            deadline.saturating_sub(crate::now_ms()),
        ))
        .await;
    } else {
        std::future::pending().await
    }
}

pub(crate) fn get_goal(
    store: &Store,
    blobs: &BlobStore,
    session: SessionId,
    id: Option<GoalId>,
) -> StoreResult<Option<GoalView>> {
    let record = match id {
        Some(id) => Some(store.get_goal(id)?),
        None => store.active_goal(session)?,
    };
    record
        .map(|record| {
            require_owner(&record, session)?;
            let goal = read_goal(blobs, &record)?;
            let reason = match goal.status(crate::now_ms()) {
                GoalStatus::Waiting { reason, .. } => Some(format!("{reason:?}")),
                GoalStatus::Paused { reason } => Some(format!("{reason:?}")),
                GoalStatus::Blocked { block } => Some(format!("{block:?}")),
                _ => None,
            };
            Ok(GoalView {
                record,
                spec: GoalSpec {
                    objective: goal.objective().to_owned(),
                    criteria: goal
                        .criteria()
                        .criteria
                        .values()
                        .map(|c| c.description.clone())
                        .collect(),
                },
                reason,
                work_items: goal
                    .work()
                    .values()
                    .take(MAX_QUERY_ITEMS as usize)
                    .map(|item| GoalWorkView {
                        id: item.id.0,
                        label: item.label.clone(),
                        consecutive_unchanged: item.retry.consecutive_unchanged(),
                        eligible_at: item.retry.eligible_at(),
                    })
                    .collect(),
            })
        })
        .transpose()
}

fn control(
    store: &mut Store,
    blobs: &BlobStore,
    request: &GoalRequest,
) -> StoreResult<(GoalOperationOutcome, Option<RunLease>)> {
    let mut cancellation = None;
    let now = crate::now_ms();
    let execution = store.execute_goal_operation(
        blobs,
        request.id,
        &(request.session_id, &request.command),
        now,
        |tx| {
            let session = tx.get_session(request.session_id)?;
            let id = GoalId(request.id.0);
            match &request.command {
                GoalUserCommand::Create { spec } => {
                    no_active_run(tx, session.id)?;
                    create(tx, blobs, id, &session, GoalSlot::Active, spec, now)?;
                }
                GoalUserCommand::Queue { spec } => {
                    if tx.active_goal(session.id)?.is_none() {
                        no_active_run(tx, session.id)?;
                    }
                    create(tx, blobs, id, &session, GoalSlot::Queued, spec, now)?;
                    promote(tx, session.id, now)?;
                }
                GoalUserCommand::Replace { target, spec } => {
                    let (record, mut goal) = checked_target(tx, blobs, session.id, *target)?;
                    if record.slot != GoalSlot::Active || goal.attempt().is_some() {
                        return Err(StoreError::Busy(
                            "pause the current goal and wait for its turn before replacing it"
                                .into(),
                        ));
                    }
                    retire_idle_run(tx, &record)?;
                    mutate(
                        tx,
                        blobs,
                        &record,
                        &mut goal,
                        Authority::User,
                        GoalCommand::Cancel,
                        now,
                    )?;
                    create(tx, blobs, id, &session, GoalSlot::Active, spec, now)?;
                }
                command => {
                    let (target, operation) = match command {
                        GoalUserCommand::Edit { target, spec } => {
                            let (record, mut goal) =
                                checked_target(tx, blobs, session.id, *target)?;
                            let criteria = criteria(spec, goal.criteria().revision + 1);
                            mutate(
                                tx,
                                blobs,
                                &record,
                                &mut goal,
                                Authority::User,
                                GoalCommand::Edit {
                                    objective: spec.objective.clone(),
                                    criteria,
                                },
                                now,
                            )?;
                            return Ok(());
                        }
                        GoalUserCommand::Pause { target } => {
                            (*target, GoalCommand::Pause(PauseReason::UserRequested))
                        }
                        GoalUserCommand::Resume { target, retry_item } => (
                            *target,
                            GoalCommand::Resume {
                                retry_item: retry_item.map(WorkItemId),
                            },
                        ),
                        GoalUserCommand::Cancel { target } => (*target, GoalCommand::Cancel),
                        GoalUserCommand::Reopen { target } => (*target, GoalCommand::Reopen),
                        _ => unreachable!("handled creation commands"),
                    };
                    let (record, mut goal) = checked_target(tx, blobs, session.id, target)?;
                    if matches!(operation, GoalCommand::Pause(_) | GoalCommand::Cancel) {
                        cancellation = request_pause(tx, &goal)?;
                    }
                    if matches!(operation, GoalCommand::Cancel) && goal.attempt().is_none() {
                        retire_idle_run(tx, &record)?;
                    }
                    mutate(
                        tx,
                        blobs,
                        &record,
                        &mut goal,
                        Authority::User,
                        operation,
                        now,
                    )?;
                    promote(tx, session.id, now)?;
                }
            }
            Ok(())
        },
    )?;
    Ok((execution.outcome, cancellation))
}

fn create(
    tx: &mut GoalTransaction<'_>,
    blobs: &BlobStore,
    id: GoalId,
    session: &Session,
    slot: GoalSlot,
    spec: &GoalSpec,
    now: TimestampMs,
) -> StoreResult<()> {
    let owner = match session.parent_id {
        Some(parent) => GoalOwner::Delegated {
            session: session.id,
            parent,
        },
        None => GoalOwner::Root {
            session: session.id,
        },
    };
    let first_item = WorkRegistration {
        key: Digest(Sha256::digest(id.0.as_bytes()).into()),
        label: "Complete the goal".into(),
        progress: ProgressSnapshot {
            criteria_revision: 1,
            ..ProgressSnapshot::default()
        },
        availability: WorkAvailability::Ready,
    };
    let goal = Goal::new(
        id,
        owner,
        spec.objective.clone(),
        criteria(spec, 1),
        first_item,
    )
    .map_err(goal_error)?;
    tx.create_goal(id, session.id, slot, checkpoint(blobs, &goal, slot, now)?)?;
    Ok(())
}

fn criteria(spec: &GoalSpec, revision: Revision) -> GoalCriteria {
    let default = ["Fulfill the stated objective and report how it was checked.".to_owned()];
    let descriptions = if spec.criteria.is_empty() {
        default.as_slice()
    } else {
        &spec.criteria
    };
    GoalCriteria {
        revision,
        criteria: descriptions
            .iter()
            .enumerate()
            .map(|(index, description)| {
                (
                    CriterionId(index as u64 + 1),
                    Criterion {
                        description: description.clone(),
                        artifacts: Default::default(),
                        required_checks: Default::default(),
                    },
                )
            })
            .collect(),
    }
}

fn checked_target(
    tx: &GoalTransaction<'_>,
    blobs: &BlobStore,
    session: SessionId,
    target: GoalTarget,
) -> StoreResult<(GoalRecord, Goal)> {
    let record = tx.get_goal(target.id)?;
    require_owner(&record, session)?;
    if record.revision != target.revision {
        return Err(StoreError::Conflict(
            "goal changed; refresh its status and retry".into(),
        ));
    }
    let goal = read_goal(blobs, &record)?;
    Ok((record, goal))
}

fn require_owner(record: &GoalRecord, session: SessionId) -> StoreResult<()> {
    if record.session_id != session {
        return Err(StoreError::Invalid("goal belongs to another chat".into()));
    }
    Ok(())
}

fn no_active_run(tx: &GoalTransaction<'_>, session: SessionId) -> StoreResult<()> {
    if tx.active_run(session)?.is_some() {
        return Err(StoreError::Busy(
            "this chat already has an unfinished turn".into(),
        ));
    }
    Ok(())
}

fn request_pause(tx: &mut GoalTransaction<'_>, goal: &Goal) -> StoreResult<Option<RunLease>> {
    let Some(attempt) = goal.attempt() else {
        return Ok(None);
    };
    let run = tx.get_run(attempt.lease.run_id)?;
    if run.lease() == attempt.lease && matches!(run.state, RunState::Running | RunState::Waiting) {
        tx.execute_command(&CommandRequest::new(Command::RequestRunPause {
            lease: attempt.lease,
        }))?;
        return Ok(Some(attempt.lease));
    }
    Ok(None)
}

fn retire_idle_run(tx: &mut GoalTransaction<'_>, record: &GoalRecord) -> StoreResult<()> {
    if record.slot == GoalSlot::Active
        && let Some(run) = tx.active_run(record.session_id)?
        && tx.goal_owns_run(record.id, run.id)?
    {
        if matches!(run.state, RunState::Running | RunState::Waiting) {
            return Err(StoreError::Busy("the goal turn is still executing".into()));
        }
        close_run(tx, &run)?;
    }
    Ok(())
}

fn close_run(tx: &mut GoalTransaction<'_>, run: &Run) -> StoreResult<()> {
    tx.execute_command(&CommandRequest::new(Command::SetRunState {
        lease: run.lease(),
        state: RunState::Cancelled,
        reason: Some("goal cancelled".into()),
    }))?;
    Ok(())
}

fn promote(tx: &mut GoalTransaction<'_>, session: SessionId, now: TimestampMs) -> StoreResult<()> {
    if tx.active_goal(session)?.is_none()
        && tx.active_run(session)?.is_none()
        && let Some(queued) = tx.next_queued_goal(session)?
    {
        let wake = (queued.checkpoint.status == GoalStatusKind::Running).then_some(now);
        tx.promote_goal(queued.id, queued.revision, wake)?;
    }
    Ok(())
}

fn claim(
    store: &mut Store,
    blobs: &BlobStore,
    previous: &GoalRecord,
) -> StoreResult<Option<(Run, String)>> {
    let id = previous.id;
    let now = crate::now_ms();
    let mut spawn = None;
    let result = store.execute_goal_operation(
        blobs,
        CommandId::new(),
        &(id, previous.revision, "claim"),
        now,
        |tx| {
            let record = tx.get_goal(id)?;
            if record.revision != previous.revision || record.slot != GoalSlot::Active {
                return Err(StoreError::Conflict(
                    "scheduler observed an older goal revision".into(),
                ));
            }
            let mut goal = read_goal(blobs, &record)?;
            let item = goal
                .next_runnable(now)
                .ok_or_else(|| StoreError::Conflict("goal is no longer runnable".into()))?;
            let session = tx.get_session(record.session_id)?;
            let command = if let Some(run) = tx.active_run(session.id)? {
                if !tx.goal_owns_run(record.id, run.id)? {
                    return Err(StoreError::Busy(
                        "another turn already owns this chat".into(),
                    ));
                }
                Command::ResumeRun {
                    run_id: run.id,
                    expected_epoch: run.epoch,
                }
            } else if tx.goal_has_attempts(id)? {
                Command::BeginRun {
                    id: RunId::new(),
                    session_id: session.id,
                    branch_id: session.active_branch,
                }
            } else {
                let branch = tx.get_branch(session.active_branch)?;
                Command::BeginTurn {
                    id: RunId::new(),
                    session_id: session.id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    user_node_id: NodeId::new(),
                    message: Message::text(Role::User, goal.objective()),
                }
            };
            let result = tx.execute_command(&CommandRequest::new(command))?;
            let CommandResult::Run(run) = result.outcome.result else {
                return Err(StoreError::Corrupt(
                    "goal admission did not acquire a run".into(),
                ));
            };
            mutate(
                tx,
                blobs,
                &record,
                &mut goal,
                Authority::Controller,
                GoalCommand::Claim {
                    item,
                    lease: run.lease(),
                },
                now,
            )?;
            spawn = Some((run, prompt(&goal)));
            Ok(())
        },
    )?;
    if result.disposition != CommandDisposition::Applied {
        return Ok(None);
    }
    Ok(spawn)
}

fn settle(store: &mut Store, blobs: &BlobStore, id: GoalId, lease: RunLease) -> StoreResult<()> {
    let now = crate::now_ms();
    let previous = store.get_goal(id)?;
    if previous
        .checkpoint
        .attempt
        .is_none_or(|attempt| attempt.lease != lease)
    {
        return Ok(());
    }
    store
        .execute_goal_operation(blobs, CommandId::new(), &(id, lease, "settle"), now, |tx| {
            let record = tx.get_goal(id)?;
            let mut goal = read_goal(blobs, &record)?;
            let run = tx.get_run(lease.run_id)?;
            let mut record = record;
            if run.pause_requested
                && !matches!(
                    goal.status(now),
                    GoalStatus::Paused { .. } | GoalStatus::Cancelled
                )
            {
                let reason = if run.pause_reason.as_deref() == Some("user_requested_stop") {
                    PauseReason::RuntimeStopped
                } else {
                    PauseReason::TurnAborted
                };
                record = mutate(
                    tx,
                    blobs,
                    &record,
                    &mut goal,
                    Authority::Controller,
                    GoalCommand::Pause(reason),
                    now,
                )?;
            }
            if matches!(goal.status(now), GoalStatus::Cancelled) && !run.state.is_terminal() {
                close_run(tx, &run)?;
            }
            let Some(attempt) = goal.attempt() else {
                return Err(StoreError::Corrupt(
                    "goal controller is missing its attempt".into(),
                ));
            };
            let progress = goal.work()[&attempt.item].progress.clone();
            let directive = settlement(tx, &run)?;
            mutate(
                tx,
                blobs,
                &record,
                &mut goal,
                Authority::Controller,
                GoalCommand::Settle {
                    lease,
                    progress,
                    directive,
                },
                now,
            )?;
            promote(tx, record.session_id, now)?;
            Ok(())
        })
        .map(|_| ())
}

fn settlement(tx: &GoalTransaction<'_>, run: &Run) -> StoreResult<AttemptDirective> {
    let mut after = None;
    loop {
        let tools = tx.list_run_tools(run.id, after, 128)?;
        if tools.is_empty() {
            break;
        }
        for tool in tools {
            after = Some(tool.id);
            if tool.state == ToolState::OutcomeUnknown {
                return Ok(AttemptDirective::ObserveBlocked(
                    BlockReason::UncertainEffect {
                        invocation: tool.id,
                    },
                ));
            }
        }
    }
    if run.state == RunState::Blocked {
        return Ok(AttemptDirective::ObserveBlocked(dependency(
            run.reason
                .clone()
                .unwrap_or_else(|| "the goal turn was blocked".into()),
        )));
    }
    Ok(AttemptDirective::Continue)
}

fn dependency(mut detail: String) -> BlockReason {
    if detail.len() > 1_024 {
        let end = detail
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= 1_024)
            .last()
            .unwrap_or(0);
        detail.truncate(end);
    }
    BlockReason::Dependency {
        dependency: DependencyId(1),
        detail,
        next_action: "Resolve the run dependency and re-evaluate the goal.".into(),
    }
}

fn mutate(
    tx: &mut GoalTransaction<'_>,
    blobs: &BlobStore,
    record: &GoalRecord,
    goal: &mut Goal,
    authority: Authority,
    command: GoalCommand,
    now: TimestampMs,
) -> StoreResult<GoalRecord> {
    let reopen = matches!(command, GoalCommand::Reopen);
    let transition = goal
        .apply(
            authority,
            record.checkpoint.controller_revision,
            command,
            now,
        )
        .map_err(goal_error)?;
    let slot = if reopen {
        GoalSlot::Active
    } else {
        record.slot
    };
    let checkpoint = checkpoint(blobs, goal, slot, now)?;
    let detail = write_json(blobs, GOAL_EVENT_MEDIA_TYPE, &transition.event)?;
    if reopen {
        tx.reopen_goal(record.id, record.revision, checkpoint, detail)
    } else {
        tx.checkpoint_goal(record.id, record.revision, checkpoint, detail)
    }
}

fn checkpoint(
    blobs: &BlobStore,
    goal: &Goal,
    slot: GoalSlot,
    now: TimestampMs,
) -> StoreResult<GoalCheckpoint> {
    let status = goal.status(now);
    let wake_at = if slot == GoalSlot::Active && goal.attempt().is_none() {
        match &status {
            GoalStatus::Running => Some(now),
            GoalStatus::Waiting {
                reason: WaitReason::Backoff { until },
                ..
            } => Some(*until),
            _ => None,
        }
    } else {
        None
    };
    let status = match status {
        GoalStatus::Running => GoalStatusKind::Running,
        GoalStatus::Waiting { .. } => GoalStatusKind::Waiting,
        GoalStatus::Paused { .. } => GoalStatusKind::Paused,
        GoalStatus::Blocked { .. } => GoalStatusKind::Blocked,
        GoalStatus::Complete => GoalStatusKind::Complete,
        GoalStatus::Cancelled => GoalStatusKind::Cancelled,
    };
    Ok(GoalCheckpoint {
        controller_revision: goal.revision(),
        status,
        wake_at,
        attempt: goal.attempt().map(|attempt| GoalAttempt {
            item: attempt.item.0,
            lease: attempt.lease,
        }),
        state: write_json(blobs, GOAL_STATE_MEDIA_TYPE, goal)?,
    })
}

fn write_json(blobs: &BlobStore, media_type: &str, value: &impl Serialize) -> StoreResult<BlobRef> {
    let bytes = serde_json::to_vec(value)?;
    blobs.put(bytes.as_slice(), media_type, bytes.len() as u64)
}

fn read_goal(blobs: &BlobStore, record: &GoalRecord) -> StoreResult<Goal> {
    let reader = blobs.open_reader(&record.checkpoint.state)?;
    let goal: Goal = serde_json::from_reader(std::io::BufReader::new(reader))?;
    let session = match goal.owner() {
        GoalOwner::Root { session } | GoalOwner::Delegated { session, .. } => session,
    };
    let attempt = goal.attempt().map(|attempt| GoalAttempt {
        item: attempt.item.0,
        lease: attempt.lease,
    });
    if goal.id() != record.id
        || session != record.session_id
        || goal.revision() != record.checkpoint.controller_revision
        || attempt != record.checkpoint.attempt
    {
        return Err(StoreError::Corrupt(
            "goal checkpoint and controller state differ".into(),
        ));
    }
    Ok(goal)
}

fn prompt(goal: &Goal) -> String {
    let mut prompt = format!(
        "Continue this persistent goal at criteria revision {}.\nObjective: {}\nAcceptance criteria:",
        goal.criteria().revision,
        goal.objective(),
    );
    for (id, criterion) in &goal.criteria().criteria {
        use std::fmt::Write;
        let _ = write!(prompt, "\n{}: {}", id.0, criterion.description);
    }
    prompt
}

fn goal_error(error: GoalError) -> StoreError {
    match error {
        GoalError::StaleRevision { .. }
        | GoalError::ActiveAttempt
        | GoalError::NotRunnable
        | GoalError::StaleLease
        | GoalError::RecoveryBlocked(_) => StoreError::Conflict(error.to_string()),
        _ => StoreError::Invalid(error.to_string()),
    }
}

fn runtime_error(error: StoreError) -> RuntimeError {
    RuntimeError::State(error.to_string())
}
