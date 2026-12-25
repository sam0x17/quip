//! A held child can wake one goal attempt, never a later ordinary turn.

use super::*;
use quip_store::{AgentSetupFailure, MailView};

pub(in crate::execution) struct SetupReport {
    goal: GoalRecord,
    child: AgentRecord,
    metadata: Revision,
    registration: Option<AgentWait>,
    item: WorkItemId,
    eligible_at: Option<TimestampMs>,
    pub(super) receipt: CommandId,
    pub(super) intent: (GoalId, EventSequence, &'static str),
}

impl SetupReport {
    fn intent(goal: GoalId, child: &AgentRecord) -> (GoalId, EventSequence, &'static str) {
        (goal, child.assignment_event, "held_child_setup")
    }

    /// A crash after claim can prevent the prompt reaching the model.
    /// Keep the notice visible with its wait without replaying the turn.
    pub(super) fn wait_reason(
        store: &Store,
        goal: &GoalRecord,
        reason: WaitReason,
    ) -> StoreResult<String> {
        let wait = match reason {
            WaitReason::Child { session } => AgentWait::Child {
                agent_id: session,
                timeout_seconds: None,
            },
            WaitReason::AgentAnswer { correlation_id } => AgentWait::Answer {
                correlation_id,
                timeout_seconds: None,
            },
            _ => return Ok(format!("{reason:?}")),
        };
        let mut text = format!("{reason:?}");
        if let Some((child, receipt)) = store.held_setup_receipt(goal, wait)?
            && store
                .replay_goal_operation(receipt, &Self::intent(goal.id, &child))?
                .is_some()
        {
            text.push_str(&format!(". Turn setup failed for agent {}.", child.id));
        }
        Ok(text)
    }

    pub(in crate::execution) fn pending(
        store: &Store,
        blobs: &BlobStore,
        child: AgentRecord,
        metadata: Revision,
        receipt: CommandId,
    ) -> StoreResult<Option<Self>> {
        let Some(goal) = store.active_goal(child.parent_id)? else {
            return Ok(None);
        };
        // Check before decoding the checkpoint or preparing the parent.
        // The receipt ID already includes the goal and the child turn.
        // Neither parent revision nor repeated waits can rearm it.
        let intent = Self::intent(goal.id, &child);
        if store.replay_goal_operation(receipt, &intent)?.is_some() {
            return Ok(None);
        }
        let controller = read_goal(blobs, &goal)?;
        let GoalStatus::Waiting { item, reason } = controller.status(crate::now_ms()) else {
            return Ok(None);
        };
        let registration = store.agent_wait(child.parent_id)?;
        // The store matched the registration's actual dependency, including
        // the recipient of a question. Match the controller item as well.
        match (reason, registration) {
            (WaitReason::Child { session }, None) if session == child.id => {}
            (WaitReason::Child { session }, Some(AgentWait::Child { agent_id, .. }))
                if session == child.id && session == agent_id => {}
            (
                WaitReason::AgentAnswer { correlation_id },
                Some(AgentWait::Answer {
                    correlation_id: id, ..
                }),
            ) if correlation_id == id => {}
            _ => return Ok(None),
        }
        Ok(Some(Self {
            goal,
            child,
            metadata,
            registration,
            item,
            eligible_at: controller.work()[&item].retry.eligible_at(),
            receipt,
            intent,
        }))
    }

    pub(super) fn reason(&self) -> String {
        format!(
            "Turn setup failed for agent {}. Your wait is still pending. Report the problem without duplicating the work.",
            self.child.id
        )
    }

    /// Preparation runs outside the journal. Check both sessions again in
    /// the same writer job that will claim the goal. In particular never
    /// ask the ordinary notice path to report a now-cancelled goal.
    pub(super) fn claim(
        &self,
        store: &mut Store,
        blobs: &BlobStore,
        parent: &Session,
        view: MailView,
    ) -> StoreResult<Option<GoalClaim>> {
        if store.active_goal(parent.id)?.as_ref() != Some(&self.goal)
            || store.get_session(parent.id)? != *parent
            || store.has_chat_turn(parent.id)?
            || store.get_session(self.child.id)?.metadata_revision != self.metadata
            || store.agent_setup_failed(&self.child, view, crate::now_ms())?
                != AgentSetupFailure::WaitingGoal(self.receipt)
        {
            return Ok(None);
        }
        claim_turn(store, blobs, &self.goal, Some(self))
    }

