//! Chat deletion archives the chat family and fences its dormant work.

use quip_store::{CommandDisposition, Store, StoreError};
use quip_types::*;
use serde_json::json;

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1000)
        .unwrap()
        .result
}

fn try_execute(store: &mut Store, command: Command) -> Result<CommandResult, StoreError> {
    store
        .execute(&CommandRequest::new(command), 2000)
        .map(|outcome| outcome.result)
}

fn create(store: &mut Store, parent: Option<SessionId>, name: &str) -> Session {
    match execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: parent,
            cwd: "/synthetic/project".into(),
            name: name.into(),
            environment: Some(EnvironmentId::new()),
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn begin(store: &mut Store, session: &Session) -> Run {
    match execute(
        store,
        Command::BeginRun {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
        },
    ) {
        CommandResult::Run(run) => run,
        other => panic!("unexpected {other:?}"),
    }
}

fn set_state(store: &mut Store, run: &Run, state: RunState) -> Run {
    match execute(
        store,
        Command::SetRunState {
            lease: run.lease(),
            state,
            reason: Some("test transition".into()),
        },
    ) {
        CommandResult::Run(run) => run,
        other => panic!("unexpected {other:?}"),
    }
}

fn start_tool(store: &mut Store, run: &Run) -> ToolInvocation {
    let id = ToolInvocationId::new();
    execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id,
            call_id: "call".into(),
            name: "bash".into(),
            arguments: json!({"command": "synthetic, never executed"}),
            effect: EffectKind::Mutating,
        },
    );
    match execute(
        store,
        Command::StartTool {
            lease: run.lease(),
            id,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("unexpected {other:?}"),
    }
}

fn archive_request(session: &Session) -> CommandRequest {
    CommandRequest::new(Command::ArchiveSession {
        session_id: session.id,
        expected_revision: session.metadata_revision,
    })
}

