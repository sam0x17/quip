use quip_store::{Store, StoreError};
use quip_test_support::journal::TriggerFault;
use quip_types::*;
use std::sync::{Arc, Barrier};

fn apply(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 10)
        .unwrap()
        .result
}

fn chat(store: &mut Store, parent: Option<SessionId>) -> UserShellScope {
    let scope = UserShellScope {
        session_id: SessionId::new(),
        branch_id: BranchId::new(),
    };
    apply(
        store,
        Command::CreateSession {
            id: scope.session_id,
            branch_id: scope.branch_id,
            parent_id: parent,
            environment: None,
            name: "test".into(),
            cwd: "/tmp".into(),
            tools: None,
        },
    );
    scope
}

fn request(scope: UserShellScope, command: &str, excluded: bool) -> UserShellRequest {
    UserShellRequest {
        id: CommandId::new(),
        session_id: scope.session_id,
        branch_id: scope.branch_id,
        command: command.into(),
        exclude_from_context: excluded,
    }
}

fn result(request: &UserShellRequest, output: &str) -> UserShellRecord {
    UserShellRecord {
        request: request.clone(),
        status: UserShellStatus::Completed { exit_code: 0 },
        output: output.into(),
        truncated: false,
        artifact: None,
        output_offset: 0,
        printed_bytes: Some(output.len() as u64),
        output_raw_end: None,
    }
}

fn bind(
    store: &mut Store,
    scope: UserShellScope,
    id: CommandId,
    pid: u32,
) -> quip_store::Result<()> {
    store.bind_user_shell_process(
        scope,
        id,
        ProcessIdentity {
            pid,
            start_identity: "start".into(),
            boot_identity: "boot".into(),
            process_group: Some(pid),
        },
    )
}

fn revision(store: &Store, scope: UserShellScope) -> Revision {
    store.get_branch(scope.branch_id).unwrap().context_revision
}

fn append(store: &mut Store, scope: UserShellScope, run: &Run, message: Message) {
    let revision = revision(store, scope);
    apply(
        store,
        Command::AppendNode {
            session_id: scope.session_id,
            branch_id: scope.branch_id,
            expected_revision: revision,
            lease: Some(run.lease()),
            consume_mail: None,
            id: NodeId::new(),
            payload: NodePayload::Message(message),
        },
    );
}

fn run(store: &mut Store, command: Command) -> Run {
    let CommandResult::Run(run) = apply(store, command) else {
        panic!("expected a run")
    };
    run
}

fn start_turn(store: &mut Store, scope: UserShellScope) -> Run {
    let rev = revision(store, scope);
    run(
        store,
        Command::BeginTurn {
            id: RunId::new(),
            session_id: scope.session_id,
            branch_id: scope.branch_id,
            expected_revision: rev,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "hello"),
            from_queue: None,
            supersede: None,
        },
    )
}

fn state(store: &mut Store, current: &Run, next: RunState) -> Run {
    run(
        store,
        Command::SetRunState {
            lease: current.lease(),
            state: next,
            reason: None,
        },
    )
}

fn resume(store: &mut Store, current: &Run) -> Run {
    run(
        store,
        Command::ResumeRun {
            run_id: current.id,
            expected_epoch: current.epoch,
        },
    )
}

#[test]
fn session_card_can_list_shell_only_chats_without_disclosing_their_contents() {
    let mut store = Store::in_memory().unwrap();
    let scope = chat(&mut store, None);
    assert_eq!(store.session_card(scope.session_id).unwrap().shell, None);
    let req = request(scope, "echo private-command", true);
    store.start_user_shell(&req, 1).unwrap();
    let card = store.session_card(scope.session_id).unwrap();
    assert_eq!(card.shell, Some(SessionShellActivity::Running));
    assert_eq!(card.message_count, 0);
    assert_eq!(card.first_prompt, None);
    store
        .finish_user_shell(&result(&req, "private-output"), 2)
        .unwrap();
    let card = store.session_card(scope.session_id).unwrap();
    assert_eq!(card.shell, Some(SessionShellActivity::Finished));
    assert_eq!(card.message_count, 0);
    assert!(!serde_json::to_string(&card).unwrap().contains("private"));
}

