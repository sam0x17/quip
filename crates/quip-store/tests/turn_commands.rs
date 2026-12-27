use quip_store::{CommandDisposition, Store, StoreError};
use quip_test_support::journal::TriggerFault;
use quip_types::*;
use rusqlite::Connection;
use serde_json::json;

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1000)
        .unwrap()
        .result
}

fn create(store: &mut Store, name: &str) -> Session {
    match execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/synthetic/project".into(),
            name: name.into(),
            environment: None,
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn turn_request(session: &Session, revision: Revision) -> CommandRequest {
    CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "run the synthetic task"),
        from_queue: None,
        supersede: None,
    })
}

fn as_run(result: &CommandResult) -> Run {
    match result {
        CommandResult::Run(run) => run.clone(),
        other => panic!("unexpected {other:?}"),
    }
}

fn begin(store: &mut Store, session: &Session) -> Run {
    let revision = store
        .get_branch(session.active_branch)
        .unwrap()
        .context_revision;
    as_run(
        &store
            .execute(&turn_request(session, revision), 1000)
            .unwrap()
            .result,
    )
}

fn state(store: &mut Store, run: &Run, state: RunState) -> Run {
    as_run(&execute(
        store,
        Command::SetRunState {
            lease: run.lease(),
            state,
            reason: Some("test transition".into()),
        },
    ))
}

fn prepare(store: &mut Store, run: &Run, call_id: &str) -> ToolInvocation {
    match execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id: ToolInvocationId::new(),
            call_id: call_id.into(),
            name: "synthetic".into(),
            arguments: json!({"never_executed": true}),
            effect: EffectKind::Mutating,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("unexpected {other:?}"),
    }
}

fn start(store: &mut Store, run: &Run, tool: &ToolInvocation) -> ToolInvocation {
    match execute(
        store,
        Command::StartTool {
            lease: run.lease(),
            id: tool.id,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("unexpected {other:?}"),
    }
}

fn outcome(text: &str) -> ToolOutcome {
    ToolOutcome {
        content: vec![ContentBlock::text(text)],
        is_error: false,
        structured_content: json!({"exit_code": 0, "machine_only": "not model context"}),
    }
}

fn settlement(run: &Run, tool: &ToolInvocation, revision: Revision) -> CommandRequest {
    CommandRequest::new(Command::SettleToolAndAppend {
        lease: run.lease(),
        id: tool.id,
        outcome: outcome("finished"),
        expected_revision: revision,
        node_id: NodeId::new(),
    })
}

fn assert_absent(db: &Connection, table: &str, id: impl ToString) {
    let count: i64 = db
        .query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE id = ?1"),
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0, "unexpected row in {table}");
}

fn blob() -> BlobRef {
    BlobRef {
        sha256: "a".repeat(64),
        byte_length: 12,
        media_type: "application/octet-stream".into(),
    }
}

