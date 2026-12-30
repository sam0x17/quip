//! Transactional admission for child turns and parent mailbox continuations.

mod setup;
mod waits;

use super::*;
use serde::Deserialize;
pub use setup::AgentSetupFailure;
pub(super) use waits::{
    already_resolved, recover_registered_wait, resolved_by as wait_resolved_by, retire_read_answer,
    standalone_timer, time_out_waits,
};
pub(crate) use waits::{
    condition as wait_condition, retire_read_wait, retire_timer, timer_during_wait,
};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct AgentTurnClaim {
    pub run: Run,
    pub agent: Option<AgentRecord>,
    pub trigger: AgentTurnTrigger,
    /// Set when the claim is a one-turn answer run.
    #[serde(default)]
    pub answer: Option<AnswerRun>,
}

/// What a claim found for a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentClaim {
    Started(Box<AgentTurnClaim>),
    /// Mail would start a turn, but a rate limit holds it until then.
    Deferred(TimestampMs),
    Idle,
}

impl Store {
    /// Whether an agent has a qualifying unread message or a satisfied wait.
    /// The scheduler uses this before marking a finished child terminal.
    pub fn agent_wake_pending(&self, session_id: SessionId) -> Result<bool> {
        if !schema_available(&self.connection)? {
            return Ok(false);
        }
        Ok(self.agent_wait_is_ready(session_id)?
            || waits::wake_mail(&self.connection, &self.limits, session_id)?.is_some())
    }

    /// Whether the agent still waits for an answer to a question it sent: the
    /// question is unanswered, its recipient can still answer, and the agent
    /// has not read a reply in another form. Such an agent waits instead of
    /// finishing.
    pub fn agent_awaits_answer(&self, session_id: SessionId) -> Result<bool> {
        Ok(!mail::awaited_questions(&self.connection, session_id, 1)?.is_empty())
    }

    /// The text of a turn that an `AnswerOwed` trigger started before cycle
    /// notices replaced it: what the recipient owes, why nothing else would
    /// wake either side, and the call that answers.
    pub fn owed_answer_notice(&self, question: MailId) -> Result<String> {
        let (asker, _) = question_parties(&self.connection, question)?;
        let name = session_label(&self.connection, asker)?;
        Ok(format!(
            "Question {} from {name} is still unanswered. {name} is waiting for your answer, and you are waiting for {name}, so neither of you would run again. Reply with agent_send {}.",
            short_id(question),
            mail::answer_call(asker, question)
        ))
    }

    /// Return a bounded page of potential candidates. Claiming rechecks the
    /// selected branch, model, ancestor state, and actual wake condition.
    pub fn agent_candidates(&self, after: Option<SessionId>, limit: u32) -> Result<Vec<SessionId>> {
        query_limit(limit)?;
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        let candidates = if schema::version(&self.connection)? >= schema::WAKE_TIMER_SCHEMA_VERSION
        {
            CANDIDATES_WITH_TIMERS
        } else {
            CANDIDATES
        };
        page_records(
            &self.connection,
            candidates,
            params![
                after.map(|id| id.to_string()).unwrap_or_default(),
                limit,
                self.limits.chatter_limit
            ],
        )
    }

    /// A stopped local engine holds back local candidates only. Reading
    /// the saved selection here neither starts a provider nor claims work.
    pub fn agent_can_dispatch(&self, id: SessionId, view: MailView) -> Result<bool> {
        view.admits(&self.connection, id)
    }

    /// Recheck the wake and record ownership in the same transaction that
    /// authorizes the run. A resolved wait is removed only when a claim commits.
    pub fn claim_agent_turn(
        &mut self,
        session_id: SessionId,
        model: &str,
        now: TimestampMs,
    ) -> Result<Option<AgentTurnClaim>> {
        Ok(match self.try_claim_agent_turn(session_id, model, now)? {
            AgentClaim::Started(claim) => Some(*claim),
            AgentClaim::Deferred(_) | AgentClaim::Idle => None,
        })
    }

    /// Like `claim_agent_turn`, but say when rate limits hold a turn that
    /// mail would start, so the scheduler can come back then.
    pub fn try_claim_agent_turn(
        &mut self,
        session_id: SessionId,
        model: &str,
        now: TimestampMs,
    ) -> Result<AgentClaim> {
        self.try_claim_agent_turn_with(session_id, model, PausedRootMail::Hold, now)
    }

    /// Like `try_claim_agent_turn`, with what child mail does to a root chat
    /// the user paused.
    pub fn try_claim_agent_turn_with(
        &mut self,
        session_id: SessionId,
        model: &str,
        paused_root: PausedRootMail,
        now: TimestampMs,
    ) -> Result<AgentClaim> {
        self.try_claim_scheduled_turn(
            session_id,
            model,
            MailView::running(paused_root),
            false,
            now,
        )
    }

    /// Like `try_claim_agent_turn_with`, for a session whose shared directory
    /// is busy: a shared agent that changes files works there alone, so this
    /// claims only a one-turn answer run, which reads and sends mail and
    /// changes no files. Mail that would start a work turn for a root chat or
    /// a pending or waiting agent starts an answer run in its place. When that
    /// run reads the mail and the user does not stop it, the session gets the
    /// work turn once the directory is free. Any other work stays unclaimed
    /// for a later claim.
    pub fn try_claim_answer_run(
        &mut self,
        session_id: SessionId,
        model: &str,
        paused_root: PausedRootMail,
        now: TimestampMs,
    ) -> Result<AgentClaim> {
        self.try_claim_scheduled_turn(session_id, model, MailView::running(paused_root), true, now)
    }

