//! Delegation waits with exact run authority and durable wake decisions.

use super::*;
use std::collections::HashSet;

pub(super) struct StoredWait {
    lease: RunLease,
    invocation: ToolInvocationId,
    pub(super) dependency: SessionId,
    pub(super) condition: AgentWait,
    goal: Option<GoalId>,
    retired: bool,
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
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let waiting = register(&tx, lease, invocation, wait)?;
        tx.commit()?;
        Ok(waiting)
    }

    /// Whether this `agent_wait` call committed a registration and, if so,
    /// whether it still holds the turn. `None` means the call changed nothing.
    pub fn registered_agent_wait(
        &self,
        lease: RunLease,
        invocation: ToolInvocationId,
    ) -> Result<Option<bool>> {
        let session_id = run(&self.connection, lease.run_id)?.session_id;
        let Some(wait) = last_registration(&self.connection, session_id)? else {
            return Ok(None);
        };
        if wait.lease != lease || wait.invocation != invocation {
            return Ok(None);
        }
        Ok(Some(!wait.retired && !resolved(&self.connection, &wait)?))
    }

    pub fn agent_wait(&self, session_id: SessionId) -> Result<Option<AgentWait>> {
        condition(&self.connection, session_id)
    }

    pub fn agent_wait_is_ready(&self, session_id: SessionId) -> Result<bool> {
        let Some(wait) = stored(&self.connection, session_id)? else {
            return Ok(false);
        };
        Ok(
            resolved(&self.connection, &wait)?
                || wake_mail(&self.connection, session_id)?.is_some(),
        )
    }
}

fn register(
    c: &Connection,
    lease: RunLease,
    invocation: ToolInvocationId,
    condition: &AgentWait,
) -> Result<bool> {
    let run = commands::executing_run(c, lease, false)?;
    require_admission(c, run.session_id)?;
    let tool = tool(c, invocation)?;
    if tool.run_id != run.id || tool.state != ToolState::Started || tool.name != "agent_wait" {
        return Err(StoreError::Conflict(
            "wait needs a started agent_wait invocation from its executor".into(),
        ));
    }
    if tool.arguments != serde_json::to_value(condition)? {
        return Err(StoreError::Invalid(
            "wait differs from the journaled invocation arguments".into(),
        ));
    }
    if !schema_available(c)? {
        return Err(StoreError::Invalid(
            "no coordinated agents are registered".into(),
        ));
    }
    if let Some(previous) = last_registration(c, run.session_id)?
        && previous.lease == lease
    {
        if previous.invocation == invocation && &previous.condition == condition {
            return Ok(!previous.retired && !resolved(c, &previous)?);
        }
        return Err(StoreError::Conflict(
            "executor already registered a different wait".into(),
        ));
    }
    let dependency = match condition {
        AgentWait::Child { agent_id } => {
            let agent = find_agent(c, *agent_id)?.ok_or_else(|| missing_agent(*agent_id))?;
            if agent.parent_id != run.session_id {
                return Err(StoreError::Invalid(
                    "a child wait requires a direct child".into(),
                ));
            }
            agent.id
        }
        AgentWait::Answer { correlation_id } => {
            let question = typed_question(c, *correlation_id)?;
            if question.from != run.session_id {
                return Err(StoreError::Invalid(
                    "an answer wait requires the executor's own question".into(),
                ));
            }
            question.to
        }
    };
    let next = StoredWait {
        lease,
        invocation,
        dependency,
        condition: *condition,
        goal: goals::goal_for_executor(c, run.session_id, lease)?,
        retired: false,
    };
    if resolved(c, &next)? {
        retire(c, run.session_id)?;
        return Ok(false);
    }
    admit_wait(c, run.session_id, dependency)?;
    c.execute(
        "INSERT INTO agent_waits(session_id, run_id, epoch, invocation_id, dependency_id, wait, goal_id, retired)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)
         ON CONFLICT(session_id) DO UPDATE SET run_id = excluded.run_id, epoch = excluded.epoch,
             invocation_id = excluded.invocation_id, dependency_id = excluded.dependency_id,
             wait = excluded.wait, goal_id = excluded.goal_id, retired = 0",
        params![
            run.session_id.to_string(),
            lease.run_id.to_string(),
            sql_integer(lease.epoch)?,
            invocation.to_string(),
            dependency.to_string(),
            json(condition)?,
            next.goal.map(|goal| goal.to_string()),
        ],
    )?;
    Ok(true)
}