#[test]
fn begin_turn_appends_user_and_replays_before_later_state_validation() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "turn");
    let mut request = turn_request(&session, 0);
    let Command::BeginTurn {
        user_node_id,
        message,
        ..
    } = &mut request.command
    else {
        unreachable!()
    };
    message.content.extend([
        ContentBlock::Image { source: blob() },
        ContentBlock::Resource {
            source: blob(),
            description: "attachment".into(),
        },
    ]);
    let node_id = *user_node_id;
    let expected_message = message.clone();
    let sequence = store.last_event_sequence().unwrap();
    assert_eq!(store.replay_command(&request).unwrap(), None);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);

    let accepted = store.execute_with_disposition(&request, 20).unwrap();
    assert_eq!(accepted.disposition, CommandDisposition::Applied);
    let run = as_run(&accepted.outcome.result);
    assert_eq!(run.state, RunState::Running);
    assert_eq!(run.session_id, session.id);
    assert_eq!(run.branch_id, session.active_branch);
    let branch = store.get_branch(session.active_branch).unwrap();
    assert_eq!(branch.head, Some(node_id));
    assert_eq!(branch.context_revision, 1);
    let nodes = store.read_branch(branch.id, None, 100).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].id, node_id);
    assert_eq!(nodes[0].parent, None);
    assert_eq!(nodes[0].created_at, 20);
    assert_eq!(nodes[0].payload, NodePayload::Message(expected_message));
    let events = store.read_events(sequence, 100).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event, Event::RunChanged(run.clone()));
    assert!(matches!(&events[1].event, Event::NodeAppended { node, .. } if node.id == node_id));

    let completed = state(&mut store, &run, RunState::Completed);
    let replacement = begin(&mut store, &session);
    let sequence = store.last_event_sequence().unwrap();
    assert_eq!(
        store.replay_command(&request).unwrap(),
        Some(accepted.outcome.clone())
    );
    let replay = store.execute_with_disposition(&request, 9999).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, accepted.outcome);
    assert_eq!(store.get_run(run.id).unwrap(), completed);
    assert_eq!(store.get_run(replacement.id).unwrap(), replacement);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    assert_eq!(store.read_branch(branch.id, None, 100).unwrap().len(), 2);

    let mut reused = request;
    if let Command::BeginTurn { message, .. } = &mut reused.command {
        message.content = vec![ContentBlock::text("different request")];
    }
    assert!(matches!(
        store.replay_command(&reused),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.execute(&reused, 30),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
}

#[test]
fn begin_turn_requires_user_content_selected_branch_and_no_live_run() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "validation");
    let mut invalid = vec![
        Message::text(Role::System, "system"),
        Message::text(Role::Assistant, "assistant"),
        Message::text(Role::Tool, "tool"),
    ];
    let mut message = Message::text(Role::User, "unsolicited result");
    message.tool_call_id = Some("call-id".into());
    invalid.push(message);
    for content in [
        ContentBlock::thinking("private"),
        ContentBlock::ToolCall {
            call_id: "call-id".into(),
            name: "synthetic".into(),
            arguments: json!({}),
            item: None,
        },
    ] {
        let mut message = Message::text(Role::User, "user");
        message.content.push(content);
        invalid.push(message);
    }
    let sequence = store.last_event_sequence().unwrap();
    for message in invalid {
        let mut request = turn_request(&session, 0);
        let Command::BeginTurn {
            id,
            message: actual,
            ..
        } = &mut request.command
        else {
            unreachable!()
        };
        let run_id = *id;
        *actual = message;
        assert!(matches!(
            store.execute(&request, 20),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            store.get_run(run_id),
            Err(StoreError::NotFound { .. })
        ));
        assert_eq!(store.replay_command(&request).unwrap(), None);
        assert_eq!(store.last_event_sequence().unwrap(), sequence);
    }
    assert_eq!(store.get_branch(session.active_branch).unwrap().head, None);

    let fork = BranchId::new();
    execute(
        &mut store,
        Command::ForkBranch {
            session_id: session.id,
            id: fork,
            from: None,
        },
    );
    let mut request = turn_request(&session, 0);
    if let Command::BeginTurn { branch_id, .. } = &mut request.command {
        *branch_id = fork;
    }
    let sequence = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.execute(&request, 21),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.get_branch(fork).unwrap().head, None);
    assert_eq!(store.replay_command(&request).unwrap(), None);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);

    let run = begin(&mut store, &session);
    let busy = turn_request(&session, 1);
    let sequence = store.last_event_sequence().unwrap();
    assert!(matches!(store.execute(&busy, 22), Err(StoreError::Busy(_))));
    assert_eq!(store.replay_command(&busy).unwrap(), None);
    assert_eq!(store.get_run(run.id).unwrap(), run);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
}

