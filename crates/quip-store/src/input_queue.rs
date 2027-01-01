use crate::*;

pub(super) mod bodies;
mod dialogue;
pub(super) mod workspace;

pub(super) use dialogue::has_answers;
pub use dialogue::{TOOL_DIALOGUE_CONTINUE, ToolDialogue};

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
    Finished(Box<Run>),
}

/// Where an executor takes queued input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBoundary {
    /// Before a model request following a tool group. Deliver steering
    /// or finish a chat that has a goal waiting at this boundary.
    Request,
    /// Recheck an empty steering queue after automatic compaction. This
    /// continues the same attempt, so follow-ups and goal handoffs wait.
    AfterCompaction,
    /// Interrupt a generating request only if this steering input still
    /// heads the batch. An editor can have taken it since the preview.
    Steering(NodeId),
    /// Where the run would end, after a response without tool calls or a
    /// tool group that registered a wait: queued steering or a follow-up,
    /// then unread agent mail, and otherwise completion. The step that ends
    /// here counts toward update-only exchanges on its edge, and mail on an
    /// edge that reached the limit does not continue the run.
    Final,
}

impl Store {
    /// Whether a tool boundary on this branch could deliver new user input.
    /// A follow-up waits for the end of the turn. Leave both kinds queued
    /// for the executor, including any attachments and their original order.
    pub fn has_queued_steering(&self, branch: BranchId) -> Result<bool> {
        has_queued_steering(&self.connection, branch)
    }

    /// Only new steering can move a later shell call into the background.
    /// Goal recovery still needs to see all queued steering until delivery.
    pub fn has_unanswered_steering(&self, branch: BranchId) -> Result<bool> {
        Ok(enabled(&self.connection)?
            && self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE branch_id = ?1 AND priority = 0
                   AND json_type(record, '$.reply_during_tool') IS NULL)",
                [branch.to_string()],
                |row| row.get(0),
            )?)
    }

    /// Return a pending message for editing when a saved root chat
    /// reopens on a blocked goal. Merely looking must never dequeue it.
    pub fn queued_draft(
        &self,
        session_id: SessionId,
        branch: BranchId,
        draft: QueuedDraftId,
    ) -> Result<Option<QueuedInput>> {
        let tx = self.connection.unchecked_transaction()?;
        let mut item = editable(&tx, session_id, branch, draft)?;
        bodies::restore(item.as_mut_slice(), self.queue_blobs.as_deref())?;
        Ok(item)
    }

    pub fn queued_inputs(
        &self,
        session: SessionId,
        branch: BranchId,
    ) -> Result<Vec<QueuedInputPreview>> {
        commands::own_branch(&self.connection, session, branch)?;
        if !enabled(&self.connection)? {
            return Ok(Vec::new());
        }
        let goal = follow_up_owner(&self.connection)?;
        let mut statement = self.connection.prepare(&format!(
            "SELECT priority, substr(COALESCE(json_extract(record, '$.text.preview'), json_extract(record, '$.text')), 1, 256), id, CASE WHEN priority = 1 THEN {goal} END,
                    json_extract(record, '$.workspace_session') IS NOT NULL,
                    json_extract(record, '$.reply_during_tool.text'),
                    COALESCE(json_extract(record, '$.reply_during_tool.observer_for') = id, 0),
                    json_extract(record, '$.attachments')
             FROM queued_inputs WHERE branch_id = ?1 ORDER BY priority, ordinal"
        ))?;
        let mut rows = statement.query([branch.to_string()])?;
        let mut previews = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row
                .get::<_, String>(2)?
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid queued message ID".into()))?;
            let goal_id = row
                .get::<_, Option<String>>(3)?
                .map(|raw| raw.parse())
                .transpose()
                .map_err(|_| StoreError::Corrupt("invalid queued goal ID".into()))?;
            // The label can be beyond the preview or repeated in another
            // draft. Use this row's verified references without restoring
            // the body or opening files while polling the queue.
            let images = if let Some(raw) = row.get::<_, Option<String>>(7)? {
                #[derive(serde::Deserialize)]
                struct AttachmentSource {
                    source: BlobRef,
                }
                QueuedInputPreview::recent_images(
                    serde_json::from_str::<Vec<AttachmentSource>>(&raw)?
                        .into_iter()
                        .map(|item| item.source),
                )
            } else {
                Vec::new()
            };
            previews.push(QueuedInputPreview {
                images,
                observer_reply: row.get(6)?,
                reply_during_tool: row.get(5)?,
                waiting_for_workspace: row.get(4)?,
                id: Some(id),
                goal_id,
                kind: if row.get::<_, u32>(0)? == 0 {
                    QueuedInputKind::Steering
                } else {
                    QueuedInputKind::FollowUp
                },
                preview: row.get(1)?,
            });
        }
        Ok(previews)
    }

    /// Append queued input atomically using the default delivery policy. At a
    /// final response, unread mail and updates may continue the run.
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

    /// Append queued input and remove it atomically, as
    /// [`Store::advance_input_with`] does with [`QueueDelivery::default`].
    pub fn advance_input_at(
        &mut self,
        lease: RunLease,
        boundary: InputBoundary,
        now: TimestampMs,
    ) -> Result<InputAdvance> {
        self.advance_input_with(lease, boundary, QueueDelivery::default(), now)
    }

    /// Append queued input and remove it atomically. Steering comes first.
    /// Follow-ups are eligible only at a final boundary and share a delivery
    /// with steering only when both modes are [`QueueMode::All`]. Otherwise,
    /// take the first eligible kind according to its own mode.
    ///
    /// An observer question is delivered alone at every boundary. At a
    /// final boundary All flushes the eligible batch up to the next
    /// observer question. Mid-turn steering takes the longest prefix whose
    /// text and attached text files fit `max_batch_bytes`, always at least
    /// the first, with images alone.
    /// Each input becomes its own user message with its original node ID,
    /// and the queue changes once.
    ///
    /// At a final boundary, completing the run shares the transaction with
    /// the empty queue and unread mail checks, so neither a late enqueue nor
    /// mail accepted during the final response is stranded behind
    /// completion: the mail either continues this run or arrives after it
    /// ended and wakes the session like any other.
    pub fn advance_input_with(
        &mut self,
        lease: RunLease,
        boundary: InputBoundary,
        delivery: QueueDelivery,
        now: TimestampMs,
    ) -> Result<InputAdvance> {
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = commands::executing_run(&tx, lease, false)?;
        let answering = agents::answer_record(&tx, run.id)?.is_some();
        // Check the queued goal inside the same transaction as completion.
        // Explicit early steering can happen mid-generation and is never a
        // safe boundary. A goal cancelled before this check has no effect.
        let handoff = matches!(boundary, InputBoundary::Request | InputBoundary::Final)
            && !answering
            && !run.pause_requested
            && goals::should_yield(&tx, &run)?
            && supersede::goal_run(&tx, run.id)?.is_none()
            && !commands::has_unsettled(&tx, run.id)?
            && !commands::session_has_unknown(&tx, run.session_id)?;
        let final_response = boundary == InputBoundary::Final || handoff;
        if final_response {
            agents::delivery::count_step(&tx, run.session_id, &branch(&tx, run.branch_id)?)?;
        }
        // An answer run answers its mail and nothing else: queued input waits
        // for the next work turn, and its end restores the run it resumed.
        let queued = if run.pause_requested || answering {
            Vec::new()
        } else if handoff {
            // As with a new prompt, carry ordinary messages across together.
            // An unowned follow-up left here could never be delivered to
            // the goal, which only takes follow-ups addressed to it.
            batch(
                &tx,
                &run,
                true,
                QueueDelivery {
                    steering: QueueMode::All,
                    follow_up: QueueMode::All,
                    ..delivery
                },
            )?
        } else {
            batch(&tx, &run, final_response, delivery)?
        };
        if let InputBoundary::Steering(id) = boundary
            && queued
                .first()
                .is_none_or(|input| input.id != id || input.kind != QueuedInputKind::Steering)
        {
            return Ok(InputAdvance::Empty);
        }
        let lease_session = run.session_id;
        // An earlier, already answered batch always stays together, even
        // when the delivery mode has changed since the tool started.
        let answered = !run.pause_requested && !answering && dialogue::append(&tx, &run, now)?;
        // Carry the eligible messages into the next goal's history.
        // Otherwise continuous steering could indefinitely renew this
        // ordinary turn. A direct observer question still needs its own
        // request with the question at the tail.
        let appended = !queued.is_empty() || answered;
        let needs_observer = queued.iter().any(observer_question);
        if !queued.is_empty() {
            append_inputs(&tx, &run, queued, self.queue_blobs.as_deref(), now)?;
        } else if answered {
            changed(&tx, run.session_id, run.branch_id, now)?;
        }
        // An observer question can split a batch even in all-at-once
        // mode. Keep the original recipient until it has been served.
        let more = handoff && appended && !batch(&tx, &run, true, delivery)?.is_empty();
        let outcome = if appended && (!handoff || needs_observer || more) {
            InputAdvance::Appended
        } else if final_response
            && !handoff
            && !run.pause_requested
            && agents::delivery::continuing_mail(&tx, &limits, &run)?
        {
            InputAdvance::Mail
        } else if final_response && answering && !run.pause_requested {
            InputAdvance::Finished(Box::new(agents::end_answer(&tx, run, now)?))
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
            InputAdvance::Finished(Box::new(run))
        } else {
            InputAdvance::Empty
        };
        // A scheduled turn may still be looking for its own notice.
        // In that case check the mail when it is actually consumed.
        if !answering
            && (appended
                || (matches!(outcome, InputAdvance::Mail)
                    && !agents::turns::timer_during_wait(&tx, lease_session, lease.run_id)?))
        {
            agents::turns::retire_timer(&tx, lease_session)?;
        }
        crate::txn::commit(tx, "input.advance", self.path.as_deref())?;
        Ok(outcome)
    }
}

