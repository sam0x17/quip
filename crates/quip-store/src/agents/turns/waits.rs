//! Delegation waits and timers with exact run authority and durable wake decisions.

use super::*;

pub(super) struct StoredWait {
    session: SessionId,
    lease: RunLease,
    invocation: ToolInvocationId,
    pub(super) dependency: SessionId,
    pub(super) condition: AgentWait,
    goal: Option<GoalId>,
    retired: bool,
    /// A timer always starts with a deadline. Clearing it marks the timer
    /// due. For delegation waits, absent means no timeout was requested.
    timeout_at: Option<TimestampMs>,
}

impl Store {
    /// Record a model wait only from its authorized started invocation. Return
    /// false if the expected result or answer is already present.
    pub fn register_agent_wait(
        &mut self,
        lease: RunLease,
        invocation: ToolInvocationId,
        wait: &AgentWait,
        now: TimestampMs,
    ) -> Result<bool> {
        Ok(self
            .register_agent_wait_receipt(lease, invocation, wait, now)?
            .is_some())
    }

    /// The effective dependency, including the original timeout if the
    /// turn is yielding again after handling another message.
    pub fn register_agent_wait_receipt(
        &mut self,
        lease: RunLease,
        invocation: ToolInvocationId,
        wait: &AgentWait,
        now: TimestampMs,
    ) -> Result<Option<AgentWait>> {
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let waiting = register(&tx, self.path.as_deref(), lease, invocation, wait, now)?;
        crate::txn::commit(tx, "agent.register_wait", self.path.as_deref())?;
        Ok(waiting)
    }

    /// Whether this `agent_wait` call committed a registration and, if so,
    /// whether it still holds the turn. A call whose dependency is already
    /// settled has nothing to wait for, whether or not it committed, so it
    /// reports `Some(false)`. `None` means the call changed nothing.
    pub fn registered_agent_wait(
        &self,
        lease: RunLease,
        invocation: ToolInvocationId,
    ) -> Result<Option<bool>> {
        let c = &self.connection;
        let session_id = run(c, lease.run_id)?.session_id;
        if let Some(wait) = last_registration(c, session_id)?
            && wait.lease == lease
            && wait.invocation == invocation
        {
            return Ok(Some(!wait.retired && !resolved(c, &wait)?));
        }
        let tool = tool(c, invocation)?;
        let Ok(condition) = serde_json::from_value::<AgentWait>(tool.arguments.clone()) else {
            return Ok(None);
        };
        Ok(already_resolved(c, session_id, &condition)?.then_some(false))
    }

    pub fn agent_wait(&self, session_id: SessionId) -> Result<Option<AgentWait>> {
        condition(&self.connection, session_id)
    }

    /// Cancel only the idle root timer the caller saw. A due timer remains
    /// cancellable until the scheduler claims it in its own write transaction.
    pub fn cancel_timer(
        &mut self,
        session_id: SessionId,
        invocation: ToolInvocationId,
    ) -> Result<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if standalone_timer(&tx, session_id)? != Some(invocation) {
            return Ok(false);
        }
        retire(&tx, session_id)?;
        crate::txn::commit(tx, "agent.cancel_timer", self.path.as_deref())?;
        Ok(true)
    }

    pub fn agent_wait_is_ready(&self, session_id: SessionId) -> Result<bool> {
        let Some(wait) = stored(&self.connection, session_id)? else {
            return Ok(false);
        };
        Ok(resolved(&self.connection, &wait)?
            || wake_mail(&self.connection, &self.limits, session_id)?.is_some())
    }
}

fn same_dependency(first: &AgentWait, next: &AgentWait) -> bool {
    match (first, next) {
        (AgentWait::Child { agent_id: a, .. }, AgentWait::Child { agent_id: b, .. }) => a == b,
        (
            AgentWait::Answer {
                correlation_id: a, ..
            },
            AgentWait::Answer {
                correlation_id: b, ..
            },
        ) => a == b,
        _ => false,
    }
}