#[test]
fn stale_begin_turn_cas_rolls_back_run_node_and_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, "stale turn");
    execute(
        &mut store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: 0,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, "existing history")),
            lease: None,
            consume_mail: None,
        },
    );
    let mut request = turn_request(&session, 0);
    let Command::BeginTurn {
        id, user_node_id, ..
    } = request.command
    else {
        unreachable!()
    };
    let db = Connection::open(&path).unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    let session_before = store.get_session(session.id).unwrap();
    let sequence = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.execute(&request, 20),
        Err(StoreError::Conflict(_))
    ));
    assert_absent(&db, "runs", id);
    assert_absent(&db, "nodes", user_node_id);
    assert_absent(&db, "commands", request.id);
    assert_eq!(store.replay_command(&request).unwrap(), None);
    assert_eq!(store.get_branch(branch.id).unwrap(), branch);
    assert_eq!(store.get_session(session.id).unwrap(), session_before);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);

    if let Command::BeginTurn {
        expected_revision, ..
    } = &mut request.command
    {
        *expected_revision = 1;
    }
    let applied = store.execute_with_disposition(&request, 21).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    assert_eq!(as_run(&applied.outcome.result).id, id);
    assert_eq!(
        store.get_branch(branch.id).unwrap().head,
        Some(user_node_id)
    );
}

#[test]
fn begin_turn_receipt_failure_rolls_back_all_projections() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, "turn rollback");
    let request = turn_request(&session, 0);
    let Command::BeginTurn {
        id, user_node_id, ..
    } = request.command
    else {
        unreachable!()
    };
    let db = Connection::open(&path).unwrap();
    let fault = TriggerFault::fail_receipt(&path, request.id);
    let sequence = store.last_event_sequence().unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    assert!(matches!(
        store.execute(&request, 2000),
        Err(StoreError::Database(_))
    ));
    assert_absent(&db, "runs", id);
    assert_absent(&db, "nodes", user_node_id);
    assert_absent(&db, "commands", request.id);
    assert_eq!(store.replay_command(&request).unwrap(), None);
    assert_eq!(store.get_session(session.id).unwrap(), session);
    assert_eq!(store.get_branch(branch.id).unwrap(), branch);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    drop(fault);

    let applied = store.execute_with_disposition(&request, 2001).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    assert_eq!(as_run(&applied.outcome.result).id, id);
    assert_eq!(
        store.get_branch(branch.id).unwrap().head,
        Some(user_node_id)
    );
    assert_eq!(store.last_event_sequence().unwrap(), sequence + 2);
}

#[test]
fn waiting_settlement_links_exact_result_rejects_duplicates_and_replays() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "waiting result");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "call-42");
    start(&mut store, &run, &tool);
    let waiting = state(&mut store, &run, RunState::Waiting);
    let before = store.get_branch(session.active_branch).unwrap();
    let tool_outcome = ToolOutcome {
        content: vec![
            ContentBlock::text("command failed"),
            ContentBlock::Resource {
                source: blob(),
                description: "diagnostic artifact".into(),
            },
        ],
        is_error: true,
        structured_content: json!({"exit_code": 17, "machine_only": "private diagnostics"}),
    };
    let node_id = NodeId::new();
    let request = CommandRequest::new(Command::SettleToolAndAppend {
        lease: waiting.lease(),
        id: tool.id,
        outcome: tool_outcome.clone(),
        expected_revision: before.context_revision,
        node_id,
    });
    let applied = store.execute_with_disposition(&request, 20).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    let CommandResult::Node { node, branch } = &applied.outcome.result else {
        unreachable!()
    };
    assert_eq!(node.id, node_id);
    assert_eq!(node.parent, before.head);
    assert_eq!(node.session_id, session.id);
    assert_eq!(node.branch_id, before.id);
    assert_eq!(
        node.payload,
        NodePayload::Message(Message {
            role: Role::Tool,
            content: vec![
                ContentBlock::text("Tool reported an error:\n"),
                ContentBlock::text("command failed"),
                ContentBlock::Resource {
                    source: blob(),
                    description: "diagnostic artifact".into(),
                },
            ],
            tool_call_id: Some("call-42".into()),
            model: None,
            usage: None,
        })
    );
    assert_eq!(branch.context_revision, before.context_revision + 1);
    assert_eq!(branch.head, Some(node_id));
    let settled = store.get_tool(tool.id).unwrap();
    assert_eq!(settled.state, ToolState::Settled);
    assert_eq!(settled.outcome, Some(tool_outcome));
    assert_eq!(settled.result_node_id, Some(node_id));
    assert_eq!(store.get_run(run.id).unwrap(), waiting);

    // A fresh command with a current revision must not append the result twice.
    let mut duplicate = CommandRequest::new(request.command.clone());
    if let Command::SettleToolAndAppend {
        expected_revision,
        node_id,
        ..
    } = &mut duplicate.command
    {
        *expected_revision = branch.context_revision;
        *node_id = NodeId::new();
    }
    let sequence = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.execute(&duplicate, 21),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.replay_command(&duplicate).unwrap(), None);
    assert_eq!(store.get_branch(branch.id).unwrap(), *branch);
    assert_eq!(store.get_tool(tool.id).unwrap(), settled);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);

    state(&mut store, &waiting, RunState::Completed);
    let replacement = begin(&mut store, &session);
    let sequence = store.last_event_sequence().unwrap();
    let replay = store.execute_with_disposition(&request, 9999).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, applied.outcome);
    assert_eq!(
        store.replay_command(&request).unwrap(),
        Some(applied.outcome)
    );
    assert_eq!(store.get_run(replacement.id).unwrap(), replacement);
    assert_eq!(store.get_tool(tool.id).unwrap(), settled);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
}

