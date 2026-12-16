//! Journaled shell commands entered directly in the chat editor.
use crate::*;
use std::collections::{HashMap, HashSet};

// A native shell can return 50 KiB of raw inline text. Leave room for its
// JSON escaping, diagnostics and the node/event envelopes at settlement.
const MAX_ENCODED_INTENT_BYTES: usize = MAX_RECORD_BYTES / 2;

impl Store {
    /// Only a newly committed intent authorizes the caller to release a shell.
    pub fn start_user_shell(
        &mut self,
        request: &UserShellRequest,
        now: TimestampMs,
    ) -> Result<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if available(&tx)?
            && let Some(stored) = lookup(&tx, request.id)?
        {
            same_request(&stored, request)?;
            return Ok(false);
        }
        insert(&tx, self.path.as_deref(), request, now)?;
        crate::txn::commit(tx, "user_shell.start", self.path.as_deref())?;
        Ok(true)
    }

    /// Match the original creation parameters as well as the command.
    /// The shell's own journal supplies its most recent status.
    pub fn replay_first_shell(
        &self,
        first: &FirstTurnRequest<UserShellRequest>,
    ) -> Result<Option<UserShellRecord>> {
        first_receipt(
            &self.connection,
            first,
            &intent_hash(&("first_shell_v1", first))?,
        )
    }

    /// Accept a shell intent and the draft it belongs to in one write.
    /// Only an applied, newly accepted intent can release the process gate.
    pub fn start_first_shell(
        &mut self,
        first: &FirstTurnRequest<UserShellRequest>,
        now: TimestampMs,
    ) -> Result<(UserShellRecord, CommandDisposition)> {
        let hash = intent_hash(&("first_shell_v1", first))?;
        let request = &first.turn;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(previous) = first_receipt(&tx, first, &hash)? {
            return Ok((previous, CommandDisposition::Replayed));
        }
        if available(&tx)? && lookup(&tx, request.id)?.is_some() {
            return Err(StoreError::Conflict(
                "shell command ID is already in use".into(),
            ));
        }
        let before = last_sequence(&tx)?;
        let path = self.path.as_deref();
        first_turn::create_root(
            &tx,
            path,
            first,
            now,
            request.session_id,
            Some(request.branch_id),
        )?
        .save(&tx, path, now)?;
        let record = insert(&tx, path, request, now)?;
        let result = CommandResult::Session(session(&tx, request.session_id)?);
        record_command_receipt(&tx, request.id, &hash, before, last_sequence(&tx)?, result)?;
        crate::txn::commit(tx, "first_shell", path)?;
        Ok((record, CommandDisposition::Applied))
    }

    pub fn inspect_user_shell(
        &self,
        scope: UserShellScope,
        id: CommandId,
    ) -> Result<Option<UserShellRecord>> {
        if !available(&self.connection)? {
            return Ok(None);
        }
        Ok(lookup(&self.connection, id)?.filter(|r| scoped(r, scope)))
    }

    /// Persist the unreaped helper's identity before it receives the command.
    pub fn bind_user_shell_process(
        &mut self,
        scope: UserShellScope,
        id: CommandId,
        process: ProcessIdentity,
    ) -> Result<()> {
        if process.pid == 0 || process.start_identity.is_empty() || process.boot_identity.is_empty()
        {
            return Err(StoreError::Invalid(
                "shell process requires a PID, boot identity and start identity".into(),
            ));
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !available(&tx)? {
            return Err(missing(id));
        }
        let row: Option<(String, Option<String>)> = tx.query_row(
            "SELECT state, process FROM user_shells WHERE id = ?1 AND session_id = ?2 AND branch_id = ?3",
            params![id.to_string(), scope.session_id.to_string(), scope.branch_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let (state, bound) = row.ok_or_else(|| missing(id))?;
        if state != "running" {
            return Err(StoreError::Conflict(
                "the shell command has already finished".into(),
            ));
        }
        let encoded = json(&process)?;
        if let Some(bound) = bound {
            if bound != encoded {
                return Err(StoreError::Conflict(
                    "the shell command already owns another process".into(),
                ));
            }
        } else {
            tx.execute(
                "UPDATE user_shells SET process = ?1 WHERE id = ?2",
                params![encoded, id.to_string()],
            )?;
        }
        crate::txn::commit(tx, "user_shell.bind", self.path.as_deref())?;
        Ok(())
    }

    /// Record the observed outcome even while a model turn owns the branch.
    pub fn finish_user_shell(&mut self, record: &UserShellRecord, now: TimestampMs) -> Result<()> {
        sql_integer(now)?;
        if record.status == UserShellStatus::Running {
            return Err(StoreError::Invalid(
                "expected a terminal shell outcome".into(),
            ));
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = record.request.id;
        if !available(&tx)? {
            return Err(missing(id));
        }
        let stored = lookup(&tx, id)?.ok_or_else(|| missing(id))?;
        same_request(&stored, &record.request)?;
        if stored.status != UserShellStatus::Running {
            if &stored != record {
                return Err(StoreError::Conflict(
                    "the recorded shell outcome cannot be replaced".into(),
                ));
            }
            return Ok(());
        }
        let encoded = json(record)?;
        // The result must still fit in a later node event, including its envelope
        // and any diagnostic appended to the transcript. Do this before settlement.
        if encoded.len() > MAX_RECORD_BYTES - 4096 {
            return Err(StoreError::Invalid(
                "shell outcome exceeds the journal record limit".into(),
            ));
        }
        tx.execute(
            "UPDATE user_shells SET state = 'pending', record = ?1 WHERE id = ?2",
            params![encoded, id.to_string()],
        )?;
        publish_ready(&tx, record.request.branch_id, now)?;
        crate::txn::commit(tx, "user_shell.finish", self.path.as_deref())?;
        Ok(())
    }
}

pub(super) fn running_in_session(c: &Connection, id: SessionId) -> Result<bool> {
    if !available(c)? {
        return Ok(false);
    }
    Ok(c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM user_shells WHERE session_id = ?1 AND state = 'running')",
    )?
    .query_row([id.to_string()], |row| row.get(0))?)
}

fn first_receipt(
    c: &Connection,
    first: &FirstTurnRequest<UserShellRequest>,
    hash: &str,
) -> Result<Option<UserShellRecord>> {
    let request = &first.turn;
    let Some(outcome) = command_receipt(c, request.id, hash)? else {
        return Ok(None);
    };
    if !matches!(outcome.result,CommandResult::Session(ref session) if session.id==request.session_id && session.active_branch==request.branch_id)
    {
        return Err(StoreError::Conflict(
            "first shell receipt has a different chat".into(),
        ));
    }
    let record = lookup(c, request.id)?.ok_or_else(|| missing(request.id))?;
    same_request(&record, request)?;
    Ok(Some(record))
}

fn insert(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&std::path::Path>,
    request: &UserShellRequest,
    now: TimestampMs,
) -> Result<UserShellRecord> {
    sql_integer(now)?;
    if request.command.trim().is_empty() || request.command.contains('\0') {
        return Err(StoreError::Invalid(
            "shell command must be nonempty text without NUL".into(),
        ));
    }
    let session = commands::writable_session(tx, request.session_id)?;
    if session.parent_id.is_some() {
        return Err(StoreError::Invalid(
            "shell commands require a root chat".into(),
        ));
    }
    let branch = commands::own_branch(tx, session.id, request.branch_id)?;
    if session.active_branch != branch.id {
        return Err(StoreError::Conflict(
            "the selected shell branch changed".into(),
        ));
    }
    legacy_import::require_executable(tx, &session, &branch)?;
    schema::activate_user_shell(tx, path)?;
    commands::unused(tx, "nodes", &request.id.to_string())?;
    commands::unused(tx, "queued_inputs", &request.id.to_string())?;
    if running_in_session(tx, session.id)? {
        return Err(StoreError::Busy(
            "a shell command is already running in this chat".into(),
        ));
    }
    let record = UserShellRecord {
        request: request.clone(),
        status: UserShellStatus::Running,
        output: String::new(),
        truncated: false,
        artifact: None,
        output_offset: 0,
        printed_bytes: None,
        output_raw_end: None,
    };
    let encoded = json(&record)?;
    if encoded.len() > MAX_ENCODED_INTENT_BYTES {
        return Err(StoreError::Invalid(
            "encoded shell command exceeds the 512 KiB journal intent limit".into(),
        ));
    }
    tx.execute(
            "INSERT INTO user_shells(id, session_id, branch_id, state, record) VALUES (?1, ?2, ?3, 'running', ?4)",
            params![request.id.to_string(), session.id.to_string(), branch.id.to_string(), encoded],
        )?;
    Ok(record)
}

fn available(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::USER_SHELL_SCHEMA_VERSION)
}

