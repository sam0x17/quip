//! Explicit user goal commands and queue ownership.

use super::*;
use quip_store::GoalOperationExecution;

fn first_intent(first: &FirstTurnRequest<GoalRequest>) -> impl Serialize {
    ("first_goal_v1", first)
}

pub(crate) fn replay_first(
    store: &Store,
    first: &FirstTurnRequest<GoalRequest>,
) -> StoreResult<Option<GoalOperationOutcome>> {
    store.replay_goal_operation(first.turn.id, &first_intent(first))
}

pub(crate) fn apply_first(
    store: &mut Store,
    blobs: &BlobStore,
    first: &FirstTurnRequest<GoalRequest>,
    now: TimestampMs,
) -> StoreResult<GoalOperationExecution> {
    store.execute_goal_operation(blobs, first.turn.id, &first_intent(first), now, |tx| {
        // A newly created root cannot have an earlier run or tool effect.
        let goal = tx.create_first_goal(first, |id, session, slot, spec| {
            initial_checkpoint(blobs, id, session, slot, spec, now)
        })?;
        if goal.slot == GoalSlot::Queued {
            promote(tx, goal.session_id, now)?;
        }
        Ok(())
    })
}

pub(super) fn apply(
    store: &mut Store,
    blobs: &BlobStore,
    request: &GoalRequest,
    engine_available: bool,
) -> StoreResult<(GoalOperationOutcome, Option<RunLease>)> {
    apply_at(store, blobs, request, engine_available, crate::now_ms())
}

