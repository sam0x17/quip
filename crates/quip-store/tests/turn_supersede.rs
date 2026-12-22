//! `BeginTurn.supersede`: a new user turn that starts in place of a paused or
//! interrupted one, as a turn starts after an abort.

use quip_store::{SUPERSEDED_CALL, SUPERSEDED_REASON, Store, StoreError};
use quip_types::*;
use serde_json::json;

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 10)
        .unwrap()
        .result
}

fn as_run(result: CommandResult) -> Run {
    match result {
        CommandResult::Run(run) => run,
        other => panic!("expected a run, got {other:?}"),
    }
}

fn chat(store: &mut Store) -> Session {
    match execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/synthetic/project".into(),
            name: "replaced turns".into(),
            environment: None,
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("expected a session, got {other:?}"),
    }
}

fn revision(store: &Store, branch: BranchId) -> Revision {
    store.get_branch(branch).unwrap().context_revision
}

fn turn(
    store: &Store,
    session: &Session,
    text: &str,
    supersede: Option<RunLease>,
) -> CommandRequest {
    CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: revision(store, session.active_branch),
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, text),
        from_queue: None,
        supersede,
    })
}

fn begin(store: &mut Store, session: &Session) -> Run {
    let request = turn(store, session, "first task", None);
    as_run(store.execute(&request, 10).unwrap().result)
}

fn queue_follow_up(store: &mut Store, run: &Run, text: &str) -> NodeId {
    let id = NodeId::new();
    execute(
        store,
        Command::QueueInput {
            session_id: run.session_id,
            branch_id: run.branch_id,
            lease: run.lease(),
            input: QueuedInput {
                id,
                kind: QueuedInputKind::FollowUp,
                text: text.into(),
                expanded: None,
                attachments: Vec::new(),
            },
        },
    );
    id
}

fn append(store: &mut Store, session: &Session, run: &Run, message: Message) -> NodeId {
    let id = NodeId::new();
    let revision = revision(store, session.active_branch);
    execute(
        store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: revision,
            id,
            payload: NodePayload::Message(message),
            lease: Some(run.lease()),
            consume_mail: None,
        },
    );
    id
}

fn set_state(store: &mut Store, run: &Run, state: RunState) -> Run {
    as_run(execute(
        store,
        Command::SetRunState {
            lease: run.lease(),
            state,
            reason: Some("fixture".into()),
        },
    ))
}

fn calls(ids: &[&str]) -> Message {
    let mut message = Message::text(Role::Assistant, "Working on it.");
    message
        .content
        .extend(ids.iter().map(|id| ContentBlock::ToolCall {
            call_id: (*id).into(),
            name: "read".into(),
            arguments: json!({"path": format!("{id}.txt")}),
            item: None,
        }));
    message
}

fn prepare(store: &mut Store, run: &Run, call_id: &str, effect: EffectKind) -> ToolInvocation {
    match execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id: ToolInvocationId::new(),
            call_id: call_id.into(),
            name: "read".into(),
            arguments: json!({"path": format!("{call_id}.txt")}),
            effect,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("expected a tool, got {other:?}"),
    }
}

fn start(store: &mut Store, run: &Run, tool: &ToolInvocation) {
    execute(
        store,
        Command::StartTool {
            lease: run.lease(),
            id: tool.id,
        },
    );
}

fn message_text(node: &ConversationNode) -> (Role, Option<&str>, String) {
    let NodePayload::Message(message) = &node.payload else {
        panic!("expected a message, got {:?}", node.payload);
    };
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    (message.role, message.tool_call_id.as_deref(), text)
}