#[test]
fn reopened_picker_counts_new_nodes_across_connections_and_branches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let mut writer = Store::open(&path).unwrap();
    let scope = chat(&mut writer, None);
    let other = chat(&mut writer, None);
    let reader = Store::open_snapshot(&path).unwrap();
    let card = || {
        reader
            .picker_card(scope.session_id, quip_store::MailView::STOPPED, 100)
            .unwrap()
            .0
    };
    assert_eq!(card().message_count, 0);
    let shell = request(scope, "echo private", false);
    writer.start_user_shell(&shell, 10).unwrap();
    writer
        .finish_user_shell(&result(&shell, "private"), 11)
        .unwrap();
    assert_eq!(card().shell, Some(SessionShellActivity::Finished));

    let current = start_turn(&mut writer, scope);
    let _ = start_turn(&mut writer, other);
    assert_eq!(card().message_count, 1);
    assert_eq!(card().first_prompt.as_deref(), Some("hello"));
    append(
        &mut writer,
        scope,
        &current,
        Message::text(Role::Assistant, "done"),
    );
    state(&mut writer, &current, RunState::Completed);
    assert_eq!(card().message_count, 2);

    let branch_id = BranchId::new();
    apply(
        &mut writer,
        Command::ForkBranch {
            session_id: scope.session_id,
            id: branch_id,
            from: None,
        },
    );
    let writer_revision = writer
        .get_session(scope.session_id)
        .unwrap()
        .metadata_revision;
    apply(
        &mut writer,
        Command::SelectBranch {
            session_id: scope.session_id,
            branch_id,
            expected_revision: writer_revision,
        },
    );
    let _ = start_turn(&mut writer, UserShellScope { branch_id, ..scope });
    let latest = card();
    assert_eq!(latest.message_count, 3);
    assert_eq!(latest.shell, Some(SessionShellActivity::Finished));
    assert_eq!(latest, card());
    assert_eq!(
        latest,
        writer
            .picker_card(scope.session_id, quip_store::MailView::STOPPED, 100)
            .unwrap()
            .0
    );
}