fn missing(id: CommandId) -> StoreError {
    StoreError::NotFound {
        kind: "shell command",
        id: id.to_string(),
    }
}

fn scoped(record: &UserShellRecord, scope: UserShellScope) -> bool {
    record.request.session_id == scope.session_id && record.request.branch_id == scope.branch_id
}

fn same_request(stored: &UserShellRecord, request: &UserShellRequest) -> Result<()> {
    if &stored.request != request {
        return Err(StoreError::Conflict(
            "shell command ID was reused for a different request".into(),
        ));
    }
    Ok(())
}

fn lookup(c: &Connection, id: CommandId) -> Result<Option<UserShellRecord>> {
    let record: Option<String> = c
        .query_row(
            "SELECT record FROM user_shells WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    record
        .map(|record| Ok(serde_json::from_str(&record)?))
        .transpose()
}

pub(super) fn require_unreserved(c: &Connection, id: NodeId) -> Result<()> {
    if available(c)? {
        commands::unused(c, "user_shells", &id.to_string())?;
    }
    Ok(())
}

fn transcript(record: UserShellRecord) -> UserShellResult {
    let mut output = record.output;
    let diagnostic = match &record.status {
        UserShellStatus::Failed(reason) => Some(reason.as_str()),
        UserShellStatus::Interrupted => {
            Some("Shell execution interrupted before its outcome was recorded.")
        }
        _ => None,
    };
    if let Some(reason) = diagnostic {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(reason);
    }
    UserShellResult {
        command: record.request.command,
        exclude_from_context: record.request.exclude_from_context,
        output,
        exit_code: match record.status {
            UserShellStatus::Completed { exit_code } => Some(exit_code),
            _ => None,
        },
        cancelled: record.status == UserShellStatus::Cancelled,
        truncated: record.truncated,
    }
}

pub(super) fn publish_ready(c: &Connection, branch_id: BranchId, now: TimestampMs) -> Result<()> {
    if !available(c)? {
        return Ok(());
    }
    let key = branch_id.to_string();
    let mut query = c.prepare("SELECT record FROM user_shells WHERE branch_id = ?1 AND state = 'pending' ORDER BY ordinal LIMIT 1")?;
    let next = |query: &mut rusqlite::Statement<'_>| -> Result<Option<UserShellRecord>> {
        let record: Option<String> = query.query_row([&key], |row| row.get(0)).optional()?;
        record
            .map(|record| Ok(serde_json::from_str(&record)?))
            .transpose()
    };
    let Some(mut record) = next(&mut query)? else {
        return Ok(());
    };
    let mut branch = branch(c, branch_id)?;
    let mut session = session(c, branch.session_id)?;
    if commands::live_run(c, session.id)?.is_some_and(|run| {
        run.branch_id == branch_id && matches!(run.state, RunState::Running | RunState::Waiting)
    }) {
        return Ok(());
    }
    // A pause or crash can land between an assistant call and its result,
    // including before PrepareTool was ever recorded.
    let mut verified_tail = false;
    loop {
        if !record.request.exclude_from_context && !verified_tail {
            if !open_tool_calls(c, branch.head)?.is_empty() {
                break;
            }
            verified_tail = true;
        }
        let id = record.request.id;
        let node = ConversationNode {
            step_ms: None,
            id: NodeId(id.0),
            session_id: session.id,
            branch_id,
            parent: branch.head,
            created_at: now,
            payload: NodePayload::UserShell(transcript(record)),
        };
        commands::append_node(c, &mut session, &mut branch, &node)?;
        c.execute(
            "UPDATE user_shells SET state = 'published' WHERE id = ?1",
            [id.to_string()],
        )?;
        let Some(pending) = next(&mut query)? else {
            break;
        };
        record = pending;
    }
    Ok(())
}

