//! A parent blocked by a shared writer may be idle or answering mail.
//! In either case the message waits for a separate ordinary turn.
//! Taking the last such message withdraws permission to start it.

use super::*;

/// Store-only metadata on the existing queue row. The ordinary queue
/// reader, preview, edit and receipt formats stay unchanged.
pub(super) fn record(owner: SessionId, input: &QueuedInput) -> Result<String> {
    #[derive(Serialize)]
    struct Waiting<'a> {
        workspace_session: SessionId,
        #[serde(flatten)]
        input: &'a QueuedInput,
    }
    json(&Waiting {
        workspace_session: owner,
        input,
    })
}

// Start with the pending queue, never the entire chat directory. The
// session primary key and live-run and active-goal indexes cover the rest.
const CANDIDATES: &str = "
    SELECT DISTINCT json_quote(s.id)
    FROM queued_inputs q
    CROSS JOIN sessions s ON s.id = CASE WHEN json_valid(q.record)
        THEN json_extract(q.record, '$.workspace_session') END
    WHERE s.id > ?1 AND s.active_branch = q.branch_id
      AND s.parent_id IS NULL AND s.archived = 0
      AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.session_id = s.id
                     AND r.state NOT IN ('completed','cancelled'))
      AND NOT EXISTS(SELECT 1 FROM goal_heads g WHERE g.session_id = s.id AND g.slot = 'active')
    ORDER BY s.id LIMIT ?2";

impl Store {
    /// Check in the same journal job as admission. Only a plain launch
    /// may pick up a prompt sent under the saved chat settings.
    pub fn has_workspace_inputs(&self, branch: BranchId) -> Result<bool> {
        waiting(&self.connection, branch)
    }

    /// Return a page of possible starts. The runtime holds off while
    /// another writer owns the checkout. The claim checks the queue again.
    pub fn workspace_input_candidates(
        &self,
        after: Option<SessionId>,
        limit: u32,
    ) -> Result<Vec<SessionId>> {
        query_limit(limit)?;
        if !enabled(&self.connection)? {
            return Ok(Vec::new());
        }
        page_records(
            &self.connection,
            CANDIDATES,
            params![after.map(|id| id.to_string()).unwrap_or_default(), limit],
        )
    }

    /// After the supervisor admits a turn in this directory, start it
    /// with the first batch of waiting messages. A concurrent edit, turn or
    /// branch switch can invalidate the earlier candidate.
    pub fn claim_workspace_inputs(
        &mut self,
        session_id: SessionId,
        now: TimestampMs,
    ) -> Result<Option<Run>> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let chat = session(&tx, session_id)?;
        if !waiting(&tx, chat.active_branch)? || !eligible(&tx, &chat)? {
            return Ok(None);
        }
        let run = commands::begin_run(
            &tx,
            RunId::new(),
            session_id,
            chat.active_branch,
            now,
            commands::RunStart::UserMessage,
        )?;
        deliver(&tx, &run, None, self.queue_blobs.as_deref(), now)?;
        crate::txn::commit(tx, "input.workspace", self.path.as_deref())?;
        Ok(Some(run))
    }
}

pub(crate) fn enqueue(
    c: &Connection,
    steps: schema::Steps<'_>,
    (session_id, metadata_revision): (SessionId, Revision),
    branch_id: BranchId,
    expected_revision: Revision,
    input: &QueuedInput,
    now: TimestampMs,
) -> Result<CommandResult> {
    let chat = commands::writable_session(c, session_id)?;
    commands::revision(chat.metadata_revision, metadata_revision)?;
    let branch = commands::own_branch(c, session_id, branch_id)?;
    commands::revision(branch.context_revision, expected_revision)?;
    if chat.active_branch != branch_id || !eligible(c, &chat)? {
        return Err(StoreError::Conflict(
            "The chat changed before the message could be queued. Check the chat and send it again.".into(),
        ));
    }
    if input.kind != QueuedInputKind::Steering {
        return Err(StoreError::Invalid("Expected an idle chat prompt.".into()));
    }
    save(c, steps, &chat, &branch, input, now)
}

/// The caller checked the current lease, answer and input kind. Require
/// the same chat and queue conditions as an idle send. Dispatch still
/// requires no live run and a free directory, in either completion order.
pub(super) fn during_answer(
    c: &Connection,
    steps: schema::Steps<'_>,
    run: &Run,
    input: &QueuedInput,
    now: TimestampMs,
) -> Result<CommandResult> {
    let chat = commands::writable_session(c, run.session_id)?;
    if chat.active_branch != run.branch_id || !ordinary_chat(c, &chat)? {
        return Err(StoreError::Conflict(
            "The chat changed before the message could be queued. Check the chat and send it again.".into(),
        ));
    }
    let branch = commands::own_branch(c, run.session_id, run.branch_id)?;
    save(c, steps, &chat, &branch, input, now)
}