/// A fresh prompt replacing a blocked or interrupted chat must follow what the user
/// already sent, even if the old turn never reached a delivery boundary.
/// Deliver the parent's branch steering in display order, then ordinary
/// follow-ups. Questions for the observer need their own delivery boundary.
/// Only a follow-up can be reserved for a goal.
pub(super) fn append_before_prompt(
    c: &Connection,
    run: &Run,
    message: &Message,
    deliver_pending: bool,
    blobs: Option<&BlobStore>,
    now: TimestampMs,
) -> Result<()> {
    if !enabled(c)? {
        return Ok(());
    }
    let answered = dialogue::append(c, run, now)?;
    if !deliver_pending {
        if answered {
            changed(c, run.session_id, run.branch_id, now)?;
        }
        return Ok(());
    }
    let owner = follow_up_owner(c)?;
    let mut queued: Vec<QueuedInput> = records(
        c,
        &format!(
            "SELECT record FROM queued_inputs WHERE branch_id = ?1 AND (priority = 0 OR {owner} IS NULL)
             ORDER BY priority, ordinal"
        ),
        [run.branch_id.to_string()],
    )?;
    // A verbatim resubmission already delivers one held-goal message.
    // Remove it in this batch so the queue changes only once.
    let retyped = retyped_steering(c, run.session_id, run.branch_id, message)?;
    if let Some(id) = retyped {
        queued.retain(|input| input.id != id);
        remove_input(c, run.branch_id, id)?;
    }
    before_fresh_prompt(&mut queued, message);
    if answered || retyped.is_some() || !queued.is_empty() {
        append_inputs(c, run, queued, blobs, now)?;
    }
    Ok(())
}

fn append_inputs(
    c: &Connection,
    run: &Run,
    queued: Vec<QueuedInput>,
    blobs: Option<&BlobStore>,
    now: TimestampMs,
) -> Result<()> {
    for input in queued {
        let id = input.id;
        let message = bodies::message(input, blobs)?;
        commands::apply(
            c,
            &Command::AppendNode {
                session_id: run.session_id,
                branch_id: run.branch_id,
                expected_revision: branch(c, run.branch_id)?.context_revision,
                id,
                payload: NodePayload::Message(message),
                lease: Some(run.lease()),
                consume_mail: None,
            },
            now,
        )?;
        remove_input(c, run.branch_id, id)?;
    }
    changed(c, run.session_id, run.branch_id, now)
}

fn remove_input(c: &Connection, branch: BranchId, id: NodeId) -> Result<()> {
    if c.execute(
        "DELETE FROM queued_inputs WHERE branch_id = ?1 AND id = ?2",
        params![branch.to_string(), id.to_string()],
    )? != 1
    {
        return Err(StoreError::Corrupt("queued message ID mismatch".into()));
    }
    Ok(())
}

pub(super) fn enqueue(
    c: &Connection,
    steps: schema::Steps<'_>,
    (session_id, branch_id): (SessionId, BranchId),
    saved_input: bool,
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
    // Answer runs never consume steering. The executing lease above
    // identifies the exact reply even as mail changes the branch revision.
    if let Some(answer) = agents::answer_record(c, run.id)?.filter(|record| record.busy) {
        if saved_input
            && input.kind == QueuedInputKind::Steering
            && answer.resumed.is_none()
            && answer.epoch == Some(run.epoch)
        {
            return workspace::during_answer(c, steps, &run, input, now);
        }
        return Err(StoreError::Conflict(
            "a shared child is still working in this directory".into(),
        ));
    }
    insert(
        c,
        steps,
        session_id,
        branch_id,
        Recipient::Turn(delivery_target(c, &run)?),
        input,
        now,
    )
}

