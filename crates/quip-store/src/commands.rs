use crate::*;

pub(super) fn apply(c: &Connection, command: &Command, now: TimestampMs) -> Result<CommandResult> {
    apply_with_waiting(c, None, command, now, false, Default::default(), None)
}

#[derive(Default)]
pub(super) struct RequestContext<'a> {
    /// Only a manual checkpoint validated inside the same transaction.
    pub stopped_checkpoint: Option<RunLease>,
    pub saved_input: bool,
    pub process_exited: Option<&'a ExitCheck>,
    pub queue_blobs: Option<&'a BlobStore>,
}

/// Apply the command of a journal request. Only this entry point can take a
/// schema step, because only a request carries the journal path for its backup.
pub(super) fn apply_request(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    command: &Command,
    now: TimestampMs,
    context: RequestContext<'_>,
    step_ms: Option<u64>,
) -> Result<CommandResult> {
    apply_with_waiting(
        tx,
        Some(schema::Steps::new(tx, path)),
        command,
        now,
        false,
        context,
        step_ms,
    )
}

/// The steps of a command that writes records older builds cannot read. An
/// internal caller has no journal path, so it cannot apply such a command.
pub(super) fn request_steps(steps: Option<schema::Steps<'_>>) -> Result<schema::Steps<'_>> {
    steps.ok_or_else(|| {
        StoreError::Invalid("this command takes a schema step and must be a journal request".into())
    })
}

pub(super) struct SessionCreation<'a> {
    pub id: SessionId,
    pub branch_id: BranchId,
    pub parent_id: Option<SessionId>,
    pub cwd: &'a str,
    pub name: &'a str,
    pub environment: Option<EnvironmentId>,
    pub copied_from: Option<SessionCopySource>,
}

pub(super) fn create_session(
    c: &Connection,
    creation: SessionCreation<'_>,
    now: TimestampMs,
) -> Result<CommandResult> {
    let SessionCreation {
        id,
        branch_id,
        parent_id,
        cwd,
        name,
        environment,
        copied_from,
    } = creation;
    unused(c, "sessions", &id.to_string())?;
    crate::first_turn::check_destination(c, id)?;
    unused(c, "branches", &branch_id.to_string())?;
    check_cwd(cwd)?;
    validate_name(name, true)?;
    let root_id = match parent_id {
        Some(parent) => {
            let root_id = writable_session(c, parent)?.root_id;
            chat_tools::check_nesting(c, parent)?;
            root_id
        }
        None => id,
    };
    let session = Session {
        id,
        root_id,
        parent_id,
        copied_from,
        cwd: cwd.into(),
        name: name.trim().into(),
        environment,
        active_branch: branch_id,
        metadata_revision: 0,
        created_at: now,
        updated_at: now,
        archived: false,
        binding: None,
    };
    let branch = Branch {
        id: branch_id,
        session_id: id,
        head: None,
        context_revision: 0,
    };
    c.execute("INSERT INTO sessions(id, root_id, parent_id, active_branch, metadata_revision, updated_at, archived, record) VALUES (?1,?2,?3,?4,0,?5,0,?6)",
        params![id.to_string(), root_id.to_string(), parent_id.map(|v|v.to_string()), branch_id.to_string(), sql_integer(now)?, json(&session)?])?;
    insert_branch(c, &branch)?;
    c.execute(
        "INSERT INTO mailbox_cursors(session_id) VALUES (?1)",
        [id.to_string()],
    )?;
    emit(c, id, Event::SessionCreated(session.clone()), now)?;
    emit(c, id, Event::BranchCreated(branch), now)?;
    Ok(CommandResult::Session(session))
}

