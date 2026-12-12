use crate::*;

const MAX_QUEUED_INPUTS: u32 = 128;
// The queue and command receipt both have to fit a journal record.
const QUEUE_RECORD_BUDGET: usize = MAX_RECORD_BYTES - 4096;

#[derive(Debug)]
pub enum InputAdvance {
    Empty,
    Appended,
    /// Unread agent mail continues the run at its final boundary. The
    /// executor stages it in the next model request.
    Mail,
    Finished(Run),
}

/// Where an executor takes queued input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBoundary {
    /// Before a model request that follows a tool group: queued steering.
    Request,
    /// Where the run would end, after a response without tool calls or a
    /// tool group that registered a wait: queued steering or a follow-up,
    /// then unread agent mail, and otherwise completion. The step that ends
    /// here counts toward update-only exchanges on its edge, and mail on an
    /// edge that reached the limit does not continue the run.
    Final,
}

impl Store {
    pub fn queued_inputs(
        &self,
        session: SessionId,
        branch: BranchId,
    ) -> Result<Vec<QueuedInputPreview>> {
        commands::own_branch(&self.connection, session, branch)?;
        if !enabled(&self.connection)? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT priority, substr(json_extract(record, '$.text'), 1, 256)
             FROM queued_inputs WHERE branch_id = ?1 ORDER BY priority, ordinal",
        )?;
        let rows = statement.query_map([branch.to_string()], |row| {
            Ok(QueuedInputPreview {
                kind: if row.get::<_, u32>(0)? == 0 {
                    QueuedInputKind::Steering
                } else {
                    QueuedInputKind::FollowUp
                },
                preview: row.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Append at most one queued input and remove it atomically. At a final
    /// response, unread mail continues the run and updates may continue it.
    pub fn advance_input(
        &mut self,
        lease: RunLease,
        final_response: bool,
        now: TimestampMs,
    ) -> Result<InputAdvance> {
        let boundary = if final_response {
            InputBoundary::Final
        } else {
            InputBoundary::Request
        };
        self.advance_input_at(lease, boundary, now)
    }

    /// Append at most one queued input and remove it atomically. At a final
    /// boundary, completing the run shares the transaction with the empty
    /// queue and unread mail checks, so neither a late enqueue nor mail
    /// accepted during the final response is stranded behind completion: the
    /// mail either continues this run or arrives after it ended and wakes the
    /// session like any other.
    pub fn advance_input_at(
        &mut self,
        lease: RunLease,
        boundary: InputBoundary,
        now: TimestampMs,
    ) -> Result<InputAdvance> {
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = commands::executing_run(&tx, lease, false)?;
        let final_response = boundary == InputBoundary::Final;
        if final_response {
            agents::delivery::count_step(&tx, run.session_id, &branch(&tx, run.branch_id)?)?;
        }
        // An answer run answers its mail and nothing else: queued input waits
        // for the next work turn, and its end restores the run it resumed.
        let answering = agents::answer_record(&tx, run.id)?.is_some();
        let queued = if run.pause_requested || answering {
            None
        } else {
            next(&tx, run.branch_id, final_response)?
        };
        let outcome = if let Some(input) = queued {
            let branch = branch(&tx, run.branch_id)?;
            let mut message = Message::text(Role::User, input.expanded.unwrap_or(input.text));
            message
                .content
                .extend(input.attachments.iter().map(InputAttachment::block));
            commands::apply(
                &tx,
                &Command::AppendNode {
                    session_id: run.session_id,
                    branch_id: run.branch_id,
                    expected_revision: branch.context_revision,
                    id: input.id,
                    payload: NodePayload::Message(message),
                    lease: Some(lease),
                    consume_mail: None,
                },
                now,
            )?;
            tx.execute(
                "DELETE FROM queued_inputs WHERE id = ?1",
                [input.id.to_string()],
            )?;
            changed(&tx, run.session_id, run.branch_id, now)?;
            InputAdvance::Appended
        } else if final_response
            && !run.pause_requested
            && agents::delivery::continuing_mail(&tx, &limits, run.session_id)?
        {
            InputAdvance::Mail
        } else if final_response && answering && !run.pause_requested {
            InputAdvance::Finished(agents::end_answer(&tx, run, now)?)
        } else if final_response {
            // SetRunState also preserves a pause that arrived before this commit.
            // A paused run leaves its mail unread for the turn that resumes it.
            let CommandResult::Run(run) = commands::apply(
                &tx,
                &Command::SetRunState {
                    lease,
                    state: RunState::Completed,
                    reason: None,
                },
                now,
            )?
            else {
                return Err(StoreError::Corrupt(
                    "completion did not return a run".into(),
                ));
            };
            InputAdvance::Finished(run)
        } else {
            InputAdvance::Empty
        };
        tx.commit()?;
        Ok(outcome)
    }
}

pub(super) fn enqueue(
    c: &Connection,
    session_id: SessionId,
    branch_id: BranchId,
    lease: RunLease,
    input: &QueuedInput,
    now: TimestampMs,
) -> Result<CommandResult> {
    let run = commands::executing_run(c, lease, true)?;
    if run.session_id != session_id || run.branch_id != branch_id || run.pause_requested {
        return Err(StoreError::Conflict(
            "the active turn changed before the input was queued".into(),
        ));
    }
    if agents::find_agent(c, session_id)?.is_some() {
        return Err(StoreError::Invalid(
            "send user guidance to a coordinated child through its mailbox".into(),
        ));
    }
    // A run that answers mail while a shared child keeps the directory busy
    // takes no input, and no turn may follow it until the directory is free:
    // input is refused there as a prompt is, and stays the user's draft.
    if agents::answer_record(c, run.id)?.is_some_and(|record| record.busy) {
        return Err(StoreError::Conflict(
            "a shared child is still working in this directory".into(),
        ));
    }
    if std::iter::once(&input.text)
        .chain(&input.expanded)
        .any(|text| text.trim().is_empty() || text.contains('\0'))
    {
        return Err(StoreError::Invalid("queued input must contain text".into()));
    }
    if input.attachments.len() > MAX_PROMPT_IMAGES
        || input.attachments.iter().any(|item| {
            item.label.is_empty()
                || item.label.len() > 4096
                || item.label.chars().any(char::is_control)
                || !item.selected_by(&input.text)
                || !matches!(
                    item.source.media_type.as_str(),
                    "text/plain" | "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                )
                || item.source.sha256.len() != 64
                || !item.source.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                || item.source.byte_length > MAX_UPLOAD_IMAGE_BYTES as u64
                || item.source.byte_length == 0
        })
        || input
            .attachments
            .iter()
            .map(|item| item.source.byte_length)
            .sum::<u64>()
            > MAX_PROMPT_IMAGE_BYTES as u64
    {
        return Err(StoreError::Invalid("invalid queued attachment".into()));
    }
    commands::unused(c, "nodes", &input.id.to_string())?;
    user_shell::require_unreserved(c, input.id)?;
    commands::unused(c, "queued_inputs", &input.id.to_string())?;
    let record = json(input)?;
    let (count, bytes): (u32, i64) = c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(length(CAST(record AS BLOB))), 0)
         FROM queued_inputs WHERE branch_id = ?1",
        [branch_id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if count >= MAX_QUEUED_INPUTS
        || bytes.saturating_add(record.len() as i64) > QUEUE_RECORD_BUDGET as i64
    {
        return Err(StoreError::Busy("the pending input queue is full".into()));
    }
    let priority = match input.kind {
        QueuedInputKind::Steering => 0,
        QueuedInputKind::FollowUp => 1,
    };
    c.execute(
        "INSERT INTO queued_inputs(id, branch_id, priority, record) VALUES (?1, ?2, ?3, ?4)",
        params![
            input.id.to_string(),
            branch_id.to_string(),
            priority,
            record
        ],
    )?;
    changed(c, session_id, branch_id, now)?;
    Ok(CommandResult::QueuedInput(input.id))
}

pub(super) fn take(
    c: &Connection,
    session: SessionId,
    branch: BranchId,
    max_bytes: usize,
    now: TimestampMs,
) -> Result<CommandResult> {
    commands::own_branch(c, session, branch)?;
    let inputs = read(c, branch)?;
    let bytes = inputs.iter().map(|input| input.text.len()).sum::<usize>()
        + inputs.len().saturating_sub(1) * 2;
    if bytes > max_bytes {
        return Err(StoreError::Invalid(QUEUED_INPUTS_TOO_LARGE.into()));
    }
    if !inputs.is_empty() {
        c.execute(
            "DELETE FROM queued_inputs WHERE branch_id = ?1",
            [branch.to_string()],
        )?;
        changed(c, session, branch, now)?;
    }
    Ok(CommandResult::TakenInputs(inputs))
}

fn read(c: &Connection, branch: BranchId) -> Result<Vec<QueuedInput>> {
    if !enabled(c)? {
        return Ok(Vec::new());
    }
    records(
        c,
        "SELECT record FROM queued_inputs WHERE branch_id = ?1 ORDER BY priority, ordinal",
        [branch.to_string()],
    )
}

fn next(c: &Connection, branch: BranchId, final_response: bool) -> Result<Option<QueuedInput>> {
    if !enabled(c)? {
        return Ok(None);
    }
    let max_priority = if final_response { 1 } else { 0 };
    let record: Option<String> = c
        .query_row(
            "SELECT record FROM queued_inputs WHERE branch_id = ?1 AND priority <= ?2
             ORDER BY priority, ordinal LIMIT 1",
            params![branch.to_string(), max_priority],
            |row| row.get(0),
        )
        .optional()?;
    record
        .map(|data| Ok(serde_json::from_str(&data)?))
        .transpose()
}

fn enabled(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::INPUT_QUEUE_SCHEMA_VERSION)
}

pub(super) fn has_queued_inputs(c: &Connection, branch: BranchId) -> Result<bool> {
    if !enabled(c)? {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE branch_id = ?1)",
        [branch.to_string()],
        |row| row.get(0),
    )?)
}

fn changed(
    c: &Connection,
    session: SessionId,
    branch_id: BranchId,
    now: TimestampMs,
) -> Result<()> {
    emit(c, session, Event::InputQueueChanged { branch_id }, now)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_advance_and_retrieval_share_the_run_and_command_transactions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        let run_id = RunId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: "/tmp".into(),
                    name: String::new(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        store
            .execute(
                &CommandRequest::new(Command::BeginTurn {
                    id: run_id,
                    session_id,
                    branch_id,
                    expected_revision: 0,
                    user_node_id: NodeId::new(),
                    message: Message::text(Role::User, "initial"),
                    supersede: None,
                }),
                2,
            )
            .unwrap();
        let lease = store.get_run(run_id).unwrap().lease();
        let queue = |kind, text: &str| {
            CommandRequest::new(Command::QueueInput {
                session_id,
                branch_id,
                lease,
                input: QueuedInput {
                    attachments: Vec::new(),
                    expanded: None,
                    id: NodeId::new(),
                    kind,
                    text: text.into(),
                },
            })
        };
        let follow_up = queue(QueuedInputKind::FollowUp, "follow up");
        let mut steer = queue(QueuedInputKind::Steering, "steering");
        let attachment = InputAttachment {
            label: "steering".into(),
            source: BlobRef {
                sha256: "38".repeat(32),
                byte_length: 16,
                media_type: "image/png".into(),
            },
        };
        let Command::QueueInput { input, .. } = &mut steer.command else {
            unreachable!()
        };
        input.attachments.push(attachment.clone());
        input.expanded = Some("attached image".into());
        store.execute(&follow_up, 3).unwrap();
        let receipt = store.execute(&steer, 4).unwrap();
        drop(store);

        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.execute(&steer, 5).unwrap(), receipt);
        assert!(matches!(
            store.advance_input(lease, false, 6).unwrap(),
            InputAdvance::Appended
        ));
        assert!(matches!(
            store.advance_input(lease, false, 7).unwrap(),
            InputAdvance::Empty
        ));
        store
            .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 8)
            .unwrap();
        assert!(
            matches!(store.advance_input(lease, true, 9).unwrap(), InputAdvance::Finished(run) if run.state == RunState::Paused)
        );

        let take = |max_bytes| {
            CommandRequest::new(Command::TakeQueuedInputs {
                session_id,
                branch_id,
                max_bytes,
            })
        };
        assert!(matches!(
            store.execute(&take(1), 10),
            Err(StoreError::Invalid(message)) if message == QUEUED_INPUTS_TOO_LARGE
        ));
        assert_eq!(store.queued_inputs(session_id, branch_id).unwrap().len(), 1);
        let retrieval = take(100);
        let receipt = store.execute(&retrieval, 11).unwrap();
        assert!(
            matches!(&receipt.result, CommandResult::TakenInputs(items) if items.len() == 1 && items[0].text == "follow up")
        );
        assert_eq!(store.execute(&retrieval, 12).unwrap(), receipt);
        assert!(
            store
                .queued_inputs(session_id, branch_id)
                .unwrap()
                .is_empty()
        );
        let history = store.read_branch(branch_id, None, 100).unwrap();
        assert_eq!(history.len(), 2);
        let mut expected = Message::text(Role::User, "attached image");
        expected.content.push(attachment.block());
        assert_eq!(history[0].payload, NodePayload::Message(expected));
    }
}