fn register(
    c: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    lease: RunLease,
    invocation: ToolInvocationId,
    condition: &AgentWait,
    now: TimestampMs,
) -> Result<Option<AgentWait>> {
    let run = commands::executing_run(c, lease, false)?;
    require_admission(c, run.session_id)?;
    let call = tool(c, invocation)?;
    if call.run_id != run.id || call.state != ToolState::Started || call.name != "agent_wait" {
        return Err(StoreError::Conflict(
            "wait needs a started agent_wait invocation from its executor".into(),
        ));
    }
    if call.arguments != serde_json::to_value(condition)? {
        return Err(StoreError::Invalid(
            "wait differs from the journaled invocation arguments".into(),
        ));
    }
    if !matches!(condition, AgentWait::Timer { .. }) && !schema_available(c)? {
        return Err(StoreError::Invalid(
            "no coordinated agents are registered".into(),
        ));
    }
    let timeout = condition.timeout_seconds();
    if timeout.is_some_and(|seconds| !(1..=AgentWait::MAX_TIMEOUT_SECONDS).contains(&seconds)) {
        return Err(StoreError::Invalid(format!(
            "Not waiting: timeout_seconds must be between 1 and {}.",
            AgentWait::MAX_TIMEOUT_SECONDS
        )));
    }
    if let Some(previous) = last_registration(c, run.session_id)?
        && previous.lease == lease
    {
        if previous.invocation == invocation
            && (&previous.condition == condition || same_dependency(&previous.condition, condition))
        {
            return Ok(
                (!previous.retired && !resolved(c, &previous)?).then_some(previous.condition)
            );
        }
        // A run can consume the reply or report it was waiting for, or
        // receive input during a timer, then continue on this same lease.
        // Keep the registration while its call can still need recovery.
        if tool(c, previous.invocation)?.state != ToolState::Settled {
            return Err(StoreError::Conflict(
                "the earlier wait call has not settled".into(),
            ));
        }
        if !previous.retired {
            // Mail or input can continue this run at the wait boundary.
            // Yield again for the same dependency. Only the new call can
            // still need recovery. Keep the original deadline and never
            // change the key of a delivered timeout.
            if same_dependency(&previous.condition, condition)
                && stored(c, run.session_id)?.is_some()
            {
                if resolved_on(c, previous.dependency, condition)? {
                    return Ok(None);
                }
                if timed_out(c, &previous)? {
                    return Err(StoreError::Conflict(
                        "Not waiting again until the pending timeout notice is read. End this turn.".into(),
                    ));
                }
                admit_wait(c, run.session_id, condition, previous.dependency)?;
                c.execute(
                    "UPDATE agent_waits SET invocation_id = ?1 WHERE session_id = ?2",
                    params![invocation.to_string(), run.session_id.to_string()],
                )?;
                return Ok(Some(previous.condition));
            }
            let pending = match previous.condition {
                AgentWait::Child { agent_id, .. } => format!("child {agent_id}"),
                AgentWait::Answer { correlation_id, .. } => {
                    format!("answer to question {correlation_id}")
                }
                AgentWait::Timer { .. } => "timer".into(),
            };
            return Err(StoreError::Conflict(format!(
                "Not replacing the existing wait ({pending}). End this turn. Quip will wake you automatically. Do not retry or poll."
            )));
        }
    }
    // A scheduled check can run alongside any pending wait.
    // It must not replace the chat's only wait row or reset its deadline.
    if let Some(pending) = stored(c, run.session_id)?
        && pending.lease.run_id != run.id
        && let Some(turn) = recorded_turn(c, run.id)?
        && timer_trigger(&turn.trigger)
    {
        return Err(StoreError::Conflict(
            "Your earlier wait is still registered. Finish this check without another wait.".into(),
        ));
    }
    let dependency = match condition {
        AgentWait::Timer { .. } => {
            if answer_record(c, run.id)?.is_some() {
                return Err(StoreError::Invalid(
                    "An answer turn cannot schedule a timer.".into(),
                ));
            }
            // A timer depends only on this session, without a child or edge.
            run.session_id
        }
        AgentWait::Child { agent_id, .. } => {
            let agent = find_agent(c, *agent_id)?.ok_or_else(|| missing_agent(*agent_id))?;
            if agent.parent_id != run.session_id {
                return Err(StoreError::Invalid(
                    "a child wait requires a direct child".into(),
                ));
            }
            agent.id
        }
        AgentWait::Answer { correlation_id, .. } => match typed_question(c, *correlation_id) {
            Ok(question) if question.from == run.session_id => question.to,
            Ok(_) | Err(StoreError::NotFound { .. }) => {
                return Err(StoreError::Invalid(format!(
                    "Not waiting: {} is not a question you sent. {}",
                    short_id(correlation_id),
                    mail::own_question_list(c, run.session_id)?
                )));
            }
            Err(error) => return Err(error),
        },
    };
    let timeout_at = timeout.map(|seconds| now.saturating_add(u64::from(seconds) * 1000));
    let next = StoredWait {
        session: run.session_id,
        lease,
        invocation,
        dependency,
        condition: *condition,
        goal: goals::goal_for_executor(c, run.session_id, lease)?,
        retired: false,
        timeout_at,
    };
    if resolved(c, &next)? {
        retire(c, run.session_id)?;
        return Ok(None);
    }
    admit_wait(c, run.session_id, condition, dependency)?;
    let timeout_at = timeout_at.map(sql_integer).transpose()?;
    if matches!(condition, AgentWait::Timer { .. }) {
        // A held goal still owns the scheduler slot. An ordinary turn
        // can run beside it, but its timer could never wake the chat.
        if next.goal.is_none() && goals::active_id(c, run.session_id)?.is_some() {
            return Err(StoreError::Conflict(
                "this turn cannot schedule a timer while a goal is on hold".into(),
            ));
        }
        schema::activate_timers(c, path)?;
    }
    c.execute(
        "INSERT INTO agent_waits(session_id, run_id, epoch, invocation_id, dependency_id, wait, goal_id,
                                 retired, registered_at, timeout_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9)
         ON CONFLICT(session_id) DO UPDATE SET run_id = excluded.run_id, epoch = excluded.epoch,
             invocation_id = excluded.invocation_id, dependency_id = excluded.dependency_id,
             wait = excluded.wait, goal_id = excluded.goal_id, retired = 0,
             registered_at = excluded.registered_at, timeout_at = excluded.timeout_at",
        params![
            run.session_id.to_string(),
            lease.run_id.to_string(),
            sql_integer(lease.epoch)?,
            invocation.to_string(),
            dependency.to_string(),
            json(condition)?,
            next.goal.map(|goal| goal.to_string()),
            sql_integer(now)?,
            timeout_at,
        ],
    )?;
    Ok(Some(*condition))
}