/// A pause keeps queued input available to the editor even when cleanup
/// leaves the run blocked or interrupted after a pause request. The new
/// prompt follows the partial answer, and a retry returns the same receipt.
#[test]
fn a_new_turn_replaces_a_stopped_turn() {
    for stopped in [RunState::Paused, RunState::Interrupted, RunState::Blocked] {
        let mut store = Store::in_memory().unwrap();
        let session = chat(&mut store);
        let first = begin(&mut store, &session);
        let partial = append(
            &mut store,
            &session,
            &first,
            Message::text(Role::Assistant, "Partial answer"),
        );
        queue_follow_up(&mut store, &first, "too large for the editor");
        if stopped != RunState::Paused {
            execute(
                &mut store,
                Command::RequestRunPause {
                    lease: first.lease(),
                },
            );
        }
        let stopped_run = set_state(&mut store, &first, stopped);
        let before = store.last_event_sequence().unwrap();
        let request = turn(&store, &session, "start over", Some(stopped_run.lease()));
        let receipt = store.execute(&request, 20).unwrap();
        let replacing = match &receipt.result {
            CommandResult::Run(run) => run.clone(),
            other => panic!("expected the new run, got {other:?}"),
        };
        assert_eq!(replacing.state, RunState::Running, "{stopped:?}");
        assert_ne!(replacing.id, first.id);
        let ended = store.get_run(first.id).unwrap();
        assert_eq!(ended.state, RunState::Cancelled, "{stopped:?}");
        assert_eq!(ended.reason.as_deref(), Some(SUPERSEDED_REASON));
        assert_eq!(
            store.active_run(session.id).unwrap(),
            Some(replacing.clone())
        );

        let nodes = store.read_branch(session.active_branch, None, 10).unwrap();
        assert_eq!(nodes.len(), 3, "{nodes:?}");
        assert_eq!(nodes[1].id, partial);
        assert_eq!(nodes[0].parent, Some(partial));
        assert_eq!(
            message_text(&nodes[0]),
            (Role::User, None, "start over".to_owned())
        );
        let Command::BeginTurn { user_node_id, .. } = &request.command else {
            unreachable!()
        };
        assert_eq!(nodes[0].id, *user_node_id);

        let events = store.read_events(before, 10).unwrap();
        assert!(
            matches!(&events[0].event, Event::RunChanged(run) if run.id == first.id && run.state == RunState::Cancelled)
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(&event.event, Event::RunChanged(run) if run == &replacing))
        );
        assert_eq!(
            store
                .queued_inputs(session.id, session.active_branch)
                .unwrap()
                .len(),
            1
        );
        let after = store.last_event_sequence().unwrap();
        assert_eq!(store.execute(&request, 30).unwrap(), receipt);
        assert_eq!(store.last_event_sequence().unwrap(), after);
    }
}

/// A daemon restart before the first reply leaves an interrupted turn
/// with no unknown tool outcome and no pause request from the editor.
#[test]
fn replacing_a_recovered_turn_flushes_follow_ups_before_the_fresh_prompt_once() {
    let mut store = Store::in_memory().unwrap();
    let session = chat(&mut store);
    let first = begin(&mut store, &session);
    let older = queue_follow_up(&mut store, &first, "older");
    let newer = queue_follow_up(&mut store, &first, "newer");
    let recovered = store.recover_interrupted(15).unwrap();
    assert_eq!(recovered.len(), 1);
    let stopped = &recovered[0];
    assert_eq!(stopped.state, RunState::Interrupted);
    assert!(!stopped.pause_requested);

    let request = turn(&store, &session, "fresh", Some(stopped.lease()));
    let receipt = store.execute(&request, 20).unwrap();
    assert_eq!(store.get_run(first.id).unwrap().state, RunState::Cancelled);
    assert!(
        store
            .queued_inputs(session.id, session.active_branch)
            .unwrap()
            .is_empty()
    );
    let mut nodes = store.read_branch(session.active_branch, None, 10).unwrap();
    nodes.reverse();
    assert_eq!(nodes.len(), 4);
    assert_eq!([nodes[1].id, nodes[2].id], [older, newer]);
    for (node, text) in nodes.iter().zip(["first task", "older", "newer", "fresh"]) {
        assert_eq!(message_text(node), (Role::User, None, text.to_owned()));
    }
    let after = store.last_event_sequence().unwrap();
    assert_eq!(store.execute(&request, 30).unwrap(), receipt);
    assert_eq!(store.last_event_sequence().unwrap(), after);
}