#[test]
fn stale_settlement_cas_rolls_back_outcome_node_and_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, "stale settlement");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "call");
    let started = start(&mut store, &run, &tool);
    let mut request = settlement(&run, &tool, 0);
    let Command::SettleToolAndAppend { node_id, .. } = request.command else {
        unreachable!()
    };
    let db = Connection::open(&path).unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    let sequence = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.execute(&request, 20),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.get_tool(tool.id).unwrap(), started);
    assert_eq!(store.get_branch(branch.id).unwrap(), branch);
    assert_eq!(store.get_run(run.id).unwrap(), run);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    assert_absent(&db, "nodes", node_id);
    assert_absent(&db, "commands", request.id);
    assert_eq!(store.replay_command(&request).unwrap(), None);

    if let Command::SettleToolAndAppend {
        expected_revision, ..
    } = &mut request.command
    {
        *expected_revision = branch.context_revision;
    }
    let applied = store.execute_with_disposition(&request, 21).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    assert_eq!(
        store.get_tool(tool.id).unwrap().result_node_id,
        Some(node_id)
    );
    assert_eq!(store.get_branch(branch.id).unwrap().head, Some(node_id));
}

#[test]
fn settlement_receipt_failure_rolls_back_outcome_and_result_link() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, "settlement rollback");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "call");
    let started = start(&mut store, &run, &tool);
    let request = settlement(&run, &tool, 1);
    let Command::SettleToolAndAppend { node_id, .. } = request.command else {
        unreachable!()
    };
    let db = Connection::open(&path).unwrap();
    let fault = TriggerFault::fail_receipt(&path, request.id);
    let branch = store.get_branch(session.active_branch).unwrap();
    let session_before = store.get_session(session.id).unwrap();
    let sequence = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.execute(&request, 2000),
        Err(StoreError::Database(_))
    ));
    assert_eq!(store.get_tool(tool.id).unwrap(), started);
    assert_eq!(store.get_branch(branch.id).unwrap(), branch);
    assert_eq!(store.get_session(session.id).unwrap(), session_before);
    assert_eq!(store.get_run(run.id).unwrap(), run);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    assert_absent(&db, "nodes", node_id);
    assert_absent(&db, "commands", request.id);
    assert_eq!(store.replay_command(&request).unwrap(), None);
    drop(fault);

    let applied = store.execute_with_disposition(&request, 2001).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    drop(store);
    let store = Store::open(&path).unwrap();
    let settled = store.get_tool(tool.id).unwrap();
    assert_eq!(settled.state, ToolState::Settled);
    assert_eq!(settled.outcome, Some(outcome("finished")));
    assert_eq!(settled.result_node_id, Some(node_id));
    assert_eq!(store.get_branch(branch.id).unwrap().head, Some(node_id));
    assert_eq!(
        store.replay_command(&request).unwrap(),
        Some(applied.outcome)
    );
}