fn typed_question(c: &Connection, id: MailId) -> Result<AgentMail> {
    let record = c
        .query_row(
            "SELECT m.record FROM mail m JOIN agent_mail a ON a.id = m.id
         WHERE m.id = ?1 AND a.correlation_id = m.id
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

fn admit_wait(c: &Connection, owner: SessionId, target: SessionId) -> Result<()> {
    let mut visited = HashSet::new();
    let mut current = target;
    let mut woken_peer = None;
    loop {
        if current == owner {
            // A queued question can let the parent run and answer while the
            // child waits. Retire that parent's old wait in this transaction
            // so the durable graph never contains a cycle.
            if let Some(peer) = woken_peer {
                retire(c, peer)?;
                return Ok(());
            }
            return Err(StoreError::Conflict(format!(
                "agent wait from {owner} to {target} would create a dependency cycle"
            )));
        }
        if !visited.insert(current) {
            return Err(StoreError::Corrupt(
                "persisted agent waits contain a dependency cycle".into(),
            ));
        }
        let Some(wait) = stored(c, current)? else {
            return Ok(());
        };
        if resolved(c, &wait)? {
            return Ok(());
        }
        if woken_peer.is_none() && wake_mail(c, current)?.is_some() {
            woken_peer = Some(current);
        }
        current = wait.dependency;
    }
}

pub(crate) fn condition(c: &Connection, id: SessionId) -> Result<Option<AgentWait>> {
    Ok(stored(c, id)?.map(|wait| wait.condition))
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
        && serde_json::to_value(wait.condition)? == tool.arguments)
        .then_some(wait.condition))
}

pub(super) fn stored(c: &Connection, id: SessionId) -> Result<Option<StoredWait>> {
    let Some(wait) = last_registration(c, id)? else {
        return Ok(None);
    };
    if wait.retired
        || wait.goal != goals::active_id(c, id)?
        || session(c, id)?.active_branch != run(c, wait.lease.run_id)?.branch_id
    {
        return Ok(None);
    }
    Ok(Some(wait))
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
    let record = c.query_row(
        "SELECT run_id, epoch, invocation_id, dependency_id, wait, goal_id, retired FROM agent_waits WHERE session_id = ?1",
        [id.to_string()],
        |row| Ok((row.get::<_, String>(0)?, read_u64(row, 1)?, row.get::<_, String>(2)?,
            row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, Option<String>>(5)?,
            row.get::<_, bool>(6)?)),
    ).optional()?;
    record
        .map(
            |(run_id, epoch, tool_id, session_id, record, goal, retired)| {
                check_record(&record)?;
                Ok(StoredWait {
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

pub(super) fn resolved(c: &Connection, wait: &StoredWait) -> Result<bool> {
    // The answer's authenticated correlation and participants were checked when
    // accepting it. A terminated recipient can no longer answer the question.
    if find_agent(c, wait.dependency)?.is_some_and(|agent| agent.state.is_terminal()) {
        return Ok(true);
    }
    match wait.condition {
        AgentWait::Child { .. } => Ok(false),
        AgentWait::Answer { correlation_id } => Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_mail a JOIN mail m ON m.id = a.id
             WHERE a.correlation_id = ?1 AND m.reply_to = ?1
               AND json_extract(m.record, '$.mail.kind') = 'answer')",
            [correlation_id.to_string()],
            |row| row.get(0),
        )?),
    }
}

pub(super) fn wake_mail(c: &Connection, id: SessionId) -> Result<Option<MailSequence>> {
    Ok(c.query_row(
        "SELECT m.sequence FROM mail m JOIN mailbox_cursors b ON b.session_id = m.recipient
            JOIN agent_mail a ON a.id = m.id
         WHERE m.recipient = ?1 AND m.sequence > b.consumed
           AND json_extract(m.record, '$.mail.kind') IN ('question','redirect','result')
         ORDER BY m.sequence LIMIT 1",
        [id.to_string()],
        |row| read_u64(row, 0),
    )
    .optional()?)
}