/// An agent's question by its own mail ID. A question that replies to earlier
/// mail shares that mail's correlation, so the wait names the question itself.
fn typed_question(c: &Connection, id: MailId) -> Result<AgentMail> {
    let record = c
        .query_row(
            "SELECT m.record FROM mail m JOIN agent_mail a ON a.id = m.id
         WHERE m.id = ?1
           AND json_extract(a.record, '$.origin') = 'agent'
           AND json_extract(m.record, '$.mail.kind') = 'question'",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            kind: "coordinated question",
            id: id.to_string(),
        })?;
    check_record(&record)?;
    Ok(serde_json::from_str::<MailItem>(&record)?.mail)
}

/// An answer wait is always admitted: its owner is woken by the answer
/// itself, so that edge cannot deadlock. A child wait is refused only when
/// the child is waiting for this agent's answer to a question this agent has
/// already read, since neither side would ever run again. Mail goes one level
/// at a time, so only the child itself can have sent that question.
fn admit_wait(
    c: &Connection,
    owner: SessionId,
    condition: &AgentWait,
    target: SessionId,
) -> Result<()> {
    if !matches!(condition, AgentWait::Child { .. }) {
        return Ok(());
    }
    let question = c
        .query_row(
            ADMIT_CHILD_WAIT,
            params![owner.to_string(), target.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(question) = question else {
        return Ok(());
    };
    let question: MailId = question
        .parse()
        .map_err(|_| StoreError::Corrupt("invalid question mail ID".into()))?;
    let name = session_label(c, target)?;
    Err(StoreError::Conflict(format!(
        "Not waiting: answer question {} from {name} first. {name} is waiting for your answer, so waiting for it to finish would never end. Reply with agent_send {}.",
        short_id(question),
        mail::answer_call(target, question)
    )))
}

/// A question from the child (?2) that the waiting parent (?1) has read and
/// not answered, while the child waits for it explicitly or implicitly.
pub(super) const ADMIT_CHILD_WAIT: &str = concat!(
    "SELECT q.id FROM mail q
         JOIN agent_mail qa ON qa.id = q.id
         JOIN mailbox_cursors b ON b.session_id = q.recipient
     WHERE q.recipient = ?1 AND q.sender = ?2 AND q.sequence <= b.consumed
       AND ",
    agent_question!(),
    " AND ",
    unanswered!(),
    " AND (EXISTS(SELECT 1 FROM agent_waits w WHERE w.session_id = q.sender
                  AND w.retired = 0 AND json_extract(w.wait, '$.kind') = 'answer'
                  AND json_extract(w.wait, '$.correlation_id') = q.id)
            OR (EXISTS(SELECT 1 FROM agents x WHERE x.id = q.sender
                       AND x.state = 'waiting'
                       AND json_extract(x.record, '$.reason') = 'awaiting answer')
                AND ",
    unreplied!(),
    " AND NOT ",
    wait_timed_out!("0"),
    "))
     ORDER BY q.sequence LIMIT 1"
);

pub(crate) fn condition(c: &Connection, id: SessionId) -> Result<Option<AgentWait>> {
    Ok(stored(c, id)?.map(|wait| wait.condition))
}

/// Shared by the pending display and its cancellation transaction. A
/// live wait already belongs to the active branch and current goal slot.
/// Child assignments and goals have their own stop controls.
pub(in crate::agents) fn standalone_timer(
    c: &Connection,
    id: SessionId,
) -> Result<Option<ToolInvocationId>> {
    let Some(wait) = stored(c, id)? else {
        return Ok(None);
    };
    if wait.goal.is_some() || !matches!(wait.condition, AgentWait::Timer { .. }) {
        return Ok(None);
    }
    let chat = session(c, id)?;
    Ok(
        (chat.parent_id.is_none() && !chat.archived && commands::live_run(c, id)?.is_none())
            .then_some(wait.invocation),
    )
}

pub(in crate::agents) fn recover_registered_wait(
    c: &Connection,
    run: &Run,
    tool: &ToolInvocation,
) -> Result<Option<AgentWait>> {
    let Some(wait) = last_registration(c, run.session_id)? else {
        return Ok(None);
    };
    // A retired registration still proves that this exact call committed
    // before recovery. Resuming must honor its original turn boundary.
    Ok((wait.lease == run.lease()
        && wait.invocation == tool.id
        && (serde_json::to_value(wait.condition)? == tool.arguments
            || serde_json::from_value::<AgentWait>(tool.arguments.clone())
                .is_ok_and(|args| same_dependency(&wait.condition, &args))))
    .then_some(wait.condition))
}

/// The session's live wait. A retired wait, one left behind by a goal or
/// branch change, and an answer wait whose answer the session has read are
/// over.
pub(super) fn stored(c: &Connection, id: SessionId) -> Result<Option<StoredWait>> {
    let Some(wait) = last_registration(c, id)? else {
        return Ok(None);
    };
    if wait.retired
        || wait.goal != goals::active_id(c, id)?
        || session(c, id)?.active_branch != run(c, wait.lease.run_id)?.branch_id
        || answer_read(c, id, &wait.condition)?
        // Older journals can contain an already answered registration.
        || child_report_read(c, &wait)?
    {
        return Ok(None);
    }
    Ok(Some(wait))
}

/// A goal or a different branch can hide an ordinary wait while an
/// answer turn handles the child's report. Use the assignment boundary
/// so a response to an earlier assignment cannot dismiss a new result.
fn child_report_read(c: &Connection, wait: &StoredWait) -> Result<bool> {
    if wait.goal.is_some() || matches!(wait.condition, AgentWait::Timer { .. }) {
        return Ok(false);
    }
    let Some(child) = find_agent(c, wait.dependency)? else {
        return Ok(false);
    };
    // Only an ordinary root chat is done after acknowledging the report.
    // An agent can read it in a limited answer turn while an ancestor is
    // paused. The wait must still wake its assignment when work resumes.
    if wait.session != child.root_id || wait.session != child.parent_id {
        return Ok(false);
    }
    let event = match child.state {
        AgentState::Complete => "completed",
        AgentState::Failed => "failed",
        AgentState::Cancelled => "cancelled",
        _ => return Ok(false),
    };
    let boundary = sql_integer(child.assignment_event)?;
    let after = match wait.condition {
        AgentWait::Child { agent_id, .. } if agent_id == child.id => boundary,
        AgentWait::Child { .. } | AgentWait::Timer { .. } => return Ok(false),
        AgentWait::Answer { correlation_id, .. } => {
            // A terminal notice resolves only an unanswered question
            // which this assignment can no longer answer. Real replies
            // still need to be consumed, and a new parent follow-up is
            // answerable even after the child has finished.
            let question = c
                .query_row(
                    concat!(
                        "SELECT qa.first_event FROM mail q JOIN agent_mail qa ON qa.id = q.id
                     WHERE q.id = ?1 AND q.sender = ?2 AND q.recipient = ?3
                       AND ",
                        agent_question!(),
                        " AND ",
                        unanswered!(),
                        " AND NOT (",
                        answerable!(),
                        ")"
                    ),
                    params![
                        correlation_id.to_string(),
                        wait.session.to_string(),
                        child.id.to_string()
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            let Some(question) = question else {
                return Ok(false);
            };
            // A parent may ask just after redirecting. Consuming both
            // together moves the assignment boundary past the question.
            // The acknowledged report must come after both events.
            question.max(boundary)
        }
    };
    // A worktree move advances the revision without sending a notice.
    // Only the system sends terminal notices, once per assignment. Even
    // for a child created before assignment events (zero), every redirect
    // since system notices were introduced advances this boundary.
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail m
             JOIN mailbox_cursors b ON b.session_id = m.recipient
             JOIN agent_mail a ON a.id = m.id
         WHERE m.sender = ?1 AND m.recipient = ?2 AND m.sequence <= b.read
           AND json_extract(a.record, '$.origin') = 'system'
           AND json_extract(a.record, '$.event.kind') = ?3
           AND a.first_event > ?4)",
        params![child.id.to_string(), wait.session.to_string(), event, after,],
        |row| row.get(0),
    )?)
}

/// Retire the registration in the transaction that records a full response.
/// Staging mail or interrupting the request does not acknowledge the report.
pub(crate) fn retire_read_wait(
    c: &Connection,
    id: SessionId,
    lease: Option<RunLease>,
) -> Result<()> {
    if let Some(wait) = last_registration(c, id)?
        && !wait.retired
        && (child_report_read(c, &wait)? || (lease == Some(wait.lease) && timeout_read(c, &wait)?))
    {
        retire(c, id)?;
    }
    Ok(())
}

/// Retire the session's answer wait once it has read the answer that
/// resolves it. The consuming transaction calls this, so a run that reads the
/// answer before it ends is not woken again for it with nothing new to read.
pub(in crate::agents) fn retire_read_answer(c: &Connection, id: SessionId) -> Result<()> {
    if let Some(wait) = last_registration(c, id)?
        && !wait.retired
        && answer_read(c, id, &wait.condition)?
    {
        retire(c, id)?;
    }
    Ok(())
}

/// Whether `condition` is an answer wait whose answer `id` has consumed.
fn answer_read(c: &Connection, id: SessionId, condition: &AgentWait) -> Result<bool> {
    let AgentWait::Answer { correlation_id, .. } = condition else {
        return Ok(false);
    };
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail m
             JOIN mailbox_cursors b ON b.session_id = m.recipient
         WHERE m.reply_to = ?1 AND m.recipient = ?2 AND m.sequence <= b.consumed
           AND json_extract(m.record, '$.mail.kind') = 'answer')",
        params![correlation_id.to_string(), id.to_string()],
        |row| row.get(0),
    )?)
}