    /// Publish both the wake and its claim in one transaction. The controller
    /// remembers an implicit wait. Explicit registrations keep their own
    /// receipts and deadlines as they do when steering wakes this goal.
    pub(super) fn wake(
        &self,
        tx: &mut GoalTransaction<'_>,
        blobs: &BlobStore,
        goal: &mut Goal,
        now: TimestampMs,
    ) -> StoreResult<GoalRecord> {
        let changed = || StoreError::Conflict("the goal is no longer waiting on this child".into());
        let item = self.item;
        let parent = self.goal.session_id;
        let branch = tx.get_session(parent)?.active_branch;
        if tx
            .last_settled_goal_run(self.goal.id)?
            .is_none_or(|run| run.branch_id != branch)
        {
            return Err(changed());
        }
        if tx.agent_wait(parent)? != self.registration {
            return Err(changed());
        }
        let command = if self.registration.is_some() {
            GoalCommand::Observe {
                item,
                progress: goal.work()[&item].progress.clone(),
                availability: WorkAvailability::Ready,
            }
        } else {
            GoalCommand::WakeDuringChildWait { item }
        };
        let transition = goal
            .apply(
                Authority::Controller,
                self.goal.checkpoint.controller_revision,
                command,
                now,
            )
            .map_err(goal_error)?;
        if goal.next_runnable(now) != Some(item) {
            return Err(changed());
        }
        #[derive(Serialize)]
        struct Audit {
            transition: GoalEvent,
            child_setup: String,
        }
        let audit = Audit {
            transition: transition.event,
            child_setup: self.reason(),
        };
        publish(tx, blobs, &self.goal, goal, false, &audit, now)
    }
}

impl Supervisor {
    /// Called only during an admitted agent scheduling pass. If the parent
    /// cannot run too, leave the original wait intact for the next pass.
    pub(in crate::execution) async fn report_goal_setup(
        &mut self,
        report: SetupReport,
        refused: &Session,
    ) -> Result<Option<PreparedExecution>> {
        let id = report.goal.session_id;
        if !self.engine_available()
            || self.branch_summaries.owns_session(id)
            || self.active.values().any(|active| active.session_id == id)
        {
            return Ok(None);
        }
        // A transient model failure can preserve this wait and still
        // require the next attempt to respect a provider retry deadline.
        if let Some(until) = report.eligible_at.filter(|until| *until > crate::now_ms()) {
            self.agent_wake_at = Some(self.agent_wake_at.map_or(until, |at| at.min(until)));
            return Ok(None);
        }
        let parent = self.journal.get_session(id).await.map_err(runtime_error)?;
        let Ok(prepared) = self.prepare_execution(parent.clone()) else {
            return Ok(None);
        };
        if self.workspace_busy(&prepared) {
            return Ok(None);
        }
        // Recheck the very preparation that failed, including a finished
        // child's fallback. A mount may return without a metadata change.
        if let Ok(child) = self.prepare_execution(refused.clone()) {
            // The one scheduled retry may already be spent. Return the
            // recovered preparation to normal admission in this pass.
            return Ok(Some(child));
        }
        let blobs = self.blobs.clone();
        let view = self.mail_views().view();
        match self
            .journal
            .call(move |store| report.claim(store, &blobs, &parent, view))
            .await
        {
            Ok(Some((run, turn, _))) => self.spawn_run(
                &run,
                prepared,
                Some(turn),
                None,
                crate::execution::RunOrigin::Goal,
                None,
            ),
            Ok(None) | Err(StoreError::Conflict(_) | StoreError::Busy(_)) => {}
            Err(error) => return Err(runtime_error(error)),
        }
        Ok(None)
    }
}