fn archive(store: &mut Store, session: &Session) -> Session {
    match store
        .execute(&archive_request(session), 3000)
        .unwrap()
        .result
    {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn unarchive(store: &mut Store, session: &Session) -> Session {
    match execute(
        store,
        Command::UnarchiveSession {
            session_id: session.id,
            expected_revision: session.metadata_revision,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn events(store: &Store, session: SessionId) -> Vec<Event> {
    store
        .read_events(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.session_id == session)
        .map(|event| event.event)
        .collect()
}

fn listed(store: &Store) -> Vec<SessionId> {
    store
        .list_sessions_page(None, 100)
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect()
}

fn archived(store: &Store) -> Vec<SessionId> {
    store
        .list_archived_sessions_page(None, 100)
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect()
}

fn conflict(error: StoreError, text: &str) {
    match error {
        StoreError::Conflict(message) => assert!(message.contains(text), "{message}"),
        other => panic!("expected a conflict containing {text:?}, got {other:?}"),
    }
}

fn busy(error: StoreError, text: &str) {
    match error {
        StoreError::Busy(message) => assert!(message.contains(text), "{message}"),
        other => panic!("expected busy containing {text:?}, got {other:?}"),
    }
}

#[test]
fn archive_hides_the_chat_and_records_a_metadata_revision() {
    let mut store = Store::in_memory().unwrap();
    let kept = create(&mut store, None, "kept");
    let chat = create(&mut store, None, "plans");
    assert_eq!(chat.metadata_revision, 0);

    let deleted = archive(&mut store, &chat);
    assert!(deleted.archived);
    assert_eq!(deleted.metadata_revision, 1);
    assert_eq!(deleted.updated_at, 3000);
    assert_eq!(store.get_session(chat.id).unwrap(), deleted);
    assert_eq!(
        events(&store, chat.id).last(),
        Some(&Event::SessionArchived {
            metadata_revision: 1
        })
    );
    assert_eq!(listed(&store), vec![kept.id]);
    assert_eq!(archived(&store), vec![chat.id]);
    // The transcript is retained: the active branch is still readable.
    store.get_branch(chat.active_branch).unwrap();
}

#[test]
fn archive_requires_the_current_revision_and_rejects_a_second_delete() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, "plans");
    let error = try_execute(
        &mut store,
        Command::ArchiveSession {
            session_id: chat.id,
            expected_revision: 5,
        },
    )
    .unwrap_err();
    conflict(error, "expected revision");
    assert!(!store.get_session(chat.id).unwrap().archived);

    let deleted = archive(&mut store, &chat);
    let error = try_execute(
        &mut store,
        Command::ArchiveSession {
            session_id: chat.id,
            expected_revision: deleted.metadata_revision,
        },
    )
    .unwrap_err();
    conflict(error, "already deleted");
}

#[test]
fn archive_replays_its_receipt_and_rejects_command_id_reuse() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, "plans");
    let request = archive_request(&chat);
    let first = store.execute_with_disposition(&request, 3000).unwrap();
    assert_eq!(first.disposition, CommandDisposition::Applied);
    let replay = store.execute_with_disposition(&request, 4000).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert_eq!(
        events(&store, chat.id)
            .iter()
            .filter(|event| matches!(event, Event::SessionArchived { .. }))
            .count(),
        1
    );
    let mut reused = request.clone();
    reused.command = Command::ArchiveSession {
        session_id: chat.id,
        expected_revision: 1,
    };
    assert!(matches!(
        store.execute(&reused, 5000),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn archived_chats_reject_mutation_and_execution() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, "plans");
    let run = begin(&mut store, &chat);
    let paused = set_state(&mut store, &run, RunState::Paused);
    let deleted = archive(&mut store, &chat);

    conflict(
        try_execute(
            &mut store,
            Command::RenameSession {
                session_id: chat.id,
                expected_revision: deleted.metadata_revision,
                name: "renamed".into(),
            },
        )
        .unwrap_err(),
        "archived",
    );
    let branch = store.get_branch(chat.active_branch).unwrap();
    conflict(
        try_execute(
            &mut store,
            Command::BeginTurn {
                id: RunId::new(),
                session_id: chat.id,
                branch_id: chat.active_branch,
                expected_revision: branch.context_revision,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "hello"),
                from_queue: None,
                supersede: None,
            },
        )
        .unwrap_err(),
        "archived",
    );
    // Deletion cancelled the paused run with a fresh epoch, so it cannot resume.
    let cancelled = store.get_run(run.id).unwrap();
    assert!(matches!(
        try_execute(
            &mut store,
            Command::ResumeRun {
                run_id: run.id,
                expected_epoch: cancelled.epoch,
            },
        ),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        try_execute(
            &mut store,
            Command::ResumeRun {
                run_id: run.id,
                expected_epoch: paused.epoch,
            },
        ),
        Err(StoreError::Conflict(_))
    ));
    let preferences = store.chat_model_preferences(chat.id).unwrap();
    assert!(matches!(
        store.set_chat_model_preferences(
            chat.id,
            ChatModelPreferences {
                model: Some("synthetic".into()),
                ..preferences
            },
            3000,
        ),
        Err(StoreError::Invalid(message)) if message.contains("archived")
    ));
    assert!(matches!(
        try_execute(
            &mut store,
            Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: Some(chat.id),
                cwd: "/synthetic/project".into(),
                name: "child".into(),
                environment: None,
                tools: None,
            },
        ),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn archive_cancels_dormant_runs_and_fences_started_tools() {
    for dormant in [RunState::Paused, RunState::Blocked, RunState::Interrupted] {
        let mut store = Store::in_memory().unwrap();
        let chat = create(&mut store, None, "plans");
        let run = begin(&mut store, &chat);
        let tool = start_tool(&mut store, &run);
        let stopped = set_state(&mut store, &run, dormant);
        // A dormant transition already fences started tools.
        assert_eq!(
            store.get_tool(tool.id).unwrap().state,
            ToolState::OutcomeUnknown
        );

        archive(&mut store, &chat);
        let run = store.get_run(run.id).unwrap();
        assert_eq!(run.state, RunState::Cancelled);
        assert_eq!(run.reason.as_deref(), Some("chat deleted"));
        assert_eq!(run.epoch, stopped.epoch + 1);
        let tool = store.get_tool(tool.id).unwrap();
        assert_eq!(tool.state, ToolState::OutcomeUnknown);
        assert!(events(&store, chat.id).iter().any(
            |event| matches!(event, Event::RunChanged(changed) if changed.id == run.id && changed.state == RunState::Cancelled)
        ));
    }
}

#[test]
fn archive_refuses_executing_runs_and_running_shells() {
    for executing in [RunState::Running, RunState::Waiting] {
        let mut store = Store::in_memory().unwrap();
        let chat = create(&mut store, None, "plans");
        let run = begin(&mut store, &chat);
        if executing == RunState::Waiting {
            set_state(&mut store, &run, RunState::Waiting);
        }
        busy(
            store.execute(&archive_request(&chat), 3000).unwrap_err(),
            "Press Esc to stop it",
        );
        let session = store.get_session(chat.id).unwrap();
        assert!(!session.archived);
        assert_eq!(session.metadata_revision, 0);
        assert_eq!(store.get_run(run.id).unwrap().state, executing);
    }

    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, "plans");
    let request = UserShellRequest {
        id: CommandId::new(),
        session_id: chat.id,
        branch_id: chat.active_branch,
        command: "sleep 100".into(),
        exclude_from_context: false,
    };
    assert!(store.start_user_shell(&request, 10).unwrap());
    busy(
        store.execute(&archive_request(&chat), 3000).unwrap_err(),
        "shell command",
    );
    assert!(!store.get_session(chat.id).unwrap().archived);
}

#[test]
fn archive_takes_delegated_descendants_with_the_root() {
    let mut store = Store::in_memory().unwrap();
    let root = create(&mut store, None, "root");
    let child = create(&mut store, Some(root.id), "child");
    let grandchild = create(&mut store, Some(child.id), "grandchild");
    let other = create(&mut store, None, "other");
    let child_run = begin(&mut store, &child);

    conflict(
        store.execute(&archive_request(&child), 3000).unwrap_err(),
        "Delete its root chat instead",
    );
    busy(
        store.execute(&archive_request(&root), 3000).unwrap_err(),
        "A delegated agent in this chat is still working",
    );
    assert!(!store.get_session(root.id).unwrap().archived);

    set_state(&mut store, &child_run, RunState::Paused);
    let mut family: Vec<_> = store
        .session_family(grandchild.id)
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(family.remove(0), root.id);
    family.sort();
    let mut expected = vec![child.id, grandchild.id];
    expected.sort();
    assert_eq!(family, expected);

    archive(&mut store, &root);
    for id in [root.id, child.id, grandchild.id] {
        let session = store.get_session(id).unwrap();
        assert!(session.archived, "{id} stayed visible");
        assert_eq!(session.metadata_revision, 1);
        assert!(
            events(&store, id)
                .iter()
                .any(|event| matches!(event, Event::SessionArchived { .. }))
        );
    }
    assert_eq!(
        store.get_run(child_run.id).unwrap().state,
        RunState::Cancelled
    );
    assert!(!store.get_session(other.id).unwrap().archived);
    assert_eq!(listed(&store), vec![other.id]);
    // Only the root is listed; descendants are restored with it.
    assert_eq!(archived(&store), vec![root.id]);
}

#[test]
fn unarchive_restores_the_family_and_requires_a_deleted_root() {
    let mut store = Store::in_memory().unwrap();
    let root = create(&mut store, None, "root");
    let child = create(&mut store, Some(root.id), "child");

    conflict(
        try_execute(
            &mut store,
            Command::UnarchiveSession {
                session_id: root.id,
                expected_revision: 0,
            },
        )
        .unwrap_err(),
        "not deleted",
    );
    let deleted = archive(&mut store, &root);
    conflict(
        try_execute(
            &mut store,
            Command::UnarchiveSession {
                session_id: child.id,
                expected_revision: 1,
            },
        )
        .unwrap_err(),
        "Restore its root chat instead",
    );
    conflict(
        try_execute(
            &mut store,
            Command::UnarchiveSession {
                session_id: root.id,
                expected_revision: 0,
            },
        )
        .unwrap_err(),
        "expected revision",
    );

    let restored = unarchive(&mut store, &deleted);
    assert!(!restored.archived);
    assert_eq!(restored.metadata_revision, 2);
    assert_eq!(
        events(&store, root.id).last(),
        Some(&Event::SessionUnarchived {
            metadata_revision: 2
        })
    );
    let child = store.get_session(child.id).unwrap();
    assert!(!child.archived);
    assert_eq!(child.metadata_revision, 2);
    assert!(archived(&store).is_empty());
    let mut visible = listed(&store);
    visible.sort();
    let mut expected = vec![root.id, child.id];
    expected.sort();
    assert_eq!(visible, expected);
    // A restored chat is writable again.
    execute(
        &mut store,
        Command::RenameSession {
            session_id: root.id,
            expected_revision: restored.metadata_revision,
            name: "restored".into(),
        },
    );
}

#[test]
fn archived_listing_pages_by_most_recent_deletion() {
    let mut store = Store::in_memory().unwrap();
    let first = create(&mut store, None, "first");
    let second = create(&mut store, None, "second");
    store.execute(&archive_request(&second), 3000).unwrap();
    store.execute(&archive_request(&first), 4000).unwrap();
    assert_eq!(archived(&store), vec![first.id, second.id]);
    let page = store.list_archived_sessions_page(None, 1).unwrap();
    assert_eq!(page.len(), 1);
    let cursor = SessionCursor {
        updated_at: page[0].updated_at,
        id: page[0].id,
    };
    let next = store.list_archived_sessions_page(Some(cursor), 10).unwrap();
    assert_eq!(
        next.into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        vec![second.id]
    );
}

/// A deleted chat can be copied, as it can be exported: the copy is a new
/// chat with the deleted one's history, and the deleted one stays deleted.
#[test]
fn a_deleted_chat_can_be_copied_and_stays_deleted() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, "plans");
    let branch = store.get_branch(chat.active_branch).unwrap();
    execute(
        &mut store,
        Command::AppendNode {
            session_id: chat.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, "keep this")),
            lease: None,
            consume_mail: None,
        },
    );
    let deleted = archive(&mut store, &chat);
    let branch = store.get_branch(chat.active_branch).unwrap();
    let CommandResult::Session(copy) = execute(
        &mut store,
        Command::ForkSession {
            source_session_id: chat.id,
            expected_revision: deleted.metadata_revision,
            expected_context_revision: branch.context_revision,
            target: SessionForkTarget::ActiveLeaf,
            id: SessionId::new(),
            branch_id: BranchId::new(),
            cwd: Some("/elsewhere".into()),
            environment: None,
        },
    ) else {
        panic!("expected the copy");
    };
    assert!(!copy.archived);
    assert_eq!(
        (copy.name.as_str(), copy.cwd.as_str()),
        ("plans", "/elsewhere")
    );
    let history = store.read_branch(copy.active_branch, None, 10).unwrap();
    assert!(matches!(
        &history[..],
        [node] if node.payload == NodePayload::Message(Message::text(Role::User, "keep this"))
    ));
    assert_eq!(store.get_session(chat.id).unwrap(), deleted);
    assert_eq!(listed(&store), vec![copy.id]);
}
