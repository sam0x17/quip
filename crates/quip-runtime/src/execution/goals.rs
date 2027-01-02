//! Daemon admission and user controls for persistent goal loops.

mod archive;
pub(super) mod control;
#[cfg(feature = "bench")]
pub(crate) use control::apply_at;
mod evidence;
mod permissions;
mod setup;
#[cfg(test)]
mod tests;

use super::*;
pub(crate) use archive::archive_session;
use control::{close_run, promote, require_owner};
pub(crate) use permissions::{GoalSettings, LastCeiling};
use quip_agent::compaction::{CompactionError, EMPTY_SUMMARY, SUMMARY_LENGTH_LIMIT, TOOL_SUMMARY};
use quip_agent::executor::{TOOL_ARGUMENTS_INVALID, TOOL_ARGUMENTS_TOO_LARGE};
use quip_agent::goals::{
    AttemptDirective, Authority, BlockReason, Criterion, CriterionId, DependencyId, Digest, Goal,
    GoalCommand, GoalCriteria, GoalError, GoalEvent, GoalOwner, GoalStatus, PauseReason,
    ProgressSnapshot, WaitReason, WorkAvailability, WorkItemId, WorkRegistration,
};
use quip_store::{
    GOAL_EVENT_MEDIA_TYPE, GOAL_STATE_MEDIA_TYPE, GoalTransaction, Store, StoreError,
};
use serde::Serialize;
pub(super) use setup::SetupReport;
use sha2::{Digest as _, Sha256};
use std::time::Duration;

type StoreResult<T> = quip_store::Result<T>;
type ControlResult = std::result::Result<ServerResult, ProtocolError>;

/// Cancelling a held goal during ordinary conversation leaves its queue
/// behind the user's turn. A paused or otherwise unfinished turn still owns
/// the chat. Never retire it or release an unresolved effect here.
pub(super) fn promote_idle_queue(
    store: &mut Store,
    blobs: &BlobStore,
    session: SessionId,
) -> StoreResult<()> {
    let Some(queued) = store.next_queued_goal(session)? else {
        return Ok(());
    };
    if store.active_goal(session)?.is_some()
        || store.active_run(session)?.is_some()
        || store.session_has_unknown_tool_effects(session)?
        || store.get_session(session)?.archived
    {
        return Ok(());
    }
    let now = crate::now_ms();
    store.execute_goal_operation(
        blobs,
        CommandId::new(),
        &(queued.id, queued.revision, "promote_idle_queue"),
        now,
        |tx| promote(tx, session, now),
    )?;
    Ok(())
}

