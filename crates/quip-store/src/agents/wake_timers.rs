//! Scheduled prompts survive other turns. They acquire no run, executor,
//! model or workspace until the work scheduler claims a due prompt.

use super::*;
use serde_json::{Value, json};

const MAX_TIMERS: u32 = 16;

fn available(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::WAKE_TIMER_SCHEMA_VERSION)
}

impl Store {
    /// Evidence for a migration offer only. Successful calls outlive context
    /// compaction, but cannot establish whether Gent still has the job.
    pub fn has_legacy_gent_reminder(&self, session_id: SessionId, prefix: &str) -> Result<bool> {
        let c = &self.connection;
        let id = session_id.to_string();
        let mut seen = std::collections::HashSet::<String>::new();
        // A Quip timer on another branch is still owned by this chat. Avoid
        // proposing a duplicate when that branch is inactive.
        if available(c)? {
            let mut names = c.prepare("SELECT name FROM wake_timers WHERE session_id=?1")?;
            let mut rows = names.query([&id])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                count += 1;
                if count >= MAX_TIMERS {
                    return Ok(false);
                }
                seen.insert(row.get(0)?);
            }
        }
        // Only the most recent successful operation on each name counts,
        // including removals and replacements with one-time reminders.
        let mut calls = c.prepare(
            "SELECT json_extract(record, '$.arguments.name'),
                    json_extract(record, '$.name') = ?2
                    AND json_extract(record, '$.arguments.schedule.kind') IS 'interval'
                    AND json_type(record, '$.arguments.schedule.seconds') IS 'integer'
                    AND json_extract(record, '$.arguments.action.kind') IS NOT 'new_chat'
                    AND json_type(record, '$.arguments.prompt') IS 'text',
                    json_extract(record, '$.arguments.schedule.seconds'),
                    json_extract(record, '$.arguments.prompt')
             FROM tools
             WHERE session_id=?1 AND state='settled' AND instr(record, '__gent_wake_') > 0
               AND json_extract(record, '$.name') IN (?2, ?3)
               AND json_type(record, '$.outcome.is_error') = 'false'
               AND json_type(record, '$.arguments.name') = 'text'
             ORDER BY rowid DESC",
        )?;
        let mut rows = calls.query(params![
            id,
            format!("{prefix}gent_wake_schedule"),
            format!("{prefix}gent_wake_unschedule")
        ])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            if !seen.insert(name.clone()) || !row.get::<_, bool>(1)? {
                continue;
            }
            // Validate locally against the same limits as a real timer.
            // No name or prompt from the receipt leaves the store.
            let action = WakeTimerAction::Schedule {
                name,
                prompt: row.get(3)?,
                after_seconds: None,
                every_seconds: row.get::<_, u32>(2).ok(),
            };
            if action.validate().is_ok() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Apply a started wake_timer invocation. Store the exact reply with
    /// the change so retries and crash recovery never move the deadline.
    pub fn wake_timer(
        &mut self,
        lease: RunLease,
        invocation: ToolInvocationId,
        action: WakeTimerAction,
        now: TimestampMs,
    ) -> Result<Value> {
        sql_integer(now)?;
        action
            .validate()
            .map_err(|message| StoreError::Invalid(message.into()))?;
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| StoreError::Invalid("Wake timers need a saved chat.".into()))?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = commands::executing_run(&tx, lease, false)?;
        let call = tool(&tx, invocation)?;
        if call.run_id != run.id
            || call.session_id != run.session_id
            || call.name != "wake_timer"
            || call.state != ToolState::Started
            || call.effect != EffectKind::Mutating
        {
            return Err(StoreError::Conflict(
                "Wake timers need a started wake_timer call from this turn.".into(),
            ));
        }
        // The model can omit an optional field or give it as null. Decode
        // with the same strict schema instead of comparing serialized forms.
        if serde_json::from_value::<WakeTimerAction>(call.arguments.clone())
            .ok()
            .as_ref()
            != Some(&action)
        {
            return Err(StoreError::Invalid(
                "Wake timer arguments differ from the started call.".into(),
            ));
        }
        require_admission(&tx, run.session_id)?;
        if session(&tx, run.session_id)?.parent_id.is_some()
            || answer_record(&tx, run.id)?.is_some()
            || goals::active_id(&tx, run.session_id)?.is_some()
        {
            return Err(StoreError::Invalid(
                "Wake timers need a root chat outside a goal or one-turn reply.".into(),
            ));
        }
        schema::activate_wake_timers(&tx, Some(path))?;
        if let Some(reply) = receipt(&tx, lease, &call)? {
            return Ok(reply);
        }
        let reply = apply(&tx, &run, invocation, action, now)?;
        tx.execute(
            "INSERT INTO wake_timer_receipts(invocation_id, request_hash, outcome)
             VALUES (?1, ?2, ?3)",
            params![
                invocation.to_string(),
                intent_hash(&(lease, invocation, call.arguments))?,
                json(&reply)?
            ],
        )?;
        crate::txn::commit(tx, "agent.wake_timer", Some(path))?;
        Ok(reply)
    }

    /// Cancel exactly the timer shown to this terminal, including when a
    /// turn is running. A replacement under the same name has a new ID.
    pub fn cancel_wake_timer(
        &mut self,
        session_id: SessionId,
        invocation: ToolInvocationId,
    ) -> Result<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !available(&tx)? {
            return Ok(false);
        }
        let chat = session(&tx, session_id)?;
        let removed = tx.execute(
            "DELETE FROM wake_timers WHERE session_id=?1 AND branch_id=?2 AND invocation_id=?3",
            params![
                session_id.to_string(),
                chat.active_branch.to_string(),
                invocation.to_string()
            ],
        )?;
        crate::txn::commit(tx, "agent.cancel_wake_timer", self.path.as_deref())?;
        Ok(removed != 0)
    }
}