/// Only the chat's own stopped turn, under the lease the client
/// read and on the branch it names, is replaced; each refusal changes
/// nothing.
#[test]
fn only_the_unfinished_turn_the_client_read_is_replaced() {
    let mut store = Store::in_memory().unwrap();
    let session = chat(&mut store);
    let first = begin(&mut store, &session);
    let refused = |store: &mut Store, request: &CommandRequest, run: &Run, expected: &str| {
        let before = store.last_event_sequence().unwrap();
        let result = store.execute(request, 20);
        assert!(
            matches!(&result, Err(StoreError::Conflict(message)) if message.contains(expected)),
            "{result:?}"
        );
        assert_eq!(store.last_event_sequence().unwrap(), before);
        assert_eq!(&store.get_run(run.id).unwrap(), run);
    };
    // A running turn still owns the chat.
    let request = turn(&store, &session, "start over", Some(first.lease()));
    refused(&mut store, &request, &first, "only a stopped turn");
    let blocked = set_state(&mut store, &first, RunState::Blocked);
    let resumed = as_run(execute(
        &mut store,
        Command::ResumeRun {
            run_id: first.id,
            expected_epoch: blocked.epoch,
        },
    ));
    let paused = set_state(&mut store, &resumed, RunState::Paused);
    // A lease from before the pause.
    let request = turn(&store, &session, "start over", Some(resumed.lease()));
    refused(
        &mut store,
        &request,
        &paused,
        "has changed since it was read",
    );
    // Another branch of the chat.
    let other = BranchId::new();
    execute(
        &mut store,
        Command::ForkBranch {
            session_id: session.id,
            id: other,
            from: None,
        },
    );
    let mut elsewhere = turn(&store, &session, "start over", Some(paused.lease()));
    if let Command::BeginTurn { branch_id, .. } = &mut elsewhere.command {
        *branch_id = other;
    }
    refused(&mut store, &elsewhere, &paused, "belongs to another branch");
    // A stale context revision is checked before the turn ends.
    let mut stale = turn(&store, &session, "start over", Some(paused.lease()));
    if let Command::BeginTurn {
        expected_revision, ..
    } = &mut stale.command
    {
        *expected_revision += 1;
    }
    refused(&mut store, &stale, &paused, "expected revision");
    // A user node ID already in use fails the append after the turn ended,
    // and the whole transaction rolls back.
    let used = store
        .get_branch(session.active_branch)
        .unwrap()
        .head
        .unwrap();
    let mut reused = turn(&store, &session, "start over", Some(paused.lease()));
    if let Command::BeginTurn { user_node_id, .. } = &mut reused.command {
        *user_node_id = used;
    }
    refused(&mut store, &reused, &paused, "already exists in nodes");
    // A turn that ended has nothing to replace.
    let request = turn(&store, &session, "start over", Some(paused.lease()));
    let replacing = as_run(store.execute(&request, 20).unwrap().result);
    let completed = set_state(&mut store, &replacing, RunState::Completed);
    let request = turn(&store, &session, "again", Some(paused.lease()));
    refused(&mut store, &request, &completed, "no unfinished turn");
}

#[test]
fn detached_calls_and_bound_processes_still_prevent_replacement() {
    for bound in [false, true] {
        let mut store = Store::in_memory().unwrap();
        let session = chat(&mut store);
        let run = begin(&mut store, &session);
        if bound {
            append(&mut store, &session, &run, calls(&["edit"]));
        }
        let tool = prepare(&mut store, &run, "edit", EffectKind::Mutating);
        start(&mut store, &run, &tool);
        if bound {
            execute(
                &mut store,
                Command::BindToolProcess {
                    lease: run.lease(),
                    id: tool.id,
                    process: ProcessIdentity {
                        pid: 123,
                        start_identity: "then".into(),
                        boot_identity: "boot".into(),
                        process_group: None,
                    },
                },
            );
        }
        let paused = set_state(&mut store, &run, RunState::Paused);
        let before = store.last_event_sequence().unwrap();
        let request = turn(&store, &session, "start over", Some(paused.lease()));
        let result = store.execute(&request, 20);
        assert!(matches!(result, Err(StoreError::Conflict(_))));
        assert_eq!(store.last_event_sequence().unwrap(), before);
        assert_eq!(store.get_run(run.id).unwrap(), paused);
        assert_eq!(
            store.get_tool(tool.id).unwrap().state,
            ToolState::OutcomeUnknown
        );
        if bound {
            store.set_process_exit_check(|_| false);
            assert!(matches!(
                store.execute(&request, 21),
                Err(StoreError::Conflict(_))
            ));
            store.set_process_exit_check(|recorded| {
                recorded.pid == 123 && recorded.start_identity == "then"
            });
            store.execute(&request, 22).unwrap();
            let recovered = store.get_tool(tool.id).unwrap();
            assert_eq!(recovered.process.unwrap().pid, 123);
            assert_eq!(
                recovered.outcome.unwrap().structured_content["outcome_unknown"],
                true
            );
        }
    }
}