fn apply_with_waiting(
    c: &Connection,
    steps: Option<schema::Steps<'_>>,
    command: &Command,
    now: TimestampMs,
    allow_waiting_append: bool,
    context: RequestContext<'_>,
    step_ms: Option<u64>,
) -> Result<CommandResult> {
    match command {
        Command::CreateSession {
            id,
            branch_id,
            parent_id,
            cwd,
            name,
            environment,
            tools,
        } => {
            if let Some(tools) = tools {
                tools.validate().map_err(StoreError::Invalid)?;
            }
            let result = create_session(
                c,
                SessionCreation {
                    id: *id,
                    branch_id: *branch_id,
                    parent_id: *parent_id,
                    cwd,
                    name,
                    environment: *environment,
                    copied_from: None,
                },
                now,
            )?;
            if let Some(tools) = tools {
                chat_tools::write_initial(c, steps, *id, tools)?;
            }
            Ok(result)
        }
        Command::RenameSession {
            session_id,
            expected_revision,
            name,
        } => {
            validate_name(name, false)?;
            let mut session = writable_session(c, *session_id)?;
            revision(session.metadata_revision, *expected_revision)?;
            session.name = name.trim().into();
            session.metadata_revision = increment(session.metadata_revision)?;
            session.updated_at = session.updated_at.max(now);
            put_session(c, &session)?;
            emit(
                c,
                *session_id,
                Event::SessionRenamed {
                    name: session.name.clone(),
                    metadata_revision: session.metadata_revision,
                },
                now,
            )?;
            Ok(CommandResult::Session(session))
        }
        Command::ArchiveSession {
            session_id,
            expected_revision,
        } => archive::archive(
            c,
            request_steps(steps)?,
            *session_id,
            *expected_revision,
            now,
        ),
        Command::UnarchiveSession {
            session_id,
            expected_revision,
        } => archive::unarchive(
            c,
            request_steps(steps)?,
            *session_id,
            *expected_revision,
            now,
        ),
        Command::SetChatTools {
            session_id,
            expected_revision,
            flags,
        } => chat_tools::set(c, steps, *session_id, *expected_revision, flags, now),
        Command::AppendNode {
            session_id,
            branch_id,
            expected_revision,
            id,
            payload,
            lease,
            consume_mail,
        } => {
            let mut session = writable_session(c, *session_id)?;
            let mut branch = own_branch(c, *session_id, *branch_id)?;
            legacy_import::require_editable(c, &branch)?;
            revision(branch.context_revision, *expected_revision)?;
            if let Some(stopped) = context.stopped_checkpoint {
                let run = matching_run(c, stopped)?;
                if !matches!(payload, NodePayload::Compaction { .. })
                    || lease.is_some()
                    || consume_mail.is_some()
                    || run.session_id != *session_id
                    || run.branch_id != *branch_id
                    || !matches!(
                        run.state,
                        RunState::Paused | RunState::Blocked | RunState::Interrupted
                    )
                {
                    return Err(StoreError::Conflict(
                        "stopped run changed before compaction".into(),
                    ));
                }
            } else {
                actor(
                    c,
                    *session_id,
                    *lease,
                    allow_waiting_append
                        || matches!(payload, NodePayload::InterruptedAssistant { .. }),
                    Some(*branch_id),
                )?;
            }
            if let NodePayload::InterruptedAssistant { run_id, .. } = payload
                && lease.map(|lease| lease.run_id) != Some(*run_id)
            {
                return Err(StoreError::Invalid(
                    "interrupted assistant history requires its own run lease".into(),
                ));
            }
            if let NodePayload::CustomMessage { kind, .. } = payload
                && is_observer_kind(kind)
                && lease.is_none()
            {
                return Err(StoreError::Invalid(
                    "observer suggestions require an executor lease".into(),
                ));
            }
            unused(c, "nodes", &id.to_string())?;
            user_shell::require_unreserved(c, *id)?;
            validate_node(c, &branch, payload)?;
            let consumption = if let Some(consumption) = consume_mail {
                if lease.is_none() {
                    return Err(StoreError::Invalid(
                        "mail consumption requires an executor lease".into(),
                    ));
                }
                let cursor = mailbox(c, *session_id)?;
                revision(cursor.consumed, consumption.expected_consumed)?;
                if consumption.through < cursor.consumed || consumption.through > cursor.delivered {
                    return Err(StoreError::Invalid(
                        "mail consumption must be a delivered contiguous prefix".into(),
                    ));
                }
                Some(*consumption)
            } else {
                None
            };
            if let NodePayload::AgentMail { items, .. } = payload {
                agents::validate_mail_context(c, *session_id, items, consumption)?;
            }
            if section_blobs(payload).next().is_some() && !schema::system_blobs_active(c)? {
                request_steps(steps)?.system_blobs()?;
            }
            let node = ConversationNode {
                step_ms,
                id: *id,
                session_id: *session_id,
                branch_id: *branch_id,
                parent: branch.head,
                payload: payload.clone(),
                created_at: now,
            };
            append_node(c, &mut session, &mut branch, &node)?;
            let final_answer = match payload {
                NodePayload::Message(message) => {
                    message.role == Role::Assistant
                        && !message
                            .content
                            .iter()
                            .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
                }
                NodePayload::CustomMessage {
                    kind,
                    display: true,
                    ..
                } => kind == OBSERVER_FINAL_KIND,
                _ => false,
            };
            if let Some(lease) = lease
                && final_answer
            {
                // Remembered so a resumed executor can tell its own final
                // response from one that ended an earlier run.
                let mut run = matching_run(c, *lease)?;
                run.final_response = Some(*id);
                put_run(c, &run)?;
            }
            if let (Some(consumption), Some(lease)) = (consumption, lease) {
                c.execute(
                    "UPDATE mailbox_cursors SET consumed = ?1 WHERE session_id = ?2",
                    params![sql_integer(consumption.through)?, session_id.to_string()],
                )?;
                emit(
                    c,
                    *session_id,
                    Event::MailConsumed {
                        through: consumption.through,
                    },
                    now,
                )?;
                agents::mail_consumed(c, *session_id, lease.run_id, consumption, now)?;
            }
            // What a model request returned, in full or cut short.
            let response = match payload {
                NodePayload::Message(message) => message.role == Role::Assistant,
                NodePayload::InterruptedAssistant { .. } => true,
                _ => false,
            };
            if let Some(lease) = lease
                && response
                && schema::version(c)? >= schema::AGENT_COMMS_SCHEMA_VERSION
            {
                if matches!(payload, NodePayload::Message(_)) {
                    // The model has answered everything it was given.
                    let advanced = c.execute(
                        "UPDATE mailbox_cursors SET read = consumed
                         WHERE session_id = ?1 AND read != consumed",
                        [session_id.to_string()],
                    )?;
                    if advanced != 0 {
                        agents::turns::retire_read_wait(c, *session_id, Some(*lease))?;
                    }
                }
                agents::count_answer_request(c, *lease)?;
            }
            Ok(CommandResult::Node { node, branch })
        }
        Command::ForkBranch {
            session_id,
            id,
            from,
        } => {
            writable_session(c, *session_id)?;
            unused(c, "branches", &id.to_string())?;
            if let Some(from) = from {
                own_node(c, *session_id, *from)?;
            }
            let branch = Branch {
                id: *id,
                session_id: *session_id,
                head: *from,
                context_revision: 0,
            };
            insert_branch(c, &branch)?;
            emit(c, *session_id, Event::BranchCreated(branch.clone()), now)?;
            Ok(CommandResult::Branch(branch))
        }
        Command::SelectBranch {
            session_id,
            expected_revision,
            branch_id,
        } => {
            let mut session = writable_session(c, *session_id)?;
            revision(session.metadata_revision, *expected_revision)?;
            own_branch(c, *session_id, *branch_id)?;
            if live_run(c, *session_id)?
                .is_some_and(|r| matches!(r.state, RunState::Running | RunState::Waiting))
            {
                return Err(StoreError::Busy(
                    "pause the session executor before selecting a branch".into(),
                ));
            }
            if session.active_branch != *branch_id
                && matches!(
                    agents::turns::wait_condition(c, *session_id)?,
                    Some(AgentWait::Timer { .. })
                )
            {
                if goals::has_active_goal(c, *session_id)?
                    || agents::find_agent(c, *session_id)?.is_some()
                {
                    return Err(StoreError::Busy(
                        "the current branch has a goal or agent waiting on a timer".into(),
                    ));
                }
                agents::turns::retire_timer(c, *session_id)?;
            }
            session.active_branch = *branch_id;
            session.metadata_revision = increment(session.metadata_revision)?;
            session.updated_at = session.updated_at.max(now);
            put_session(c, &session)?;
            emit(
                c,
                *session_id,
                Event::BranchSelected {
                    branch_id: *branch_id,
                    metadata_revision: session.metadata_revision,
                },
                now,
            )?;
            Ok(CommandResult::Session(session))
        }
        Command::NavigateTree {
            session_id,
            expected_revision,
            expected_context_revision,
            node_id,
            branch_id,
        } => {
            let session = writable_session(c, *session_id)?;
            revision(session.metadata_revision, *expected_revision)?;
            let active = own_branch(c, *session_id, session.active_branch)?;
            revision(active.context_revision, *expected_context_revision)?;
            session_tree::navigate(c, &session, &active, *node_id, *branch_id, now)
        }
        Command::SetTreeLabel {
            session_id,
            node_id,
            label,
            expected_revision,
            expected_context_revision,
        } => {
            let session = writable_session(c, *session_id)?;
            revision(session.metadata_revision, *expected_revision)?;
            let active = own_branch(c, *session_id, session.active_branch)?;
            revision(active.context_revision, *expected_context_revision)?;
            session_tree::set_label(c, &session, &active, *node_id, label.as_deref(), now)
        }
        Command::RefreshSessionEnvironment {
            session_id,
            expected_revision,
            environment,
            cwd,
            descendants,
        } => environment_binding::refresh(
            c,
            request_steps(steps)?,
            environment_binding::Refresh {
                session_id: *session_id,
                expected_revision: *expected_revision,
                environment: *environment,
                cwd: cwd.as_deref(),
                descendants: *descendants,
            },
            now,
        ),
        Command::SetSessionCwdOverride {
            session_id,
            expected_revision,
            cwd,
            descendants,
        } => environment_binding::set_cwd_override(
            c,
            request_steps(steps)?,
            *session_id,
            *expected_revision,
            cwd.as_deref(),
            *descendants,
            now,
        ),
        Command::ForkSession {
            source_session_id,
            expected_revision,
            expected_context_revision,
            target,
            id,
            branch_id,
            cwd,
            environment,
        } => {
            // A deleted chat can be copied, as it can be exported. The copy
            // is a new chat; the deleted one stays as it is.
            let source = session(c, *source_session_id)?;
            revision(source.metadata_revision, *expected_revision)?;
            let active = own_branch(c, *source_session_id, source.active_branch)?;
            revision(active.context_revision, *expected_context_revision)?;
            session_tree::fork(
                c,
                session_tree::Fork {
                    source: &source,
                    active: &active,
                    target: *target,
                    id: *id,
                    branch_id: *branch_id,
                    cwd: cwd.as_deref(),
                    environment: *environment,
                },
                now,
            )
        }
        Command::BeginTurn {
            id,
            session_id,
            branch_id,
            expected_revision,
            user_node_id,
            message,
            from_queue,
            supersede,
        } => {
            if message.role != Role::User
                || message.tool_call_id.is_some()
                || message.content.iter().any(|block| {
                    !matches!(
                        block,
                        ContentBlock::Text { .. }
                            | ContentBlock::TextBlob {
                                kind: TextBlobKind::Text,
                                ..
                            }
                            | ContentBlock::Image { .. }
                            | ContentBlock::Resource { .. }
                    )
                })
            {
                return Err(StoreError::Invalid(
                    "a turn must begin with a user message".into(),
                ));
            }
            if let Some(draft) = from_queue
                && input_queue::editable(c, *session_id, *branch_id, *draft)?.is_none()
            {
                return Err(StoreError::Conflict(
                    "The queued message or its goal changed. Review the draft before sending."
                        .into(),
                ));
            }
            let (mut expected_revision, deliver_pending) = match supersede {
                Some(lease) => supersede::end_replaced_run(
                    c,
                    *session_id,
                    *branch_id,
                    *expected_revision,
                    *lease,
                    now,
                    context.process_exited,
                )?,
                None if commands::session_has_unknown(c, *session_id)? => (
                    supersede::recover_cancelled_goal(
                        c,
                        *session_id,
                        *branch_id,
                        *expected_revision,
                        now,
                        context.process_exited,
                    )?,
                    false,
                ),
                None => (*expected_revision, false),
            };
            let run = begin_run(c, *id, *session_id, *branch_id, now, RunStart::UserMessage)?;
            if input_queue::workspace::waiting(c, *branch_id)? {
                // A new prompt can beat the scheduler to a newly free
                // checkout. Validate its revision before draining older
                // messages, then append it at the resulting head.
                revision(branch(c, *branch_id)?.context_revision, expected_revision)?;
                input_queue::workspace::deliver(c, &run, Some(message), context.queue_blobs, now)?;
                expected_revision = branch(c, *branch_id)?.context_revision;
            } else if from_queue.is_none()
                && (deliver_pending || input_queue::has_answers(c, *branch_id)?)
            {
                revision(branch(c, *branch_id)?.context_revision, expected_revision)?;
                input_queue::append_before_prompt(
                    c,
                    &run,
                    message,
                    deliver_pending,
                    context.queue_blobs,
                    now,
                )?;
                expected_revision = branch(c, *branch_id)?.context_revision;
            }
            apply(
                c,
                &Command::AppendNode {
                    session_id: *session_id,
                    branch_id: *branch_id,
                    expected_revision,
                    id: *user_node_id,
                    payload: NodePayload::Message(message.clone()),
                    lease: Some(run.lease()),
                    consume_mail: None,
                },
                now,
            )?;
            if let Some(draft) = from_queue {
                input_queue::take_one(c, *session_id, *branch_id, draft.input_id, usize::MAX, now)?;
            } else if !deliver_pending {
                input_queue::consume_retyped_steering(c, *session_id, *branch_id, message, now)?;
            }
            Ok(CommandResult::Run(run))
        }
        Command::BeginRun {
            id,
            session_id,
            branch_id,
        } => Ok(CommandResult::Run(begin_run(
            c,
            *id,
            *session_id,
            *branch_id,
            now,
            RunStart::Automatic,
        )?)),
        Command::QueueInput {
            session_id,
            branch_id,
            lease,
            input,
        } => input_queue::enqueue(
            c,
            request_steps(steps)?,
            (*session_id, *branch_id),
            context.saved_input,
            *lease,
            input,
            now,
        ),
        Command::QueueWorkspaceInput {
            session_id,
            branch_id,
            expected_metadata_revision,
            expected_revision,
            input,
        } => input_queue::workspace::enqueue(
            c,
            request_steps(steps)?,
            (*session_id, *expected_metadata_revision),
            *branch_id,
            *expected_revision,
            input,
            now,
        ),
        Command::QueueGoalInput {
            session_id,
            branch_id,
            goal_id,
            input,
        } => input_queue::enqueue_goal(
            c,
            request_steps(steps)?,
            *session_id,
            *branch_id,
            *goal_id,
            input,
            now,
        ),
        Command::TakeQueuedInput {
            session_id,
            branch_id,
            id,
            max_bytes,
        } => input_queue::take_one(c, *session_id, *branch_id, *id, *max_bytes, now),
        Command::TakeQueuedInputs {
            session_id,
            branch_id,
            max_bytes,
        } => input_queue::take(c, *session_id, *branch_id, *max_bytes, now),
        Command::TakePausedInputs {
            session_id,
            branch_id,
            lease,
            max_bytes,
        } => input_queue::take_paused(c, *session_id, *branch_id, *lease, *max_bytes, now),
        Command::BeginGoalContinuation {
            id,
            goal_id,
            session_id,
            branch_id,
        } => {
            goals::require_continuation(c, *goal_id, *session_id, *branch_id)?;
            Ok(CommandResult::Run(begin_run(
                c,
                *id,
                *session_id,
                *branch_id,
                now,
                RunStart::UserMessage,
            )?))
        }
        Command::RequestRunPause { lease } | Command::RequestRunStopPause { lease } => {
            let mut run = executing_run(c, *lease, true)?;
            agents::turns::retire_timer(c, run.session_id)?;
            run.pause_requested = true;
            if matches!(command, Command::RequestRunStopPause { .. }) {
                run.pause_reason = Some("user_requested_stop".into());
                run.reason = run.pause_reason.clone();
            }
            put_run(c, &run)?;
            emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
            Ok(CommandResult::Run(run))
        }
        Command::SetRunState {
            lease,
            state,
            reason,
        } => {
            let mut run = matching_run(c, *lease)?;
            transition_run(c, &mut run, *state, reason.clone(), now)?;
            Ok(CommandResult::Run(run))
        }
        Command::RequestRunBoundaryPause { lease, cause } => Ok(CommandResult::Run(
            agents::request_boundary_pause(c, *lease, *cause, now)?,
        )),
        Command::RecordModelRetry { lease, update } => model_retry::record(c, *lease, update, now),
        Command::ResumeRun {
            run_id,
            expected_epoch,
        } => {
            let mut run = run(c, *run_id)?;
            revision(run.epoch, *expected_epoch)?;
            if !matches!(
                run.state,
                RunState::Paused | RunState::Blocked | RunState::Interrupted
            ) {
                return Err(StoreError::Conflict(
                    "only paused, blocked, or interrupted runs can resume".into(),
                ));
            }
            let chat = writable_session(c, run.session_id)?;
            agents::require_execution(c, run.session_id, run.branch_id)?;
            goals::require_settled_attempt(c, run.session_id)?;
            // After restart a borrowed answer can be interrupted before
            // the scheduler reclaims it. Only that claim restores the
            // answer's permissions, request budget and return state.
            if agents::answer_record(c, run.id)?.is_some() {
                return Err(StoreError::Conflict(
                    "Quip is recovering an agent answer in this chat. Try again when it finishes."
                        .into(),
                ));
            }
            // A cancelled goal may retain a stopped turn until a tool exits.
            // Settling that tool does not authorize the remaining calls.
            if goals::cancelled_run(c, &run)? {
                return Err(StoreError::Conflict(
                    "This goal was cancelled. Send a new message to continue the chat.".into(),
                ));
            }
            if chat.active_branch != run.branch_id {
                return Err(StoreError::Conflict(
                    "select the run's branch before resuming it".into(),
                ));
            }
            let branch = own_branch(c, run.session_id, run.branch_id)?;
            legacy_import::require_executable(c, &chat, &branch)?;
            if session_has_unknown(c, run.session_id)? {
                return Err(StoreError::Conflict(
                    "unknown tool outcomes require reconciliation before resume".into(),
                ));
            }
            run.epoch = increment(run.epoch)?;
            run.state = RunState::Running;
            run.attempt_started_at = Some(now);
            run.reason = None;
            run.pause_requested = false;
            run.pause_reason = None;
            // Explicit recovery and goal re-claims start a fresh retry budget.
            run.model_retry = None;
            put_run(c, &run)?;
            agents::run_resumed(c, run.id)?;
            emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
            Ok(CommandResult::Run(run))
        }
        Command::PrepareTool {
            lease,
            id,
            call_id,
            name,
            arguments,
            effect,
        } => {
            let run = executing_run(c, *lease, false)?;
            agents::may_execute(c, &run)?;
            if run.pause_requested {
                return Err(StoreError::Conflict(
                    "run has a pending user pause request".into(),
                ));
            }
            if call_id.is_empty() || call_id.len() > 1024 || name.is_empty() || name.len() > 1024 {
                return Err(StoreError::Invalid(
                    "tool call ID and name must be nonempty and bounded".into(),
                ));
            }
            unused(c, "tools", &id.to_string())?;
            let duplicate: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM tools WHERE run_id = ?1 AND call_id = ?2)",
                params![run.id.to_string(), call_id],
                |r| r.get(0),
            )?;
            if duplicate {
                return Err(StoreError::Conflict(
                    "tool call ID was already prepared in this run".into(),
                ));
            }
            let tool = ToolInvocation {
                id: *id,
                run_id: run.id,
                session_id: run.session_id,
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                effect: *effect,
                state: ToolState::Prepared,
                process: None,
                outcome: None,
                result_node_id: None,
            };
            c.execute("INSERT INTO tools(id,run_id,session_id,call_id,state,record) VALUES (?1,?2,?3,?4,?5,?6)",
                params![id.to_string(), run.id.to_string(), run.session_id.to_string(), call_id, tool_state(tool.state), json(&tool)?])?;
            emit(c, run.session_id, Event::ToolChanged(tool.clone()), now)?;
            Ok(CommandResult::Tool(tool))
        }
        Command::StartTool { lease, id } => {
            let run = executing_run(c, *lease, false)?;
            agents::may_execute(c, &run)?;
            if run.pause_requested {
                return Err(StoreError::Conflict(
                    "run has a pending user pause request".into(),
                ));
            }
            let mut tool = own_tool(c, *lease, *id)?;
            if tool.state != ToolState::Prepared {
                return Err(StoreError::Conflict(
                    "only a prepared invocation can start".into(),
                ));
            }
            tool.state = ToolState::Started;
            put_tool(c, &tool)?;
            emit(c, tool.session_id, Event::ToolChanged(tool.clone()), now)?;
            Ok(CommandResult::Tool(tool))
        }
        Command::BindToolProcess { lease, id, process } => {
            let run = executing_run(c, *lease, true)?;
            let mut tool = own_tool(c, *lease, *id)?;
            if tool.state != ToolState::Started {
                return Err(StoreError::Conflict(
                    "process identity can only bind to a started invocation".into(),
                ));
            }
            if run.pause_requested && tool.process.is_none() {
                return Err(StoreError::Conflict(
                    "cannot bind a new process after a user pause request".into(),
                ));
            }
            if process.pid == 0
                || process.start_identity.is_empty()
                || process.boot_identity.is_empty()
            {
                return Err(StoreError::Invalid(
                    "process identity needs PID, start identity, and boot identity".into(),
                ));
            }
            if tool.process.as_ref().is_some_and(|old| old != process) {
                return Err(StoreError::Conflict(
                    "invocation is already bound to another process".into(),
                ));
            }
            tool.process = Some(process.clone());
            put_tool(c, &tool)?;
            emit(c, tool.session_id, Event::ToolChanged(tool.clone()), now)?;
            Ok(CommandResult::Tool(tool))
        }
        Command::SettleTool { lease, id, outcome } => {
            executing_run(c, *lease, true)?;
            let mut tool = own_tool(c, *lease, *id)?;
            match tool.state {
                ToolState::Started => {
                    tool.state = ToolState::Settled;
                    tool.outcome = Some(outcome.clone());
                }
                // A refusal decided before the start settles the call
                // directly, so a crash never leaves it started.
                ToolState::Prepared if outcome.not_started() => {
                    tool.state = ToolState::Settled;
                    tool.outcome = Some(outcome.clone());
                }
                ToolState::Settled if tool.outcome.as_ref() == Some(outcome) => {}
                ToolState::Settled => {
                    return Err(StoreError::Conflict(
                        "settled tool outcome cannot be replaced".into(),
                    ));
                }
                _ => return Err(StoreError::Conflict(
                    "only a started invocation, or a prepared one refused before it started, can \
                     settle; unknown effects require reconciliation"
                        .into(),
                )),
            }
            put_tool(c, &tool)?;
            emit(c, tool.session_id, Event::ToolChanged(tool.clone()), now)?;
            Ok(CommandResult::Tool(tool))
        }
        Command::SettleToolAndAppend {
            lease,
            id,
            outcome,
            expected_revision,
            node_id,
        } => {
            let run = executing_run(c, *lease, true)?;
            let invocation = own_tool(c, *lease, *id)?;
            if invocation.result_node_id.is_some() {
                return Err(StoreError::Conflict(
                    "tool invocation already has a conversation result".into(),
                ));
            }
            // Both transitions run under execute's one transaction. A stale
            // context revision or receipt failure rolls back the settlement too.
            let CommandResult::Tool(mut invocation) = apply(
                c,
                &Command::SettleTool {
                    lease: *lease,
                    id: *id,
                    outcome: outcome.clone(),
                },
                now,
            )?
            else {
                unreachable!("settle_tool returns an invocation")
            };
            let result = apply_with_waiting(
                c,
                None,
                &Command::AppendNode {
                    session_id: run.session_id,
                    branch_id: run.branch_id,
                    expected_revision: *expected_revision,
                    id: *node_id,
                    payload: NodePayload::Message(outcome.message(invocation.call_id.clone())),
                    lease: Some(*lease),
                    consume_mail: None,
                },
                now,
                true,
                Default::default(),
                step_ms,
            )?;
            invocation.result_node_id = Some(*node_id);
            put_tool(c, &invocation)?;
            emit(c, run.session_id, Event::ToolChanged(invocation), now)?;
            Ok(result)
        }
        Command::MarkToolUncertain { lease, id, reason } => {
            executing_run(c, *lease, true)?;
            let tool = own_tool(c, *lease, *id)?;
            if tool.state != ToolState::Started {
                return Err(StoreError::Conflict(
                    "only a started tool can acquire an uncertain outcome".into(),
                ));
            }
            apply(
                c,
                &Command::SetRunState {
                    lease: *lease,
                    state: RunState::Blocked,
                    reason: Some(reason.clone()),
                },
                now,
            )
        }
        Command::ReconcileTool { id, outcome } => {
            let mut tool = tool(c, *id)?;
            if tool.state != ToolState::OutcomeUnknown {
                return Err(StoreError::Conflict(
                    "only an unknown outcome can be reconciled".into(),
                ));
            }
            tool.state = ToolState::Settled;
            tool.outcome = Some(outcome.clone());
            put_tool(c, &tool)?;
            emit(c, tool.session_id, Event::ToolChanged(tool.clone()), now)?;
            agents::reconciled(c, &tool, now)?;
            Ok(CommandResult::Tool(tool))
        }
        Command::SettleUnrunCall {
            lease,
            call_id,
            name,
            arguments,
            disposition,
            expected_revision,
            node_id,
        } => Ok(CommandResult::Tool(agents::settle_unrun(
            c,
            *lease,
            call_id,
            name,
            arguments,
            *disposition,
            *expected_revision,
            *node_id,
            now,
        )?)),
        Command::EndAnswerRun { lease } => {
            let run = executing_run(c, *lease, true)?;
            if agents::answer_record(c, run.id)?.is_none() {
                return Err(StoreError::Conflict("the run is not an answer run".into()));
            }
            Ok(CommandResult::Run(agents::end_answer(c, run, now)?))
        }
        Command::SendMail { mail, lease } => {
            if agents::typed_mail_required(c, mail.from, mail.to)? {
                return Err(StoreError::Invalid(
                    "coordinated agent mail needs a typed agent command".into(),
                ));
            }
            actor(c, mail.from, *lease, true, None)?;
            Ok(CommandResult::Mail(accept_mail(c, mail, now)?))
        }
        Command::MarkMailDelivered {
            session_id,
            through,
        } => {
            let mut cursor = mailbox(c, *session_id)?;
            if *through > cursor.accepted {
                return Err(StoreError::Invalid(
                    "cannot deliver mail beyond the accepted prefix".into(),
                ));
            }
            cursor.delivered = cursor.delivered.max(*through);
            c.execute(
                "UPDATE mailbox_cursors SET delivered = ?1 WHERE session_id = ?2",
                params![sql_integer(cursor.delivered)?, session_id.to_string()],
            )?;
            emit(
                c,
                *session_id,
                Event::MailDelivered {
                    through: cursor.delivered,
                },
                now,
            )?;
            Ok(CommandResult::Mailbox(cursor))
        }
    }
}