/// One call of an assistant response: its ID, tool name and arguments.
pub(super) type OpenCall = (String, String, serde_json::Value);

/// The calls without a result in the tool group that ends the context at
/// `cursor`, in their response's order: none when the context ends in a
/// closed group or anything else. Reads only the conversational suffix that
/// could still own tool calls; context edits and diagnostic nodes can occur
/// after an interrupted stream.
pub(super) fn open_tool_calls(c: &Connection, mut cursor: Option<NodeId>) -> Result<Vec<OpenCall>> {
    let mut retained_start = None;
    let mut responses = HashSet::new();
    let mut edits = HashMap::new();
    while let Some(id) = cursor {
        let node = node(c, id)?;
        cursor = if retained_start == Some(id) {
            None
        } else {
            node.parent
        };
        match node.payload {
            NodePayload::ContextEdit {
                target,
                replacement,
            } => {
                edits.entry(target).or_insert(replacement);
            }
            NodePayload::Message(mut message) => {
                if let Some(replacement) = edits.remove(&id) {
                    let Some(content) = replacement else {
                        continue;
                    };
                    message.content = content;
                }
                match message.role {
                    Role::System => {}
                    Role::User => return Ok(Vec::new()),
                    Role::Tool => {
                        responses.extend(message.tool_call_id);
                    }
                    Role::Assistant => {
                        return Ok(message
                            .content
                            .into_iter()
                            .filter_map(|block| match block {
                                ContentBlock::ToolCall {
                                    call_id,
                                    name,
                                    arguments,
                                    ..
                                } if !responses.contains(&call_id) => {
                                    Some((call_id, name, arguments))
                                }
                                _ => None,
                            })
                            .collect());
                    }
                }
            }
            NodePayload::UserShell(shell) if !shell.exclude_from_context => return Ok(Vec::new()),
            NodePayload::CustomMessage { .. } if edits.remove(&id) != Some(None) => {
                return Ok(Vec::new());
            }
            NodePayload::Compaction { first_kept, .. } if retained_start.is_none() => {
                let Some(start) = first_kept else {
                    return Ok(Vec::new());
                };
                retained_start = Some(start);
            }
            NodePayload::AgentMail { .. } | NodePayload::BranchSummary { .. } => {
                return Ok(Vec::new());
            }
            _ => {}
        }
    }
    Ok(Vec::new())
}

pub(super) fn recover(c: &Connection, now: TimestampMs) -> Result<()> {
    if !available(c)? {
        return Ok(());
    }
    // Even an unbound intent might have lost its acknowledgement. Never reuse it.
    let mut query = c.prepare("SELECT record FROM user_shells WHERE state = 'running' LIMIT 1")?;
    while let Some(encoded) = query
        .query_row([], |row| row.get::<_, String>(0))
        .optional()?
    {
        let mut record: UserShellRecord = serde_json::from_str(&encoded)?;
        record.status = UserShellStatus::Interrupted;
        c.execute(
            "UPDATE user_shells SET state = 'pending', record = ?1 WHERE id = ?2",
            params![json(&record)?, record.request.id.to_string()],
        )?;
    }
    let mut query =
        c.prepare("SELECT DISTINCT branch_id FROM user_shells WHERE state = 'pending'")?;
    let branches = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for key in branches {
        let id = key
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid shell branch ID".into()))?;
        publish_ready(c, id, now)?;
    }
    Ok(())
}