#[test]
fn a_new_message_closes_the_interrupted_group_once_without_claiming_an_effect() {
    let mut store = Store::in_memory().unwrap();
    let session = chat(&mut store);
    let run = begin(&mut store, &session);
    let head = append(
        &mut store,
        &session,
        &run,
        calls(&["lost", "prepared", "later"]),
    );
    let lost = prepare(&mut store, &run, "lost", EffectKind::Mutating);
    start(&mut store, &run, &lost);
    let prepared = prepare(&mut store, &run, "prepared", EffectKind::Mutating);
    let pending = queue_follow_up(&mut store, &run, "pending");
    let blocked = set_state(&mut store, &run, RunState::Blocked);
    let before = store.last_event_sequence().unwrap();
    let mut bad = turn(&store, &session, "duplicate node", Some(blocked.lease()));
    if let Command::BeginTurn { user_node_id, .. } = &mut bad.command {
        *user_node_id = head;
    }
    assert!(matches!(
        store.execute(&bad, 20),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), before);
    assert_eq!(
        store.get_tool(lost.id).unwrap().state,
        ToolState::OutcomeUnknown
    );
    assert_eq!(
        store.get_tool(prepared.id).unwrap().state,
        ToolState::Prepared
    );
    let request = turn(&store, &session, "continue here", Some(blocked.lease()));
    let receipt = store.execute(&request, 20).unwrap();
    assert_eq!(store.execute(&request, 21).unwrap(), receipt);
    assert_eq!(store.last_event_sequence().unwrap(), receipt.last_event);
    assert_eq!(store.get_run(run.id).unwrap().state, RunState::Cancelled);
    assert!(!store.session_has_unknown_tool_effects(session.id).unwrap());
    let tool = store.get_tool(lost.id).unwrap();
    let outcome = tool.outcome.unwrap();
    assert!(outcome.is_error);
    assert_eq!(outcome.structured_content["outcome_unknown"], true);
    assert!(
        store
            .get_tool(prepared.id)
            .unwrap()
            .outcome
            .unwrap()
            .not_started()
    );
    let mut nodes = store.read_branch(session.active_branch, None, 10).unwrap();
    nodes.reverse();
    assert_eq!(nodes.len(), 7);
    assert_eq!(tool.result_node_id, Some(nodes[2].id));
    assert!(message_text(&nodes[2]).2.contains("may have taken effect"));
    for (node, id) in nodes[2..5].iter().zip(["lost", "prepared", "later"]) {
        let (role, call, text) = message_text(node);
        assert_eq!((role, call), (Role::Tool, Some(id)));
        if id != "lost" {
            assert!(text.contains(SUPERSEDED_CALL));
        }
    }
    assert_eq!(nodes[5].id, pending);
    assert_eq!(
        message_text(&nodes[5]),
        (Role::User, None, "pending".into())
    );
    assert_eq!(
        message_text(&nodes[6]),
        (Role::User, None, "continue here".into())
    );
    assert_eq!(store.mailbox_cursor(session.id).unwrap().accepted, 0);
}