pub(super) fn accept_mail(c: &Connection, mail: &AgentMail, now: TimestampMs) -> Result<MailItem> {
    let sender = writable_session(c, mail.from)?;
    let recipient = writable_session(c, mail.to)?;
    if sender.root_id != recipient.root_id {
        return Err(StoreError::Invalid(
            "agent mail requires sessions in the same root tree".into(),
        ));
    }
    if mail.body.trim().is_empty() || mail.body.len() > 65_536 || mail.attachments.len() > 32 {
        return Err(StoreError::Invalid(
            "mail needs a nonempty body of at most 64KiB and at most 32 attachments".into(),
        ));
    }
    let existing: Option<String> = c
        .query_row(
            "SELECT record FROM mail WHERE id = ?1",
            [mail.id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        let existing: MailItem = serde_json::from_str(&existing)?;
        if existing.mail != *mail {
            return Err(StoreError::Conflict(
                "mail ID was already used with different content".into(),
            ));
        }
        emit(c, mail.to, Event::MailAccepted(existing.clone()), now)?;
        return Ok(existing);
    }
    if let Some(reply_to) = mail.reply_to {
        let original: MailItem = record(
            c,
            "SELECT record FROM mail WHERE id = ?1",
            reply_to.to_string(),
            "mail",
        )?;
        let participants_match = (original.mail.from == mail.from && original.mail.to == mail.to)
            || (original.mail.from == mail.to && original.mail.to == mail.from);
        if !participants_match {
            return Err(StoreError::Invalid(
                "reply must stay between the original participants".into(),
            ));
        }
    }
    let cursor = mailbox(c, mail.to)?;
    let item = MailItem {
        sequence: increment(cursor.accepted)?,
        mail: mail.clone(),
    };
    c.execute(
        "INSERT INTO mail(id,recipient,sender,sequence,reply_to,record) VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            mail.id.to_string(),
            mail.to.to_string(),
            mail.from.to_string(),
            sql_integer(item.sequence)?,
            mail.reply_to.map(|v| v.to_string()),
            json(&item)?
        ],
    )?;
    c.execute(
        "UPDATE mailbox_cursors SET accepted = ?1 WHERE session_id = ?2",
        params![sql_integer(item.sequence)?, mail.to.to_string()],
    )?;
    emit(c, mail.to, Event::MailAccepted(item.clone()), now)?;
    Ok(item)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RunStart {
    UserMessage,
    Automatic,
    /// A timer registered by a local tool on this branch, claimed in this transaction.
    Timer,
}

pub(super) fn begin_run(
    c: &Connection,
    id: RunId,
    session_id: SessionId,
    branch_id: BranchId,
    now: TimestampMs,
    start: RunStart,
) -> Result<Run> {
    let session = writable_session(c, session_id)?;
    agents::require_execution(c, session_id, branch_id)?;
    let branch = own_branch(c, session_id, branch_id)?;
    let imported = legacy_import::require_executable(c, &session, &branch)?;
    if imported && start == RunStart::Automatic {
        // Imported calls are history, never pending work. A timer, unlike
        // ordinary mail, requires a local run on this exact branch after
        // import. Neither timer registrations nor runs come from an export.
        return Err(StoreError::Conflict(
            "start imported history with a new user turn".into(),
        ));
    }
    if session.active_branch != branch_id {
        return Err(StoreError::Conflict(
            "run must own the selected branch".into(),
        ));
    }
    if live_run(c, session_id)?.is_some() {
        return Err(StoreError::Busy("session already has a live run".into()));
    }
    goals::require_settled_attempt(c, session_id)?;
    // An unattended wake cannot take a deferred user's place. An
    // answer-only run has its own admission and never drains the queue.
    if input_queue::workspace::waiting(c, branch_id)?
        && (start != RunStart::UserMessage || goals::has_active_goal(c, session_id)?)
    {
        return Err(StoreError::Conflict(
            "The parent has messages waiting for its working directory.".into(),
        ));
    }
    if session_has_unknown(c, session_id)? {
        return Err(StoreError::Conflict(
            "reconcile unknown tool outcomes before starting another run".into(),
        ));
    }
    // A turn of its own replaces the work turn a busy answer run owed it.
    agents::turns::clear_owed_turn(c, session_id)?;
    // A standalone timer retires itself at claim. A named wake can
    // start its own turn while that separate timer is still counting.
    if start != RunStart::Timer {
        agents::turns::retire_timer(c, session_id)?;
    }
    insert_run(c, id, session_id, branch_id, now)
}

/// Begin a run for a one-turn answer run, which may execute where work may
/// not: under a paused ancestor, for a paused or finished agent, or with an
/// earlier unknown outcome.
pub(super) fn begin_answer_run(
    c: &Connection,
    id: RunId,
    session_id: SessionId,
    branch_id: BranchId,
    now: TimestampMs,
) -> Result<Run> {
    let session = writable_session(c, session_id)?;
    let branch = own_branch(c, session_id, branch_id)?;
    if legacy_import::require_executable(c, &session, &branch)? {
        return Err(StoreError::Conflict(
            "start imported history with a new user turn".into(),
        ));
    }
    if session.active_branch != branch_id {
        return Err(StoreError::Conflict(
            "run must own the selected branch".into(),
        ));
    }
    if live_run(c, session_id)?.is_some() {
        return Err(StoreError::Busy("session already has a live run".into()));
    }
    insert_run(c, id, session_id, branch_id, now)
}

fn insert_run(
    c: &Connection,
    id: RunId,
    session_id: SessionId,
    branch_id: BranchId,
    now: TimestampMs,
) -> Result<Run> {
    unused(c, "runs", &id.to_string())?;
    let run = Run {
        id,
        session_id,
        branch_id,
        epoch: 1,
        state: RunState::Running,
        reason: None,
        pause_requested: false,
        pause_reason: None,
        final_response: None,
        attempt_started_at: Some(now),
        model_retry: None,
    };
    c.execute(
        "INSERT INTO runs(id,session_id,branch_id,epoch,state,record) VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            id.to_string(),
            session_id.to_string(),
            branch_id.to_string(),
            sql_integer(run.epoch)?,
            run_state(run.state),
            json(&run)?
        ],
    )?;
    emit(c, session_id, Event::RunChanged(run.clone()), now)?;
    Ok(run)
}