#[test]
fn standalone_settlement_repair_requires_the_exact_durable_outcome() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "settlement repair");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "call");
    let mut legacy = serde_json::to_value(&tool).unwrap();
    legacy.as_object_mut().unwrap().remove("result_node_id");
    assert_eq!(
        serde_json::from_value::<ToolInvocation>(legacy).unwrap(),
        tool
    );
    start(&mut store, &run, &tool);
    execute(
        &mut store,
        Command::SettleTool {
            lease: run.lease(),
            id: tool.id,
            outcome: outcome("finished"),
        },
    );
    let settled = store.get_tool(tool.id).unwrap();
    assert_eq!(settled.result_node_id, None);
    let branch = store.get_branch(session.active_branch).unwrap();
    let sequence = store.last_event_sequence().unwrap();
    let mut different_metadata = outcome("finished");
    different_metadata.structured_content["exit_code"] = json!(1);
    let mut different_error = outcome("finished");
    different_error.is_error = true;
    for wrong in [
        different_metadata,
        different_error,
        outcome("changed content"),
    ] {
        let mut request = settlement(&run, &tool, branch.context_revision);
        if let Command::SettleToolAndAppend { outcome, .. } = &mut request.command {
            *outcome = wrong;
        }
        assert!(matches!(
            store.execute(&request, 20),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(store.get_tool(tool.id).unwrap(), settled);
        assert_eq!(store.get_branch(branch.id).unwrap(), branch);
        assert_eq!(store.replay_command(&request).unwrap(), None);
        assert_eq!(store.last_event_sequence().unwrap(), sequence);
    }
    let request = settlement(&run, &tool, branch.context_revision);
    let applied = store.execute_with_disposition(&request, 21).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    let CommandResult::Node { node, .. } = applied.outcome.result else {
        unreachable!()
    };
    assert_eq!(
        node.payload,
        NodePayload::Message(Message {
            role: Role::Tool,
            content: vec![ContentBlock::text("finished")],
            tool_call_id: Some(tool.call_id),
            model: None,
            usage: None,
        })
    );
    let repaired = store.get_tool(tool.id).unwrap();
    assert_eq!(repaired.outcome, settled.outcome);
    assert_eq!(repaired.result_node_id, Some(node.id));
}

#[test]
fn settlement_and_uncertainty_require_the_owning_run_and_current_lease() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "owner");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "call");
    let started = start(&mut store, &run, &tool);
    let foreign_session = create(&mut store, "foreign owner");
    let foreign_run = begin(&mut store, &foreign_session);
    let branch = store.get_branch(session.active_branch).unwrap();
    let sequence = store.last_event_sequence().unwrap();
    for lease in [
        foreign_run.lease(),
        RunLease {
            run_id: run.id,
            epoch: run.epoch - 1,
        },
    ] {
        for command in [
            Command::SettleToolAndAppend {
                lease,
                id: tool.id,
                outcome: outcome("finished"),
                expected_revision: branch.context_revision,
                node_id: NodeId::new(),
            },
            Command::MarkToolUncertain {
                lease,
                id: tool.id,
                reason: "uncertain".into(),
            },
        ] {
            let request = CommandRequest::new(command);
            assert!(matches!(
                store.execute(&request, 20),
                Err(StoreError::Conflict(_))
            ));
            assert_eq!(store.replay_command(&request).unwrap(), None);
        }
    }
    assert_eq!(store.get_tool(tool.id).unwrap(), started);
    assert_eq!(store.get_run(run.id).unwrap(), run);
    assert_eq!(store.get_run(foreign_run.id).unwrap(), foreign_run);
    assert_eq!(store.get_branch(branch.id).unwrap(), branch);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
}