pub(super) fn enqueue_goal(
    c: &Connection,
    steps: schema::Steps<'_>,
    session_id: SessionId,
    branch_id: BranchId,
    goal_id: GoalId,
    input: &QueuedInput,
    now: TimestampMs,
) -> Result<CommandResult> {
    let session = commands::writable_session(c, session_id)?;
    let branch = commands::own_branch(c, session_id, branch_id)?;
    if session.parent_id.is_some() {
        return Err(StoreError::Invalid(
            "only queue input for a goal in a root chat".into(),
        ));
    }
    let Some(goal) = goals::active(c, session_id)?.filter(|goal| {
        session.active_branch == branch_id
            && goal.id == goal_id
            && !goal.checkpoint.status.is_terminal()
    }) else {
        return Err(StoreError::Conflict(
            "the goal or branch changed before the input was queued".into(),
        ));
    };
    if input.kind == QueuedInputKind::Steering
        && matches!(
            goal.checkpoint.status,
            GoalStatusKind::Blocked | GoalStatusKind::Paused
        )
    {
        let stopped_goal = held_lease(c, &goal, branch_id)?;
        return Err(StoreError::GoalOnHold {
            status: goal.checkpoint.status,
            target: GoalTarget {
                id: goal_id,
                revision: goal.revision,
            },
            context_revision: branch.context_revision,
            stopped_goal,
        });
    }
    // Completion and final delivery share a transaction. If that boundary
    // won, this attempt might be the last. Keep the new message editable.
    if let Some(attempt) = goal.checkpoint.attempt
        && run(c, attempt.lease.run_id)?.state.is_terminal()
    {
        return Err(StoreError::Conflict(
            "the goal just finished its turn. Check its status and send your message again".into(),
        ));
    }
    insert(
        c,
        steps,
        session_id,
        branch_id,
        Recipient::Turn(Some(goal_id)),
        input,
        now,
    )
}

// Only the settled goal's own stopped turn can yield. Keep ordinary
// turns, answer runs and already queued steering under their own controls.
fn held_lease(c: &Connection, goal: &GoalRecord, branch: BranchId) -> Result<Option<RunLease>> {
    if goal.checkpoint.attempt.is_some() || has_queued_steering(c, branch)? {
        return Err(StoreError::Conflict(
            "The turn or its queue changed. Review the chat and send your message again.".into(),
        ));
    }
    let Some(run) = commands::live_run(c, goal.session_id)? else {
        return Ok(None);
    };
    if run.branch_id != branch
        || !matches!(
            run.state,
            RunState::Paused | RunState::Interrupted | RunState::Blocked
        )
        || agents::answer_record(c, run.id)?.is_some()
        || supersede::goal_run(c, run.id)? != Some(goal.id.to_string())
    {
        return Err(StoreError::Conflict(
            "The current turn changed. Check the chat and send your message again.".into(),
        ));
    }
    Ok(Some(run.lease()))
}

/// Recheck the refusal's goal in the same transaction that appends the
/// prompt. BeginTurn checks the active branch and its context revision.
pub(super) fn check_held_turn(c: &Connection, target: GoalTarget, command: &Command) -> Result<()> {
    let Command::BeginTurn {
        session_id,
        branch_id,
        supersede,
        from_queue: None,
        ..
    } = command
    else {
        return Err(StoreError::Invalid("expected a new chat turn".into()));
    };
    let goal = goals::active(c, *session_id)?
        .filter(|goal| {
            goal.id == target.id
                && goal.revision == target.revision
                && matches!(
                    goal.checkpoint.status,
                    GoalStatusKind::Blocked | GoalStatusKind::Paused
                )
        })
        .ok_or_else(|| {
            StoreError::Conflict(
                "The goal changed. Review the chat and send your message again.".into(),
            )
        })?;
    if session(c, *session_id)?.parent_id.is_some() {
        return Err(StoreError::Invalid("expected a root chat".into()));
    }
    if held_lease(c, &goal, *branch_id)? != *supersede {
        return Err(StoreError::Conflict(
            "The stopped goal turn changed. Review your message before sending.".into(),
        ));
    }
    Ok(())
}

enum Recipient {
    Turn(Option<GoalId>),
    Workspace,
}