/// A scheduled turn can read several pages of quiet system notices
/// before reaching its own prompt. It does not own the earlier wait.
pub(crate) fn timer_during_wait(c: &Connection, id: SessionId, run: RunId) -> Result<bool> {
    if schema::version(c)? < schema::TIMER_SCHEMA_VERSION {
        return Ok(false);
    }
    Ok(last_registration(c, id)?.is_some_and(|wait| {
        !wait.retired
            && wait.lease.run_id != run
            && matches!(wait.condition, AgentWait::Timer { .. })
    }) && recorded_turn(c, run)?.is_some_and(|turn| timer_trigger(&turn.trigger)))
}

/// A fresh input, a stop or a change in ownership supersedes the one-shot
/// reminder. Keep the registration for invocation recovery.
pub(crate) fn retire_timer(c: &Connection, id: SessionId) -> Result<()> {
    if schema::version(c)? >= schema::TIMER_SCHEMA_VERSION {
        c.execute(
            "UPDATE agent_waits SET retired = 1
             WHERE session_id = ?1 AND retired = 0 AND json_extract(wait, '$.kind') = 'timer'",
            [id.to_string()],
        )?;
    }
    Ok(())
}

pub(super) fn retire(c: &Connection, id: SessionId) -> Result<()> {
    c.execute(
        "UPDATE agent_waits SET retired = 1 WHERE session_id = ?1",
        [id.to_string()],
    )?;
    Ok(())
}