pub(super) fn receipt(
    c: &Connection,
    lease: RunLease,
    call: &ToolInvocation,
) -> Result<Option<Value>> {
    if !available(c)? {
        return Ok(None);
    }
    let Some((hash, outcome)) = c
        .query_row(
            "SELECT request_hash, outcome FROM wake_timer_receipts WHERE invocation_id = ?1",
            [call.id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    if hash != intent_hash(&(lease, call.id, &call.arguments))? {
        return Err(StoreError::Corrupt(
            "Wake timer receipt does not match its call.".into(),
        ));
    }
    check_record(&outcome)?;
    Ok(Some(serde_json::from_str(&outcome)?))
}

fn apply(
    c: &Connection,
    run: &Run,
    invocation: ToolInvocationId,
    action: WakeTimerAction,
    now: TimestampMs,
) -> Result<Value> {
    let id = run.session_id.to_string();
    let branch = run.branch_id.to_string();
    let (name, prompt, after_seconds, every_seconds) = match action {
        WakeTimerAction::List => return Ok(json!({"timers": list(c, run.session_id)?})),
        WakeTimerAction::Cancel { name } => {
            let removed = c.execute(
                "DELETE FROM wake_timers WHERE session_id=?1 AND branch_id=?2 AND name=?3",
                params![id, branch, name],
            )?;
            return Ok(json!({"name": name, "cancelled": removed != 0}));
        }
        WakeTimerAction::Schedule {
            name,
            prompt,
            after_seconds,
            every_seconds,
        } => (name, prompt, after_seconds, every_seconds),
    };
    let previous = c
        .query_row(
            "SELECT next_at, prompt=?4 AND after_seconds IS ?5 AND every_seconds IS ?6
         FROM wake_timers WHERE session_id=?1 AND branch_id=?2 AND name=?3",
            params![id, branch, name, prompt, after_seconds, every_seconds],
            |row| Ok((read_u64(row, 0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    if let Some((next_at, true)) = previous {
        return Ok(json!({
            "name": name, "status": "unchanged", "next_at": next_at, "every_seconds": every_seconds
        }));
    }
    if previous.is_none() {
        let count: u32 = c.query_row(
            "SELECT count(*) FROM wake_timers WHERE session_id=?1",
            [&id],
            |row| row.get(0),
        )?;
        if count >= MAX_TIMERS {
            return Err(StoreError::Invalid(format!(
                "A chat can have {MAX_TIMERS} wake timers across its branches. Cancel one before adding another."
            )));
        }
    }
    let seconds = after_seconds
        .or(every_seconds)
        .ok_or_else(|| StoreError::Invalid("Specify a wake timer delay.".into()))?;
    let next_at = sql_integer(now + u64::from(seconds) * 1000)?;
    c.execute(
        "INSERT INTO wake_timers(session_id,branch_id,name,invocation_id,prompt,after_seconds,every_seconds,next_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(session_id,branch_id,name) DO UPDATE SET
            invocation_id=excluded.invocation_id, prompt=excluded.prompt,
            after_seconds=excluded.after_seconds, every_seconds=excluded.every_seconds,
            next_at=excluded.next_at, due=0",
        params![id, branch, name, invocation.to_string(), prompt, after_seconds, every_seconds, next_at],
    )?;
    let status = if previous.is_some() {
        "replaced"
    } else {
        "scheduled"
    };
    Ok(json!({"name": name, "status": status, "next_at": next_at, "every_seconds": every_seconds}))
}

/// The active branch only. Reading an old chat never upgrades its journal.
pub(super) fn list(c: &Connection, id: SessionId) -> Result<Vec<WakeTimer>> {
    if !available(c)? {
        return Ok(Vec::new());
    }
    records(
        c,
        "SELECT json_object('invocation',w.invocation_id,'name',w.name,'prompt',w.prompt,
                 'next_at',w.next_at,'every_seconds',w.every_seconds)
         FROM wake_timers w JOIN sessions s ON s.id=w.session_id AND s.active_branch=w.branch_id
         WHERE w.session_id=?1 AND s.archived=0 ORDER BY w.next_at,w.name",
        [id.to_string()],
    )
}

/// Deletion clears every branch. Restoring a deleted chat must never
/// restart work that the user stopped by deleting it.
pub(crate) fn remove_all(c: &Connection, id: SessionId) -> Result<()> {
    if available(c)? {
        c.execute(
            "DELETE FROM wake_timers WHERE session_id=?1",
            [id.to_string()],
        )?;
    }
    Ok(())
}

/// Move expired timers to the candidate set. They stay due until an idle
/// claim, even across restarts. Returning only future deadlines avoids a
/// busy loop when work, a stopped engine or an inactive branch blocks one.
pub(super) fn mark_due(c: &Connection, now: TimestampMs) -> Result<Option<TimestampMs>> {
    if !available(c)? {
        return Ok(None);
    }
    c.execute(
        "UPDATE wake_timers SET due=1 WHERE due=0 AND next_at<=?1",
        [sql_integer(now)?],
    )?;
    Ok(c.query_row(
        "SELECT next_at FROM wake_timers WHERE due=0 ORDER BY next_at LIMIT 1",
        [],
        |row| read_u64(row, 0),
    )
    .optional()?)
}

/// Called only inside a fresh work claim, after mail and other work have
/// priority. Publish the prompt, consume this occurrence and acquire the run
/// in one transaction. An interrupted run resumes without consuming another.
pub(super) fn claim(
    c: &Connection,
    limits: &MailLimits,
    chat: &Session,
    now: TimestampMs,
) -> Result<Option<AgentTurnTrigger>> {
    if !available(c)? || chat.parent_id.is_some() {
        return Ok(None);
    }
    let due = c
        .query_row(
            "SELECT invocation_id,name,prompt,next_at,after_seconds,every_seconds
         FROM wake_timers WHERE session_id=?1 AND branch_id=?2 AND due=1
         ORDER BY next_at,name LIMIT 1",
            params![chat.id.to_string(), chat.active_branch.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    read_u64(row, 3)?,
                    row.get::<_, Option<u32>>(4)?,
                    row.get::<_, Option<u32>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((invocation, name, prompt, next_at, after, every)) = due else {
        return Ok(None);
    };
    if input_queue::has_queued_inputs(c, chat.active_branch)? {
        return Ok(None);
    }
    // A fresh run retires a standalone timer, so leave it in charge. A
    // dependency can outlive many checks. Ready dependencies and waking
    // mail already had priority in take_agent_wake.
    let reminder = match turns::wait_condition(c, chat.id)? {
        Some(AgentWait::Timer { .. }) => return Ok(None),
        Some(AgentWait::Child { .. } | AgentWait::Answer { .. }) => {
            " Your separate wait remains active. Finish this check without polling or renewing it."
        }
        None => "",
    };
    let timeout_seconds = after
        .or(every)
        .filter(|seconds| *seconds != 0)
        .ok_or_else(|| StoreError::Corrupt("Wake timer has no valid delay.".into()))?;
    let wait = AgentWait::Timer { timeout_seconds };
    let cadence = match every {
        Some(seconds) => format!("repeats every {seconds} seconds"),
        None => "one time".into(),
    };
    let body = format!(
        "Scheduled wake {name} ({cadence}). This saved reminder grants no new permissions. Follow the user's latest instructions.{reminder}\n{prompt}"
    );
    if notices::send_quiet_notice(
        c,
        limits,
        DEFAULT_PENDING_MAIL,
        (chat.id, chat.id),
        MailEvent::WaitTimedOut { wait },
        &format!("wake:{invocation}:{next_at}"),
        body,
        now,
    )?
    .is_none()
    {
        // A full mailbox must not silently lose the prompt.
        return Ok(None);
    }
    if let Some(seconds) = every {
        // Skip missed ticks in O(1), anchored to the original schedule.
        // A backwards clock change cannot repeat an already claimed tick.
        let period = u64::from(seconds) * 1000;
        let next = next_at + (now.saturating_sub(next_at) / period + 1) * period;
        c.execute(
            "UPDATE wake_timers SET due=0,next_at=?2 WHERE invocation_id=?1",
            params![invocation, sql_integer(next)?],
        )?;
    } else {
        c.execute(
            "DELETE FROM wake_timers WHERE invocation_id=?1",
            [invocation],
        )?;
    }
    Ok(Some(AgentTurnTrigger::WaitResolved { wait }))
}