#[test]
fn only_one_admission_survives_a_race_and_receipts_remain_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let mut first = Store::open(&path).unwrap();
    let scope = chat(&mut first, None);
    let other = chat(&mut first, None);
    let mut second = Store::open(&path).unwrap();
    let request = request(scope, "printf test", true);
    let fence = Arc::new(Barrier::new(2));
    let (a, b) = std::thread::scope(|threads| {
        let a = threads.spawn(|| {
            fence.wait();
            first.start_user_shell(&request, 11).unwrap()
        });
        let b = threads.spawn(|| {
            fence.wait();
            second.start_user_shell(&request, 11).unwrap()
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_ne!(a, b);
    assert_eq!(revision(&first, scope), 0);
    assert!(matches!(
        first.start_user_shell(
            &UserShellRequest {
                id: CommandId::new(),
                ..request.clone()
            },
            12
        ),
        Err(StoreError::Busy(_))
    ));
    assert!(matches!(
        first.start_user_shell(
            &UserShellRequest {
                exclude_from_context: false,
                ..request.clone()
            },
            12
        ),
        Err(StoreError::Conflict(_))
    ));
    assert!(
        first
            .inspect_user_shell(other, request.id)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        bind(&mut first, other, request.id, 222),
        Err(StoreError::NotFound { .. })
    ));
    bind(&mut first, scope, request.id, 222).unwrap();
    bind(&mut second, scope, request.id, 222).unwrap();
    assert!(matches!(
        bind(&mut second, scope, request.id, 333),
        Err(StoreError::Conflict(_))
    ));
    let mut result = result(&request, "captured");
    result.status = UserShellStatus::Completed { exit_code: 7 };
    first.finish_user_shell(&result, 12).unwrap();
    second.finish_user_shell(&result, 13).unwrap();
    assert_eq!(revision(&first, scope), 1);
    assert!(!second.start_user_shell(&request, 14).unwrap());
    assert_eq!(
        first.inspect_user_shell(scope, request.id).unwrap(),
        Some(result.clone())
    );
    let node = second
        .get_session_node(scope.session_id, NodeId(request.id.0))
        .unwrap();
    let NodePayload::UserShell(body) = node.payload else {
        panic!("expected shell result")
    };
    assert!(body.exclude_from_context);
    assert_eq!(body.output, "captured");
    assert_eq!(body.exit_code, Some(7));
    let mut wrong = result;
    wrong.output.push('X');
    assert!(matches!(
        first.finish_user_shell(&wrong, 14),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn branch_selection_cannot_redirect_a_shell_that_already_started() {
    let mut store = Store::in_memory().unwrap();
    let scope = chat(&mut store, None);
    let child = chat(&mut store, Some(scope.session_id));
    assert!(matches!(
        store.start_user_shell(&request(child, "pwd", false), 0),
        Err(StoreError::Invalid(_))
    ));
    let shell = request(scope, "pwd", false);
    store.start_user_shell(&shell, 0).unwrap();
    let other = BranchId::new();
    apply(
        &mut store,
        Command::ForkBranch {
            session_id: scope.session_id,
            id: other,
            from: None,
        },
    );
    apply(
        &mut store,
        Command::SelectBranch {
            session_id: scope.session_id,
            branch_id: other,
            expected_revision: 0,
        },
    );
    let other = UserShellScope {
        branch_id: other,
        ..scope
    };
    assert!(store.inspect_user_shell(other, shell.id).unwrap().is_none());
    assert!(matches!(
        store.start_user_shell(&request(other, "echo concurrent", false), 1),
        Err(StoreError::Busy(_))
    ));
    store.finish_user_shell(&result(&shell, "/tmp"), 1).unwrap();
    assert_eq!(revision(&store, other), 0);
    assert_eq!(revision(&store, scope), 1);
    assert!(store.active_run(scope.session_id).unwrap().is_none());
    assert!(!store.start_user_shell(&shell, 2).unwrap());
    assert!(matches!(
        store.start_user_shell(&request(scope, "echo stale", false), 2),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn deferred_outcomes_survive_pause_recovery_and_a_partial_tool_group() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let mut store = Store::open(&path).unwrap();
    let scope = chat(&mut store, None);
    let current = start_turn(&mut store, scope);
    let mut calls = Message::text(Role::Assistant, "");
    calls.content = ["one", "two"]
        .map(|call| ContentBlock::ToolCall {
            call_id: call.into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            item: None,
        })
        .to_vec();
    append(&mut store, scope, &current, calls);
    let first = request(scope, "pwd", false);
    let second = request(scope, "echo secret", true);
    for shell in [&first, &second] {
        assert!(store.start_user_shell(shell, 10).unwrap());
        store.finish_user_shell(&result(shell, "out"), 11).unwrap();
    }
    assert_eq!(revision(&store, scope), 2);
    let current = state(&mut store, &current, RunState::Paused);
    assert_eq!(revision(&store, scope), 2);
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert!(store.recover_interrupted(15).unwrap().is_empty());
    assert_eq!(revision(&store, scope), 2);
    let current = resume(&mut store, &current);
    let mut tool = Message::text(Role::Tool, "result");
    tool.tool_call_id = Some("one".into());
    append(&mut store, scope, &current, tool.clone());
    let current = state(&mut store, &current, RunState::Interrupted);
    assert_eq!(revision(&store, scope), 3);
    let current = resume(&mut store, &current);
    tool.tool_call_id = Some("two".into());
    append(&mut store, scope, &current, tool);
    state(&mut store, &current, RunState::Paused);
    let branch = store.read_branch(scope.branch_id, None, 20).unwrap();
    assert_eq!(branch.len(), 6);
    assert_eq!(branch[0].id, NodeId(second.id.0));
    assert_eq!(branch[1].id, NodeId(first.id.0));
    assert_eq!(branch[0].parent, Some(branch[1].id));
}

#[test]
fn interrupted_dispatch_is_visible_and_never_retried_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let mut store = Store::open(&path).unwrap();
    let scope = chat(&mut store, None);
    let current = start_turn(&mut store, scope);
    let shell = request(scope, "printf once", false);
    store.start_user_shell(&shell, 1).unwrap();
    bind(&mut store, scope, shell.id, 123).unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.recover_interrupted(20).unwrap()[0].id, current.id);
    assert_eq!(
        store
            .inspect_user_shell(scope, shell.id)
            .unwrap()
            .unwrap()
            .status,
        UserShellStatus::Interrupted
    );
    let NodePayload::UserShell(body) = store
        .get_session_node(scope.session_id, NodeId(shell.id.0))
        .unwrap()
        .payload
    else {
        panic!("expected history")
    };
    assert!(body.output.contains("interrupted"));
    assert!(body.exit_code.is_none());
    assert!(!body.exclude_from_context);
    assert!(!store.start_user_shell(&shell, 21).unwrap());
    store.recover_interrupted(22).unwrap();
    assert_eq!(revision(&store, scope), 2);
    assert!(
        store
            .start_user_shell(&request(scope, "echo next", true), 23)
            .unwrap()
    );
}

#[test]
fn final_response_flushes_a_shell_without_starting_another_turn() {
    let mut store = Store::in_memory().unwrap();
    let scope = chat(&mut store, None);
    let current = start_turn(&mut store, scope);
    let shell = request(scope, "sleep 10", true);
    store.start_user_shell(&shell, 1).unwrap();
    let mut result = result(&shell, "partial");
    result.status = UserShellStatus::Cancelled;
    store.finish_user_shell(&result, 2).unwrap();
    append(
        &mut store,
        scope,
        &current,
        Message::text(Role::Assistant, "answer"),
    );
    assert!(matches!(
        store.advance_input(current.lease(), true, 5).unwrap(),
        quip_store::InputAdvance::Finished(_)
    ));
    let node = store
        .get_session_node(scope.session_id, NodeId(shell.id.0))
        .unwrap();
    assert!(matches!(
        node.payload,
        NodePayload::UserShell(UserShellResult {
            cancelled: true,
            exclude_from_context: true,
            ..
        })
    ));
    assert!(store.active_run(scope.session_id).unwrap().is_none());
    assert_eq!(
        store
            .list_runs(Some(scope.session_id), None, 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn failed_publication_rolls_back_the_settlement_and_preserves_the_reserved_node_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let mut store = Store::open(&path).unwrap();
    let scope = chat(&mut store, None);
    let shell = request(scope, "false", true);
    store.start_user_shell(&shell, 1).unwrap();
    let replacement = Command::AppendNode {
        session_id: scope.session_id,
        branch_id: scope.branch_id,
        expected_revision: 0,
        id: NodeId(shell.id.0),
        payload: NodePayload::Message(Message::text(Role::User, "collision")),
        lease: None,
        consume_mail: None,
    };
    assert!(matches!(
        store.execute(&CommandRequest::new(replacement), 2),
        Err(StoreError::Conflict(_))
    ));
    let mut final_record = result(&shell, "stderr");
    final_record.status = UserShellStatus::Failed("capture failed".into());
    let fault = TriggerFault::fail_insert(&path, "nodes", "1");
    assert!(store.finish_user_shell(&final_record, 2).is_err());
    assert_eq!(revision(&store, scope), 0);
    assert_eq!(
        store
            .inspect_user_shell(scope, shell.id)
            .unwrap()
            .unwrap()
            .status,
        UserShellStatus::Running
    );
    assert!(!store.start_user_shell(&shell, 3).unwrap());
    drop(fault);
    store.finish_user_shell(&final_record, 3).unwrap();
    let NodePayload::UserShell(body) = store
        .get_session_node(scope.session_id, NodeId(shell.id.0))
        .unwrap()
        .payload
    else {
        panic!("expected history")
    };
    assert_eq!(body.output, "stderr\ncapture failed");
    assert_eq!(
        store
            .read_session_tree(scope.session_id, None, 1)
            .unwrap()
            .entries[0]
            .preview,
        "!!false"
    );
}

#[test]
fn capacity_is_checked_before_authorizing_a_shell() {
    let mut store = Store::in_memory().unwrap();
    let scope = chat(&mut store, None);
    let mut shell = request(scope, "", false);
    for command in [
        "".to_owned(),
        " \t ".to_owned(),
        "echo\0bad".to_owned(),
        "\u{1}".repeat(90 * 1024),
    ] {
        shell.command = command;
        assert!(matches!(
            store.start_user_shell(&shell, 1),
            Err(StoreError::Invalid(_))
        ));
        assert!(store.inspect_user_shell(scope, shell.id).unwrap().is_none());
    }
    shell.command = "x".repeat(500 * 1024);
    assert!(store.start_user_shell(&shell, 2).unwrap());
    let record = result(&shell, &"\u{1}".repeat(50 * 1024));
    store.finish_user_shell(&record, 3).unwrap();
    assert_eq!(
        store.inspect_user_shell(scope, shell.id).unwrap(),
        Some(record)
    );
}