#[test]
fn uncertainty_fences_started_siblings_and_blocks_replacement_until_reconciled() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "uncertain siblings");
    let run = begin(&mut store, &session);
    let first = prepare(&mut store, &run, "first");
    let sibling = prepare(&mut store, &run, "sibling");
    let prepared = prepare(&mut store, &run, "prepared");
    let settled = prepare(&mut store, &run, "settled");
    for command in [
        Command::MarkToolUncertain {
            lease: run.lease(),
            id: prepared.id,
            reason: "not started".into(),
        },
        settlement(&run, &prepared, 1).command,
    ] {
        assert!(matches!(
            store.execute(&CommandRequest::new(command), 20),
            Err(StoreError::Conflict(_))
        ));
    }
    let start_request = CommandRequest::new(Command::StartTool {
        lease: run.lease(),
        id: first.id,
    });
    let start_receipt = store.execute_with_disposition(&start_request, 21).unwrap();
    assert_eq!(start_receipt.disposition, CommandDisposition::Applied);
    start(&mut store, &run, &sibling);
    start(&mut store, &run, &settled);
    execute(
        &mut store,
        Command::SettleTool {
            lease: run.lease(),
            id: settled.id,
            outcome: outcome("already done"),
        },
    );
    let settled_before = store.get_tool(settled.id).unwrap();
    let foreign_session = create(&mut store, "separate executor");
    let foreign_run = begin(&mut store, &foreign_session);
    let foreign_tool = prepare(&mut store, &foreign_run, "foreign");
    let foreign_started = start(&mut store, &foreign_run, &foreign_tool);
    let waiting = state(&mut store, &run, RunState::Waiting);
    let request = CommandRequest::new(Command::MarkToolUncertain {
        lease: waiting.lease(),
        id: first.id,
        reason: "transport closed before outcome was known".into(),
    });
    let applied = store.execute_with_disposition(&request, 22).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    let blocked = as_run(&applied.outcome.result);
    assert_eq!(blocked.state, RunState::Blocked);
    assert!(blocked.epoch > waiting.epoch);
    assert_eq!(
        blocked.reason.as_deref(),
        Some("transport closed before outcome was known")
    );
    for tool in [&first, &sibling] {
        let unknown = store.get_tool(tool.id).unwrap();
        assert_eq!(unknown.state, ToolState::OutcomeUnknown);
        assert_eq!(unknown.outcome, None);
        assert_eq!(unknown.result_node_id, None);
    }
    assert_eq!(store.get_tool(prepared.id).unwrap(), prepared);
    assert_eq!(store.get_tool(settled.id).unwrap(), settled_before);
    assert_eq!(store.get_tool(foreign_tool.id).unwrap(), foreign_started);
    assert_eq!(store.get_run(foreign_run.id).unwrap(), foreign_run);

    let sequence = store.last_event_sequence().unwrap();
    for lease in [waiting.lease(), blocked.lease()] {
        for tool in [&first, &sibling] {
            for command in [
                Command::StartTool { lease, id: tool.id },
                Command::SettleToolAndAppend {
                    lease,
                    id: tool.id,
                    outcome: outcome("late result"),
                    expected_revision: 1,
                    node_id: NodeId::new(),
                },
            ] {
                let retry = CommandRequest::new(command);
                assert!(matches!(
                    store.execute(&retry, 23),
                    Err(StoreError::Conflict(_))
                ));
                assert_eq!(store.replay_command(&retry).unwrap(), None);
            }
        }
    }
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: blocked.id,
                expected_epoch: blocked.epoch,
            }),
            23
        ),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), sequence);

    // Remove the live owner so unknown effects are what prevent replacement.
    let cancelled = state(&mut store, &blocked, RunState::Cancelled);
    let replacement_request = turn_request(&session, 1);
    assert!(matches!(
        store.execute(&replacement_request, 24),
        Err(StoreError::Conflict(_))
    ));
    execute(
        &mut store,
        Command::ReconcileTool {
            id: first.id,
            outcome: outcome("reconciled first"),
        },
    );
    assert!(matches!(
        store.execute(&replacement_request, 25),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.replay_command(&replacement_request).unwrap(), None);
    assert_eq!(
        store
            .get_branch(session.active_branch)
            .unwrap()
            .context_revision,
        1
    );
    execute(
        &mut store,
        Command::ReconcileTool {
            id: sibling.id,
            outcome: outcome("reconciled sibling"),
        },
    );
    let replacement = store
        .execute_with_disposition(&replacement_request, 26)
        .unwrap();
    assert_eq!(replacement.disposition, CommandDisposition::Applied);
    let replacement_run = as_run(&replacement.outcome.result);
    assert_eq!(store.get_tool(prepared.id).unwrap(), prepared);

    let sequence = store.last_event_sequence().unwrap();
    let replay = store.execute_with_disposition(&request, 9999).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, applied.outcome);
    let start_replay = store
        .execute_with_disposition(&start_request, 9999)
        .unwrap();
    assert_eq!(start_replay.disposition, CommandDisposition::Replayed);
    assert_eq!(start_replay.outcome, start_receipt.outcome);
    assert_eq!(store.get_run(run.id).unwrap(), cancelled);
    assert_eq!(store.get_run(replacement_run.id).unwrap(), replacement_run);
    assert_eq!(store.get_tool(first.id).unwrap().state, ToolState::Settled);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
}

