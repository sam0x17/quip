//! A scheduler candidate can lose its turn before setup finishes. Recheck
//! before failing an assignment or reporting a held turn to its parent.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSetupFailure {
    /// Only the original, untouched assignment can be failed.
    FailFresh,
    /// Keep the assignment, run and any pending wake as they are.
    Held,
    /// The turn is held and a new status message wakes its waiting parent.
    Notified,
    /// The controller must match the goal's exact wait before admission.
    /// The receipt identifies this held turn through retries and restarts.
    WaitingGoal(CommandId),
}

impl Store {
    /// Return the candidate setup receipt for the work a goal still awaits.
    /// This lookup neither wakes the child nor infers a failure from a wait.
    /// The caller checks the receipt before showing a previous refusal.
    pub fn held_setup_receipt(
        &self,
        goal: &GoalRecord,
        wait: AgentWait,
    ) -> Result<Option<(AgentRecord, CommandId)>> {
        let c = &self.connection;
        if goal.slot != GoalSlot::Active || goal.checkpoint.status != GoalStatusKind::Waiting {
            return Ok(None);
        }
        let id = match wait {
            AgentWait::Child { agent_id, .. } => agent_id,
            AgentWait::Answer { correlation_id, .. } => {
                let Some(registration) = waits::stored(c, goal.session_id)? else {
                    return Ok(None);
                };
                if !matches!(registration.condition, AgentWait::Answer { correlation_id: id, .. } if id == correlation_id)
                {
                    return Ok(None);
                }
                registration.dependency
            }
            _ => return Ok(None),
        };
        let Some(child) = find_agent(c, id)? else {
            return Ok(None);
        };
        if child.parent_id != goal.session_id || !held_turn(c, &self.limits, &child)? {
            return Ok(None);
        }
        let receipt = goal_key(c, goal.id, &child)?;
        Ok(Some((child, receipt)))
    }

    /// Decide how to handle a refusal outside the environment pause path.
    /// The controller applies `FailFresh` with the expected revision in the
    /// same serialized journal job. No refusal text crosses into the store.
    pub fn agent_setup_failed(
        &mut self,
        expected: &AgentRecord,
        view: MailView,
        now: TimestampMs,
    ) -> Result<AgentSetupFailure> {
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(child) = find_agent(&tx, expected.id)? else {
            return Ok(AgentSetupFailure::Held);
        };
        let chat = session(&tx, child.id)?;
        if child.revision != expected.revision
            || child.state == AgentState::Cancelled
            || (child.state == AgentState::Paused
                && child.paused_by() != Some(PauseCause::Ancestor))
            || chat.archived
            || chat.active_branch != child.branch_id
            || !view.admits(&tx, child.id)?
            || goals::active_id(&tx, child.id)?.is_some()
            || commands::session_has_unknown(&tx, child.id)?
            // A root can be answering in a run borrowed from a user pause.
            || answers::paused_ancestor(&tx, child.id)?.is_some()
        {
            return Ok(AgentSetupFailure::Held);
        }
        // An explicit follow-up can ask a finished child of an earlier
        // goal for an answer. Only work still belongs to that earlier goal.
        let admission = if child.state.is_terminal() {
            require_admission(&tx, child.parent_id)
        } else {
            require_agent_parent(&tx, &child)
        };
        match admission {
            Ok(()) => {}
            Err(StoreError::Busy(_) | StoreError::Conflict(_)) => {
                return Ok(AgentSetupFailure::Held);
            }
            Err(error) => return Err(error),
        }
        if untouched(&tx, &child)? {
            return Ok(AgentSetupFailure::FailFresh);
        }
        if !held_turn(&tx, &limits, &child)? {
            return Ok(AgentSetupFailure::Held);
        }
        // Ordinary mail can wake the chat after the user clears its goal.
        // Leave goal-owned reporting to the controller, including dedup.
        let parent = child.parent_id;
        if let Some(goal) = goals::active(&tx, parent)? {
            if goal.checkpoint.status != GoalStatusKind::Waiting
                || goal.checkpoint.attempt.is_some()
                || goal.checkpoint.wake_at.is_some()
                || commands::session_has_unknown(&tx, parent)?
                || wake_pending(&tx, &limits, parent)?
                || input_queue::has_queued_steering(&tx, session(&tx, parent)?.active_branch)?
            {
                return Ok(AgentSetupFailure::Held);
            }
            // An answer can come from an older child. Only implicit waits
            // require the goal itself to have spawned the child.
            let matches = match waits::stored(&tx, parent)? {
                Some(wait) => wait.dependency == child.id,
                None => child.parent_goal == Some(goal.id) && !child.state.is_terminal(),
            };
            if !matches {
                return Ok(AgentSetupFailure::Held);
            }
            return Ok(AgentSetupFailure::WaitingGoal(goal_key(
                &tx, goal.id, &child,
            )?));
        }
        if !parent_waits(&tx, &child)? {
            return Ok(AgentSetupFailure::Held);
        }
        let before = last_sequence(&tx)?;
        notices::send_notice(
            &tx,
            &limits,
            DEFAULT_PENDING_MAIL,
            (child.id, child.parent_id),
            MailEvent::Held {
                mail: Vec::new(),
                reason: HoldReason::Blocked {
                    reason: "turn setup failed".into(),
                },
            },
            &setup_key(&tx, &child)?,
            format!(
                "Turn setup failed for agent {}. The assignment and your wait are unchanged.",
                child.id
            ),
            now,
        )?;
        // send_notice also returns the original ID on replay.
        if last_sequence(&tx)? == before {
            return Ok(AgentSetupFailure::Held);
        }
        crate::txn::commit(tx, "agent.setup_failed", self.path.as_deref())?;
        Ok(AgentSetupFailure::Notified)
    }
}