fn last_registration(c: &Connection, id: SessionId) -> Result<Option<StoredWait>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let record = c
        .query_row(
            "SELECT run_id, epoch, invocation_id, dependency_id, wait, goal_id, retired, timeout_at
         FROM agent_waits WHERE session_id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    read_u64(row, 1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, bool>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                ))
            },
        )
        .optional()?;
    record
        .map(
            |(run_id, epoch, tool_id, session_id, record, goal, retired, timeout_at)| {
                check_record(&record)?;
                Ok(StoredWait {
                    session: id,
                    timeout_at: timeout_at.map(|at| at.max(0) as u64),
                    lease: RunLease {
                        run_id: parse_run_id(&run_id)?,
                        epoch,
                    },
                    invocation: tool_id
                        .parse()
                        .map_err(|_| StoreError::Corrupt("invalid wait invocation ID".into()))?,
                    dependency: session_id
                        .parse()
                        .map_err(|_| StoreError::Corrupt("invalid wait dependency ID".into()))?,
                    condition: serde_json::from_str(&record)?,
                    goal: goal
                        .map(|id| {
                            id.parse()
                                .map_err(|_| StoreError::Corrupt("invalid wait goal ID".into()))
                        })
                        .transpose()?,
                    retired,
                })
            },
        )
        .transpose()
}