impl Supervisor {
    /// Settles the attempts the previous daemon left outstanding and readies
    /// the goals whose chat's directory or snapshot is usable again. Unless
    /// `[goals]` lets goals resume after a restart, it then pauses every goal
    /// that would run, those it just readied included, before the scheduler
    /// can claim one, and keeps the count for lifecycle inspections. Last it
    /// releases the work that waited for the engine, which leaves a paused
    /// goal paused, so a goal the user resumes later does not wait for an
    /// engine that is already up.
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
                self.settle_goal(goal.id, attempt.lease, None).await?;
            }
        }
        // The daemon may have stopped between the ordinary turn's final
        // write and its completion notification. Recover its queue before
        // applying the same startup pause policy as for every active goal.
        let mut after = None;
        loop {
            let blobs = self.blobs.clone();
            after = self
                .journal
                .call(move |store| {
                    let page = store.unclaimed_goal_queues(after, 64)?;
                    for &session in &page {
                        promote_idle_queue(store, &blobs, session)?;
                    }
                    Ok(page.last().copied())
                })
                .await
                .map_err(runtime_error)?;
            if after.is_none() {
                break;
            }
        }
        self.recheck_binding_blocks().await;
        if !self.resume_goals_after_restart() {
            self.goals_paused_at_startup = self.pause_goals_after_restart().await?;
            if self.goals_paused_at_startup > 0 {
                eprintln!(
                    "quip: {}",
                    crate::lifecycle::goals_paused_notice(self.goals_paused_at_startup)
                );
            }
        }
        self.wake_engine_goals().await?;
        // The settings may have changed while the daemon was stopped.
        self.wake_permission_goals().await
    }

    /// How many goals startup recovery paused because the saved settings do
    /// not resume goals after a restart.
    pub fn goals_paused_at_startup(&self) -> u64 {
        self.goals_paused_at_startup
    }

    /// A daemon without saved settings resumes goals, as before `[goals]`.
    fn resume_goals_after_restart(&self) -> bool {
        self.live_settings
            .as_ref()
            .is_none_or(|live| live.goals_at_startup().resume_after_restart)
    }

    /// Pauses each active goal that is running or waiting, timed retries
    /// included, in a goal operation of its own. A crash partway leaves the
    /// rest for the next start, which skips the goals already paused.
    async fn pause_goals_after_restart(&mut self) -> Result<u64> {
        let mut paused = 0;
        let mut cursor = None;
        loop {
            let blobs = self.blobs.clone();
            let (count, next) = self
                .journal
                .call(move |store| pause_page_after_restart(store, &blobs, cursor))
                .await
                .map_err(runtime_error)?;
            paused += count;
            cursor = next;
            if cursor.is_none() {
                break Ok(paused);
            }
        }
    }

    pub fn goal_deadline(&self) -> Option<TimestampMs> {
        // A probe's end wakes goals again.
        if self.dispatch_closed() {
            return None;
        }
        if !self.engine_available() || !self.at_active_work_limit() {
            self.goal_wake_at
                .into_iter()
                .chain(self.binding_recheck_at)
                .min()
        } else {
            None
        }
    }

    pub async fn schedule_goals(&mut self) -> Result<()> {
        // A probe's end wakes goals again, and the binding recheck with them.
        if self.dispatch_closed() {
            return Ok(());
        }
        if self
            .binding_recheck_at
            .is_some_and(|at| at <= crate::now_ms())
        {
            self.recheck_binding_blocks().await;
        }
        let page = self
            .journal
            .call(|store| store.ready_goals(crate::now_ms(), None, 1))
            .await
            .map_err(runtime_error)?;
        let Some(record) = page.into_iter().next() else {
            return self.refresh_goal_wake().await.map_err(runtime_error);
        };
        if !self.engine_available() {
            self.observe_before_claim(
                record,
                WorkAvailability::Waiting {
                    reason: WaitReason::EngineDisabled,
                },
            )
            .await
            .map_err(runtime_error)?;
            return self.refresh_goal_wake().await.map_err(runtime_error);
        }
        // The goal stays as it is, charged nothing, until the settings read
        // again and their watch wakes this scheduler.
        if self.settings_held() {
            self.goal_wake_at = None;
            return Ok(());
        }
        let session = self
            .journal
            .get_session(record.session_id)
            .await
            .map_err(runtime_error)?;
        let prepared = match self.prepare_execution(session) {
            Ok(prepared) => prepared,
            Err(error) => {
                let reason = preparation_block(error);
                if binding_dependency(&reason) {
                    self.arm_binding_recheck();
                }
                self.block_before_claim(record, reason)
                    .await
                    .map_err(runtime_error)?;
                return self.refresh_goal_wake().await.map_err(runtime_error);
            }
        };
        if self.workspace_busy(&prepared) {
            // A completing owner refreshes the deadline after shared writes.
            self.goal_wake_at = None;
            return Ok(());
        }
        let blobs = self.blobs.clone();
        let lookup = record.clone();
        let claimed = self
            .journal
            .call(move |store| claim(store, &blobs, &lookup))
            .await;
        match claimed {
            Ok(Some((run, turn, trigger))) => {
                let wake = match trigger {
                    Some(trigger) => self
                        .coordination
                        .wake_prompt(&trigger)
                        .await
                        .map_err(runtime_error)?,
                    None => None,
                };
                self.spawn_run(
                    &run,
                    prepared,
                    Some(turn),
                    wake,
                    super::RunOrigin::Goal,
                    None,
                );
            }
            Ok(None) => {}
            Err(
                StoreError::Conflict(reason)
                | StoreError::Busy(reason)
                | StoreError::Invalid(reason),
            ) => {
                self.block_before_claim(record, dependency(reason))
                    .await
                    .map_err(runtime_error)?;
            }
            Err(error) => return Err(runtime_error(error)),
        }
        self.refresh_goal_wake().await.map_err(runtime_error)
    }

    async fn block_before_claim(
        &self,
        previous: GoalRecord,
        reason: BlockReason,
    ) -> StoreResult<()> {
        self.observe_before_claim(previous, WorkAvailability::Blocked { reason })
            .await
    }

    async fn observe_before_claim(
        &self,
        previous: GoalRecord,
        availability: WorkAvailability,
    ) -> StoreResult<()> {
        let blobs = self.blobs.clone();
        self.journal
            .call(move |store| {
                let now = crate::now_ms();
                store
                    .execute_goal_operation(
                        &blobs,
                        CommandId::new(),
                        &(previous.id, previous.revision, "observe_admission"),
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
                                    availability,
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
        if let GoalUserCommand::ResumeAfterChat { lease, .. }
        | GoalUserCommand::CreateAfterChat { lease, .. } = &request.command
            && self.active.contains_key(&lease.run_id)
        {
            return Err(protocol(
                ErrorCode::Conflict,
                "Wait for the current chat turn to finish before starting or resuming a goal.",
            ));
        }
        if self.branch_summaries.owns_session(request.session_id) {
            return Err(protocol(
                ErrorCode::Busy,
                "wait for this chat's summary before changing its goal",
            ));
        }
        let blobs = self.blobs.clone();
        let engine_available = self.engine_available();
        let boundary = match &request.command {
            GoalUserCommand::StopAfterTool { target, lease, .. } => self
                .active
                .get(&lease.run_id)
                .filter(|active| {
                    active.lease == *lease
                        && active.session_id == request.session_id
                        && active.goal == Some(target.id)
                })
                .and_then(|active| active.stop_after_tool.clone()),
            _ => None,
        };
        let (outcome, cancel) = self
            .journal
            .call(move |store| {
                match store.get_agent(request.session_id) {
                    Ok(_) => {
                        return Err(StoreError::Invalid(
                            "the parent assigns work to coordinated child chats".into(),
                        ));
                    }
                    Err(StoreError::NotFound { .. }) => {}
                    Err(error) => return Err(error),
                }
                let result = control::apply(store, &blobs, &request, engine_available)?;
                // Arm the exact executor inside the ordered journal job. A
                // subsequent tool commit must observe the accepted request.
                if let Some(boundary) = boundary {
                    boundary.cancel();
                }
                Ok(result)
            })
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
        // A grant made while the goal was paused or cancelled readies its
        // work now that it can run, and work that still waits arms the
        // settings watch again.
        self.check_permission_goals(|| {})
            .await
            .map_err(store_error)?;
        Ok(ServerResult::GoalCommand(outcome))
    }

    /// Settles the attempt under `lease`, whose checks last read `last` as
    /// the settings ceiling. Returns whether its work now waits for a
    /// permission.
    pub(super) async fn settle_goal(
        &mut self,
        id: GoalId,
        lease: RunLease,
        last: Option<AgentPermissions>,
    ) -> Result<bool> {
        let blobs = self.blobs.clone();
        let engine_available = self.engine_available();
        let settings = self.goal_settings(last);
        let blocked = self
            .journal
            .call(move |store| settle(store, &blobs, id, lease, engine_available, settings))
            .await
            .map_err(runtime_error)?;
        self.refresh_goal_wake().await.map_err(runtime_error)?;
        Ok(blocked)
    }

    /// The settings that goal work is settled or woken under: those now,
    /// within `last`, what an attempt's checks last read. Settings that
    /// cannot be read now leave `last`, or full access.
    fn goal_settings(&self, last: Option<AgentPermissions>) -> GoalSettings {
        GoalSettings {
            permissions: permissions::settled_settings(self.settings_permissions(), last),
            browser: self.browsers.is_some(),
        }
    }

    /// The agent permissions in settings, or `None` while they cannot be
    /// read.
    fn settings_permissions(&self) -> Option<AgentPermissions> {
        match self.coordination.ceiling() {
            quip_agent::executor::Ceiling::Ready(permissions)
            | quip_agent::executor::Ceiling::Limited { permissions, .. } => Some(permissions),
            quip_agent::executor::Ceiling::Held { .. } => None,
        }
    }

    /// A grant, engine restart or repaired binding may have arrived while
    /// an independent user turn owned this chat. Recheck just its goal.
    /// The caller refreshes the scheduler deadline after these writes.
    pub(super) async fn wake_after_chat(&self, record: GoalRecord) -> Result<()> {
        let blobs = self.blobs.clone();
        let engine = self.engine_available();
        let settings = self.settings_permissions().map(|permissions| GoalSettings {
            permissions,
            browser: self.browsers.is_some(),
        });
        self.journal
            .call(move |store| {
                let session = record.session_id;
                let goal = read_goal(&blobs, &record)?;
                let needs = |test: fn(&WorkAvailability) -> bool| {
                    goal.work().values().any(|item| test(&item.availability))
                };
                if engine && needs(waits_for_engine) {
                    wake_engine_goal(store, &blobs, &record)?;
                }
                if needs(blocked_by_binding) {
                    // The chat passed admission to start the user turn.
                    // A new binding problem blocks again at admission.
                    release_binding_blocks(store, &blobs, session)?;
                }
                if needs(|availability| {
                    matches!(
                        availability,
                        WorkAvailability::Blocked {
                            reason: BlockReason::Permission { .. }
                        }
                    )
                }) {
                    // An earlier wake in this batch may have advanced the
                    // revision. A still-blocked grant keeps its watch.
                    let current = store.get_goal(record.id)?;
                    permissions::wake_permission_goal(store, &blobs, &current, settings)?;
                }
                Ok(())
            })
            .await
            .map_err(runtime_error)
    }

    pub(crate) async fn wake_engine_goals(&mut self) -> Result<()> {
        if self.engine_available() {
            let mut cursor = None;
            loop {
                let blobs = self.blobs.clone();
                cursor = self
                    .journal
                    .call(move |store| {
                        let page = store.active_goals(cursor, 64)?;
                        for record in &page {
                            wake_engine_goal(store, &blobs, record)?;
                        }
                        Ok(page.last().map(|record| record.id))
                    })
                    .await
                    .map_err(runtime_error)?;
                if cursor.is_none() {
                    break;
                }
            }
        }
        self.refresh_goal_wake().await.map_err(runtime_error)
    }

    /// Readies goal work blocked on a permission that the settings now let
    /// its session use, or that no settings change could give it, and arms
    /// the settings watch while some still waits. The watch compares the
    /// settings file with its key from before this check read the settings,
    /// so a change made after that read is seen at the next tick, and the
    /// permissions the file reads as with those this check read, which
    /// change without the file when a removed file's grace ends.
    pub(super) async fn wake_permission_goals(&mut self) -> Result<()> {
        self.check_permission_goals(|| {})
            .await
            .map_err(runtime_error)
    }

    /// Does what [`Self::wake_permission_goals`] does, and runs `after_read`
    /// right after reading the settings, where a test saves them.
    pub(super) async fn check_permission_goals(
        &mut self,
        after_read: impl FnOnce(),
    ) -> StoreResult<()> {
        let key = self.coordination.settings_key();
        let permissions = self.settings_permissions();
        after_read();
        // Nothing is readied until the settings read again.
        let settings = permissions.map(|permissions| GoalSettings {
            permissions,
            browser: self.browsers.is_some(),
        });
        let mut waiting = false;
        let mut cursor = None;
        loop {
            let blobs = self.blobs.clone();
            let (last, blocked) = self
                .journal
                .call(move |store| {
                    let page = store.active_goals(cursor, 64)?;
                    let mut blocked = false;
                    for record in &page {
                        blocked |=
                            permissions::wake_permission_goal(store, &blobs, record, settings)?;
                    }
                    Ok((page.last().map(|record| record.id), blocked))
                })
                .await?;
            waiting |= blocked;
            cursor = last;
            if cursor.is_none() {
                break;
            }
        }
        // Settings that do not come from the file never change, so there is
        // nothing to watch for.
        self.permission_watch = key
            .filter(|_| waiting)
            .map(|key| PermissionWatch { key, permissions });
        self.notify_agent_scheduler();
        self.refresh_goal_wake().await
    }

    /// Whether the settings changed since the last check of goal work that
    /// waits for a permission: the file, or the permissions it reads as.
    pub(super) fn permission_settings_changed(&self) -> bool {
        self.permission_watch.is_some_and(|watch| {
            self.coordination.settings_key() != Some(watch.key)
                || self.settings_permissions() != watch.permissions
        })
    }

    /// Make work items of `sessions`' goals that a missing directory or an
    /// unusable snapshot blocked ready again, with the controller's
    /// authority, after the chats' binding changed. An item that still
    /// cannot run blocks again at its next admission. This never undoes the
    /// change that led here: a goal that cannot be re-evaluated is logged by
    /// its chat and the error's kind, and keeps its block.
    pub(super) async fn reevaluate_binding_blocks(&mut self, sessions: Vec<SessionId>) {
        let blobs = self.blobs.clone();
        let lookup = sessions.clone();
        let result = self
            .journal
            .call(move |store| {
                let mut changed = false;
                let mut failed = Vec::new();
                for session in lookup {
                    match release_binding_blocks(store, &blobs, session) {
                        Ok(released) => changed |= released,
                        Err(error) => failed.push((session, error.code())),
                    }
                }
                Ok((changed, failed))
            })
            .await;
        let changed = match result {
            Ok((changed, failed)) => {
                for (session, code) in failed {
                    self.arm_binding_recheck();
                    binding_reevaluation_failed(session, code);
                }
                changed
            }
            Err(error) => {
                self.arm_binding_recheck();
                for session in sessions {
                    binding_reevaluation_failed(session, error.code());
                }
                return;
            }
        };
        if changed && let Err(error) = self.refresh_goal_wake().await {
            self.arm_binding_recheck();
            eprintln!(
                "quip: the next goal wake was not read after a binding change ({:?})",
                error.code()
            );
        }
    }

    pub(super) async fn refresh_goal_wake(&mut self) -> StoreResult<()> {
        self.goal_wake_at = self.journal.call(|store| store.next_goal_wake()).await?;
        Ok(())
    }

    /// Whether the goal controller owns mail wakes for `session`, after
    /// readying a waiting item that its mail is for. A paused goal with
    /// one-turn answers and a goal blocked other than by an unknown effect
    /// leave the wake to the agent scheduler, which starts an answer run.
    pub(super) async fn wake_agent_goal(&mut self, session: SessionId) -> Result<bool> {
        let blobs = self.blobs.clone();
        let paused_root = self.coordination.settings().mail.paused_root;
        let result = self
            .journal
            .call(move |store| {
                let Some(record) = store.active_goal(session)? else {
                    return Ok((false, false));
                };
                if record.checkpoint.attempt.is_none() {
                    match record.checkpoint.status {
                        GoalStatusKind::Paused if paused_root == PausedRootMail::OneTurn => {
                            return Ok((false, false));
                        }
                        GoalStatusKind::Blocked
                            if !store.session_has_unknown_tool_effects(session)? =>
                        {
                            return Ok((false, false));
                        }
                        _ => {}
                    }
                }
                if record.checkpoint.attempt.is_some()
                    || !matches!(
                        record.checkpoint.status,
                        GoalStatusKind::Waiting | GoalStatusKind::Running
                    )
                {
                    return Ok((true, false));
                }
                let mut goal = read_goal(&blobs, &record)?;
                let children = store.goal_child_states(record.id)?;
                let running = store.running_jobs(Some(session))?;
                // Recheck steering in case another terminal took it back.
                // The next attempt delivers it. Unresolved child and answer
                // waits stay registered while the parent responds.
                let input_ready = store.agent_wake_pending(session)?
                    || store.has_queued_steering(store.get_session(session)?.active_branch)?;
                let waiting = goal
                    .work()
                    .values()
                    .find(|item| match item.availability {
                        WorkAvailability::Waiting {
                            reason: WaitReason::Child { session },
                        } => {
                            input_ready
                                || children
                                    .iter()
                                    .any(|&(id, state)| id == session && state.is_terminal())
                        }
                        WorkAvailability::Waiting {
                            reason:
                                WaitReason::Timer
                                | WaitReason::AgentAnswer { .. }
                                | WaitReason::UserAnswer { .. },
                        } => input_ready,
                        WorkAvailability::Waiting {
                            reason: WaitReason::Job { job },
                        } => input_ready || !running.iter().any(|record| record.id == job),
                        _ => false,
                    })
                    .map(|item| (item.id, item.progress.clone()));
                let Some((item, progress)) = waiting else {
                    return Ok((true, false));
                };
                let now = crate::now_ms();
                store.execute_goal_operation(
                    &blobs,
                    CommandId::new(),
                    &(record.id, record.revision, "coordinated_wake"),
                    now,
                    |tx| {
                        // A completion check can wait for a child without an
                        // agent_wait tool. Preserve only that implicit wait.
                        // Explicit ones have their own deadlines and receipts.
                        let command = if input_ready
                            && let WorkAvailability::Waiting {
                                reason: WaitReason::Child { session: child },
                            } = goal.work()[&item].availability
                            && children
                                .iter()
                                .any(|&(id, state)| id == child && !state.is_terminal())
                            && tx.agent_wait(session)?.is_none()
                        {
                            GoalCommand::WakeDuringChildWait { item }
                        } else {
                            GoalCommand::Observe {
                                item,
                                progress,
                                availability: WorkAvailability::Ready,
                            }
                        };
                        mutate(
                            tx,
                            &blobs,
                            &record,
                            &mut goal,
                            Authority::Controller,
                            command,
                            now,
                        )?;
                        Ok(())
                    },
                )?;
                Ok((true, true))
            })
            .await
            .map_err(runtime_error)?;
        if result.1 {
            self.refresh_goal_wake().await.map_err(runtime_error)?;
        }
        Ok(result.0)
    }
}

/// What the last check of goal work that waits for a permission read of
/// the settings, for the daemon's watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PermissionWatch {
    /// The settings file's key from before the check read the settings.
    key: Option<crate::settings::filesystem::FileKey>,
    /// The permissions the check read, or `None` while they could not be
    /// read.
    permissions: Option<AgentPermissions>,
}

/// The keys of agent settings that cannot be read, or `None` while they
/// read.
pub(crate) type SettingsHold = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// A running goal's work waits while the agent settings cannot be read,
/// though its record does not change: its status says why.
pub(crate) fn add_settings_reason(view: &mut GoalView, hold: &SettingsHold) {
    if view.record.checkpoint.status == GoalStatusKind::Running
        && view.reason.is_none()
        && let Some(keys) = hold()
    {
        view.reason = Some(format!(
            "Waiting for settings.toml ({keys}). Fix settings.toml; quip doctor shows the problem."
        ));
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
                GoalStatus::Waiting {
                    reason: WaitReason::EngineDisabled,
                    ..
                } => Some(ENGINE_DISABLED_RUN_REASON.into()),
                GoalStatus::Waiting { reason, .. } => {
                    Some(SetupReport::wait_reason(store, &record, reason)?)
                }
                GoalStatus::Paused { reason } => Some(format!("{reason:?}")),
                // What the work needs and how to give it.
                GoalStatus::Blocked {
                    block:
                        quip_agent::goals::GoalBlock::Work {
                            reason: BlockReason::Permission { next_action, .. },
                            ..
                        },
                } => Some(next_action),
                GoalStatus::Blocked { block } => Some(blocked_reason(&goal, &block)),
                _ => None,
            };
            let stopped_chat_turn = if record.slot == GoalSlot::Active
                && matches!(
                    record.checkpoint.status,
                    GoalStatusKind::Paused | GoalStatusKind::Blocked
                ) {
                store.stopped_chat_turn(session)?
            } else {
                None
            };
            Ok(GoalView {
                stopped_chat_turn,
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
                        last_failure: item.retry.last_failure().map(str::to_owned),
                    })
                    .collect(),
            })
        })
        .transpose()
}