/// The calls of the replaced turn's last response that have no result get
/// one before the new user message, in the response's order: the result a
/// call recorded when its turn stopped, or `SUPERSEDED_CALL` for one that
/// never started. Shell output the open group held back lands next.
#[test]
fn the_replaced_turns_open_calls_get_results_before_the_new_turn() {
    let mut store = Store::in_memory().unwrap();
    let session = chat(&mut store);
    let run = begin(&mut store, &session);
    append(
        &mut store,
        &session,
        &run,
        calls(&["done", "stopped", "never"]),
    );
    let done = prepare(&mut store, &run, "done", EffectKind::ReadOnly);
    start(&mut store, &run, &done);
    let revision = revision(&store, session.active_branch);
    execute(
        &mut store,
        Command::SettleToolAndAppend {
            lease: run.lease(),
            id: done.id,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text("done contents")],
                is_error: false,
                structured_content: serde_json::Value::Null,
            },
            expected_revision: revision,
            node_id: NodeId::new(),
        },
    );
    let stopped = prepare(&mut store, &run, "stopped", EffectKind::ReadOnly);
    start(&mut store, &run, &stopped);
    let shell = UserShellRequest {
        id: CommandId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        command: "pwd".into(),
        exclude_from_context: false,
    };
    assert!(store.start_user_shell(&shell, 10).unwrap());
    store
        .finish_user_shell(
            &UserShellRecord {
                request: shell.clone(),
                status: UserShellStatus::Completed { exit_code: 0 },
                output: "/synthetic/project".into(),
                truncated: false,
                artifact: None,
                output_offset: 0,
                printed_bytes: None,
                output_raw_end: None,
            },
            11,
        )
        .unwrap();
    // The pause settles the started read-only call as interrupted, without
    // its result in the context yet, and the open group holds the shell.
    let paused = set_state(&mut store, &run, RunState::Paused);
    let interrupted = store.get_tool(stopped.id).unwrap();
    assert_eq!(interrupted.state, ToolState::Settled);
    assert_eq!(interrupted.result_node_id, None);
    let held = store.read_branch(session.active_branch, None, 20).unwrap();
    assert_eq!(held.len(), 3);

    let request = turn(&store, &session, "start over", Some(paused.lease()));
    let replacing = as_run(store.execute(&request, 20).unwrap().result);
    let mut nodes = store.read_branch(session.active_branch, None, 20).unwrap();
    nodes.reverse();
    assert_eq!(nodes.len(), 7, "{nodes:?}");
    // Each result reads as the executor would have appended it.
    let recorded = interrupted.outcome.clone().unwrap();
    assert_eq!(
        nodes[3].payload,
        NodePayload::Message(recorded.message("stopped".into()))
    );
    let not_run = ToolOutcome {
        content: vec![ContentBlock::text(SUPERSEDED_CALL)],
        is_error: true,
        structured_content: serde_json::Value::Null,
    };
    assert_eq!(
        nodes[4].payload,
        NodePayload::Message(not_run.message("never".into()))
    );
    assert_eq!(nodes[5].id, NodeId(shell.id.0));
    assert!(matches!(nodes[5].payload, NodePayload::UserShell(_)));
    assert_eq!(
        message_text(&nodes[6]),
        (Role::User, None, "start over".to_owned())
    );
    let interrupted = store.get_tool(stopped.id).unwrap();
    assert_eq!(interrupted.result_node_id, Some(nodes[3].id));
    let tools = store.list_run_tools(run.id, None, 10).unwrap();
    let never = tools.iter().find(|tool| tool.call_id == "never").unwrap();
    assert_eq!(never.state, ToolState::Settled);
    assert_eq!(never.effect, EffectKind::Unknown);
    assert_eq!(never.result_node_id, Some(nodes[4].id));
    assert_eq!(never.outcome, Some(not_run));
    assert_eq!(replacing.branch_id, session.active_branch);
}

/// A call ID that a later response of the same turn reuses is not answered
/// with the earlier call's result: a record that names another call, or
/// already has its result in the conversation, keeps the turn for
/// `/run-resume`, where the executor blocks on it, and nothing changes.
#[test]
fn a_reused_call_id_is_not_answered_with_an_earlier_calls_result() {
    for same_call in [false, true] {
        let mut store = Store::in_memory().unwrap();
        let session = chat(&mut store);
        let run = begin(&mut store, &session);
        append(&mut store, &session, &run, calls(&["c1"]));
        let first = prepare(&mut store, &run, "c1", EffectKind::ReadOnly);
        start(&mut store, &run, &first);
        let revision = revision(&store, session.active_branch);
        execute(
            &mut store,
            Command::SettleToolAndAppend {
                lease: run.lease(),
                id: first.id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("contents of c1.txt")],
                    is_error: false,
                    structured_content: serde_json::Value::Null,
                },
                expected_revision: revision,
                node_id: NodeId::new(),
            },
        );
        let path = if same_call { "c1.txt" } else { "b.txt" };
        let mut reused = Message::text(Role::Assistant, "Next.");
        reused.content.push(ContentBlock::ToolCall {
            call_id: "c1".into(),
            name: "read".into(),
            arguments: json!({ "path": path }),
            item: None,
        });
        append(&mut store, &session, &run, reused);
        let paused = set_state(&mut store, &run, RunState::Paused);
        let settled = store.get_tool(first.id).unwrap();
        let nodes = store.read_branch(session.active_branch, None, 20).unwrap();
        let before = store.last_event_sequence().unwrap();
        let request = turn(&store, &session, "start over", Some(paused.lease()));
        let result = store.execute(&request, 20);
        assert!(
            matches!(&result, Err(StoreError::Conflict(message)) if message.contains("call ID")),
            "{same_call}: {result:?}"
        );
        assert_eq!(store.last_event_sequence().unwrap(), before);
        assert_eq!(store.get_run(run.id).unwrap(), paused);
        assert_eq!(store.get_tool(first.id).unwrap(), settled);
        assert_eq!(
            store.read_branch(session.active_branch, None, 20).unwrap(),
            nodes
        );
    }
}