/// The syntax every stored or override directory must have. Whether it
/// exists is the runtime's check, made before it sends the command.
pub(super) fn check_cwd(cwd: &str) -> Result<()> {
    if !Path::new(cwd).is_absolute() || cwd.len() > 16_384 || cwd.contains('\0') {
        return Err(StoreError::Invalid(
            "session cwd must be an absolute bounded path".into(),
        ));
    }
    Ok(())
}

/// Move a run to `state` with `SetRunState` semantics: the pause and stop
/// overrides, the epoch fence and unknown tool outcomes when leaving
/// `Running`/`Waiting`, the model-retry stamping rule, and the change event.
pub(super) fn transition_run(
    c: &Connection,
    run: &mut Run,
    state: RunState,
    reason: Option<String>,
    now: TimestampMs,
) -> Result<()> {
    if run.state.is_terminal() {
        return Err(StoreError::Conflict(
            "terminal runs cannot be changed".into(),
        ));
    }
    // The pause request can commit after an executor's last check but
    // before completion. Preserve the user's durable intent atomically.
    let paused_completion = state == RunState::Completed && run.pause_requested;
    let stopped = run.pause_requested
        && run.pause_reason.as_deref() == Some("user_requested_stop")
        && matches!(
            state,
            RunState::Paused | RunState::Blocked | RunState::Interrupted | RunState::Completed
        );
    let state = if paused_completion || stopped {
        RunState::Paused
    } else {
        state
    };
    if matches!(state, RunState::Running | RunState::Waiting)
        && !matches!(run.state, RunState::Running | RunState::Waiting)
    {
        return Err(StoreError::Conflict(
            "use resume_run to obtain a fresh executor epoch".into(),
        ));
    }
    if state == RunState::Completed && has_unsettled(c, run.id)? {
        return Err(StoreError::Conflict(
            "cannot complete a run with unsettled tool invocations".into(),
        ));
    }
    let leaving = !matches!(state, RunState::Running | RunState::Waiting);
    if matches!(
        state,
        RunState::Paused | RunState::Cancelled | RunState::Blocked
    ) {
        agents::turns::retire_timer(c, run.session_id)?;
    }
    if leaving {
        mark_started_unknown(c, run, now)?;
        run.epoch = increment(run.epoch)?;
    }
    run.state = state;
    run.reason = if stopped {
        run.pause_reason.clone()
    } else if paused_completion {
        Some("user requested pause".into())
    } else {
        reason
    };
    if leaving {
        model_retry::stamp(run);
    }
    put_run(c, run)?;
    emit(c, run.session_id, Event::RunChanged(run.clone()), now)?;
    if leaving {
        user_shell::publish_ready(c, run.branch_id, now)?;
    }
    Ok(())
}