/// The reason a blocked goal gives, which names the model failure that
/// ended the last attempt of work that made no progress.
fn blocked_reason(goal: &Goal, block: &quip_agent::goals::GoalBlock) -> String {
    if let quip_agent::goals::GoalBlock::Work {
        reason:
            BlockReason::Dependency {
                dependency: DependencyId(1),
                detail,
                ..
            },
        ..
    } = block
    {
        match detail.as_str() {
            OUTPUT_LIMIT => return "The model reached its output length limit. Use /goal resume to retry in smaller steps.".into(),
            TOOL_ARGUMENTS_TOO_LARGE | LEGACY_LARGE_ARGUMENTS => return "The model's tool calls were too large. Quip ran none of them. Use /goal resume to retry with smaller calls.".into(),
            TOOL_ARGUMENTS_INVALID => return "The model supplied invalid tool arguments. Quip ran none of those calls. Use /goal resume to retry.".into(),
            LEGACY_SUMMARY_LIMIT | SUMMARY_LENGTH_LIMIT => return "The model ran out of space while summarizing. Use /goal resume to retry compaction.".into(),
            LEGACY_EMPTY_SUMMARY | EMPTY_SUMMARY => return "Compaction returned no summary text. Your history is intact. Use /goal resume to retry.".into(),
            reason if CompactionError::is_named_tool_summary(reason) => return format!("{reason} Use /goal resume to retry."),
            reason if summary_tool_attempt(reason) => return "The model requested a tool during compaction. No tool ran. Use /goal resume to retry compaction.".into(),
            EMPTY_ANSWER => return "The model returned no answer or tool calls after retries. Use /goal resume to try again.".into(),
            reason if context_failure(reason) => return format!("{reason} Use /goal resume to retry."),
            _ => {}
        }
    }
    if matches!(
        block,
        quip_agent::goals::GoalBlock::Work {
            reason: BlockReason::UncertainEffect { .. },
            ..
        }
    ) {
        return "A tool stopped before its result was saved. Use /goal resume to continue without repeating the call.".into();
    }
    let mut reason = format!("{block:?}");
    if let quip_agent::goals::GoalBlock::NoProgress { item } = block
        && let Some(failure) = goal
            .work()
            .get(item)
            .and_then(|item| item.retry.last_failure())
    {
        reason.push_str("; last model failure: ");
        reason.push_str(failure);
    }
    reason
}