/// Whether `session`'s wait on `condition` would resolve at once, as
/// registering it does without inserting a row. A condition that names no
/// valid dependency is not resolved; registering it is refused.
pub(in crate::agents) fn already_resolved(
    c: &Connection,
    session: SessionId,
    condition: &AgentWait,
) -> Result<bool> {
    let dependency = match *condition {
        AgentWait::Timer { .. } => return Ok(false),
        AgentWait::Child { agent_id, .. } => match find_agent(c, agent_id)? {
            Some(agent) if agent.parent_id == session => agent.id,
            _ => return Ok(false),
        },
        AgentWait::Answer { correlation_id, .. } => match typed_question(c, correlation_id) {
            Ok(question) if question.from == session => question.to,
            Ok(_) | Err(StoreError::NotFound { .. }) => return Ok(false),
            Err(error) => return Err(error),
        },
    };
    resolved_on(c, dependency, condition)
}

/// Timer deadlines are cleared by the scheduler. Delegation waits end
/// when their dependency settles or a timeout notice is committed.
pub(super) fn resolved(c: &Connection, wait: &StoredWait) -> Result<bool> {
    if matches!(wait.condition, AgentWait::Timer { .. }) {
        return Ok(wait.timeout_at.is_none());
    }
    Ok(resolved_on(c, wait.dependency, &wait.condition)? || timed_out(c, wait)?)
}

fn timeout_key(wait: &StoredWait) -> String {
    format!("timeout:{}", wait.invocation)
}