    /// Recheck the recipient's current selection in the claim transaction,
    /// including interrupted turns and one-turn answers. Ineligible mail
    /// retains its wake and never arms a rate-limit timer.
    pub fn try_claim_scheduled_turn(
        &mut self,
        session_id: SessionId,
        model: &str,
        view: MailView,
        answers_only: bool,
        now: TimestampMs,
    ) -> Result<AgentClaim> {
        let mut policy = AgentPolicy::new(model.into());
        policy.engine_available = view.engine_available;
        policy.provider_wakes = view.provider_wakes;
        policy.paused_root = view.paused_root;
        self.try_claim_scheduled_turn_with_policy(session_id, &policy, answers_only, now)
    }

    /// Check current child limits in the same transaction as the wake.
    /// An ancestor pause can end while other assignments occupy the slots.
    pub fn try_claim_scheduled_turn_with_policy(
        &mut self,
        session_id: SessionId,
        policy: &AgentPolicy,
        answers_only: bool,
        now: TimestampMs,
    ) -> Result<AgentClaim> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !policy.mail_view().admits(&tx, session_id)? {
            return Ok(AgentClaim::Idle);
        }
        let result = claim(&tx, &limits, policy, answers_only, session_id, now)?;
        if answers_only && matches!(&result, AgentClaim::Started(claim) if claim.answer.is_none()) {
            // Dropping the transaction undoes the claim.
            return Ok(AgentClaim::Idle);
        }
        let operation = if answers_only {
            "agent.claim_answer_run"
        } else {
            "agent.claim_turn"
        };
        crate::txn::commit(tx, operation, self.path.as_deref())?;
        Ok(result)
    }

    /// What started a run that Quip started without a user prompt, or `None`
    /// for any other run.
    pub fn run_origin(&self, run_id: RunId) -> Result<Option<RunOrigin>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        type Row = (String, String, bool, Option<i64>, Option<i64>);
        let row: Option<Row> = self
            .connection
            .query_row(
                "SELECT cause, kind, mail_started, started_at, settled_at
                 FROM agent_turns WHERE run_id = ?1",
                [run_id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((cause, kind, mail_started, started_at, settled_at)) = row else {
            return Ok(None);
        };
        check_record(&cause)?;
        let trigger: AgentTurnTrigger = serde_json::from_str(&cause)?;
        let sender = match &trigger {
            AgentTurnTrigger::Mailbox {
                mail: Some(mail), ..
            } => self
                .connection
                .query_row(
                    "SELECT sender FROM mail WHERE id = ?1",
                    [mail.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .map(|id| {
                    id.parse()
                        .map_err(|_| StoreError::Corrupt("invalid mail sender".into()))
                })
                .transpose()?,
            _ => None,
        };
        Ok(Some(RunOrigin {
            trigger,
            kind: serde_json::from_value(serde_json::Value::String(kind))?,
            mail_started,
            sender,
            started_at: started_at.map(|at| at.max(0) as u64),
            settled_at: settled_at.map(|at| at.max(0) as u64),
        }))
    }

    pub fn agent_turn(&self, run_id: RunId) -> Result<Option<AgentTurnClaim>> {
        recorded_turn(&self.connection, run_id)
    }

    /// These owned runs need either recovery or controller settlement. The
    /// record contains the current run epoch and current agent revision.
    pub fn unfinished_agent_turns(
        &self,
        after: Option<RunId>,
        limit: u32,
    ) -> Result<Vec<AgentTurnClaim>> {
        query_limit(limit)?;
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        page_records(
            &self.connection,
            "SELECT json_object('run', json(r.record), 'agent', json(a.record), 'trigger', json(t.cause),
                                'answer', CASE WHEN t.kind = 'answer' THEN json(t.wake) END)
             FROM agent_turns t JOIN runs r ON r.id = t.run_id
                 LEFT JOIN agents a ON a.id = t.session_id
             WHERE t.settled = 0 AND t.run_id > ?1 ORDER BY t.run_id LIMIT ?2",
            params![after.map(|id| id.to_string()).unwrap_or_default(), limit],
        )
    }

    /// Acknowledge controller reconciliation. Replaying settlement is harmless;
    /// an executing run keeps its claim until it crosses a safe boundary.
    pub fn settle_agent_turn(&mut self, run_id: RunId, now: TimestampMs) -> Result<()> {
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(mut record) = recorded_turn(&tx, run_id)? {
            if matches!(record.run.state, RunState::Running | RunState::Waiting) {
                return Err(StoreError::Busy(
                    "coordinated turn still owns execution".into(),
                ));
            }
            answers::record_responded(
                &tx,
                run_id,
                matches!(record.run.state, RunState::Blocked | RunState::Interrupted),
            )?;
            // A one-turn answer may have borrowed a stopped goal run.
            // Cancellation leaves the answer in charge until it finishes.
            // Retire only that goal's restored run, in the same transaction
            // as settlement, so a restart can also promote a queued goal.
            let retire = !record.run.state.is_terminal()
                && record
                    .answer
                    .as_ref()
                    .is_some_and(|answer| answer.resumed.is_some())
                && answers::answer_record(&tx, run_id)?.is_some()
                && goals::cancelled_run(&tx, &record.run)?;
            // The answer can itself have stopped between requesting tools
            // and preparing them. Close that group before allowing another
            // prompt. If a process is still unverified, return control to
            // the stopped run so Enter can try again after it exits.
            if retire
                && session(&tx, record.run.session_id)?.active_branch == record.run.branch_id
                && crate::supersede::recover_open_group(
                    &tx,
                    &record.run,
                    now,
                    self.process_exited.as_deref(),
                )?
            {
                crate::supersede::finish(&tx, &mut record.run, Some("goal cancelled".into()), now)?;
            } else {
                mark_settled(&tx, run_id, now)?;
            }
        }
        crate::txn::commit(tx, "agent.settle_turn", self.path.as_deref())?;
        Ok(())
    }
}

// A waiting goal can release its attempt without registering a wait,
// for example when a required child still owes a result. Look for steering
// on the goal's active branch independently of jobs and wait records.
// Timed retries have their own deadline. The controller rechecks the reason.
macro_rules! candidates {
    ($scheduled:literal) => {
        concat!(
            "WITH candidates(id) AS (
         SELECT id FROM agents WHERE state = 'pending'
         UNION
         SELECT id FROM agents WHERE state = 'paused'
               AND json_extract(record, '$.pause_cause') = 'ancestor'
         UNION
         SELECT a.id FROM agents a WHERE a.state = 'waiting'
               AND json_extract(a.record, '$.reason') = 'awaiting delegated work'
               AND NOT EXISTS(SELECT 1 FROM agents child WHERE child.parent_id = a.id
                              AND child.state NOT IN ('complete','failed','cancelled'))
         UNION
         SELECT g.session_id FROM goal_heads g JOIN agents a ON a.parent_goal = g.id
             WHERE g.slot = 'active' AND g.status = 'waiting'
               AND a.state IN ('complete','failed','cancelled')
         UNION
         SELECT g.session_id FROM goal_heads g INDEXED BY goal_one_active_session
             WHERE g.session_id > ?1 AND g.slot = 'active' AND g.status = 'waiting'
               AND g.attempt_run_id IS NULL AND g.wake_at IS NULL
               AND EXISTS(SELECT 1 FROM sessions s
                          JOIN queued_inputs q ON q.branch_id = s.active_branch
                          WHERE s.id = g.session_id AND q.priority = 0)
         UNION
         SELECT a.session_id FROM agent_turns a JOIN runs r ON r.id = a.run_id
             WHERE a.settled = 0 AND r.state = 'interrupted'
         UNION
         SELECT w.session_id FROM agent_waits w
             WHERE w.retired = 0 AND json_extract(w.wait, '$.kind') = 'timer'
               AND w.session_id > ?1 AND w.timeout_at IS NULL
         UNION
         SELECT w.session_id FROM agent_waits w JOIN agents a ON a.id = w.dependency_id
             WHERE w.retired = 0 AND a.state IN ('complete','failed','cancelled')
         UNION
         SELECT w.session_id FROM agent_waits w
             JOIN mail m ON m.reply_to = json_extract(w.wait, '$.correlation_id')
             WHERE w.retired = 0 AND json_extract(w.wait, '$.kind') = 'answer'
               AND json_extract(m.record, '$.mail.kind') = 'answer'
         UNION
         SELECT m.recipient FROM mail m
             JOIN agent_mail a ON a.id = m.id
             JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE ",
            answer_wanted!(),
            " AND ",
            wakes!("?3"),
            "
         UNION
         SELECT a.id FROM agents a WHERE a.state = 'waiting'
               AND json_extract(a.record, '$.reason') = 'awaiting answer'
               AND NOT EXISTS(SELECT 1 FROM mail q JOIN agent_mail qa ON qa.id = q.id
                              WHERE q.sender = a.id AND ",
            awaited!(),
            ")
         UNION
         SELECT session_id FROM agent_turns WHERE owes_turn = 1",
            $scheduled,
            "
     )
     SELECT json_quote(id) FROM candidates
     WHERE id > ?1
       AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id = candidates.id AND s.archived = 1)
     ORDER BY id LIMIT ?2"
        )
    };
}