fn save(
    c: &Connection,
    steps: schema::Steps<'_>,
    chat: &Session,
    branch: &Branch,
    input: &QueuedInput,
    now: TimestampMs,
) -> Result<CommandResult> {
    let (session_id, branch_id) = (chat.id, branch.id);
    legacy_import::require_executable(c, chat, branch)?;
    require_own_queue(c, session_id, branch_id)?;
    insert(
        c,
        steps,
        session_id,
        branch_id,
        Recipient::Workspace,
        input,
        now,
    )
}

fn eligible(c: &Connection, chat: &Session) -> Result<bool> {
    Ok(ordinary_chat(c, chat)? && commands::live_run(c, chat.id)?.is_none())
}

fn ordinary_chat(c: &Connection, chat: &Session) -> Result<bool> {
    Ok(chat.parent_id.is_none()
        && !chat.archived
        && !goals::has_active_goal(c, chat.id)?
        && !commands::session_has_unknown(c, chat.id)?
        && !user_shell::running_in_session(c, chat.id)?)
}

/// Include inactive branches. Selecting one later must not silently
/// start its pending work in a different directory or environment.
pub(crate) fn require_settled(c: &Connection, session: SessionId) -> Result<()> {
    if enabled(c)? && c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM queued_inputs
         WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.workspace_session') END = ?1)",
    )?.query_row([session.to_string()], |row| row.get::<_, bool>(0))? {
        return Err(StoreError::Conflict(
            "Wait for queued messages or take them back before changing the chat's directory or environment.".into(),
        ));
    }
    Ok(())
}

/// Archival retains the editable text, but restoring an archived chat
/// must not start any of the former owner's pending work.
pub(crate) fn disarm(c: &Connection, session: SessionId) -> Result<()> {
    if enabled(c)? {
        c.execute(
            "UPDATE queued_inputs SET record = json_remove(record, '$.workspace_session')
             WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.workspace_session') END = ?1",
            [session.to_string()],
        )?;
    }
    Ok(())
}

/// Only the stopped answer's branch loses its automatic start. The
/// text, attachments and order stay available after reconnecting.
pub(crate) fn stop(c: &Connection, run: &Run, now: TimestampMs) -> Result<()> {
    if enabled(c)? && disarm_branch(c, run)? {
        changed(c, run.session_id, run.branch_id, now)?;
    }
    Ok(())
}

fn disarm_branch(c: &Connection, run: &Run) -> Result<bool> {
    Ok(c.execute(
        "UPDATE queued_inputs SET record = json_remove(record, '$.workspace_session')
         WHERE branch_id = ?1 AND json_extract(record, '$.workspace_session') = ?2",
        params![run.branch_id.to_string(), run.session_id.to_string()],
    )? > 0)
}

pub(crate) fn waiting(c: &Connection, branch: BranchId) -> Result<bool> {
    Ok(enabled(c)?
        && c.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE branch_id = ?1
         AND json_extract(record, '$.workspace_session') IS NOT NULL)",
        )?
        .query_row([branch.to_string()], |row| row.get(0))?)
}

fn require_own_queue(c: &Connection, session: SessionId, branch: BranchId) -> Result<()> {
    if enabled(c)?
        && c.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE branch_id = ?1
         AND (priority != 0 OR json_extract(record, '$.workspace_session') IS NOT ?2))",
        )?
        .query_row(params![branch.to_string(), session.to_string()], |row| {
            row.get::<_, bool>(0)
        })?
    {
        return Err(StoreError::Conflict(
            "Review the other queued messages before sending this one.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn deliver(
    c: &Connection,
    run: &Run,
    prompt: Option<&Message>,
    blobs: Option<&BlobStore>,
    now: TimestampMs,
) -> Result<()> {
    require_own_queue(c, run.session_id, run.branch_id)?;
    // Every row has the same priority. The standard reader therefore
    // preserves insertion order, including identical prompts with distinct IDs.
    let mut inputs = read(c, run.branch_id)?;
    let count = inputs.len();
    if let Some(message) = prompt {
        before_fresh_prompt(&mut inputs, message);
    } else {
        one_recipient(&mut inputs);
    }
    let pending = inputs.len() < count;
    append_inputs(c, run, inputs, blobs, now)?;
    if pending {
        // The remaining inputs now belong to this running turn. Do not
        // leave a second automatic launch armed if the user stops it.
        disarm_branch(c, run)?;
    }
    Ok(())
}