fn timed_out(c: &Connection, wait: &StoredWait) -> Result<bool> {
    Ok(timeout_notice(c, wait)?.is_some())
}

fn timeout_read(c: &Connection, wait: &StoredWait) -> Result<bool> {
    let Some(sequence) = timeout_notice(c, wait)? else {
        return Ok(false);
    };
    Ok(sequence <= mailbox(c, wait.session)?.read)
}

fn timeout_notice(c: &Connection, wait: &StoredWait) -> Result<Option<MailSequence>> {
    if wait.timeout_at.is_none() || matches!(wait.condition, AgentWait::Timer { .. }) {
        return Ok(None);
    }
    let notice = notices::derived_id(wait.session, wait.session, &timeout_key(wait));
    Ok(c.query_row(
        "SELECT sequence FROM mail WHERE id = ?1",
        [notice.to_string()],
        |row| read_u64(row, 0),
    )
    .optional()?)
}

/// Publish the reminder only when the work turn claims the timer. A
/// message or pause that wins the race cannot leave a stale wake in mail.
pub(super) fn timer_notice(
    c: &Connection,
    limits: &MailLimits,
    wait: &StoredWait,
    seconds: u32,
    now: TimestampMs,
) -> Result<Option<MailId>> {
    let units = if seconds == 1 { "second" } else { "seconds" };
    // The timer has already started a work turn. The notice is input
    // to that turn, never a second reason to wake a stopped chat.
    notices::send_quiet_notice(
        c,
        limits,
        DEFAULT_PENDING_MAIL,
        (wait.session, wait.session),
        MailEvent::WaitTimedOut {
            wait: wait.condition,
        },
        &timeout_key(wait),
        format!(
            "Your timer finished after {seconds} {units}. Timer id={}. Continue the task.",
            wait.invocation
        ),
        now,
    )
}