const CANDIDATES: &str = candidates!("");
// Never let a scheduled prompt turn into a goal wake or a request on
// another branch. Only the claim checks for a live agent_wait because a
// stale registration may still belong to an old branch or a closed goal.
const CANDIDATES_WITH_TIMERS: &str = candidates!(
    " UNION
         SELECT w.session_id FROM wake_timers w INDEXED BY wake_timers_due
           JOIN sessions s ON s.id=w.session_id AND s.active_branch=w.branch_id
         WHERE w.due=1 AND w.session_id > ?1
           AND NOT EXISTS(SELECT 1 FROM goal_heads g
                          WHERE g.session_id=w.session_id AND g.slot='active')
           AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.session_id=w.session_id
                          AND r.state NOT IN ('completed','cancelled'))
           AND NOT EXISTS(SELECT 1 FROM queued_inputs q WHERE q.branch_id=w.branch_id)"
);

/// The agent's unanswered questions whose recipients were cancelled, finished
/// or deleted, newest first. Questions it has read a reply to are not lost.
const ENDED_QUESTIONS: &str = concat!(
    "SELECT json_quote(q.id) FROM mail q JOIN agent_mail qa ON qa.id = q.id
     WHERE q.sender = ?1 AND ",
    agent_question!(),
    " AND ",
    unanswered!(),
    " AND ",
    unreplied!(),
    " AND NOT (",
    answerable!(),
    ") ORDER BY qa.first_event DESC LIMIT 8"
);