#[test]
fn interrupted_history_requires_own_lease_and_preserves_only_safe_diagnostics() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "interrupted history");
    let fork = BranchId::new();
    execute(
        &mut store,
        Command::ForkBranch {
            session_id: session.id,
            id: fork,
            from: None,
        },
    );
    let run = begin(&mut store, &session);
    let foreign_session = create(&mut store, "foreign history");
    let foreign_run = begin(&mut store, &foreign_session);
    let payload = NodePayload::InterruptedAssistant {
        run_id: run.id,
        content: vec![
            ContentBlock::text("partial answer"),
            ContentBlock::thinking("partial reasoning"),
            ContentBlock::Resource {
                source: blob(),
                description: "provider diagnostic".into(),
            },
        ],
        model: Some("synthetic-model".into()),
        usage: Some(TokenUsage {
            input: 12,
            output: 3,
            cache_read: 7,
            cache_write: 2,
            generation: Some(Box::new(GenerationSample {
                backend: "oMLX".into(),
                effort: Some("high".into()),
                context_tokens: 65_536,
                // Even a transferred partial response with a timing cannot
                // contribute to the completed-reply speed.
                decode_us: Some(10_000),
                first_output_ms: None,
                thinking_finished_at: None,
                hardware: None,
            })),
        }),
        reason: "provider stream ended unexpectedly".into(),
        partial_response: json!({
            "tool_calls": [{"id": "incomplete", "name": "never_execute", "arguments": "{\"path\":"}],
            "provider": {"opaque": [null, 17, {"type": "tool_call", "extra": true}]},
        }),
        failure: None,
    };
    let make_request = || {
        CommandRequest::new(Command::AppendNode {
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: 1,
            id: NodeId::new(),
            payload: payload.clone(),
            lease: Some(run.lease()),
            consume_mail: None,
        })
    };
    let mut invalid = Vec::new();
    for content in [
        ContentBlock::Image { source: blob() },
        ContentBlock::ToolCall {
            call_id: "call".into(),
            name: "never_execute".into(),
            arguments: json!({}),
            item: None,
        },
    ] {
        let mut request = make_request();
        if let Command::AppendNode {
            payload:
                NodePayload::InterruptedAssistant {
                    content: blocks, ..
                },
            ..
        } = &mut request.command
        {
            blocks.push(content);
        }
        invalid.push((request, ErrorCode::InvalidRequest));
    }
    let mut wrong_run = make_request();
    if let Command::AppendNode {
        payload: NodePayload::InterruptedAssistant { run_id, .. },
        ..
    } = &mut wrong_run.command
    {
        *run_id = foreign_run.id;
    }
    invalid.push((wrong_run, ErrorCode::InvalidRequest));
    for (lease, error) in [
        (None, ErrorCode::Busy),
        (Some(foreign_run.lease()), ErrorCode::Conflict),
        (
            Some(RunLease {
                run_id: run.id,
                epoch: run.epoch - 1,
            }),
            ErrorCode::Conflict,
        ),
    ] {
        let mut request = make_request();
        if let Command::AppendNode { lease: actual, .. } = &mut request.command {
            *actual = lease;
        }
        invalid.push((request, error));
    }
    let mut wrong_branch = make_request();
    if let Command::AppendNode {
        branch_id,
        expected_revision,
        ..
    } = &mut wrong_branch.command
    {
        *branch_id = fork;
        *expected_revision = 0;
    }
    invalid.push((wrong_branch, ErrorCode::Conflict));
    let mut wrong_session = make_request();
    if let Command::AppendNode {
        session_id,
        branch_id,
        ..
    } = &mut wrong_session.command
    {
        *session_id = foreign_session.id;
        *branch_id = foreign_session.active_branch;
    }
    invalid.push((wrong_session, ErrorCode::Conflict));
    let sequence = store.last_event_sequence().unwrap();
    for (request, expected_error) in invalid {
        assert_eq!(
            store.execute(&request, 20).unwrap_err().code(),
            expected_error
        );
        assert_eq!(store.replay_command(&request).unwrap(), None);
        assert_eq!(store.last_event_sequence().unwrap(), sequence);
    }
    assert_eq!(store.get_branch(fork).unwrap().head, None);
    assert_eq!(
        store
            .get_branch(session.active_branch)
            .unwrap()
            .context_revision,
        1
    );
    assert_eq!(
        store
            .get_branch(foreign_session.active_branch)
            .unwrap()
            .context_revision,
        1
    );

    let request = make_request();
    let accepted = store.execute_with_disposition(&request, 21).unwrap();
    assert_eq!(accepted.disposition, CommandDisposition::Applied);
    let CommandResult::Node { node, .. } = &accepted.outcome.result else {
        unreachable!()
    };
    assert_eq!(node.payload, payload);
    assert_eq!(
        store.read_branch(session.active_branch, None, 100).unwrap()[0],
        *node
    );
    execute(
        &mut store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: 2,
            id: NodeId::new(),
            payload: NodePayload::InterruptedAssistant {
                run_id: run.id,
                content: vec![ContentBlock::text("tool requires reconciliation")],
                model: None,
                usage: None,
                reason: "tool effect requires reconciliation".into(),
                partial_response: json!({"kind":"tool_uncertainty","tool_id":ToolInvocationId::new()}),
                failure: None,
            },
            lease: Some(run.lease()),
            consume_mail: None,
        },
    );
    let stats = store
        .session_stats(session.id, &quip_store::BlobStore::in_memory())
        .unwrap();
    assert_eq!(
        (
            stats.total_messages,
            stats.assistant_messages,
            stats.tool_calls
        ),
        (2, 1, 1)
    );
    assert_eq!(
        (
            stats.usage.input,
            stats.usage.cache_read,
            stats.usage.cache_write
        ),
        (12, 7, 2)
    );
    let [row] = stats.by_model.as_slice() else {
        panic!("expected only the interrupted reply")
    };
    assert_eq!(row.model.as_deref(), Some("synthetic-model"));
    assert_eq!(row.backend.as_deref(), Some("oMLX"));
    assert_eq!(row.context_tokens, Some(65_536));
    assert_eq!(row.usage, stats.usage);
    assert_eq!((row.requests, row.speed.samples), (1, 0));
    let paused = state(&mut store, &run, RunState::Paused);
    for lease in [run.lease(), paused.lease()] {
        let mut late = make_request();
        if let Command::AppendNode {
            lease: actual,
            expected_revision,
            ..
        } = &mut late.command
        {
            *actual = Some(lease);
            *expected_revision = 3;
        }
        assert!(matches!(
            store.execute(&late, 22),
            Err(StoreError::Conflict(_))
        ));
    }
    let cancelled = state(&mut store, &paused, RunState::Cancelled);
    let mut missing_lease = make_request();
    if let Command::AppendNode {
        lease,
        expected_revision,
        ..
    } = &mut missing_lease.command
    {
        *lease = None;
        *expected_revision = 3;
    }
    assert!(matches!(
        store.execute(&missing_lease, 23),
        Err(StoreError::Invalid(_))
    ));
    let sequence = store.last_event_sequence().unwrap();
    let replay = store.execute_with_disposition(&request, 9999).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, accepted.outcome);
    assert_eq!(store.get_run(run.id).unwrap(), cancelled);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
}