/// Mark timers due and notify waiters of delegation timeouts. Returns
/// when the next live wait times out.
pub(in crate::agents) fn time_out_waits(
    c: &Connection,
    limits: &MailLimits,
    now: TimestampMs,
) -> Result<Option<TimestampMs>> {
    let sessions: Vec<String> = c
        .prepare(
            "SELECT session_id FROM agent_waits
             WHERE retired = 0 AND timeout_at IS NOT NULL ORDER BY session_id",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut next: Option<TimestampMs> = None;
    for session in sessions {
        let session: SessionId = session
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid wait session ID".into()))?;
        let Some(wait) = stored(c, session)? else {
            continue;
        };
        let Some(at) = wait.timeout_at else {
            continue;
        };
        if resolved(c, &wait)? {
            continue;
        }
        if at > now {
            next = Some(next.map_or(at, |next| next.min(at)));
            continue;
        }
        let seconds = match wait.condition.timeout_seconds().unwrap_or_default() {
            1 => "1 second".to_owned(),
            seconds => format!("{seconds} seconds"),
        };
        let name = session_label(c, wait.dependency)?;
        let text = match wait.condition {
            AgentWait::Timer { .. } => {
                c.execute(
                    "UPDATE agent_waits SET timeout_at = NULL WHERE session_id = ?1",
                    [session.to_string()],
                )?;
                continue;
            }
            AgentWait::Child { .. } => format!(
                "Your wait for {name} timed out after {seconds}; it has not finished. Wait again with agent_wait, or carry on without it."
            ),
            AgentWait::Answer { correlation_id, .. } => format!(
                "Your wait for the answer to question {} from {name} timed out after {seconds}. You no longer wait for it: carry on without it, and you can end your turn and report before it comes. The question stays open, and an answer still reaches you as mail. To wait again, call agent_wait.",
                short_id(correlation_id)
            ),
        };
        notices::send_notice(
            c,
            limits,
            DEFAULT_PENDING_MAIL,
            (session, session),
            MailEvent::WaitTimedOut {
                wait: wait.condition,
            },
            &timeout_key(&wait),
            text,
            now,
        )?;
    }
    Ok(next)
}

/// Whether the live wait of `mail`'s recipient is resolved once `mail` is
/// accepted: it is the answer the wait names, or the wait already resolved.
/// Either way the recipient's next claim starts a turn for the wait.
pub(in crate::agents) fn resolved_by(c: &Connection, mail: &AgentMail) -> Result<bool> {
    let Some(wait) = stored(c, mail.to)? else {
        return Ok(false);
    };
    if matches!(wait.condition, AgentWait::Timer { .. }) {
        // A real message supersedes the timer, including at the deadline.
        return Ok(false);
    }
    if let AgentWait::Answer { correlation_id, .. } = wait.condition
        && mail.kind == MailKind::Answer
        && mail.reply_to == Some(correlation_id)
    {
        return Ok(true);
    }
    resolved(c, &wait)
}

fn resolved_on(c: &Connection, dependency: SessionId, condition: &AgentWait) -> Result<bool> {
    match *condition {
        AgentWait::Timer { .. } => Ok(false),
        AgentWait::Child { .. } => {
            Ok(find_agent(c, dependency)?.is_some_and(|agent| agent.state.is_terminal()))
        }
        // Never leave an old registration waiting for a question that
        // cannot wake the finished assignment. Use the same predicate as
        // reminders and implicit waits, including on a journal from before
        // explicit follow-ups.
        AgentWait::Answer { correlation_id, .. } => Ok(c.query_row(
            concat!(
                "SELECT NOT EXISTS(SELECT 1 FROM mail q JOIN agent_mail qa ON qa.id=q.id
                 WHERE q.id=?1 AND ",
                answerable!(),
                " AND ",
                unanswered!(),
                ")"
            ),
            [correlation_id.to_string()],
            |row| row.get(0),
        )?),
    }
}

/// The first unread message that wakes the session, and its ID. See
/// `wakes!`.
pub(super) fn wake_mail(
    c: &Connection,
    limits: &MailLimits,
    id: SessionId,
) -> Result<Option<(MailSequence, MailId)>> {
    c.query_row(
        WAKE_MAIL,
        params![id.to_string(), limits.chatter_limit],
        |row| Ok((read_u64(row, 0)?, row.get::<_, String>(1)?)),
    )
    .optional()?
    .map(|(sequence, mail)| {
        Ok((
            sequence,
            mail.parse()
                .map_err(|_| StoreError::Corrupt("invalid mail ID".into()))?,
        ))
    })
    .transpose()
}

/// The first message an answer run answers, and its ID: unread waking mail,
/// or waking mail a turn staged and stopped before its model replied. See
/// `answer_wanted!`.
pub(super) fn answer_mail(
    c: &Connection,
    limits: &MailLimits,
    id: SessionId,
) -> Result<Option<(MailSequence, MailId)>> {
    c.query_row(
        ANSWER_MAIL,
        params![id.to_string(), limits.chatter_limit],
        |row| Ok((read_u64(row, 0)?, row.get::<_, String>(1)?)),
    )
    .optional()?
    .map(|(sequence, mail)| {
        Ok((
            sequence,
            mail.parse()
                .map_err(|_| StoreError::Corrupt("invalid mail ID".into()))?,
        ))
    })
    .transpose()
}

/// The first mail that starts a one-turn answer run. Mail from outside Quip
/// never does: such a run could not reply to it through the service that
/// delivered it, so it waits for a full turn (see `answers::external_hold`).
pub(super) const ANSWER_MAIL: &str = concat!(
    "SELECT m.sequence, m.id FROM mail m JOIN mailbox_cursors b ON b.session_id = m.recipient
        JOIN agent_mail a ON a.id = m.id
     WHERE m.recipient = ?1
       AND coalesce(json_extract(a.record, '$.origin'), '') != 'external' AND ",
    answer_wanted!(),
    " AND ",
    wakes!("?2"),
    " ORDER BY m.sequence LIMIT 1"
);

pub(super) const WAKE_MAIL: &str = concat!(
    "SELECT m.sequence, m.id FROM mail m JOIN mailbox_cursors b ON b.session_id = m.recipient
        JOIN agent_mail a ON a.id = m.id
     WHERE m.recipient = ?1 AND m.sequence > b.consumed AND ",
    wakes!("?2"),
    " ORDER BY m.sequence LIMIT 1"
);