// Keep goal provenance for older readers. Steering belongs to the branch
// and follows it across attempts. Only follow-ups wait for their recipient.
fn insert(
    c: &Connection,
    steps: schema::Steps<'_>,
    session_id: SessionId,
    branch_id: BranchId,
    recipient: Recipient,
    input: &QueuedInput,
    now: TimestampMs,
) -> Result<CommandResult> {
    if agents::find_agent(c, session_id)?.is_some() {
        return Err(StoreError::Invalid(
            "send user guidance to a coordinated child through its mailbox".into(),
        ));
    }
    // validate_command checked the full bodies and label selection before
    // command dispatch. A preview need not contain the attachment names.
    if input.attachments.len() > MAX_PROMPT_IMAGES
        || input.attachments.iter().any(|item| {
            item.label.is_empty()
                || item.label.len() > 4096
                || item.label.chars().any(char::is_control)
                || !matches!(
                    item.source.media_type.as_str(),
                    "text/plain" | "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                )
                || item.source.sha256.len() != 64
                || !item.source.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                || item.source.byte_length
                    > if item.source.media_type == "text/plain" {
                        MAX_STORED_TEXT_BYTES
                    } else {
                        MAX_UPLOAD_IMAGE_BYTES
                    } as u64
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
    let (target, record) = match recipient {
        Recipient::Turn(_) if workspace::waiting(c, branch_id)? => {
            return Err(StoreError::Conflict(
                "The parent has messages waiting for its working directory.".into(),
            ));
        }
        Recipient::Turn(goal) => (goal, json(input)?),
        Recipient::Workspace => (None, workspace::record(session_id, input)?),
    };
    let (count, bytes): (u32, i64) = if enabled(c)? {
        commands::unused(c, "queued_inputs", &input.id.to_string())?;
        c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(CAST(record AS BLOB))), 0)
         FROM queued_inputs WHERE branch_id = ?1",
            [branch_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    } else {
        (0, 0)
    };
    let stored = bodies::stored_bytes(input);
    if count >= MAX_QUEUED_INPUTS
        || !bodies::fits(c, branch_id, stored)?
        || bytes.saturating_add(record.len() as i64) > QUEUE_RECORD_BUDGET as i64
    {
        return Err(StoreError::Busy("the pending input queue is full".into()));
    }
    // An ordinary run can already be in progress when an old journal opens.
    // Attribute its existing queue to the active goal before inserting a
    // new ordinary message whose recipient must stay NULL.
    let needs_owner = target.is_some()
        || (schema::version(c)? < schema::GOAL_INPUTS_SCHEMA_VERSION
            && goals::has_active_goal(c, session_id)?);
    steps.input_queue(needs_owner, stored != 0)?;
    let priority = match input.kind {
        QueuedInputKind::Steering => 0,
        QueuedInputKind::FollowUp => 1,
    };
    if let Some(goal) = target {
        c.execute(
            "INSERT INTO queued_inputs(id, branch_id, priority, record, goal_id) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![input.id.to_string(),branch_id.to_string(),priority,record,goal.to_string()],
        )?;
    } else {
        c.execute(
            "INSERT INTO queued_inputs(id, branch_id, priority, record) VALUES (?1, ?2, ?3, ?4)",
            params![
                input.id.to_string(),
                branch_id.to_string(),
                priority,
                record
            ],
        )?;
    }
    changed(c, session_id, branch_id, now)?;
    Ok(CommandResult::QueuedInput(input.id))
}

/// The same check runs for a preview and at the start of BeginTurn,
/// before retiring a stopped run. Recheck the active owner, since a
/// goal may have resumed or a different terminal may have sent the item.
pub(super) fn editable(
    c: &Connection,
    session_id: SessionId,
    branch: BranchId,
    draft: QueuedDraftId,
) -> Result<Option<QueuedInput>> {
    let chat = session(c, session_id)?;
    if chat.parent_id.is_some()
        || chat.archived
        || chat.active_branch != branch
        || !enabled(c)?
        || !goals::active(c, session_id)?.is_some_and(|g| {
            g.id == draft.goal_id
                && g.checkpoint.status == GoalStatusKind::Blocked
                && g.checkpoint.attempt.is_none()
        })
    {
        return Ok(None);
    }
    if let Some(run) = commands::live_run(c, session_id)?
        && (run.branch_id != branch
            || matches!(run.state, RunState::Running | RunState::Waiting)
            || agents::answer_record(c, run.id)?.is_some())
    {
        return Ok(None);
    }
    let inputs = read(c, branch)?;
    let [item] = inputs.as_slice() else {
        return Ok(None);
    };
    if item.id != draft.input_id
        || item.text.byte_length() == 0
        || dialogue::has_answers(c, branch)?
    {
        return Ok(None);
    }
    // Follow-ups explicitly reserved for a goal wait for that goal.
    // Older schemas implicitly addressed every follow-up to the active goal.
    if item.kind == QueuedInputKind::FollowUp
        && (schema::version(c)? < schema::GOAL_INPUTS_SCHEMA_VERSION
            || c.query_row(
                "SELECT goal_id IS NOT NULL FROM queued_inputs WHERE branch_id = ?1 AND id = ?2",
                params![branch.to_string(), item.id.to_string()],
                |row| row.get::<_, bool>(0),
            )?)
    {
        return Ok(None);
    }
    Ok(inputs.into_iter().next())
}

/// Older clients left steering addressed to a held goal in the queue even
/// after ordinary chat turns. If the user submits it verbatim as a new
/// prompt, that prompt delivers it. Retire one matching plain-text entry
/// within BeginTurn, leaving repeats, templates and attachments intact.
pub(super) fn consume_retyped_steering(
    c: &Connection,
    session: SessionId,
    branch: BranchId,
    message: &Message,
    now: TimestampMs,
) -> Result<()> {
    if let Some(id) = retyped_steering(c, session, branch, message)? {
        remove_input(c, branch, id)?;
        changed(c, session, branch, now)?;
    }
    Ok(())
}

fn retyped_steering(
    c: &Connection,
    session: SessionId,
    branch: BranchId,
    message: &Message,
) -> Result<Option<NodeId>> {
    let [ContentBlock::Text { text, item: None }] = message.content.as_slice() else {
        return Ok(None);
    };
    if !has_queued_inputs(c, branch)? {
        return Ok(None);
    }
    let Some(goal) = goals::active(c, session)?.filter(|goal| {
        goal.checkpoint.attempt.is_none()
            && matches!(
                goal.checkpoint.status,
                GoalStatusKind::Paused | GoalStatusKind::Blocked
            )
    }) else {
        return Ok(None);
    };
    let inputs = if schema::version(c)? >= schema::GOAL_INPUTS_SCHEMA_VERSION {
        records(
            c,
            "SELECT record FROM queued_inputs
             WHERE branch_id = ?1 AND priority = 0 AND goal_id = ?2
               AND json_type(record, '$.reply_during_tool') IS NULL ORDER BY ordinal",
            params![branch.to_string(), goal.id.to_string()],
        )?
    } else {
        // The first ordinary turn may precede the ownership migration.
        // As in goal_inputs.sql, the active goal owned this queue.
        read(c, branch)?
    };
    Ok(inputs.iter().find_map(|input| {
        (input.kind == QueuedInputKind::Steering
            && input.text.complete() == Some(text.as_str())
            && input.expanded.is_none()
            && input.attachments.is_empty())
        .then_some(input.id)
    }))
}

pub(super) fn take_one(
    c: &Connection,
    session: SessionId,
    branch: BranchId,
    id: NodeId,
    max_bytes: usize,
    now: TimestampMs,
) -> Result<CommandResult> {
    commands::own_branch(c, session, branch)?;
    let changed_queue = || StoreError::Conflict("This message has already left the queue.".into());
    if !enabled(c)? {
        return Err(changed_queue());
    }
    let raw = c
        .query_row(
            "SELECT record FROM queued_inputs WHERE branch_id = ?1 AND id = ?2
               AND json_type(record, '$.reply_during_tool') IS NULL",
            params![branch.to_string(), id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(changed_queue)?;
    check_record(&raw)?;
    let input: QueuedInput = serde_json::from_str(&raw)?;
    if input.id != id {
        return Err(StoreError::Corrupt("queued message ID mismatch".into()));
    }
    if input.text.byte_length() > max_bytes as u64 {
        return Err(StoreError::Invalid(QUEUED_INPUTS_TOO_LARGE.into()));
    }
    remove_input(c, branch, id)?;
    changed(c, session, branch, now)?;
    Ok(CommandResult::TakenInputs(vec![input]))
}

/// Escape can restore only the queue of the ordinary turn it paused.
/// The pause receipt carries the original lease. Cleanup can fence that
/// lease once before the take, but any further resume invalidates it.
pub(super) fn take_paused(
    c: &Connection,
    session_id: SessionId,
    branch: BranchId,
    lease: RunLease,
    max_bytes: usize,
    now: TimestampMs,
) -> Result<CommandResult> {
    let chat = commands::writable_session(c, session_id)?;
    let run = commands::live_run(c, session_id)?;
    let paused = run.is_some_and(|run| run.branch_id == branch && run.matches_pause(lease));
    if chat.active_branch != branch || !paused {
        return Err(StoreError::Conflict("the paused turn has changed".into()));
    }
    if chat.parent_id.is_some()
        || goals::has_active_goal(c, session_id)?
        || supersede::goal_run(c, lease.run_id)?.is_some()
        || agents::answer_keeps_queue(c, lease)?
    {
        return Ok(CommandResult::TakenInputs(Vec::new()));
    }
    take(c, session_id, branch, max_bytes, now)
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
    let bytes = inputs.iter().map(|input| input.text.byte_length()).fold(
        inputs.len().saturating_sub(1) as u64 * 2,
        u64::saturating_add,
    );
    if bytes > max_bytes as u64 {
        return Err(StoreError::Invalid(QUEUED_INPUTS_TOO_LARGE.into()));
    }
    if !inputs.is_empty() {
        c.execute(
            "DELETE FROM queued_inputs WHERE branch_id = ?1
               AND json_type(record, '$.reply_during_tool') IS NULL",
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
        "SELECT record FROM queued_inputs WHERE branch_id = ?1
           AND json_type(record, '$.reply_during_tool') IS NULL ORDER BY priority, ordinal",
        [branch.to_string()],
    )
}

pub(super) fn has_legacy_inputs(c: &Connection, session: SessionId) -> Result<bool> {
    let version = schema::version(c)?;
    if !(schema::INPUT_QUEUE_SCHEMA_VERSION..schema::GOAL_INPUTS_SCHEMA_VERSION).contains(&version)
    {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM queued_inputs q JOIN branches b ON b.id = q.branch_id
                       WHERE b.session_id = ?1)",
        [session.to_string()],
        |row| row.get(0),
    )?)
}

/// SQL expression for the recipient of a follow-up in queued_inputs.
/// On older journals mirror goal_inputs.sql without migrating on a read.
/// Steering always belongs to the branch, regardless of its original goal.
fn follow_up_owner(c: &Connection) -> Result<&'static str> {
    if schema::version(c)? >= schema::GOAL_INPUTS_SCHEMA_VERSION {
        Ok("goal_id")
    } else {
        Ok(
            "(SELECT g.id FROM branches b JOIN goal_heads g ON g.session_id = b.session_id
             WHERE b.id = queued_inputs.branch_id AND g.slot = 'active')",
        )
    }
}

fn delivery_target(c: &Connection, run: &Run) -> Result<Option<GoalId>> {
    Ok(goals::active(c, run.session_id)?
        .filter(|goal| {
            goal.checkpoint
                .attempt
                .is_some_and(|attempt| attempt.lease == run.lease())
        })
        .map(|goal| goal.id))
}

/// Select eligible messages in display order. Only mid-turn steering
/// needs pacing against the recent tail of the current request.
fn batch(
    c: &Connection,
    run: &Run,
    final_response: bool,
    delivery: QueueDelivery,
) -> Result<Vec<QueuedInput>> {
    if !enabled(c)? {
        return Ok(Vec::new());
    }
    let branch = run.branch_id;
    if !has_queued_inputs(c, branch)? {
        return Ok(Vec::new());
    }
    // Steering is shared, including rows written before this policy.
    // Follow-ups still honor an explicit recipient. Both queries must
    // use the same rule, even for a one-at-a-time delivery.
    let column = follow_up_owner(c)?;
    let recipient = delivery_target(c, run)?.map(|id| id.to_string());
    let max_priority = if final_response { 1 } else { 0 };
    let head: Option<u32> = c.query_row(
        &format!(
            "SELECT MIN(priority) FROM queued_inputs WHERE branch_id = ?1 AND priority <= ?2
         AND json_type(record, '$.reply_during_tool') IS NULL
         AND (priority = 0 OR {column} IS ?3)"
        ),
        params![branch.to_string(), max_priority, recipient],
        |row| row.get(0),
    )?;
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let kind = if head == 0 {
        QueuedInputKind::Steering
    } else {
        QueuedInputKind::FollowUp
    };
    let limit = match delivery.mode(kind) {
        QueueMode::OneAtATime => 1,
        QueueMode::All => MAX_QUEUED_INPUTS,
    };
    let mix = delivery.steering == QueueMode::All && delivery.follow_up == QueueMode::All;
    let last_priority = if mix { max_priority } else { head };
    let mut inputs: Vec<QueuedInput> = records(
        c,
        &format!(
            "SELECT record FROM queued_inputs WHERE branch_id = ?1 AND priority <= ?2
         AND json_type(record, '$.reply_during_tool') IS NULL
         AND (priority = 0 OR {column} IS ?4) ORDER BY priority, ordinal LIMIT ?3"
        ),
        params![branch.to_string(), last_priority, limit, recipient],
    )?;
    one_recipient(&mut inputs);
    if final_response {
        return Ok(inputs);
    }
    let mut bytes = 0u64;
    let mut taken = 0;
    for input in &inputs {
        bytes = bytes.saturating_add(text_bytes(input));
        if taken > 0
            && (bytes > delivery.max_batch_bytes || has_image(input) || has_image(&inputs[0]))
        {
            break;
        }
        taken += 1;
    }
    Ok(inputs.into_iter().take(taken).collect())
}

// An addressed question has its own recipient. Leave any later
// messages for the next delivery, including in all-at-once mode.
fn one_recipient(inputs: &mut Vec<QueuedInput>) {
    if let Some(index) = inputs.iter().position(observer_question) {
        inputs.truncate(index.max(1));
    }
}

// BeginTurn appends a new prompt immediately after this batch. The
// observer sees only a question at the tail. Keep unanswered questions
// queued for separate delivery, or the whole queue if the new prompt
// itself asks the observer and can finish without a parent response.
fn before_fresh_prompt(inputs: &mut Vec<QueuedInput>, message: &Message) {
    if matches!(message.content.as_slice(),
        [ContentBlock::Text { text, .. }] if asks_observer(text))
    {
        inputs.clear();
    } else {
        inputs.retain(|input| !observer_question(input));
    }
}

// Use the same text as delivery. A file, stored preview or attachment
// cannot provide a command. Never inspect the text of a model reply here.
fn observer_question(input: &QueuedInput) -> bool {
    input.attachments.is_empty()
        && matches!(input.expanded.as_ref().unwrap_or(&input.text),
            QueuedBody::Inline(text) if asks_observer(text))
}

fn asks_observer(text: &str) -> bool {
    text.trim_start()
        .strip_prefix("/observer ")
        .is_some_and(|question| !question.trim().is_empty())
}

/// The bytes of text `input` adds to the context: its text, or its
/// expansion, and every text file attached to it.
fn text_bytes(input: &QueuedInput) -> u64 {
    input
        .attachments
        .iter()
        .filter(|attachment| !is_image(attachment))
        .map(|attachment| attachment.source.byte_length)
        .fold(
            input.expanded.as_ref().unwrap_or(&input.text).byte_length(),
            u64::saturating_add,
        )
}

fn has_image(input: &QueuedInput) -> bool {
    input.attachments.iter().any(is_image)
}

/// Whether `attachment` reaches the model as an image rather than as text,
/// as [`InputAttachment::block`] decides.
fn is_image(attachment: &InputAttachment) -> bool {
    attachment.source.media_type != "text/plain"
}

fn enabled(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::INPUT_QUEUE_SCHEMA_VERSION)
}