fn validate_name(name: &str, empty_allowed: bool) -> Result<()> {
    if name.len() > 1024
        || name.chars().any(char::is_control)
        || (!empty_allowed && name.trim().is_empty())
    {
        return Err(StoreError::Invalid(
            "session name must be a nonempty bounded single line".into(),
        ));
    }
    Ok(())
}
pub(super) fn revision(actual: u64, expected: u64) -> Result<()> {
    if actual != expected {
        return Err(StoreError::Conflict(format!(
            "expected revision {expected}, current revision is {actual}"
        )));
    }
    Ok(())
}
pub(super) fn unused(c: &Connection, table: &str, id: &str) -> Result<()> {
    let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id = ?1)");
    if c.query_row(&sql, [id], |r| r.get::<_, bool>(0))? {
        return Err(StoreError::Conflict(format!(
            "identifier already exists in {table}"
        )));
    }
    Ok(())
}
pub(super) fn writable_session(c: &Connection, id: SessionId) -> Result<Session> {
    let session = session(c, id)?;
    if session.archived {
        return Err(StoreError::Conflict("session is archived".into()));
    }
    Ok(session)
}
pub(super) fn own_branch(c: &Connection, session_id: SessionId, id: BranchId) -> Result<Branch> {
    let branch = branch(c, id)?;
    if branch.session_id != session_id {
        return Err(StoreError::Invalid(
            "branch belongs to another session".into(),
        ));
    }
    Ok(branch)
}
pub(super) fn own_node(
    c: &Connection,
    session_id: SessionId,
    id: NodeId,
) -> Result<ConversationNode> {
    let node = node(c, id)?;
    if node.session_id != session_id {
        return Err(StoreError::Invalid(
            "node belongs to another session".into(),
        ));
    }
    Ok(node)
}
pub(super) fn insert_branch(c: &Connection, branch: &Branch) -> Result<()> {
    c.execute(
        "INSERT INTO branches(id,session_id,head,context_revision,record) VALUES (?1,?2,?3,?4,?5)",
        params![
            branch.id.to_string(),
            branch.session_id.to_string(),
            branch.head.map(|v| v.to_string()),
            sql_integer(branch.context_revision)?,
            json(branch)?
        ],
    )?;
    Ok(())
}
/// Append a validated node and update the journal, branch, and session together.
pub(super) fn append_node(
    c: &Connection,
    session: &mut Session,
    branch: &mut Branch,
    node: &ConversationNode,
) -> Result<()> {
    c.execute(
        "INSERT INTO nodes(id,session_id,branch_id,parent_id,record) VALUES (?1,?2,?3,?4,?5)",
        params![
            node.id.to_string(),
            session.id.to_string(),
            branch.id.to_string(),
            node.parent.map(|v| v.to_string()),
            json(node)?
        ],
    )?;
    branch.head = Some(node.id);
    branch.context_revision = increment(branch.context_revision)?;
    put_branch(c, branch)?;
    session.updated_at = session.updated_at.max(node.created_at);
    put_session(c, session)?;
    emit(
        c,
        session.id,
        Event::NodeAppended {
            node: node.clone(),
            context_revision: branch.context_revision,
        },
        node.created_at,
    )?;
    Ok(())
}