// A parent can pause and resume its child without advancing its work.
// Such controls change the revision used for fencing, but must never
// rearm a setup notice. Only an assignment, context or read can do that.
fn setup_key(c: &Connection, child: &AgentRecord) -> Result<String> {
    Ok(format!(
        "setup-held:{}:{}:{}",
        child.assignment_event,
        crate::branch(c, child.branch_id)?.context_revision,
        mailbox(c, child.id)?.read
    ))
}

fn goal_key(c: &Connection, goal: GoalId, child: &AgentRecord) -> Result<CommandId> {
    let key = format!("goal:{goal}:{}", setup_key(c, child)?);
    Ok(CommandId(
        notices::derived_id(child.id, child.parent_id, &key).0,
    ))
}

fn untouched(c: &Connection, child: &AgentRecord) -> Result<bool> {
    // A question may have arrived before the first dispatch, without a
    // revision change. Failure would prevent that mail from waking it.
    Ok(child.state == AgentState::Pending
        && child.revision == 1
        && mailbox(c, child.id)?.accepted == 0
        && !input_queue::has_queued_inputs(c, child.branch_id)?
        && !c.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id = ?1)
                 OR EXISTS(SELECT 1 FROM agents WHERE parent_id = ?1)",
            [child.id.to_string()],
            |row| row.get::<_, bool>(0),
        )?)
}

fn parent_waits(c: &Connection, child: &AgentRecord) -> Result<bool> {
    let parent = child.parent_id;
    if commands::live_run(c, parent)?.is_some() || commands::session_has_unknown(c, parent)? {
        return Ok(false);
    }
    let agent = find_agent(c, parent)?;
    if let Some(agent) = &agent
        && (agent.state != AgentState::Waiting
            || session(c, parent)?.active_branch != agent.branch_id)
    {
        return Ok(false);
    }
    if let Some(wait) = waits::stored(c, parent)? {
        return Ok(wait.dependency == child.id && !waits::resolved(c, &wait)?);
    }
    match agent.as_ref().and_then(|agent| agent.reason.as_deref()) {
        Some("awaiting delegated work") => Ok(!child.state.is_terminal()),
        Some("awaiting answer") => Ok(c.query_row(
            concat!(
                "SELECT EXISTS(SELECT 1 FROM mail q JOIN agent_mail qa ON qa.id = q.id
                 WHERE q.sender = ?1 AND q.recipient = ?2 AND ",
                awaited!(),
                ")"
            ),
            params![parent.to_string(), child.id.to_string()],
            |row| row.get(0),
        )?),
        _ => Ok(false),
    }
}

/// Observe the trigger without claiming a run, consuming mail, retiring a
/// wait, or turning an interrupted claim into a new turn.
fn held_turn(c: &Connection, limits: &MailLimits, child: &AgentRecord) -> Result<bool> {
    let id = child.id;
    // As in work(), resuming the assignment does not resume its
    // stopped run until the claim succeeds. An ancestor pause lifts on
    // that same claim, once the admission checks above allow it.
    let pending =
        child.state == AgentState::Pending || child.paused_by() == Some(PauseCause::Ancestor);
    if let Some(run) = commands::live_run(c, id)? {
        if run.branch_id != child.branch_id {
            return Ok(false);
        }
        if pending {
            return Ok(matches!(
                run.state,
                RunState::Paused | RunState::Blocked | RunState::Interrupted
            ) && recorded_turn(c, run.id)?.is_some());
        }
        if run.pause_requested
            || matches!(
                run.state,
                RunState::Running | RunState::Waiting | RunState::Paused
            )
        {
            return Ok(false);
        }
        if run.state == RunState::Interrupted
            && c.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_turns WHERE run_id = ?1 AND settled = 0)",
                [run.id.to_string()],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(true);
        }
        if child.state == AgentState::Waiting {
            return Ok(false);
        }
    }
    match child.state {
        _ if pending => Ok(true),
        AgentState::Waiting => Ok(wake_pending(c, limits, id)?
            || owes_turn(c, id)?
            || match child.reason.as_deref() {
                Some("awaiting delegated work") => !has_pending_children(c, id)?,
                Some("awaiting answer") => mail::awaited_questions(c, id, 1)?.is_empty(),
                _ => false,
            }),
        AgentState::Complete | AgentState::Failed => Ok(waits::answer_mail(c, limits, id)?
            .is_some()
            && answers::broken(c, id)?.is_none()
            && answers::answer_chain(c, limits, id)? <= AnswerRun::CHAIN_LIMIT),
        _ => Ok(false),
    }
}