/// A run cancelled by chat deletion needs no controller settlement.
pub(crate) fn settle_cancelled(c: &Connection, id: RunId, now: TimestampMs) -> Result<()> {
    mark_settled(c, id, now)
}

fn mark_settled(c: &Connection, id: RunId, now: TimestampMs) -> Result<()> {
    if schema_available(c)? {
        c.execute(
            "UPDATE agent_turns SET settled = 1, settled_at = coalesce(settled_at, ?2)
             WHERE run_id = ?1",
            params![id.to_string(), sql_integer(now)?],
        )?;
    }
    Ok(())
}

pub(crate) fn settled_child_wake(c: &Connection, id: RunId) -> Result<bool> {
    if !schema_available(c)? {
        return Ok(false);
    }
    let cause: Option<String> = c
        .query_row(
            "SELECT cause FROM agent_turns
         WHERE run_id = ?1 AND kind = 'work' AND settled = 1 AND mail_started = 0",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(cause) = cause else {
        return Ok(false);
    };
    check_record(&cause)?;
    Ok(matches!(
        serde_json::from_str(&cause)?,
        AgentTurnTrigger::WaitResolved {
            wait: AgentWait::Child { .. }
        }
    ))
}

fn timer_trigger(trigger: &AgentTurnTrigger) -> bool {
    matches!(
        trigger,
        AgentTurnTrigger::WaitResolved {
            wait: AgentWait::Timer { .. }
        }
    )
}

fn recorded_turn(c: &Connection, id: RunId) -> Result<Option<AgentTurnClaim>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let record = c.query_row(
        "SELECT json_object('run', json(r.record), 'agent', json(a.record), 'trigger', json(t.cause),
                            'answer', CASE WHEN t.kind = 'answer' THEN json(t.wake) END)
         FROM agent_turns t JOIN runs r ON r.id = t.run_id
             LEFT JOIN agents a ON a.id = t.session_id
         WHERE t.run_id = ?1",
        [id.to_string()],
        |row| row.get::<_, String>(0),
    ).optional()?;
    record
        .map(|record| {
            check_record(&record)?;
            Ok(serde_json::from_str(&record)?)
        })
        .transpose()
}

/// Forget the work turn a busy answer run owes `id`: a turn of its own
/// starts, or its agent no longer waits for one.
pub(crate) fn clear_owed_turn(c: &Connection, id: SessionId) -> Result<()> {
    if schema_available(c)? {
        c.execute(
            "UPDATE agent_turns SET owes_turn = 0 WHERE session_id = ?1 AND owes_turn = 1",
            [id.to_string()],
        )?;
    }
    Ok(())
}

/// Whether a one-turn answer run that read `id`'s mail while its directory
/// was busy owes it the work turn that mail would have started.
fn owes_turn(c: &Connection, id: SessionId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_turns WHERE session_id = ?1 AND owes_turn = 1)",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

/// Claim the session's next coordinated turn. `busy` says that its shared
/// directory is busy, which admits answer runs only.
fn claim(
    c: &Connection,
    limits: &MailLimits,
    policy: &AgentPolicy,
    busy: bool,
    id: SessionId,
    now: TimestampMs,
) -> Result<AgentClaim> {
    let model = policy.model.as_str();
    let paused_root = policy.paused_root;
    if !schema_available(c)? {
        return Ok(AgentClaim::Idle);
    }
    let chat = session(c, id)?;
    let agent = find_agent(c, id)?;
    if chat.archived
        || (chat.parent_id.is_some() && agent.is_none())
        || agent
            .as_ref()
            .is_some_and(|agent| agent.state == AgentState::Cancelled)
    {
        return Ok(AgentClaim::Idle);
    }
    let live = commands::live_run(c, id)?;
    let unsettled_answer = c
        .query_row(
            "SELECT run_id FROM agent_turns WHERE session_id = ?1 AND settled = 0 AND kind = 'answer'",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| parse_run_id(&raw))
        .transpose()?;
    // A reply can unblock the very agent occupying the last slot. Starting
    // or recovering a one-turn answer never resumes the assignment itself.
    if let Some(answering) = unsettled_answer {
        // A restart interrupted the answer run: it resumes as it began, with
        // the same record. Any other unsettled answer run waits for the
        // controller to settle it.
        return match live {
            Some(run)
                if run.id == answering
                    && run.state == RunState::Interrupted
                    && run.branch_id == chat.active_branch =>
            {
                require_model(c, agent.as_ref(), model)?;
                let run = answers::resume_stopped(c, run, now)?;
                // The restart may have cut a model request short: it counts.
                answers::count_answer_request(c, run.lease())?;
                let recorded = recorded_turn(c, run.id)?.ok_or_else(|| {
                    StoreError::Corrupt("the resumed answer run has no record".into())
                })?;
                Ok(AgentClaim::Started(Box::new(AgentTurnClaim {
                    run,
                    agent,
                    trigger: recorded.trigger,
                    answer: recorded.answer,
                })))
            }
            _ => Ok(AgentClaim::Idle),
        };
    }
    if live
        .as_ref()
        .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting))
    {
        return Ok(AgentClaim::Idle);
    }
    match &agent {
        // A root the user paused holds its mail unless it answers in one turn.
        None if paused_root == PausedRootMail::Hold
            && live
                .as_ref()
                .is_some_and(|run| run.pause_requested || run.state == RunState::Paused)
            && goals::active_id(c, id)?.is_none() =>
        {
            return Ok(AgentClaim::Idle);
        }
        Some(child) if child.branch_id != chat.active_branch => return Ok(AgentClaim::Idle),
        _ => {}
    }
    if answers::answers_mail(c, id, agent.as_ref(), live.as_ref(), paused_root)? {
        answer(c, limits, &chat, agent, live, model, false, now)
    } else if !busy {
        if let Some(child) = &agent
            && child.paused_by() == Some(PauseCause::Ancestor)
        {
            match policy.require_resume_room(c, child) {
                Ok(()) => {}
                Err(StoreError::Busy(_)) => return Ok(AgentClaim::Idle),
                Err(error) => return Err(error),
            }
        }
        work(c, limits, &chat, agent, model, now)
    } else if busy_answers(c, id, agent.as_ref(), live.as_ref())? {
        // Mail that would start a work turn starts a one-turn answer run in
        // its place, so it is read now rather than when the directory frees.
        answer(c, limits, &chat, agent, live, model, true, now)
    } else {
        Ok(AgentClaim::Idle)
    }
}