pub(crate) fn apply_at(
    store: &mut Store,
    blobs: &BlobStore,
    request: &GoalRequest,
    engine_available: bool,
    now: TimestampMs,
) -> StoreResult<(GoalOperationOutcome, Option<RunLease>)> {
    let mut cancellation = None;
    let execution = store.execute_goal_operation(
        blobs,
        request.id,
        &(request.session_id, &request.command),
        now,
        |tx| {
            let session = tx.get_session(request.session_id)?;
            let id = GoalId(request.id.0);
            match &request.command {
                GoalUserCommand::Create { spec } | GoalUserCommand::CreateAfterChat { spec, .. } => {
                    if let GoalUserCommand::CreateAfterChat { lease, .. } = &request.command {
                        tx.yield_paused_child_wake(session.id, *lease)?;
                    }
                    no_active_run(tx, session.id)?;
                    create(tx, blobs, id, &session, GoalSlot::Active, spec, now)?;
                }
                GoalUserCommand::Queue { spec } => {
                    // Reserve the objective now. The current chat will
                    // yield after its pending calls settle. An attempt is
                    // still admitted only after that turn releases the chat.
                    if tx.active_goal(session.id)?.is_none()
                        && (session.parent_id.is_some() || !tx.chat_can_yield_to_goal(session.id)?)
                    {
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
                    if let Some(run) = tx.active_run(session.id)?
                        && !tx.goal_owns_run(record.id, run.id)?
                    {
                        return Err(StoreError::Conflict(
                            "Finish the current chat turn before replacing the goal.".into(),
                        ));
                    }
                    retire_idle_run(tx, &record)?;
                    // An interrupted process can still own the chat. A
                    // replacement goal would have no way to acquire it.
                    no_active_run(tx, session.id)?;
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
                            // Editing resets the no-progress limit. A blocked
                            // goal could otherwise wake into a chat that is
                            // still running or paused on an independent turn.
                            if record.slot == GoalSlot::Active
                                && record.checkpoint.status == GoalStatusKind::Blocked
                                && let Some(run) = tx.active_run(session.id)?
                                && !tx.goal_owns_run(record.id, run.id)?
                            {
                                return Err(StoreError::Conflict(
                                    "Finish the current chat turn before editing the blocked goal."
                                        .into(),
                                ));
                            }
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
                        GoalUserCommand::StopAfterTool { target, cancel, .. } => (
                            *target,
                            if *cancel {
                                GoalCommand::Cancel
                            } else {
                                GoalCommand::Pause(PauseReason::UserRequested)
                            },
                        ),
                        GoalUserCommand::Pause { target } => {
                            (*target, GoalCommand::Pause(PauseReason::UserRequested))
                        }
                        GoalUserCommand::Resume { target, retry_item }
                        | GoalUserCommand::ResumeAfterChat {
                            target, retry_item, ..
                        } => (
                            *target,
                            GoalCommand::Resume {
                                retry_item: retry_item.map(WorkItemId),
                            },
                        ),
                        GoalUserCommand::Cancel { target } => (*target, GoalCommand::Cancel),
                        GoalUserCommand::Reopen { target } => (*target, GoalCommand::Reopen),
                        _ => unreachable!("handled creation commands"),
                    };
                    let (mut record, mut goal) = checked_target(tx, blobs, session.id, target)?;
                    if let GoalUserCommand::ResumeAfterChat { lease, .. } = command {
                        if record.slot != GoalSlot::Active
                            || goal.attempt().is_some()
                            || !matches!(
                                record.checkpoint.status,
                                GoalStatusKind::Paused | GoalStatusKind::Blocked
                            )
                        {
                            return Err(StoreError::Conflict(
                                "The goal changed before it could resume.".into(),
                            ));
                        }
                        tx.yield_chat_turn(session.id, *lease)?;
                    }
                    if matches!(operation, GoalCommand::Resume { .. } | GoalCommand::Reopen) {
                        if let Some(run) = tx.active_run(session.id)? {
                            if !tx.goal_owns_run(record.id, run.id)? {
                                return Err(StoreError::Conflict(
                                    "Finish the current chat turn before resuming the goal.".into(),
                                ));
                            }
                            // The user picked this exact goal revision. Close its
                            // interrupted tool group before the controller looks up
                            // receipts, so no sibling call can run on the next claim.
                            if matches!(operation, GoalCommand::Resume { .. })
                                && goal.attempt().is_none()
                                && tx.session_has_unknown_tool_effects(session.id)?
                            {
                                tx.recover_goal_turn(record.id, run.lease())?;
                            }
                        }
                        // A work item only names the first unknown invocation.
                        // Never commit a resume if another one would stop the
                        // scheduler from acquiring the next turn.
                        if tx.session_has_unknown_tool_effects(session.id)? {
                            return Err(StoreError::Conflict(
                                "Quip could not safely recover every interrupted tool. The goal is unchanged.".into(),
                            ));
                        }
                        record = reconcile_goal(tx, blobs, record, &mut goal, now)?;
                    }
                    if let GoalCommand::Resume { retry_item } = &operation {
                        record =
                            retry_model_failure(tx, blobs, record, &mut goal, *retry_item, now)?;
                    }
                    if let GoalUserCommand::StopAfterTool { lease, .. } = command {
                        // The executor observes the halt between calls. Do not
                        // interrupt a tool or fence its result out of the journal.
                        if record.slot != GoalSlot::Active
                            || goal.attempt().is_none_or(|attempt| attempt.lease != *lease)
                        {
                            return Err(StoreError::Conflict(
                                "The goal attempt changed before the stop was queued.".into(),
                            ));
                        }
                    } else if matches!(operation, GoalCommand::Pause(_) | GoalCommand::Cancel) {
                        cancellation = request_pause(tx, &goal)?;
                    }
                    if matches!(operation, GoalCommand::Cancel) && goal.attempt().is_none() {
                        retire_idle_run(tx, &record)?;
                    }
                    let release_engine_wait =
                        engine_available && matches!(operation, GoalCommand::Reopen);
                    let record = mutate(
                        tx,
                        blobs,
                        &record,
                        &mut goal,
                        Authority::User,
                        operation,
                        now,
                    )?;
                    if release_engine_wait {
                        release_engine_waiters(tx, blobs, record, &mut goal, now)?;
                    }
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
    let initial = initial_checkpoint(blobs, id, session, slot, spec, now)?;
    tx.create_goal(id, session.id, slot, initial)?;
    Ok(())
}

fn initial_checkpoint(
    blobs: &BlobStore,
    id: GoalId,
    session: &Session,
    slot: GoalSlot,
    spec: &GoalSpec,
    now: TimestampMs,
) -> StoreResult<GoalCheckpoint> {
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
    checkpoint(blobs, &goal, slot, now)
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

pub(super) fn require_owner(record: &GoalRecord, session: SessionId) -> StoreResult<()> {
    if record.session_id != session {
        return Err(StoreError::Invalid("goal belongs to another chat".into()));
    }
    Ok(())
}

fn reconcile_goal(
    tx: &mut GoalTransaction<'_>,
    blobs: &BlobStore,
    mut record: GoalRecord,
    goal: &mut Goal,
    now: TimestampMs,
) -> StoreResult<GoalRecord> {
    let effects: Vec<_> = goal
        .work()
        .values()
        .filter_map(|item| {
            if let WorkAvailability::Blocked {
                reason: BlockReason::UncertainEffect { invocation },
            } = item.availability
            {
                Some((item.id, invocation))
            } else {
                None
            }
        })
        .collect();
    for (item, invocation) in effects {
        let Some(receipt) = tx.reconciliation_receipt(invocation)? else {
            continue;
        };
        record = mutate(
            tx,
            blobs,
            &record,
            goal,
            Authority::Controller,
            GoalCommand::ReconcileEffect {
                item,
                invocation,
                receipt,
                availability: WorkAvailability::Ready,
            },
            now,
        )?;
    }
    Ok(record)
}

/// Answer, summary and context failures are saved as generic dependencies.
/// Only an explicit retry of the matching goal and run can release one.
/// The router checks the window again before any model request.
fn retry_model_failure(
    tx: &mut GoalTransaction<'_>,
    blobs: &BlobStore,
    record: GoalRecord,
    goal: &mut Goal,
    retry_item: Option<WorkItemId>,
    now: TimestampMs,
) -> StoreResult<GoalRecord> {
    let Some((item, reason)) = goal
        .work()
        .values()
        .find_map(|item| match &item.availability {
            WorkAvailability::Blocked {
                reason:
                    BlockReason::Dependency {
                        dependency: DependencyId(1),
                        detail,
                        ..
                    },
            } if retry_item.is_none_or(|id| item.id == id) && retryable_failure(detail) => {
                Some((item, detail.as_str()))
            }
            _ => None,
        })
    else {
        return Ok(record);
    };
    if record.slot != GoalSlot::Active
        || goal.attempt().is_some()
        || !match tx.active_run(record.session_id)? {
            Some(run) => {
                retry_reason(&run, RunState::Blocked) == Some(reason)
                    && tx.goal_owns_run(record.id, run.id)?
            }
            None => yielded_reason(tx, &record)?.as_deref() == Some(reason),
        }
    {
        return Ok(record);
    }
    let operation = GoalCommand::Observe {
        item: item.id,
        progress: item.progress.clone(),
        availability: WorkAvailability::Ready,
    };
    mutate(
        tx,
        blobs,
        &record,
        goal,
        Authority::Controller,
        operation,
        now,
    )
}

fn no_active_run(tx: &GoalTransaction<'_>, session: SessionId) -> StoreResult<()> {
    if tx.active_run(session)?.is_some() {
        return Err(StoreError::Busy(
            "this chat already has an unfinished turn".into(),
        ));
    }
    if tx.session_has_unknown_tool_effects(session)? {
        return Err(StoreError::Conflict(
            "Send a new message to recover the interrupted tool before starting a goal.".into(),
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
        close_run(tx, record.id, &run)?;
    }
    Ok(())
}

/// Cancellation can arrive either before the executor reports its final
/// state or after its goal attempt settles. Preserve the missing tool result
/// in the chat in both cases before the goal gives up the active slot.
pub(super) fn close_run(tx: &mut GoalTransaction<'_>, id: GoalId, run: &Run) -> StoreResult<()> {
    // If a process outlives cancellation the store leaves its stopped
    // turn addressable. Enter can check again once the process exits.
    tx.cancel_goal_turn(id, run.lease())
}

pub(super) fn promote(
    tx: &mut GoalTransaction<'_>,
    session: SessionId,
    now: TimestampMs,
) -> StoreResult<()> {
    if tx.active_goal(session)?.is_none()
        && tx.active_run(session)?.is_none()
        && let Some(queued) = tx.next_queued_goal(session)?
    {
        let wake = (queued.checkpoint.status == GoalStatusKind::Running).then_some(now);
        tx.promote_goal(queued.id, queued.revision, wake)?;
    }
    Ok(())
}

#[cfg(test)]
mod first_tests;