pub(super) fn has_queued_steering(c: &Connection, branch: BranchId) -> Result<bool> {
    Ok(enabled(c)?
        && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE branch_id = ?1 AND priority = 0)",
            [branch.to_string()],
            |row| row.get::<_, bool>(0),
        )?)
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

    mod dialogue_tests;
    mod stored_tests;
    mod workspace_tests;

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
                    from_queue: None,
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
            matches!(&receipt.result, CommandResult::TakenInputs(items) if items.len() == 1 && items[0].text.complete() == Some("follow up"))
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

    /// A chat with a running turn, for the delivery tests below.
    struct Running {
        _root: tempfile::TempDir,
        store: Store,
        session_id: SessionId,
        branch_id: BranchId,
        lease: RunLease,
    }

    impl Running {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let mut store = Store::open(root.path().join("journal.sqlite3")).unwrap();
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
                        from_queue: None,
                        supersede: None,
                    }),
                    2,
                )
                .unwrap();
            let lease = store.get_run(run_id).unwrap().lease();
            Self {
                _root: root,
                store,
                session_id,
                branch_id,
                lease,
            }
        }

        fn queue(&mut self, kind: QueuedInputKind, text: &str) -> NodeId {
            self.queue_with(kind, text, Vec::new())
        }

        fn queue_with(
            &mut self,
            kind: QueuedInputKind,
            text: &str,
            attachments: Vec<InputAttachment>,
        ) -> NodeId {
            let id = NodeId::new();
            self.store
                .execute(
                    &CommandRequest::new(Command::QueueInput {
                        session_id: self.session_id,
                        branch_id: self.branch_id,
                        lease: self.lease,
                        input: QueuedInput {
                            attachments,
                            expanded: None,
                            id,
                            kind,
                            text: text.into(),
                        },
                    }),
                    3,
                )
                .unwrap();
            id
        }

        /// The user messages after the turn's prompt, as (node ID, text).
        fn delivered(&self) -> Vec<(NodeId, String)> {
            self.delivered_messages()
                .into_iter()
                .map(|(id, message)| match message.content.as_slice() {
                    [ContentBlock::Text { text, .. }] => (id, text.clone()),
                    content => panic!("a queued text message: {content:?}"),
                })
                .collect()
        }

        /// The user messages after the turn's prompt.
        fn delivered_messages(&self) -> Vec<(NodeId, Message)> {
            let mut history = self.store.read_branch(self.branch_id, None, 100).unwrap();
            history.reverse();
            history
                .into_iter()
                .skip(1)
                .filter_map(|node| match node.payload {
                    NodePayload::Message(message) if message.role == Role::User => {
                        Some((node.id, message))
                    }
                    _ => None,
                })
                .collect()
        }

        fn queued(&self) -> Vec<String> {
            self.store
                .queued_inputs(self.session_id, self.branch_id)
                .unwrap()
                .into_iter()
                .map(|input| input.preview)
                .collect()
        }

        fn queue_changes(&self) -> usize {
            self.store
                .read_events(0, 1_000)
                .unwrap()
                .iter()
                .filter(|event| matches!(event.event, Event::InputQueueChanged { .. }))
                .count()
        }

        fn advance(&mut self, boundary: InputBoundary, delivery: QueueDelivery) -> InputAdvance {
            self.store
                .advance_input_with(self.lease, boundary, delivery, 10)
                .unwrap()
        }
    }

    fn all(max_batch_bytes: u64) -> QueueDelivery {
        QueueDelivery::new(
            QueueModes {
                steering: QueueMode::All,
                follow_up: QueueMode::All,
            },
            max_batch_bytes,
        )
    }

    // A journal written before goal_id existed. The held goal owns the
    // follow-up even though an ordinary turn currently holds the branch.
    fn legacy_goal_queue() -> (Running, GoalId) {
        let mut chat = Running::new();
        let goal = GoalId::new();
        let blobs = BlobStore::in_memory();
        let checkpoint = GoalCheckpoint {
            controller_revision: 1,
            status: GoalStatusKind::Blocked,
            wake_at: None,
            attempt: None,
            state: blobs.put(&b"{}"[..], GOAL_STATE_MEDIA_TYPE, 2).unwrap(),
        };
        chat.store
            .execute_goal_operation(&blobs, CommandId::new(), &"held", 3, |tx| {
                tx.create_goal(goal, chat.session_id, GoalSlot::Active, checkpoint)?;
                Ok(())
            })
            .unwrap();
        let tx = chat.store.connection.transaction().unwrap();
        schema::activate_input_queue(&tx, chat.store.path.as_deref()).unwrap();
        for (priority, kind, text) in [
            (1, QueuedInputKind::FollowUp, "goal"),
            (0, QueuedInputKind::Steering, "shared"),
        ] {
            let input = QueuedInput {
                id: NodeId::new(),
                kind,
                text: text.into(),
                expanded: None,
                attachments: Vec::new(),
            };
            tx.execute(
                "INSERT INTO queued_inputs(id, branch_id, priority, record) VALUES (?1, ?2, ?3, ?4)",
                params![
                    input.id.to_string(),
                    chat.branch_id.to_string(),
                    priority,
                    json(&input).unwrap()
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        assert!(
            schema::version(&chat.store.connection).unwrap() < schema::GOAL_INPUTS_SCHEMA_VERSION
        );
        (chat, goal)
    }

    #[test]
    fn a_legacy_goal_follow_up_never_continues_an_ordinary_turn() {
        let (mut chat, goal) = legacy_goal_queue();
        let version = schema::version(&chat.store.connection).unwrap();
        let rows = chat
            .store
            .queued_inputs(chat.session_id, chat.branch_id)
            .unwrap();
        assert_eq!((rows[0].goal_id, rows[1].goal_id), (None, Some(goal)));
        assert!(matches!(
            chat.advance(InputBoundary::Final, all(u64::MAX)),
            InputAdvance::Appended
        ));
        assert_eq!(chat.delivered(), [(rows[0].id.unwrap(), "shared".into())]);
        assert!(matches!(
            chat.advance(InputBoundary::Final, all(u64::MAX)),
            InputAdvance::Finished(run) if run.state == RunState::Completed
        ));
        assert_eq!(chat.queued(), ["goal"]);
        assert_eq!(schema::version(&chat.store.connection).unwrap(), version);
    }

    #[test]
    fn a_blocked_turn_replacement_leaves_legacy_goal_input_through_its_first_final_boundary() {
        let (mut chat, goal) = legacy_goal_queue();
        let block = CommandRequest::new(Command::SetRunState {
            lease: chat.lease,
            state: RunState::Blocked,
            reason: Some("model unavailable".into()),
        });
        let CommandResult::Run(blocked) = chat.store.execute(&block, 4).unwrap().result else {
            unreachable!()
        };
        let replace = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: chat.session_id,
            branch_id: chat.branch_id,
            expected_revision: 1,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "retry"),
            from_queue: None,
            supersede: Some(blocked.lease()),
        });
        let CommandResult::Run(run) = chat.store.execute(&replace, 5).unwrap().result else {
            unreachable!()
        };
        chat.lease = run.lease();
        let delivered: Vec<_> = chat.delivered().into_iter().map(|(_, text)| text).collect();
        assert_eq!(delivered, ["shared", "retry"]);
        assert_eq!(chat.queued(), ["goal"]);
        assert!(matches!(
            chat.advance(InputBoundary::Final, all(u64::MAX)),
            InputAdvance::Finished(run) if run.state == RunState::Completed
        ));
        let rows = chat
            .store
            .queued_inputs(chat.session_id, chat.branch_id)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].goal_id, Some(goal));
    }

    #[test]
    fn enqueue_marks_the_legacy_goal_owner_before_adding_an_ordinary_follow_up() {
        let (mut chat, goal) = legacy_goal_queue();
        let ordinary = chat.queue(QueuedInputKind::FollowUp, "chat");
        assert_eq!(
            schema::version(&chat.store.connection).unwrap(),
            schema::GOAL_INPUTS_SCHEMA_VERSION
        );
        let rows = chat
            .store
            .queued_inputs(chat.session_id, chat.branch_id)
            .unwrap();
        assert_eq!((rows[1].goal_id, rows[2].goal_id), (Some(goal), None));
        chat.advance(InputBoundary::Final, all(u64::MAX));
        assert_eq!(
            chat.delivered(),
            [
                (rows[0].id.unwrap(), "shared".into()),
                (ordinary, "chat".into())
            ]
        );
        assert_eq!(chat.queued(), ["goal"]);
    }

    #[test]
    fn editing_one_preview_never_takes_another_message_even_on_replay() {
        let mut chat = Running::new();
        let first = chat.queue(QueuedInputKind::Steering, "steer");
        let last = chat.queue(QueuedInputKind::FollowUp, "later");
        let take = |max_bytes| {
            CommandRequest::new(Command::TakeQueuedInput {
                session_id: chat.session_id,
                branch_id: chat.branch_id,
                id: last,
                max_bytes,
            })
        };
        let rows = chat
            .store
            .queued_inputs(chat.session_id, chat.branch_id)
            .unwrap();
        assert_eq!((rows[0].id, rows[1].id), (Some(first), Some(last)));
        assert!(matches!(
            chat.store.execute(&take(4), 5),
            Err(StoreError::Invalid(_))
        ));
        let req = take(5);
        let receipt = chat.store.execute(&req, 6).unwrap();
        assert!(
            matches!(&receipt.result, CommandResult::TakenInputs(items) if items.len() == 1 && items[0].id == last)
        );
        assert_eq!(receipt, chat.store.execute(&req, 7).unwrap());
        assert!(matches!(
            chat.store.execute(&take(5), 8),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(chat.queued(), ["steer"]);
    }

    #[test]
    fn a_pause_take_requires_the_exact_attempt_and_replays_only_its_receipt() {
        let mut chat = Running::new();
        let (session_id, branch_id, lease) = (chat.session_id, chat.branch_id, chat.lease);
        let take = |lease| {
            CommandRequest::new(Command::TakePausedInputs {
                session_id,
                branch_id,
                lease,
                max_bytes: 8,
            })
        };
        let input = chat.queue(QueuedInputKind::Steering, "first");
        assert!(matches!(
            chat.store.execute(&take(lease), 4),
            Err(StoreError::Conflict(_))
        ));
        chat.store
            .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 5)
            .unwrap();
        for stale in [
            RunLease {
                run_id: RunId::new(),
                ..lease
            },
            RunLease {
                epoch: lease.epoch + 1,
                ..lease
            },
        ] {
            assert!(matches!(
                chat.store.execute(&take(stale), 6),
                Err(StoreError::Conflict(_))
            ));
        }
        assert_eq!(chat.queued(), ["first"]);
        let request = take(lease);
        let receipt = chat.store.execute(&request, 7).unwrap();
        assert!(
            matches!(&receipt.result, CommandResult::TakenInputs(items) if items.len() == 1 && items[0].id == input)
        );
        let InputAdvance::Finished(paused) = chat.store.advance_input(lease, true, 8).unwrap()
        else {
            panic!("expected the turn to pause");
        };
        let resume = CommandRequest::new(Command::ResumeRun {
            run_id: paused.id,
            expected_epoch: paused.epoch,
        });
        let CommandResult::Run(resumed) = chat.store.execute(&resume, 9).unwrap().result else {
            panic!("expected the turn to resume");
        };
        chat.lease = resumed.lease();
        chat.queue(QueuedInputKind::FollowUp, "second");
        chat.store
            .execute(
                &CommandRequest::new(Command::RequestRunPause { lease: chat.lease }),
                10,
            )
            .unwrap();
        assert_eq!(chat.store.execute(&request, 11).unwrap(), receipt);
        assert!(matches!(
            chat.store.execute(&take(lease), 12),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(chat.queued(), ["second"]);
    }

    #[test]
    fn early_steering_only_takes_the_batch_still_headed_by_the_requested_message() {
        let mut chat = Running::new();
        let first = chat.queue(QueuedInputKind::Steering, "first");
        let second = chat.queue(QueuedInputKind::Steering, "second");
        let later = chat.queue(QueuedInputKind::FollowUp, "later");
        let before = chat.queue_changes();
        for id in [second, later, NodeId::new()] {
            assert!(matches!(
                chat.advance(InputBoundary::Steering(id), all(u64::MAX)),
                InputAdvance::Empty
            ));
        }
        assert_eq!(chat.queue_changes(), before);
        assert_eq!(chat.queued(), ["first", "second", "later"]);
        assert!(matches!(
            chat.advance(InputBoundary::Steering(first), all(u64::MAX)),
            InputAdvance::Appended
        ));
        assert_eq!(
            chat.delivered(),
            [(first, "first".into()), (second, "second".into())]
        );
        for id in [first, later] {
            assert!(matches!(
                chat.advance(InputBoundary::Steering(id), all(u64::MAX)),
                InputAdvance::Empty
            ));
        }
        assert_eq!(chat.queue_changes(), before + 1);
        assert_eq!(chat.queued(), ["later"]);
    }

    #[test]
    fn only_steering_on_the_running_branch_can_wake_a_command() {
        let mut chat = Running::new();
        let branch = chat.branch_id;
        chat.queue(QueuedInputKind::FollowUp, "later");
        assert!(!chat.store.has_queued_steering(branch).unwrap());
        chat.queue(QueuedInputKind::Steering, "now");
        let before = chat.queue_changes();
        assert!(!chat.store.has_queued_steering(BranchId::new()).unwrap());
        assert!(chat.store.has_queued_steering(branch).unwrap());
        assert_eq!(chat.queue_changes(), before);
        assert!(matches!(
            chat.advance(InputBoundary::Request, all(u64::MAX)),
            InputAdvance::Appended
        ));
        assert!(!chat.store.has_queued_steering(branch).unwrap());
        assert_eq!(chat.queued(), ["later"]);
    }

    #[test]
    fn all_steering_appends_every_steering_input_in_order_with_one_queue_change() {
        let mut chat = Running::new();
        let ids = [
            chat.queue(QueuedInputKind::Steering, "first"),
            chat.queue(QueuedInputKind::Steering, "second"),
            chat.queue(QueuedInputKind::Steering, "third"),
        ];
        let follow_up = chat.queue(QueuedInputKind::FollowUp, "later");
        let before = chat.queue_changes();
        assert!(matches!(
            chat.advance(InputBoundary::Request, all(u64::MAX)),
            InputAdvance::Appended
        ));
        assert_eq!(
            chat.delivered(),
            [
                (ids[0], "first".to_owned()),
                (ids[1], "second".into()),
                (ids[2], "third".into()),
            ],
            "each input is its own user message, with the input's ID"
        );
        assert_eq!(chat.queue_changes(), before + 1);
        // Request boundaries leave follow-ups for a final boundary.
        assert_eq!(chat.queued(), ["later"]);
        assert!(matches!(
            chat.advance(InputBoundary::Request, all(u64::MAX)),
            InputAdvance::Empty
        ));
        assert!(matches!(
            chat.advance(InputBoundary::Final, all(u64::MAX)),
            InputAdvance::Appended
        ));
        assert_eq!(chat.delivered()[3], (follow_up, "later".to_owned()));
        assert!(chat.queued().is_empty());
    }

    #[test]
    fn all_follow_ups_arrive_together_at_a_final_boundary_after_the_steering() {
        let mut chat = Running::new();
        chat.queue(QueuedInputKind::FollowUp, "follow one");
        chat.queue(QueuedInputKind::Steering, "steer");
        chat.queue(QueuedInputKind::FollowUp, "follow two");
        let follow_ups_only = QueueDelivery::new(
            QueueModes {
                steering: QueueMode::OneAtATime,
                follow_up: QueueMode::All,
            },
            u64::MAX,
        );
        assert!(matches!(
            chat.advance(InputBoundary::Final, follow_ups_only),
            InputAdvance::Appended
        ));
        let texts = |chat: &Running| -> Vec<String> {
            chat.delivered().into_iter().map(|(_, text)| text).collect()
        };
        assert_eq!(texts(&chat), ["steer"], "steering goes first, alone");
        assert!(matches!(
            chat.advance(InputBoundary::Final, follow_ups_only),
            InputAdvance::Appended
        ));
        assert_eq!(texts(&chat), ["steer", "follow one", "follow two"]);
        assert!(matches!(
            chat.advance(InputBoundary::Final, follow_ups_only),
            InputAdvance::Finished(run) if run.state == RunState::Completed
        ));
    }

    #[test]
    fn a_final_flush_keeps_images_and_long_follow_ups_in_the_same_batch() {
        let mut chat = Running::new();
        chat.queue(QueuedInputKind::FollowUp, "aaa");
        chat.queue(QueuedInputKind::FollowUp, "bb");
        chat.queue(QueuedInputKind::Steering, "c");
        chat.queue_with(
            QueuedInputKind::FollowUp,
            "see shot.png",
            vec![attachment("shot.png", "image/png", 16)],
        );
        chat.queue(QueuedInputKind::FollowUp, "after");
        let before = chat.queue_changes();
        chat.advance(InputBoundary::Final, all(5));
        assert_eq!(chat.queue_changes(), before + 1);
        assert!(chat.queued().is_empty());
        let messages = chat.delivered_messages();
        assert_eq!(messages.len(), 5);
        assert!(matches!(
            messages[3].1.content.last(),
            Some(ContentBlock::Image { .. })
        ));
        assert_eq!(messages[4].1, Message::text(Role::User, "after"));
    }

    #[test]
    fn one_at_a_time_follow_ups_wait_for_their_own_final_boundary() {
        let mut chat = Running::new();
        let delivery = QueueDelivery {
            follow_up: QueueMode::OneAtATime,
            ..all(u64::MAX)
        };
        chat.queue(QueuedInputKind::FollowUp, "one");
        chat.queue(QueuedInputKind::Steering, "first");
        chat.queue(QueuedInputKind::Steering, "second");
        chat.queue(QueuedInputKind::FollowUp, "two");
        chat.advance(InputBoundary::Final, delivery);
        assert_eq!(chat.queued(), ["one", "two"]);
        chat.advance(InputBoundary::Final, delivery);
        assert_eq!(chat.queued(), ["two"]);
    }

    #[test]
    fn an_all_delivery_stops_at_the_byte_bound_but_always_takes_the_first_input() {
        let mut chat = Running::new();
        for text in ["aaaa", "bbbb", "cccc", "dddddddddddd", "e"] {
            chat.queue(QueuedInputKind::Steering, text);
        }
        let texts = |chat: &Running| -> Vec<String> {
            chat.delivered().into_iter().map(|(_, text)| text).collect()
        };
        // 4 + 4 fit 9 bytes; the third would make 12.
        chat.advance(InputBoundary::Request, all(9));
        assert_eq!(texts(&chat), ["aaaa", "bbbb"]);
        assert_eq!(chat.queued(), ["cccc", "dddddddddddd", "e"]);
        chat.advance(InputBoundary::Request, all(9));
        assert_eq!(texts(&chat), ["aaaa", "bbbb", "cccc"]);
        // An input larger than the bound goes alone.
        chat.advance(InputBoundary::Request, all(9));
        assert_eq!(texts(&chat)[3], "dddddddddddd");
        assert_eq!(chat.queued(), ["e"]);
        chat.advance(InputBoundary::Request, all(9));
        assert!(chat.queued().is_empty());
    }

    /// An attachment of `byte_length` bytes, named `label` in the input's
    /// text.
    fn attachment(label: &str, media_type: &str, byte_length: u64) -> InputAttachment {
        InputAttachment {
            label: label.into(),
            source: BlobRef {
                sha256: "38".repeat(32),
                byte_length,
                media_type: media_type.into(),
            },
        }
    }

    #[test]
    fn attached_text_files_count_toward_the_byte_bound_and_an_image_goes_alone() {
        let mut chat = Running::new();
        let text = |name: &str| attachment(name, "text/plain", 40);
        chat.queue_with(QueuedInputKind::Steering, "read a.txt", vec![text("a.txt")]);
        chat.queue_with(QueuedInputKind::Steering, "read b.txt", vec![text("b.txt")]);
        chat.queue(QueuedInputKind::Steering, "plain");
        chat.queue_with(
            QueuedInputKind::Steering,
            "see shot.png",
            vec![attachment("shot.png", "image/png", 16)],
        );
        chat.queue(QueuedInputKind::Steering, "after");
        let texts = |chat: &Running| -> Vec<Vec<String>> {
            chat.delivered_messages()
                .into_iter()
                .map(|(_, message)| {
                    message
                        .content
                        .iter()
                        .map(|block| match block {
                            ContentBlock::Text { text, .. } => text.clone(),
                            ContentBlock::TextBlob { preview, .. } => format!("file {preview}"),
                            ContentBlock::Image { .. } => "image".into(),
                            other => panic!("unexpected block {other:?}"),
                        })
                        .collect()
                })
                .collect()
        };
        // The two texts alone are 20 bytes, but each attached file adds 40:
        // the second input would make 100.
        chat.advance(InputBoundary::Request, all(99));
        assert_eq!(texts(&chat), [["read a.txt", "file a.txt"]]);
        // 50 and 5 fit; the input with an image does not join them.
        chat.advance(InputBoundary::Request, all(99));
        assert_eq!(
            texts(&chat)[1..],
            [vec!["read b.txt", "file b.txt"], vec!["plain"]]
        );
        assert_eq!(chat.queued().len(), 2);
        // The image's input goes alone, though the next text would fit.
        chat.advance(InputBoundary::Request, all(99));
        assert_eq!(texts(&chat)[3..], [["see shot.png", "image"]]);
        assert_eq!(chat.queued(), ["after"]);
        chat.advance(InputBoundary::Request, all(99));
        assert_eq!(texts(&chat)[4..], [["after"]]);
        assert!(chat.queued().is_empty());
    }

    #[test]
    fn one_at_a_time_delivery_takes_one_input_and_a_pause_takes_none() {
        let mut chat = Running::new();
        chat.queue(QueuedInputKind::Steering, "one");
        chat.queue(QueuedInputKind::Steering, "two");
        chat.queue(QueuedInputKind::Steering, "three");
        let delivery = QueueDelivery {
            steering: QueueMode::OneAtATime,
            follow_up: QueueMode::OneAtATime,
            max_batch_bytes: u64::MAX,
        };
        for _ in 0..2 {
            assert!(matches!(
                chat.advance(InputBoundary::Request, delivery),
                InputAdvance::Appended
            ));
        }
        assert_eq!(chat.delivered().len(), 2);
        assert_eq!(chat.queued(), ["three"]);

        chat.store
            .execute(
                &CommandRequest::new(Command::RequestRunPause { lease: chat.lease }),
                5,
            )
            .unwrap();
        assert!(matches!(
            chat.advance(InputBoundary::Request, all(u64::MAX)),
            InputAdvance::Empty
        ));
        assert!(matches!(
            chat.advance(InputBoundary::Final, all(u64::MAX)),
            InputAdvance::Finished(run) if run.state == RunState::Paused
        ));
        assert_eq!(chat.delivered().len(), 2);
        assert_eq!(chat.queued(), ["three"], "a paused run keeps its queue");
    }
}