/// Rules every journaled content block obeys. Native appends and imported
/// records both apply them, so an import accepts only content that could
/// have been appended.
pub(crate) fn validate_content(payload: &NodePayload) -> Result<()> {
    let content = match payload {
        NodePayload::Message(message) => message.content.as_slice(),
        NodePayload::InterruptedAssistant { content, .. }
        | NodePayload::CustomMessage { content, .. } => content.as_slice(),
        NodePayload::ContextEdit { replacement, .. } => replacement.as_deref().unwrap_or_default(),
        _ => &[],
    };
    for block in content {
        let invalid = |message: &str| Err(StoreError::Invalid(message.into()));
        match block {
            ContentBlock::TextBlob {
                source, preview, ..
            } if source.media_type != "text/plain"
                || preview.len() > MAX_TEXT_BLOB_PREVIEW_BYTES =>
            {
                return invalid("text blob requires text/plain and a bounded display preview");
            }
            ContentBlock::TextBlob {
                kind: TextBlobKind::Text,
                seal: Some(_),
                ..
            } => return invalid("a reasoning seal belongs to a thinking block"),
            ContentBlock::Skill { source, .. }
                if source.media_type != "text/markdown"
                    || source.byte_length > MAX_SKILL_BODY_BYTES as u64 =>
            {
                return invalid("loaded skill requires text/markdown and at most 2MiB");
            }
            _ => {}
        }
        if let Some(seal) = block.seal() {
            if seal.byte_length() > MAX_SEAL_PAYLOAD_BYTES {
                return invalid("a reasoning seal exceeds its size limit");
            }
            // An unreadable seal keeps nothing, not even its endpoint key.
            if seal.is_readable()
                && !(seal.endpoint.len() == 16
                    && seal
                        .endpoint
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
            {
                return invalid("a reasoning seal needs a 16-digit lowercase hex endpoint key");
            }
        }
    }
    Ok(())
}

/// The system sections of a record that are stored as blobs: a system
/// patch's and a compaction checkpoint's.
pub(crate) fn section_blobs(payload: &NodePayload) -> impl Iterator<Item = &BlobRef> {
    let patch = match payload {
        NodePayload::SystemPatch(patch) => Some(patch),
        NodePayload::Compaction {
            system_checkpoint, ..
        } => Some(system_checkpoint),
        _ => None,
    };
    patch
        .into_iter()
        .flat_map(|patch| &patch.sections)
        .filter_map(|(_, text)| text.as_ref()?.blob())
}

fn validate_node(c: &Connection, branch: &Branch, payload: &NodePayload) -> Result<()> {
    validate_content(payload)?;
    if section_blobs(payload).any(|blob| {
        blob.media_type != SECTION_MEDIA_TYPE || blob.byte_length > MAX_SECTION_BLOB_BYTES as u64
    }) {
        return Err(StoreError::Invalid(format!(
            "a system section stored as a blob requires {SECTION_MEDIA_TYPE} and at most {} MiB",
            MAX_SECTION_BLOB_BYTES >> 20
        )));
    }
    match payload {
        NodePayload::InterruptedAssistant {
            run_id,
            content,
            failure,
            ..
        } => {
            if let Some(failure) = failure {
                model_retry::validate_failure(failure)?;
            }
            let run = run(c, *run_id)?;
            if run.session_id != branch.session_id || run.branch_id != branch.id {
                return Err(StoreError::Invalid(
                    "interrupted response belongs to a different run branch".into(),
                ));
            }
            if content.iter().any(|block| {
                !matches!(
                    block,
                    ContentBlock::Text { .. }
                        | ContentBlock::Thinking { .. }
                        | ContentBlock::TextBlob { .. }
                        | ContentBlock::Resource { .. }
                )
            }) {
                return Err(StoreError::Invalid(
                    "interrupted response content must be non-executable diagnostics".into(),
                ));
            }
        }
        NodePayload::ContextEdit { target, .. } => {
            if !is_ancestor(c, branch.session_id, branch.head, *target)? {
                return Err(StoreError::Invalid(
                    "context edit target must be on the current branch".into(),
                ));
            }
            let target = own_node(c, branch.session_id, *target)?;
            if !matches!(
                target.payload,
                NodePayload::Message(Message {
                    role: Role::User | Role::Assistant | Role::Tool,
                    ..
                }) | NodePayload::CustomMessage { .. }
            ) {
                return Err(StoreError::Invalid(
                    "context edits can only target conversational messages".into(),
                ));
            }
        }
        NodePayload::Compaction {
            source_revision,
            first_kept,
            ..
        } => {
            revision(branch.context_revision, *source_revision)?;
            if let Some(target) = first_kept
                && !is_ancestor(c, branch.session_id, branch.head, *target)?
            {
                return Err(StoreError::Invalid(
                    "compaction boundary must be on the current branch".into(),
                ));
            }
        }
        NodePayload::BranchSummary { from, .. } => {
            own_node(c, branch.session_id, *from)?;
        }
        _ => {}
    }
    Ok(())
}
pub(super) fn live_run(c: &Connection, id: SessionId) -> Result<Option<Run>> {
    let record: Option<String> = c
        .prepare_cached(
            "SELECT record FROM runs WHERE session_id = ?1 AND state NOT IN ('completed','cancelled')",
        )?
        .query_row([id.to_string()], |r| r.get(0))
        .optional()?;
    record
        .map(|value| Ok(serde_json::from_str(&value)?))
        .transpose()
}
fn matching_run(c: &Connection, lease: RunLease) -> Result<Run> {
    let run = run(c, lease.run_id)?;
    if run.epoch != lease.epoch {
        return Err(StoreError::Conflict(
            "executor lease has been fenced".into(),
        ));
    }
    Ok(run)
}
pub(super) fn executing_run(c: &Connection, lease: RunLease, allow_waiting: bool) -> Result<Run> {
    let run = matching_run(c, lease)?;
    if run.state != RunState::Running && !(allow_waiting && run.state == RunState::Waiting) {
        return Err(StoreError::Conflict(
            "run does not authorize executor writes in its current state".into(),
        ));
    }
    if session(c, run.session_id)?.active_branch != run.branch_id {
        return Err(StoreError::Conflict(
            "executor no longer owns the selected branch".into(),
        ));
    }
    Ok(run)
}
fn actor(
    c: &Connection,
    id: SessionId,
    lease: Option<RunLease>,
    waiting: bool,
    target_branch: Option<BranchId>,
) -> Result<()> {
    if let Some(lease) = lease {
        let run = executing_run(c, lease, waiting)?;
        if run.session_id != id || target_branch.is_some_and(|branch| run.branch_id != branch) {
            return Err(StoreError::Conflict(
                "executor lease belongs to another session or branch".into(),
            ));
        }
    } else if live_run(c, id)?.is_some() {
        return Err(StoreError::Busy(
            "session is owned by a run; an executor lease is required".into(),
        ));
    }
    Ok(())
}
fn own_tool(c: &Connection, lease: RunLease, id: ToolInvocationId) -> Result<ToolInvocation> {
    let tool = tool(c, id)?;
    if tool.run_id != lease.run_id {
        return Err(StoreError::Conflict(
            "invocation belongs to another run".into(),
        ));
    }
    Ok(tool)
}
pub(super) fn has_unsettled(c: &Connection, id: RunId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM tools WHERE run_id = ?1 AND state != 'settled')",
        [id.to_string()],
        |r| r.get(0),
    )?)
}
pub(super) fn has_unknown(c: &Connection, id: RunId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM tools WHERE run_id = ?1 AND state = 'outcome_unknown')",
        [id.to_string()],
        |r| r.get(0),
    )?)
}
pub(super) fn session_has_unknown(c: &Connection, id: SessionId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM tools WHERE session_id = ?1 AND state = 'outcome_unknown')",
        [id.to_string()],
        |r| r.get(0),
    )?)
}
/// Fence the run's started tools, before its epoch advances. An agent
/// coordination call settles from its receipt, or as not applied without one,
/// because its effect commits atomically. A read-only tool has no effect to
/// reconcile, so it settles as interrupted. Any other tool's outcome is
/// unknown. Returns whether any tool was started.
pub(super) fn mark_started_unknown(c: &Connection, run: &Run, now: TimestampMs) -> Result<bool> {
    let settled = agents::recovery::recover_known_tools(c, run, now)?;
    let mut stmt =
        c.prepare("SELECT id FROM tools WHERE run_id = ?1 AND state = 'started' ORDER BY id")?;
    let ids = stmt
        .query_map([run.id.to_string()], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let changed = settled || !ids.is_empty();
    for id in ids {
        let id = id
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid tool invocation ID".into()))?;
        let mut tool = tool(c, id)?;
        if tool.effect == EffectKind::ReadOnly {
            tool.state = ToolState::Settled;
            tool.outcome = Some(ToolOutcome {
                content: vec![ContentBlock::text(INTERRUPTED_READ_ONLY)],
                is_error: true,
                structured_content: serde_json::Value::Null,
            });
        } else if let Some(job) = agents::jobs::job_of_tool(c, id)? {
            // The call detached just before the stop: its command runs on as
            // a job, which recovery re-attaches or reports lost.
            tool.state = ToolState::Settled;
            tool.outcome = Some(detached_outcome(&job));
        } else {
            tool.state = ToolState::OutcomeUnknown;
        }
        put_tool(c, &tool)?;
        emit(c, tool.session_id, Event::ToolChanged(tool), now)?;
    }
    Ok(changed)
}

/// The provisional result of a call that detached into `job`, as the shell
/// gives it, with no output yet.
fn detached_outcome(job: &JobRecord) -> ToolOutcome {
    let shown = serde_json::json!({
        "status": "detached",
        "job": job.id,
        "pid": job.process.pid,
        "output_so_far": "",
        "note": JOB_DETACHED_NOTE,
    });
    let text = serde_json::to_string_pretty(&shown).unwrap_or_else(|_| shown.to_string());
    let mut structured_content = shown;
    structured_content["outcome_unknown"] = false.into();
    ToolOutcome {
        content: vec![ContentBlock::text(text)],
        is_error: false,
        structured_content,
    }
}

const INTERRUPTED_READ_ONLY: &str =
    "Interrupted before it finished. It has no side effects; run it again if needed.";