/// Whether waking mail to `id`, whose shared directory is busy, starts a
/// one-turn answer run in place of the work turn it would start: `id` has no
/// active goal and no unknown effect, and is a root chat with no live run, or
/// a pending or waiting agent whose parent admits its work. A pending agent
/// may have a run it stopped, such as one its parent or the user resumed:
/// the answer run resumes it and puts it back as it was, for the work turn
/// to resume once the directory is free. A root's stopped run keeps its mail
/// for the user, and a run a restart interrupted resumes as it began.
fn busy_answers(
    c: &Connection,
    id: SessionId,
    agent: Option<&AgentRecord>,
    live: Option<&Run>,
) -> Result<bool> {
    if goals::active_id(c, id)?.is_some() || commands::session_has_unknown(c, id)? {
        return Ok(false);
    }
    let Some(child) = agent else {
        return Ok(live.is_none());
    };
    if !matches!(child.state, AgentState::Pending | AgentState::Waiting) {
        return Ok(false);
    }
    if let Some(run) = live {
        let recovering = run.state == RunState::Interrupted
            && c.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_turns WHERE run_id = ?1 AND settled = 0)",
                [run.id.to_string()],
                |row| row.get::<_, bool>(0),
            )?;
        if child.state != AgentState::Pending
            || !matches!(
                run.state,
                RunState::Paused | RunState::Blocked | RunState::Interrupted
            )
            || recovering
        {
            return Ok(false);
        }
    }
    match require_agent_parent(c, child) {
        Ok(()) => Ok(true),
        Err(StoreError::Busy(_) | StoreError::Conflict(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn require_model(c: &Connection, agent: Option<&AgentRecord>, model: &str) -> Result<()> {
    // Legacy children name the daemon even when they inherited a chat
    // selection. A resolved child must retain its choice. A subsequent
    // explicit /model switch supplies its own destination and revision.
    if let Some(child) = agent
        && (child.model != model || child.model_approval_required)
    {
        let saved = chat_models::load(c, child.id)?;
        let switched = saved.revision > 0 && saved.agent_route.is_some() && saved.model.is_some();
        if !switched && saved.model.as_ref() != Some(&child.model) {
            return Err(StoreError::Conflict(
                "the child's recorded model is unavailable".into(),
            ));
        }
    }
    Ok(())
}

/// Claim a one-turn answer run for unread waking mail: resume the stopped
/// run in answer mode and record the state it returns to, or begin a new
/// run. The agent's state does not change. `busy` records that the run
/// takes the place of a work turn while the shared directory is busy.
#[allow(clippy::too_many_arguments)]
fn answer(
    c: &Connection,
    limits: &MailLimits,
    chat: &Session,
    agent: Option<AgentRecord>,
    live: Option<Run>,
    model: &str,
    busy: bool,
    now: TimestampMs,
) -> Result<AgentClaim> {
    let id = chat.id;
    let Some((sequence, mail)) = waits::answer_mail(c, limits, id)? else {
        return Ok(AgentClaim::Idle);
    };
    if answers::broken(c, id)?.is_some() {
        return Ok(AgentClaim::Idle);
    }
    let chain = answers::answer_chain(c, limits, id)?;
    if chain > AnswerRun::CHAIN_LIMIT {
        return Ok(AgentClaim::Idle);
    }
    if let Some(until) = delivery::deferral(c, limits, id, now)? {
        return Ok(AgentClaim::Deferred(until));
    }
    let resumable = match live {
        Some(run)
            if run.branch_id == chat.active_branch
                && matches!(
                    run.state,
                    RunState::Paused | RunState::Blocked | RunState::Interrupted
                ) =>
        {
            Some(run)
        }
        Some(_) => return Ok(AgentClaim::Idle),
        None => None,
    };
    // A turn the controller has not settled yet keeps its claim.
    let unsettled = c
        .query_row(
            "SELECT run_id FROM agent_turns WHERE session_id = ?1 AND settled = 0",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| parse_run_id(&raw))
        .transpose()?;
    if unsettled.is_some_and(|run| resumable.as_ref().is_none_or(|live| live.id != run)) {
        return Ok(AgentClaim::Idle);
    }
    require_model(c, agent.as_ref(), model)?;
    let resumed = resumable.as_ref().map(|run| RunReturn {
        state: run.state,
        reason: run.reason.clone(),
        pause_reason: run.pause_reason.clone(),
        pause_requested: run.pause_requested,
        final_response: run.final_response,
        model_retry: run.model_retry.clone(),
    });
    let trigger = AgentTurnTrigger::Mailbox {
        sequence,
        mail: Some(mail),
    };
    let run = match resumable {
        Some(run) => answers::resume_stopped(c, run, now)?,
        None => commands::begin_answer_run(c, RunId::new(), id, chat.active_branch, now)?,
    };
    let record = AnswerRun {
        epoch: Some(run.epoch),
        chain,
        tools: AnswerTools::ReadAndMail,
        requests: 0,
        resumed,
        after: branch(c, chat.active_branch)?.head,
        busy,
    };
    c.execute(
        "INSERT INTO agent_turns(run_id, session_id, cause, settled, kind, mail_started, wake, started_at, responded)
         VALUES (?1, ?2, ?3, 0, 'answer', 1, ?4, ?5, NULL)
         ON CONFLICT(run_id) DO UPDATE SET settled = 0, settled_at = NULL, cause = excluded.cause,
             kind = 'answer', mail_started = 1, wake = excluded.wake,
             started_at = excluded.started_at, responded = NULL",
        params![
            run.id.to_string(),
            id.to_string(),
            json(&trigger)?,
            json(&record)?,
            sql_integer(now)?
        ],
    )?;
    delivery::log_mail_start(c, id, run.id, now)?;
    Ok(AgentClaim::Started(Box::new(AgentTurnClaim {
        run,
        agent,
        trigger,
        answer: Some(record),
    })))
}

/// Claim a work turn: the agent's assignment, a chat's wake, or the resume
/// of a run a restart interrupted. An agent paused only because a chat above
/// it was paused resumes here once nothing above it is paused.
fn work(
    c: &Connection,
    limits: &MailLimits,
    chat: &Session,
    mut agent: Option<AgentRecord>,
    model: &str,
    now: TimestampMs,
) -> Result<AgentClaim> {
    let id = chat.id;
    if goals::active_id(c, id)?.is_some() || commands::session_has_unknown(c, id)? {
        return Ok(AgentClaim::Idle);
    }
    let resumes_with_ancestor = agent
        .as_ref()
        .is_some_and(|child| child.paused_by() == Some(PauseCause::Ancestor));
    if let Some(child) = &agent {
        if (child.state == AgentState::Paused && !resumes_with_ancestor)
            || child.state.is_terminal()
            || child.branch_id != chat.active_branch
        {
            return Ok(AgentClaim::Idle);
        }
        require_model(c, Some(child), model)?;
        if let Err(error) = require_agent_parent(c, child) {
            return match error {
                StoreError::Busy(_) | StoreError::Conflict(_) => Ok(AgentClaim::Idle),
                other => Err(other),
            };
        }
    }
    let unsettled_id = c
        .query_row(
            "SELECT run_id FROM agent_turns WHERE session_id = ?1 AND settled = 0",
            [id.to_string()],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let unsettled = unsettled_id.map(|raw| parse_run_id(&raw)).transpose()?;
    let live = commands::live_run(c, id)?;
    let pending = resumes_with_ancestor
        || agent
            .as_ref()
            .is_some_and(|a| a.state == AgentState::Pending);
    // An interrupted claim resumes as it started; it is not a new start.
    let mut recovering = false;
    let mut mail_started = false;
    let trigger = match live.as_ref() {
        Some(run)
            if run.branch_id == chat.active_branch
                && ((Some(run.id) == unsettled
                    && run.state == RunState::Interrupted
                    && !run.pause_requested)
                    || (matches!(
                        run.state,
                        RunState::Paused | RunState::Blocked | RunState::Interrupted
                    ) && pending)) =>
        {
            let Some(recorded) = recorded_turn(c, run.id)? else {
                return Ok(AgentClaim::Idle);
            };
            if Some(run.id) == unsettled && run.state == RunState::Interrupted {
                recovering = true;
                recorded.trigger
            } else {
                // A resumed agent continues its dormant run for whatever
                // wakes it now.
                match take_agent_wake(c, limits, id, now)? {
                    Some(wake) => wake,
                    None if owes_turn(c, id)? => AgentTurnTrigger::DirectoryFree,
                    None => recorded.trigger,
                }
            }
        }
        Some(_) => return Ok(AgentClaim::Idle),
        None if unsettled.is_some() => return Ok(AgentClaim::Idle),
        None if pending => match take_agent_wake(c, limits, id, now)? {
            Some(wake) => wake,
            // Mail it read in an answer run while its directory was busy
            // owes it the turn that mail would have started.
            None if owes_turn(c, id)? => AgentTurnTrigger::DirectoryFree,
            None => AgentTurnTrigger::Initial,
        },
        None => {
            let waiting_for = |reason: &str| {
                agent.as_ref().is_some_and(|agent| {
                    agent.state == AgentState::Waiting && agent.reason.as_deref() == Some(reason)
                })
            };
            let mut wake = take_agent_wake(c, limits, id, now)?;
            // A report or reply alone cannot start a transferred chat.
            // If a local timer is due, the same transaction can resolve
            // the dependency and deliver the mail with that timer.
            if wake.as_ref().is_some_and(|trigger| !timer_trigger(trigger))
                && agent.is_none()
                && crate::legacy_import::is_imported_session(c, id)?
                && let Some(timer) = wake_timers::claim(c, limits, chat, now)?
            {
                wake = Some(timer);
            }
            if matches!(wake, Some(AgentTurnTrigger::Mailbox { .. })) {
                // Mail held by a rate limit starts nothing else either: the
                // reasons below may be the very mail that is held.
                if let Some(until) = delivery::deferral(c, limits, id, now)? {
                    return Ok(AgentClaim::Deferred(until));
                }
                mail_started = true;
            }
            if let Some(wake) = wake {
                wake
            } else if owes_turn(c, id)? {
                // Before the reasons below: the mail the answer run read may
                // be the very answer or report they wait for.
                AgentTurnTrigger::DirectoryFree
            } else if waiting_for("awaiting delegated work") && !has_pending_children(c, id)? {
                AgentTurnTrigger::ChildrenSettled
            } else if waiting_for("awaiting answer")
                && mail::awaited_questions(c, id, 1)?.is_empty()
            {
                // Every answer and reply wakes its asker as mail, so an
                // implicit answer wait ends here only when no awaited question
                // can still be answered.
                AgentTurnTrigger::AnswerWaitEnded {
                    questions: ended_questions(c, id)?,
                }
            } else if agent.is_none()
                && let Some(wake) = wake_timers::claim(c, limits, chat, now)?
            {
                wake
            } else {
                return Ok(AgentClaim::Idle);
            }
        }
    };
    // An agent whose pause ended continues the run it stopped, and reads
    // first that it was resumed, unless a note it has not read says so.
    let resumes = pending && !recovering && live.is_some();
    if let Some(child) = &mut agent
        && child.state != AgentState::Running
    {
        child.state = AgentState::Running;
        child.reason = None;
        child.pause_cause = None;
        put_agent(c, child, now)?;
        if resumes && !notices::resume_unread(c, id)? {
            let by = if resumes_with_ancestor {
                notices::Resumer::Ancestor
            } else {
                notices::Resumer::Unknown
            };
            notices::resumed(c, limits, DEFAULT_PENDING_MAIL, child, by, now)?;
        }
    }
    let run = match live {
        Some(previous) => {
            let result = commands::apply(
                c,
                &Command::ResumeRun {
                    run_id: previous.id,
                    expected_epoch: previous.epoch,
                },
                now,
            )?;
            let CommandResult::Run(run) = result else {
                return Err(StoreError::Corrupt(
                    "coordinated resume did not return a run".into(),
                ));
            };
            run
        }
        None => {
            let start = if timer_trigger(&trigger) {
                commands::RunStart::Timer
            } else {
                commands::RunStart::Automatic
            };
            commands::begin_run(c, RunId::new(), id, chat.active_branch, now, start)?
        }
    };
    // This turn is the one a busy answer run owed.
    clear_owed_turn(c, id)?;
    // A run reused for a new claim takes that claim's cause, kind and start.
    c.execute(
        "INSERT INTO agent_turns(run_id, session_id, cause, settled, kind, mail_started, started_at)
         VALUES (?1, ?2, ?3, 0, 'work', ?4, ?5)
         ON CONFLICT(run_id) DO UPDATE SET settled = 0, settled_at = NULL, responded = NULL,
             wake = NULL, cause = excluded.cause, kind = excluded.kind,
             mail_started = CASE WHEN ?6 THEN agent_turns.mail_started ELSE excluded.mail_started END,
             started_at = CASE WHEN ?6 THEN coalesce(agent_turns.started_at, excluded.started_at)
                               ELSE excluded.started_at END",
        params![
            run.id.to_string(),
            id.to_string(),
            json(&trigger)?,
            mail_started,
            sql_integer(now)?,
            recovering
        ],
    )?;
    if mail_started && !recovering {
        delivery::log_mail_start(c, id, run.id, now)?;
    }
    Ok(AgentClaim::Started(Box::new(AgentTurnClaim {
        run,
        agent,
        trigger,
        answer: None,
    })))
}

fn ended_questions(c: &Connection, asker: SessionId) -> Result<Vec<MailId>> {
    page_records(c, ENDED_QUESTIONS, [asker.to_string()])
}

/// The asker and recipient of an agent question, by its mail ID.
fn question_parties(c: &Connection, question: MailId) -> Result<(SessionId, SessionId)> {
    let record = c
        .query_row(
            "SELECT m.record FROM mail m JOIN agent_mail a ON a.id = m.id
             WHERE m.id = ?1 AND json_extract(m.record, '$.mail.kind') = 'question'",
            [question.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            kind: "agent question",
            id: question.to_string(),
        })?;
    check_record(&record)?;
    let mail = serde_json::from_str::<MailItem>(&record)?.mail;
    Ok((mail.from, mail.to))
}

pub(super) fn parse_run_id(raw: &str) -> Result<RunId> {
    raw.parse()
        .map_err(|_| StoreError::Corrupt("invalid coordinated run ID".into()))
}

/// Whether the session has a satisfied wait or unread mail that wakes it.
pub(super) fn wake_pending(c: &Connection, limits: &MailLimits, id: SessionId) -> Result<bool> {
    if let Some(wait) = waits::stored(c, id)?
        && waits::resolved(c, &wait)?
    {
        return Ok(true);
    }
    Ok(waits::wake_mail(c, limits, id)?.is_some())
}

pub(crate) fn take_agent_wake(
    c: &Connection,
    limits: &MailLimits,
    id: SessionId,
    now: TimestampMs,
) -> Result<Option<AgentTurnTrigger>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let wait = waits::stored(c, id)?;
    if let Some(wait) = &wait
        && waits::resolved(c, wait)?
    {
        if let AgentWait::Timer { timeout_seconds } = wait.condition {
            // A message may have arrived after the deadline but before
            // this claim. It takes precedence over the reminder.
            if let Some((sequence, mail)) = waits::wake_mail(c, limits, id)?
                && !crate::legacy_import::is_imported_session(c, id)?
            {
                return Ok(Some(AgentTurnTrigger::Mailbox {
                    sequence,
                    mail: Some(mail),
                }));
            }
            if input_queue::has_queued_steering(c, session(c, id)?.active_branch)? {
                return Ok(None);
            }
            if waits::timer_notice(c, limits, wait, timeout_seconds, now)?.is_none() {
                // A timer cannot be spent without delivering its ID.
                return Ok(None);
            }
        }
        waits::retire(c, id)?;
        return Ok(Some(AgentTurnTrigger::WaitResolved {
            wait: wait.condition,
        }));
    }
    Ok(
        waits::wake_mail(c, limits, id)?.map(|(sequence, mail)| AgentTurnTrigger::Mailbox {
            sequence,
            mail: Some(mail),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wake and open-question lookups run on every scheduler pass and turn
    /// end. None of them may scan the append-only mail or turn tables.
    #[test]
    fn mail_lookups_search_indexes_instead_of_scanning_mail() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let blobs = crate::BlobStore::open(directory.path().join("blobs")).unwrap();
        let mut store = Store::in_memory().unwrap();
        let root = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: root,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/tmp".into(),
                    name: "Plan".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        // Registering an agent creates the agent schema.
        store
            .execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
                        effort: None,
                        reason: None,
                        context: None,
                        id: SessionId::new(),
                        parent_id: root,
                        branch_id: BranchId::new(),
                        parent_goal: None,
                        name: "Child".into(),
                        objective: "Plan the queries.".into(),
                        model: None,
                        permissions: AgentPermissions {
                            files: AgentFileAccess::Read,
                            shell: false,
                            browser: false,
                            spawn: false,
                        },
                        workspace: AgentWorkspace::Research,
                    })),
                },
                AgentActor::User,
                &AgentPolicy::new("fixture".into()),
                &blobs,
                2,
            )
            .unwrap();
        let tx = store.connection.transaction().unwrap();
        schema::activate_wake_timers(&tx, None).unwrap();
        tx.commit().unwrap();
        // Each query, and whether it looks up answers by the question they
        // reply to.
        for (name, sql, replies) in [
            ("candidates", CANDIDATES, true),
            ("scheduled candidates", CANDIDATES_WITH_TIMERS, true),
            ("owed questions", obligations::OWED_QUESTIONS, true),
            ("asked questions", obligations::ASKED_QUESTIONS, true),
            ("waited questions", obligations::WAITED_QUESTIONS, true),
            ("ended questions", ENDED_QUESTIONS, true),
            ("awaited questions", mail::AWAITED_QUESTIONS, true),
            ("wake mail", waits::WAKE_MAIL, false),
            ("waking unread", mail::WAKING_UNREAD, false),
            ("answer mail", waits::ANSWER_MAIL, false),
            ("child wait admission", waits::ADMIT_CHILD_WAIT, true),
            ("latest mail turn", delivery::LATEST_MAIL_TURN, false),
            ("hourly mail turns", delivery::HOURLY_MAIL_TURNS, false),
            ("inbox page", surfaces::INBOX_NEWEST, true),
            ("owed reply candidates", external::OWED_CANDIDATES, false),
            ("owed reply consumption", external::CONSUMED_AT, false),
            ("owed reply response", external::FIRST_RESPONSE, false),
            ("owed reply answer run", external::ANSWER_RUN_BETWEEN, false),
        ] {
            let mut statement = store
                .connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let count = statement.parameter_count();
            let plan = statement
                .query_map(
                    rusqlite::params_from_iter(std::iter::repeat_n("", count)),
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            // Mail and turn rows grow without bound; agents and waits are
            // bounded by the agents a user has started.
            let bounded = [
                "SCAN candidates",
                // json_each visits only the sequences supplied by the
                // external reply lookup, which is bounded by OWED_SCAN.
                "SCAN owed_external VIRTUAL TABLE INDEX 1:",
                "SCAN agents USING INDEX sqlite_autoindex_agents_1",
                "SCAN agent_waits USING INDEX sqlite_autoindex_agent_waits_1",
            ];
            assert!(
                plan.iter()
                    .all(|step| !step.starts_with("SCAN ") || bounded.contains(&step.as_str())),
                "{name} scans a table:\n  {}",
                plan.join("\n  ")
            );
            if name == "candidates" {
                for index in ["goal_one_active_session", "queued_inputs_branch_order"] {
                    assert!(
                        plan.iter()
                            .any(|step| step.starts_with("SEARCH ") && step.contains(index)),
                        "steering candidates should search {index}:\n  {}",
                        plan.join("\n  ")
                    );
                }
            }
            if name == "scheduled candidates" {
                assert!(
                    plan.iter().any(|step| step.starts_with("SEARCH ") && step.contains("wake_timers_due")),
                    "scheduled candidates should search due timers:\n  {}",
                    plan.join("\n  ")
                );
            }
            assert!(
                !replies
                    || plan
                        .iter()
                        .any(|step| step.contains("USING INDEX mail_reply_to")),
                "{name} does not look up answers by reply:\n  {}",
                plan.join("\n  ")
            );
        }
    }
}