/// What `goal`'s work needs, for its row, while it is blocked on a
/// permission.
fn blocked_on(goal: &Goal) -> Option<String> {
    match goal.status(crate::now_ms()) {
        GoalStatus::Blocked {
            block: quip_agent::goals::GoalBlock::NoProgress { .. },
        } => Some("no new evidence · /goal resume".into()),
        GoalStatus::Blocked {
            block:
                quip_agent::goals::GoalBlock::Work {
                    reason: BlockReason::Permission { next_action, .. },
                    ..
                },
        } => Some(permissions::label(&next_action)),
        GoalStatus::Blocked {
            block:
                quip_agent::goals::GoalBlock::Work {
                    reason:
                        BlockReason::Dependency {
                            dependency: DependencyId(1),
                            ref detail,
                            ..
                        },
                    ..
                },
        } => match detail.as_str() {
            OUTPUT_LIMIT => Some("output limit · /goal resume".into()),
            TOOL_ARGUMENTS_TOO_LARGE | LEGACY_LARGE_ARGUMENTS => {
                Some("tool calls too large · /goal resume".into())
            }
            TOOL_ARGUMENTS_INVALID => Some("invalid tool arguments · /goal resume".into()),
            LEGACY_SUMMARY_LIMIT | SUMMARY_LENGTH_LIMIT => {
                Some("summary cut off · /goal resume".into())
            }
            LEGACY_EMPTY_SUMMARY | EMPTY_SUMMARY => Some("empty summary · /goal resume".into()),
            reason if summary_tool_attempt(reason) => {
                Some("tool request during compaction · /goal resume".into())
            }
            EMPTY_ANSWER => Some("empty reply · /goal resume".into()),
            reason if context_failure(reason) => Some("context window · /goal resume".into()),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn session_card_goal(
    store: &Store,
    blobs: &BlobStore,
    session: SessionId,
) -> StoreResult<Option<GoalCard>> {
    let record = match store.active_goal(session)? {
        Some(record) => Some(record),
        None => store.latest_historical_goal(session)?,
    };
    render_card_goal(blobs, record)
}

pub(crate) fn render_card_goal(
    blobs: &BlobStore,
    record: Option<GoalRecord>,
) -> StoreResult<Option<GoalCard>> {
    record
        .map(|record| {
            let goal = read_goal(blobs, &record)?;
            Ok(GoalCard {
                id: Some(record.id),
                objective: goal.objective().trim().chars().take(512).collect(),
                status: record.checkpoint.status,
                blocked_on: blocked_on(&goal),
            })
        })
        .transpose()
}

// Exact persisted run reason, including the error kind. Transport
// interruptions and incomplete tool calls alone never qualify.
const OUTPUT_LIMIT: &str = "Truncated: model output reached its length limit";
const LEGACY_LARGE_ARGUMENTS: &str = "executor invariant: assistant tool arguments exceed journal record capacity; no calls executed";

const EMPTY_ANSWER: &str =
    "context is not valid for this request: provider returned no answer or tool calls";

// Before summaries were split on length the executor saved this exact error.
// Preserve it for existing blocked goals without retrying other invariants.
const LEGACY_EMPTY_SUMMARY: &str = "executor invariant: summary was empty";
const LEGACY_SUMMARY_LIMIT: &str =
    "executor invariant: summary remained truncated after the permitted output retry";

// Earlier versions rejected the call in either the bridge or summary
// validation. Both paths stopped before any tool could run.
fn summary_tool_attempt(reason: &str) -> bool {
    matches!(
        reason,
        TOOL_SUMMARY
            | "executor invariant: summary attempted a tool call"
            | "executor invariant: summary provider failed: invalid request: summary attempted a tool call"
    ) || CompactionError::is_named_tool_summary(reason)
}

fn answer_cutoff(reason: &str) -> bool {
    matches!(
        reason,
        OUTPUT_LIMIT
            | EMPTY_ANSWER
            | TOOL_ARGUMENTS_TOO_LARGE
            | LEGACY_LARGE_ARGUMENTS
            | TOOL_ARGUMENTS_INVALID
    )
}

fn context_failure(reason: &str) -> bool {
    matches!(
        reason,
        chat_models::CONTEXT_CHANGED
            | chat_models::NO_SMALLER_WINDOW
            | crate::engine::EngineRoutes::UNTRACKED_WINDOW
    ) || ContextReduction::parse(reason).is_some()
        || CompactionError::is_reconstruction_limit(reason)
}

fn retryable_failure(reason: &str) -> bool {
    answer_cutoff(reason)
        || summary_tool_attempt(reason)
        || matches!(
            reason,
            LEGACY_SUMMARY_LIMIT | SUMMARY_LENGTH_LIMIT | LEGACY_EMPTY_SUMMARY | EMPTY_SUMMARY
        )
        || context_failure(reason)
}

fn retry_reason(run: &Run, expected: RunState) -> Option<&str> {
    run.reason
        .as_deref()
        .filter(|reason| run.state == expected && retryable_failure(reason))
}

/// A user prompt ended the old turn, but not its goal. Only the latest
/// settled attempt of this very goal on this branch can supply the reason.
fn yielded_reason(tx: &GoalTransaction<'_>, goal: &GoalRecord) -> StoreResult<Option<String>> {
    let branch = tx.get_session(goal.session_id)?.active_branch;
    Ok(tx
        .last_settled_goal_run(goal.id)?
        .filter(|run| {
            run.session_id == goal.session_id
                && run.branch_id == branch
                && retry_reason(run, RunState::Cancelled).is_some()
        })
        .and_then(|run| run.reason))
}

pub(super) struct GoalTurn {
    pub(super) id: GoalId,
    pub(super) prompt: String,
    pub(super) retry_output: bool,
    pub(super) awaiting_reply: bool,
}

type GoalClaim = (Run, GoalTurn, Option<quip_store::AgentTurnTrigger>);

fn claim(
    store: &mut Store,
    blobs: &BlobStore,
    previous: &GoalRecord,
) -> StoreResult<Option<GoalClaim>> {
    claim_turn(store, blobs, previous, None)
}

fn claim_turn(
    store: &mut Store,
    blobs: &BlobStore,
    previous: &GoalRecord,
    setup: Option<&SetupReport>,
) -> StoreResult<Option<GoalClaim>> {
    let id = previous.id;
    let feedback = evidence::completion_feedback(store, blobs, previous);
    let now = crate::now_ms();
    let mut spawn = None;
    let result = store.execute_goal_operation(
        blobs,
        setup.map_or_else(CommandId::new, |report| report.receipt),
        &setup.map_or((id, previous.revision, "claim"), |report| report.intent),
        now,
        |tx| {
            let mut record = tx.get_goal(id)?;
            if record.revision != previous.revision || record.slot != GoalSlot::Active {
                return Err(StoreError::Conflict(
                    "scheduler observed an older goal revision".into(),
                ));
            }
            let mut goal = read_goal(blobs, &record)?;
            if let Some(report) = setup {
                record = report.wake(tx, blobs, &mut goal, now)?;
            }
            let item = goal
                .next_runnable(now)
                .ok_or_else(|| StoreError::Conflict("goal is no longer runnable".into()))?;
            let session = tx.get_session(record.session_id)?;
            let trigger = tx.take_agent_wake(session.id)?;
            if setup.is_some() && trigger.is_some() {
                return Err(StoreError::Conflict("the goal already has input".into()));
            }
            // Summary and context retries keep the normal answer budget and steering.
            let mut retry_output = false;
            let command = if let Some(run) = tx.active_run(session.id)? {
                retry_output = retry_reason(&run, RunState::Blocked).is_some_and(answer_cutoff);
                if !tx.goal_owns_run(record.id, run.id)? {
                    return Err(StoreError::Busy(
                        "another turn already owns this chat".into(),
                    ));
                }
                Command::ResumeRun {
                    run_id: run.id,
                    expected_epoch: run.epoch,
                }
            } else if tx.goal_started_on_branch(id, session.active_branch)? {
                retry_output = yielded_reason(tx, &record)?
                    .as_deref()
                    .is_some_and(answer_cutoff);
                Command::BeginGoalContinuation {
                    id: RunId::new(),
                    goal_id: id,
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
                    from_queue: None,
                    supersede: None,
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
                    mail: trigger.is_some(),
                },
                now,
            )?;
            // The first claim establishes the boundary between the scheduled
            // objective and messages inherited from the ordinary chat.
            let awaiting_reply = tx.goal_needs_parent_reply(id, &run)?;
            let mut instruction = prompt(&goal);
            if let Some(report) = setup {
                instruction.push_str("\n\n");
                instruction.push_str(&report.reason());
            }
            if let Some(feedback) = feedback {
                instruction.push_str("\n\n");
                instruction.push_str(feedback);
            }
            let children = tx.goal_child_states(id)?;
            if !children.is_empty() {
                instruction.push_str("\n\nCurrent delegated work:");
                for (child, state) in children {
                    use std::fmt::Write;
                    let _ = write!(instruction, "\n{child}: {state:?}");
                }
                instruction
                    .push_str("\nInspect recorded child results with agent_result as needed.");
            }
            spawn = Some((
                run,
                GoalTurn {
                    id,
                    prompt: instruction,
                    retry_output,
                    awaiting_reply,
                },
                trigger,
            ));
            Ok(())
        },
    )?;
    if result.disposition != CommandDisposition::Applied {
        return Ok(None);
    }
    Ok(spawn)
}

/// Settles the attempt under `lease` and returns whether its work now waits
/// for a permission.
fn settle(
    store: &mut Store,
    blobs: &BlobStore,
    id: GoalId,
    lease: RunLease,
    engine_available: bool,
    settings: GoalSettings,
) -> StoreResult<bool> {
    let now = crate::now_ms();
    let previous = store.get_goal(id)?;
    if previous
        .checkpoint
        .attempt
        .is_none_or(|attempt| attempt.lease != lease)
    {
        return Ok(false);
    }
    let mut blocked = false;
    store.execute_goal_operation(blobs, CommandId::new(), &(id, lease, "settle"), now, |tx| {
        let record = tx.get_goal(id)?;
        let mut goal = read_goal(blobs, &record)?;
        let mut run = tx.get_run(lease.run_id)?;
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
            close_run(tx, record.id, &run)?;
            run = tx.get_run(run.id)?;
        }
        let permissions = permissions::PermissionView::of(tx, record.session_id, settings)?;
        let (progress, directive, proof) =
            evidence::settle(tx, blobs, &goal, &run, engine_available, &permissions, now)?;
        // A restart can publish a new route before the old executor
        // reaches the journal. Preserve the wait verdict and wake it here.
        let engine_restored = engine_available
            && matches!(
                directive,
                AttemptDirective::Wait(WaitReason::EngineDisabled)
            );
        let transition = goal
            .apply(
                Authority::Controller,
                record.checkpoint.controller_revision,
                GoalCommand::Settle {
                    lease,
                    progress,
                    directive,
                },
                now,
            )
            .map_err(goal_error)?;
        blocked = matches!(
            &transition.event,
            GoalEvent::AttemptSettled { settlement }
                if matches!(
                    settlement.verdict,
                    quip_agent::goals::AttemptVerdict::Blocked {
                        reason: BlockReason::Permission { .. }
                    }
                )
        );
        let record = if let Some(proof) = proof {
            #[derive(Serialize)]
            struct SettlementAudit {
                transition: GoalEvent,
                proof: evidence::Audit,
            }
            let audit = SettlementAudit {
                transition: transition.event,
                proof,
            };
            publish(tx, blobs, &record, &goal, false, &audit, now)?
        } else {
            publish(tx, blobs, &record, &goal, false, &transition.event, now)?
        };
        let session = record.session_id;
        if engine_restored {
            release_engine_waiters(tx, blobs, record, &mut goal, now)?;
        }
        promote(tx, session, now)?;
        Ok(())
    })?;
    Ok(blocked)
}

/// Blocks the goal's first work item on `reason`, as a settlement would.
#[cfg(test)]
pub(super) fn block_work(
    store: &mut Store,
    blobs: &BlobStore,
    id: GoalId,
    reason: BlockReason,
) -> StoreResult<()> {
    let record = store.get_goal(id)?;
    let mut goal = read_goal(blobs, &record)?;
    let item = goal.work().values().next().expect("a goal has work");
    let (item, progress) = (item.id, item.progress.clone());
    let now = crate::now_ms();
    store.execute_goal_operation(blobs, CommandId::new(), &(id, "block"), now, |tx| {
        mutate(
            tx,
            blobs,
            &record,
            &mut goal,
            Authority::Controller,
            GoalCommand::Observe {
                item,
                progress,
                availability: WorkAvailability::Blocked { reason },
            },
            now,
        )
        .map(drop)
    })?;
    Ok(())
}

/// Registers another ready work item on the goal, as the controller would.
#[cfg(test)]
pub(super) fn register_work(store: &mut Store, blobs: &BlobStore, id: GoalId) -> StoreResult<()> {
    let record = store.get_goal(id)?;
    let mut goal = read_goal(blobs, &record)?;
    let registration = WorkRegistration {
        key: Digest([7; 32]),
        label: "More work".into(),
        progress: ProgressSnapshot {
            criteria_revision: goal.criteria().revision,
            ..ProgressSnapshot::default()
        },
        availability: WorkAvailability::Ready,
    };
    let now = crate::now_ms();
    store.execute_goal_operation(blobs, CommandId::new(), &(id, "register"), now, |tx| {
        mutate(
            tx,
            blobs,
            &record,
            &mut goal,
            Authority::Controller,
            GoalCommand::Register(registration),
            now,
        )
        .map(drop)
    })?;
    Ok(())
}

/// The availability of the goal's work items, in their order.
#[cfg(test)]
pub(super) fn work_availability(
    store: &Store,
    blobs: &BlobStore,
    id: GoalId,
) -> StoreResult<Vec<WorkAvailability>> {
    let goal = read_goal(blobs, &store.get_goal(id)?)?;
    Ok(goal
        .work()
        .values()
        .map(|item| item.availability.clone())
        .collect())
}

/// Pauses the running and waiting goals on one page of active goals and
/// returns how many it paused, with the cursor for the next page.
fn pause_page_after_restart(
    store: &mut Store,
    blobs: &BlobStore,
    after: Option<GoalId>,
) -> StoreResult<(u64, Option<GoalId>)> {
    let page = store.active_goals(after, 64)?;
    let mut paused = 0;
    for record in &page {
        paused += u64::from(pause_after_restart(store, blobs, record)?);
    }
    Ok((paused, page.last().map(|record| record.id)))
}

/// A goal that is paused, blocked or finished keeps its state. The reason is
/// `RuntimeStopped`, which a forced stop also records: the runtime stopped,
/// and the user resumes the goal explicitly.
fn pause_after_restart(
    store: &mut Store,
    blobs: &BlobStore,
    record: &GoalRecord,
) -> StoreResult<bool> {
    if !matches!(
        record.checkpoint.status,
        GoalStatusKind::Running | GoalStatusKind::Waiting
    ) {
        return Ok(false);
    }
    let mut goal = read_goal(blobs, record)?;
    let now = crate::now_ms();
    let execution = store.execute_goal_operation(
        blobs,
        CommandId::new(),
        &(record.id, record.revision, "restart_pause"),
        now,
        |tx| {
            mutate(
                tx,
                blobs,
                record,
                &mut goal,
                Authority::Controller,
                GoalCommand::Pause(PauseReason::RuntimeStopped),
                now,
            )?;
            Ok(())
        },
    )?;
    Ok(execution.disposition == CommandDisposition::Applied)
}

/// Claiming an independent turn would permanently block the goal on
/// an ownership conflict. Even a stopped chat turn retains ownership.
fn wait_for_chat(store: &Store, record: &GoalRecord) -> StoreResult<bool> {
    Ok(record.checkpoint.status == GoalStatusKind::Blocked
        && store.has_chat_turn(record.session_id)?)
}

fn wake_engine_goal(store: &mut Store, blobs: &BlobStore, record: &GoalRecord) -> StoreResult<()> {
    if record.checkpoint.status.is_terminal() || wait_for_chat(store, record)? {
        return Ok(());
    }
    let mut goal = read_goal(blobs, record)?;
    if !goal
        .work()
        .values()
        .any(|item| waits_for_engine(&item.availability))
    {
        return Ok(());
    }
    let now = crate::now_ms();
    store.execute_goal_operation(
        blobs,
        CommandId::new(),
        &(record.id, record.revision, "engine_wake"),
        now,
        |tx| release_engine_waiters(tx, blobs, record.clone(), &mut goal, now),
    )?;
    Ok(())
}

/// Makes the work items of `session`'s goal that its directory or snapshot
/// blocked ready again. A goal that changed meanwhile is admitted afresh.
/// Returns whether anything changed.
fn release_binding_blocks(
    store: &mut Store,
    blobs: &BlobStore,
    session: SessionId,
) -> StoreResult<bool> {
    let Some(record) = store.active_goal(session)? else {
        return Ok(false);
    };
    if record.checkpoint.attempt.is_some() || wait_for_chat(store, &record)? {
        return Ok(false);
    }
    let mut goal = read_goal(blobs, &record)?;
    let blocked: Vec<_> = goal
        .work()
        .values()
        .filter(|item| blocked_by_binding(&item.availability))
        .map(|item| (item.id, item.progress.clone()))
        .collect();
    if blocked.is_empty() {
        return Ok(false);
    }
    let now = crate::now_ms();
    let result = store.execute_goal_operation(
        blobs,
        CommandId::new(),
        &(record.id, record.revision, "binding_changed"),
        now,
        |tx| {
            let mut current = tx.get_goal(record.id)?;
            if current.revision != record.revision {
                return Err(StoreError::Conflict(
                    "goal changed before re-evaluation".into(),
                ));
            }
            for (item, progress) in blocked {
                current = mutate(
                    tx,
                    blobs,
                    &current,
                    &mut goal,
                    Authority::Controller,
                    GoalCommand::Observe {
                        item,
                        progress,
                        availability: WorkAvailability::Ready,
                    },
                    now,
                )?;
            }
            Ok(())
        },
    );
    match result {
        Ok(_) => Ok(true),
        Err(StoreError::Conflict(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Active goals with work blocked on their chat's directory or snapshot.
#[derive(Default)]
pub(super) struct BindingBlocked {
    /// The chats whose goal is blocked this way.
    pub(super) sessions: Vec<SessionId>,
    /// The chats whose goal could not be read, with the error's kind.
    pub(super) unreadable: Vec<(SessionId, ErrorCode)>,
}

/// Finds the active goals with work blocked on their chat's directory or
/// snapshot. A running goal or one with an attempt is skipped: its next
/// admission checks the chat anyway.
pub(super) fn binding_blocked(store: &Store, blobs: &BlobStore) -> StoreResult<BindingBlocked> {
    let mut found = BindingBlocked::default();
    let mut cursor = None;
    loop {
        let page = store.active_goals(cursor, 64)?;
        let Some(last) = page.last() else {
            break;
        };
        cursor = Some(last.id);
        for record in page {
            let status = record.checkpoint.status;
            if status.is_terminal()
                || status == GoalStatusKind::Running
                || record.checkpoint.attempt.is_some()
            {
                continue;
            }
            match read_goal(blobs, &record) {
                Ok(goal)
                    if goal
                        .work()
                        .values()
                        .any(|item| blocked_by_binding(&item.availability)) =>
                {
                    found.sessions.push(record.session_id);
                }
                Ok(_) => {}
                Err(error) => found.unreadable.push((record.session_id, error.code())),
            }
        }
    }
    Ok(found)
}

/// Whether a work item waits for its chat's directory or snapshot.
fn blocked_by_binding(availability: &WorkAvailability) -> bool {
    matches!(
        availability,
        WorkAvailability::Blocked { reason } if binding_dependency(reason)
    )
}

/// Whether a block names the chat's directory or snapshot.
fn binding_dependency(reason: &BlockReason) -> bool {
    matches!(
        reason,
        BlockReason::Dependency { dependency, .. }
            if *dependency == DependencyId::WORKING_DIRECTORY
                || *dependency == DependencyId::ENVIRONMENT
    )
}

/// Logs a goal that a binding change could not re-evaluate, by its chat and
/// the error's kind only.
fn binding_reevaluation_failed(session: SessionId, code: ErrorCode) {
    eprintln!(
        "quip: the goal of chat {session} was not re-evaluated after its binding changed ({code:?})"
    );
}

fn waits_for_engine(availability: &WorkAvailability) -> bool {
    matches!(
        availability,
        WorkAvailability::Waiting {
            reason: WaitReason::EngineDisabled
        }
    )
}

fn release_engine_waiters(
    tx: &mut GoalTransaction<'_>,
    blobs: &BlobStore,
    mut record: GoalRecord,
    goal: &mut Goal,
    now: TimestampMs,
) -> StoreResult<()> {
    if record.checkpoint.status.is_terminal() {
        return Ok(());
    }
    let waiting: Vec<_> = goal
        .work()
        .values()
        .filter(|item| waits_for_engine(&item.availability))
        .map(|item| (item.id, item.progress.clone()))
        .collect();
    for (item, progress) in waiting {
        record = mutate(
            tx,
            blobs,
            &record,
            goal,
            Authority::Controller,
            GoalCommand::Observe {
                item,
                progress,
                availability: WorkAvailability::Ready,
            },
            now,
        )?;
    }
    Ok(())
}

fn dependency(detail: String) -> BlockReason {
    BlockReason::Dependency {
        dependency: DependencyId(1),
        detail: bounded_detail(detail),
        next_action: "Resolve the run dependency and re-evaluate the goal.".into(),
    }
}

/// The block for a goal whose turn could not be prepared. A missing
/// directory or an unusable snapshot gets a dependency of its own, which a
/// fix to the chat's binding re-evaluates without the user.
fn preparation_block(error: ProtocolError) -> BlockReason {
    let (dependency, next_action) = match &error.detail {
        Some(ErrorDetail::MissingWorkingDirectory { session_id, .. }) => (
            DependencyId::WORKING_DIRECTORY,
            format!(
                "Resume the chat in the TUI to choose a directory, or run `quip session refresh-env {session_id} --cwd DIR`; the goal re-evaluates automatically."
            ),
        ),
        Some(ErrorDetail::EnvironmentUnavailable { session_id, .. }) => (
            DependencyId::ENVIRONMENT,
            format!(
                "Run /env refresh or `quip session refresh-env {session_id}`; the goal re-evaluates automatically."
            ),
        ),
        _ => return dependency(error.message),
    };
    BlockReason::Dependency {
        dependency,
        detail: bounded_detail(error.message),
        next_action,
    }
}

fn bounded_detail(mut detail: String) -> String {
    if detail.len() > 1_024 {
        let end = detail
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= 1_024)
            .last()
            .unwrap_or(0);
        detail.truncate(end);
    }
    detail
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
    publish(tx, blobs, record, goal, reopen, &transition.event, now)
}

fn publish(
    tx: &mut GoalTransaction<'_>,
    blobs: &BlobStore,
    record: &GoalRecord,
    goal: &Goal,
    reopen: bool,
    event: &impl Serialize,
    now: TimestampMs,
) -> StoreResult<GoalRecord> {
    let slot = if reopen {
        GoalSlot::Active
    } else {
        record.slot
    };
    let checkpoint = checkpoint(blobs, goal, slot, now)?;
    if checkpoint.status == GoalStatusKind::Cancelled
        && record.checkpoint.status != GoalStatusKind::Cancelled
    {
        tx.cancel_goal_children(record.id)?;
    }
    let detail = write_json(blobs, GOAL_EVENT_MEDIA_TYPE, event)?;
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
    prompt.push_str(evidence::instructions());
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
