use quip_store::{BranchSummaryPlan, MAX_RECORD_BYTES, Store, StoreError};
use quip_types::*;

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 42)
        .unwrap()
        .result
}

fn new_session(store: &mut Store) -> Session {
    let CommandResult::Session(session) = execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/tmp".into(),
            name: "Fixture".into(),
            environment: Some(EnvironmentId::new()),
            tools: None,
        },
    ) else {
        panic!("expected a session");
    };
    session
}

fn append(store: &mut Store, session: &Session, value: NodePayload) -> NodeId {
    let id = NodeId::new();
    let branch = store.get_branch(session.active_branch).unwrap();
    execute(
        store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id,
            payload: value,
            lease: None,
            consume_mail: None,
        },
    );
    id
}

fn message(role: Role, text: &str) -> NodePayload {
    NodePayload::Message(Message::text(role, text))
}

fn copy_request(session: &Session, branch: &Branch, target: SessionForkTarget) -> CommandRequest {
    CommandRequest::new(Command::ForkSession {
        source_session_id: session.id,
        expected_revision: session.metadata_revision,
        expected_context_revision: branch.context_revision,
        target,
        id: SessionId::new(),
        branch_id: BranchId::new(),
        cwd: None,
        environment: None,
    })
}

fn summary_request(session: &Session, branch: &Branch, target: NodeId) -> BranchSummaryRequest {
    BranchSummaryRequest {
        id: CommandId::new(),
        session_id: session.id,
        expected_revision: session.metadata_revision,
        expected_context_revision: branch.context_revision,
        node_id: target,
        branch_id: BranchId::new(),
        summary_node_id: NodeId::new(),
        instructions: Some("Focus on verification".into()),
    }
}

#[test]
fn branch_summary_uses_only_abandoned_ancestry_and_replays_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = new_session(&mut store);
    append(&mut store, &session, message(Role::User, "common task"));
    let common = append(
        &mut store,
        &session,
        message(Role::Assistant, "common reply"),
    );
    let old_user = append(
        &mut store,
        &session,
        message(Role::User, "earlier approach"),
    );
    let old_head = append(
        &mut store,
        &session,
        message(Role::Assistant, "earlier result"),
    );
    let old_branch = store.get_branch(session.active_branch).unwrap();
    let CommandResult::Session(working) = execute(
        &mut store,
        Command::NavigateTree {
            session_id: session.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: old_branch.context_revision,
            node_id: old_user,
            branch_id: BranchId::new(),
        },
    ) else {
        panic!("expected alternate branch");
    };
    let new_user = append(
        &mut store,
        &working,
        message(Role::User, "different approach"),
    );
    let new_head = append(
        &mut store,
        &working,
        message(Role::Assistant, "different result"),
    );
    let new_branch = store.get_branch(working.active_branch).unwrap();
    let request = summary_request(&working, &new_branch, old_head);

    assert_eq!(
        store.prepare_branch_summary(&request).unwrap(),
        BranchSummaryPlan {
            from: Some(new_head),
            common_ancestor: Some(common),
        }
    );
    let newest = store
        .read_branch_summary_entries(session.id, Some(new_head), Some(common), 1)
        .unwrap();
    assert_eq!(newest[0].id, new_head);
    let oldest = store
        .read_branch_summary_entries(session.id, newest[0].parent, Some(common), 2)
        .unwrap();
    assert_eq!(oldest.len(), 1);
    assert_eq!(oldest[0].id, new_user);
    assert_eq!(oldest[0].parent, Some(common));
    assert!(store.replay_branch_summary(&request).unwrap().is_none());
    assert_eq!(
        store.get_session(session.id).unwrap().active_branch,
        new_branch.id
    );

    let moved = store
        .commit_branch_summary(&request, Some("Verified the different approach."), 51)
        .unwrap();
    let result = store.get_branch(moved.active_branch).unwrap();
    assert_eq!(result.head, Some(request.summary_node_id));
    let summary = store
        .get_session_node(session.id, request.summary_node_id)
        .unwrap();
    assert_eq!(summary.parent, Some(old_head));
    assert_eq!(
        summary.payload,
        NodePayload::BranchSummary {
            from: new_head,
            summary: "Verified the different approach.".into(),
        }
    );
    assert_eq!(store.get_branch(old_branch.id).unwrap(), old_branch);
    assert_eq!(store.get_branch(new_branch.id).unwrap(), new_branch);
    let seq = store.last_event_sequence().unwrap();
    drop(store);

    let mut store = Store::open(path).unwrap();
    assert_eq!(
        store.replay_branch_summary(&request).unwrap(),
        Some(moved.clone())
    );
    assert_eq!(
        store.commit_branch_summary(&request, None, 52).unwrap(),
        moved
    );
    assert_eq!(store.last_event_sequence().unwrap(), seq);
    let mut different = request.clone();
    different.instructions = None;
    assert!(matches!(
        store.replay_branch_summary(&different),
        Err(StoreError::Conflict(_))
    ));
    let unrelated_command = CommandRequest {
        step_ms: None,
        id: request.id,
        command: Command::NavigateTree {
            session_id: session.id,
            expected_revision: moved.metadata_revision,
            expected_context_revision: result.context_revision,
            node_id: old_head,
            branch_id: BranchId::new(),
        },
    };
    assert!(matches!(
        store.replay_command(&unrelated_command),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn branch_summary_is_atomic_and_rechecks_context_before_switching() {
    let mut store = Store::in_memory().unwrap();
    let session = new_session(&mut store);
    let target = append(&mut store, &session, message(Role::User, "root question"));
    append(
        &mut store,
        &session,
        message(Role::Assistant, "earlier result"),
    );
    let original = store.get_branch(session.active_branch).unwrap();
    let request = summary_request(&session, &original, target);
    assert_eq!(
        store
            .prepare_branch_summary(&request)
            .unwrap()
            .common_ancestor,
        None
    );
    let seq = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.commit_branch_summary(&request, Some(" "), 51),
        Err(StoreError::Invalid(_))
    ));
    let oversized = "x".repeat(MAX_RECORD_BYTES);
    assert!(matches!(
        store.commit_branch_summary(&request, Some(&oversized), 51),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), seq);
    assert!(store.get_branch(request.branch_id).is_err());
    assert!(store.replay_branch_summary(&request).unwrap().is_none());

    append(&mut store, &session, message(Role::User, "newly appended"));
    assert!(matches!(
        store.commit_branch_summary(&request, Some("Stale summary"), 52),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        store.get_session(session.id).unwrap().active_branch,
        original.id
    );
    let updated = store.get_branch(original.id).unwrap();
    let request = summary_request(&session, &updated, target);
    let moved = store
        .commit_branch_summary(&request, Some("Root navigation summary"), 53)
        .unwrap();
    assert_eq!(moved.active_branch, request.branch_id);
    assert_eq!(
        store
            .get_session_node(session.id, request.summary_node_id)
            .unwrap()
            .parent,
        None
    );
    assert_eq!(store.get_branch(original.id).unwrap(), updated);
}

#[test]
fn current_head_navigation_has_a_replayable_empty_event_range() {
    let mut store = Store::in_memory().unwrap();
    let session = new_session(&mut store);
    append(&mut store, &session, message(Role::User, "root question"));
    let target = append(&mut store, &session, message(Role::Assistant, "root reply"));
    let branch = store.get_branch(session.active_branch).unwrap();
    let session = store.get_session(session.id).unwrap();
    let seq = store.last_event_sequence().unwrap();
    let request = CommandRequest::new(Command::NavigateTree {
        session_id: session.id,
        expected_revision: session.metadata_revision,
        expected_context_revision: branch.context_revision,
        node_id: target,
        branch_id: BranchId::new(),
    });
    let outcome = store.execute(&request, 51).unwrap();
    assert_eq!(outcome.result, CommandResult::Session(session.clone()));
    assert_eq!((outcome.first_event, outcome.last_event), (seq + 1, seq));
    assert_eq!(store.execute(&request, 52).unwrap(), outcome);

    let request = summary_request(&session, &branch, target);
    let plan = store.prepare_branch_summary(&request).unwrap();
    assert_eq!(plan.from, plan.common_ancestor);
    assert_eq!(
        store.commit_branch_summary(&request, None, 53).unwrap(),
        session
    );
    assert_eq!(
        store.replay_branch_summary(&request).unwrap(),
        Some(session)
    );
    assert_eq!(store.last_event_sequence().unwrap(), seq);
}

#[test]
fn branch_summary_rejects_foreign_targets_and_a_turn_started_during_generation() {
    let mut store = Store::in_memory().unwrap();
    let session = new_session(&mut store);
    let target = append(&mut store, &session, message(Role::User, "root question"));
    append(&mut store, &session, message(Role::Assistant, "root reply"));
    let branch = store.get_branch(session.active_branch).unwrap();
    let other = new_session(&mut store);
    let foreign_target = append(&mut store, &other, message(Role::User, "other chat"));
    let foreign = summary_request(&session, &branch, foreign_target);
    assert!(matches!(
        store.prepare_branch_summary(&foreign),
        Err(StoreError::Invalid(_))
    ));

    let request = summary_request(&session, &branch, target);
    let invalid_instructions = BranchSummaryRequest {
        instructions: Some("φ".repeat(MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES)),
        ..request.clone()
    };
    assert!(matches!(
        store.prepare_branch_summary(&invalid_instructions),
        Err(StoreError::Invalid(_))
    ));

    store.prepare_branch_summary(&request).unwrap();
    execute(
        &mut store,
        Command::BeginRun {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
        },
    );
    let seq = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.commit_branch_summary(&request, Some("Stale summary"), 51),
        Err(StoreError::Conflict(message)) if message.contains("unfinished turn")
    ));
    assert_eq!(store.last_event_sequence().unwrap(), seq);
    assert_eq!(store.get_branch(branch.id).unwrap(), branch);
    assert!(store.replay_branch_summary(&request).unwrap().is_none());
}

#[test]
fn tree_rewinds_before_user_messages_and_preserves_the_abandoned_path() {
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&journal).unwrap();
    let session = new_session(&mut store);
    let root = append(&mut store, &session, message(Role::User, "root"));
    let first = append(&mut store, &session, message(Role::Assistant, "first"));
    let old_user = append(&mut store, &session, message(Role::User, "old question"));
    let old_answer = append(&mut store, &session, message(Role::Assistant, "old answer"));
    let old_branch = store.get_branch(session.active_branch).unwrap();
    let selected = BranchId::new();
    let request = CommandRequest::new(Command::NavigateTree {
        session_id: session.id,
        expected_revision: session.metadata_revision,
        expected_context_revision: old_branch.context_revision,
        node_id: old_user,
        branch_id: selected,
    });
    let result = store.execute(&request, 44).unwrap();
    let CommandResult::Session(chat) = &result.result else {
        panic!("expected a session");
    };
    assert_eq!(chat.active_branch, selected);
    assert_eq!(store.get_branch(selected).unwrap().head, Some(first));
    let new_user = append(&mut store, chat, message(Role::User, "new question"));
    let new_answer = append(&mut store, chat, message(Role::Assistant, "new answer"));
    assert_eq!(store.execute(&request, 50).unwrap(), result);
    assert_eq!(store.get_branch(selected).unwrap().head, Some(new_answer));
    assert_eq!(
        store.get_branch(old_branch.id).unwrap().head,
        Some(old_answer)
    );
    drop(store);

    let store = Store::open(journal).unwrap();
    let page = store.read_session_tree(chat.id, None, 3).unwrap();
    assert_eq!(page.branch.head, Some(new_answer));
    assert_eq!(
        page.entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [new_answer, new_user, old_answer]
    );
    assert!(page.entries[0].on_active_path);
    assert!(!page.entries[2].on_active_path);
    let tail = store.read_session_tree(chat.id, page.next, 3).unwrap();
    assert_eq!(
        tail.entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [old_user, first, root]
    );
    assert!(tail.next.is_none());
}

#[test]
fn clone_remaps_context_targets_and_fork_copies_an_inactive_users_prefix() {
    let mut store = Store::in_memory().unwrap();
    let session = new_session(&mut store);
    let root = append(&mut store, &session, message(Role::User, "root"));
    append(&mut store, &session, message(Role::Assistant, "answer"));
    let selected = append(
        &mut store,
        &session,
        message(Role::User, "alternate question"),
    );
    let old_branch = store.get_branch(session.active_branch).unwrap();
    let CommandResult::Session(session) = execute(
        &mut store,
        Command::NavigateTree {
            session_id: session.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: old_branch.context_revision,
            node_id: selected,
            branch_id: BranchId::new(),
        },
    ) else {
        panic!("expected a session");
    };
    append(
        &mut store,
        &session,
        NodePayload::ContextEdit {
            target: root,
            replacement: Some(vec![ContentBlock::text("edited root")]),
        },
    );
    let active = store.get_branch(session.active_branch).unwrap();
    let clone = copy_request(&session, &active, SessionForkTarget::ActiveLeaf);
    let clone_outcome = store.execute(&clone, 51).unwrap();
    let CommandResult::Session(cloned) = &clone_outcome.result else {
        panic!()
    };
    assert_eq!(cloned.root_id, cloned.id);
    assert_ne!(cloned.id, session.id);
    assert_eq!(cloned.parent_id, None);
    assert_eq!(
        cloned.copied_from,
        Some(SessionCopySource {
            session_id: session.id,
            head: active.head,
        })
    );
    assert_eq!(cloned.environment, session.environment);
    let nodes = store.read_branch(cloned.active_branch, None, 10).unwrap();
    assert_eq!(nodes.len(), 3);
    assert_ne!(root, nodes[2].id);
    assert!(
        matches!(&nodes[0].payload, NodePayload::ContextEdit { target, .. } if *target == nodes[2].id)
    );
    assert_eq!(store.execute(&clone, 52).unwrap(), clone_outcome);
    assert!(store.active_run(cloned.id).unwrap().is_none());

    let fork = copy_request(&session, &active, SessionForkTarget::BeforeUser(selected));
    let CommandResult::Session(forked) = store.execute(&fork, 53).unwrap().result else {
        panic!()
    };
    let fork_nodes = store.read_branch(forked.active_branch, None, 10).unwrap();
    assert_eq!(fork_nodes.len(), 2);
    assert_eq!(fork_nodes[0].payload, message(Role::Assistant, "answer"));
    assert_eq!(
        store.get_branch(old_branch.id).unwrap().head,
        Some(selected)
    );
    assert_eq!(store.get_branch(active.id).unwrap(), active);
}

#[test]
fn tree_cas_and_running_executor_reject_branch_mutations_atomically() {
    let mut store = Store::in_memory().unwrap();
    let session = new_session(&mut store);
    let first = append(&mut store, &session, message(Role::User, "first"));
    let branch = store.get_branch(session.active_branch).unwrap();
    let stale = copy_request(&session, &branch, SessionForkTarget::ActiveLeaf);
    append(&mut store, &session, message(Role::Assistant, "new answer"));
    assert!(matches!(
        store.execute(&stale, 55),
        Err(StoreError::Conflict(_))
    ));
    let branch = store.get_branch(session.active_branch).unwrap();
    let CommandResult::Run(run) = execute(
        &mut store,
        Command::BeginRun {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
        },
    ) else {
        panic!("expected a run")
    };
    let last = store.last_event_sequence().unwrap();
    let navigate = CommandRequest::new(Command::NavigateTree {
        session_id: session.id,
        expected_revision: session.metadata_revision,
        expected_context_revision: branch.context_revision,
        node_id: first,
        branch_id: BranchId::new(),
    });
    let fork = copy_request(&session, &branch, SessionForkTarget::BeforeUser(first));
    assert!(matches!(
        store.execute(&navigate, 56),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.execute(&fork, 56),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), last);
    assert_eq!(store.list_sessions(10).unwrap().len(), 1);

    let CommandResult::Run(paused) = execute(
        &mut store,
        Command::SetRunState {
            lease: run.lease(),
            state: RunState::Paused,
            reason: None,
        },
    ) else {
        panic!("expected a paused run")
    };
    let last = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.execute(&navigate, 57),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), last);
    assert_eq!(
        store.get_session(session.id).unwrap().active_branch,
        branch.id
    );
    let resumed = execute(
        &mut store,
        Command::ResumeRun {
            run_id: paused.id,
            expected_epoch: paused.epoch,
        },
    );
    assert!(matches!(resumed, CommandResult::Run(run) if run.state == RunState::Running));
}

#[test]
fn tree_copy_uses_resolved_labels_and_preserves_checkpoints() {
    let mut store = Store::in_memory().unwrap();
    let source = new_session(&mut store);
    let first = append(&mut store, &source, message(Role::User, "question"));
    let label_value = |target, label: Option<&str>| {
        NodePayload::ImportedMetadata(ImportedMetadata::Label {
            target,
            label: label.map(str::to_owned),
        })
    };
    let old_label = append(&mut store, &source, label_value(first, Some("superseded")));
    let answer = append(&mut store, &source, message(Role::Assistant, "answer"));
    let old_revision = store
        .get_branch(source.active_branch)
        .unwrap()
        .context_revision;
    let checkpoint = append(
        &mut store,
        &source,
        NodePayload::Compaction {
            summary: "past work".into(),
            first_kept: Some(old_label),
            source_revision: old_revision,
            system_checkpoint: SystemPatch::default(),
            controller_notes: Some(CheckpointNotes {
                recent_tools: Some(CheckpointTools {
                    calls: vec![CheckpointTool {
                        call_id: "call_old".into(),
                        name: "read".into(),
                        result: first,
                    }],
                    text: format!("read_history id {first}"),
                }),
                ..Default::default()
            }),
        },
    );
    let CommandResult::Branch(sibling) = execute(
        &mut store,
        Command::ForkBranch {
            session_id: source.id,
            id: BranchId::new(),
            from: Some(first),
        },
    ) else {
        panic!("expected a branch")
    };
    let sibling_session = Session {
        active_branch: sibling.id,
        ..source.clone()
    };
    append(
        &mut store,
        &sibling_session,
        label_value(first, Some("resolved label")),
    );
    append(
        &mut store,
        &sibling_session,
        label_value(answer, Some("removed label")),
    );
    append(&mut store, &sibling_session, label_value(answer, None));
    append(
        &mut store,
        &source,
        label_value(sibling.head.unwrap(), Some("final label")),
    );

    let page = store.read_session_tree(source.id, None, 10).unwrap();
    let root = page.entries.iter().find(|entry| entry.id == first).unwrap();
    assert_eq!(root.label.as_deref(), Some("final label"));
    assert_eq!(root.label_timestamp, Some(42));
    let response = page
        .entries
        .iter()
        .find(|entry| entry.id == answer)
        .unwrap();
    assert_eq!(response.label, None);
    assert_eq!(response.label_timestamp, None);

    // A label changed on an inactive branch is still the session's current label.
    append(
        &mut store,
        &sibling_session,
        label_value(first, Some("from other branch")),
    );
    let page = store.read_session_tree(source.id, page.next, 10).unwrap();
    let root = page.entries.iter().find(|entry| entry.id == first).unwrap();
    assert_eq!(root.label.as_deref(), Some("from other branch"));
    let active = store.get_branch(source.active_branch).unwrap();
    let request = copy_request(&source, &active, SessionForkTarget::ActiveLeaf);
    let CommandResult::Session(clone) = store.execute(&request, 51).unwrap().result else {
        panic!("expected a clone")
    };
    let nodes = store.read_branch(clone.active_branch, None, 10).unwrap();
    assert_eq!(nodes.len(), 4);
    assert!(matches!(
        &nodes[0].payload,
        NodePayload::ImportedMetadata(ImportedMetadata::Label { target, label })
            if *target == nodes[3].id && label.as_deref() == Some("from other branch")
    ));
    assert!(matches!(
        &nodes[1].payload,
        NodePayload::Compaction { first_kept, source_revision, .. }
            if *first_kept == Some(nodes[2].id) && *source_revision == 2
    ));
    let original = store
        .get_session_node(source.id, checkpoint)
        .unwrap()
        .payload;
    for copied in [
        nodes[1].payload.clone(),
        quip_store::without_system_prompt(original),
    ] {
        let NodePayload::Compaction {
            controller_notes: Some(notes),
            ..
        } = copied
        else {
            panic!("missing checkpoint");
        };
        assert_eq!(notes, CheckpointNotes::default());
    }
    assert_eq!(nodes[2].payload, message(Role::Assistant, "answer"));
    assert_eq!(nodes[3].payload, message(Role::User, "question"));
    assert_eq!(
        store
            .get_session_node(source.id, checkpoint)
            .unwrap()
            .parent,
        Some(answer)
    );
}

#[test]
fn tree_tool_preview_finds_the_call_on_its_own_ancestry() {
    let mut store = Store::in_memory().unwrap();
    let session = new_session(&mut store);
    let user = append(&mut store, &session, message(Role::User, "read a file"));
    let call = |path: &str| {
        let mut message = Message::text(Role::Assistant, "");
        message.content = vec![ContentBlock::ToolCall {
            call_id: "reused-id".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": path}),
            item: None,
        }];
        NodePayload::Message(message)
    };
    append(&mut store, &session, call("note.txt"));
    let mut result = Message::text(Role::Tool, "file text hidden from the tree");
    result.tool_call_id = Some("reused-id".into());
    let tool = append(&mut store, &session, NodePayload::Message(result));
    let CommandResult::Branch(sibling) = execute(
        &mut store,
        Command::ForkBranch {
            session_id: session.id,
            id: BranchId::new(),
            from: Some(user),
        },
    ) else {
        panic!("expected a branch")
    };
    let sibling_session = Session {
        active_branch: sibling.id,
        ..session.clone()
    };
    append(&mut store, &sibling_session, call("unrelated.txt"));

    let page = store.read_session_tree(session.id, None, 10).unwrap();
    let result = page.entries.iter().find(|entry| entry.id == tool).unwrap();
    assert_eq!(result.kind, TreeEntryKind::Tool);
    assert_eq!(result.preview, "[read: note.txt]");
}

#[test]
fn tree_label_cas_replay_and_clear_use_the_latest_label() {
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&journal).unwrap();
    let source = new_session(&mut store);
    let target = append(&mut store, &source, message(Role::User, "first"));
    let other = new_session(&mut store);
    let foreign = append(&mut store, &other, message(Role::User, "foreign"));
    let set = |target, label, context_revision| {
        CommandRequest::new(Command::SetTreeLabel {
            session_id: source.id,
            node_id: target,
            label,
            expected_revision: source.metadata_revision,
            expected_context_revision: context_revision,
        })
    };
    let last = store.last_event_sequence().unwrap();
    for (node, label) in [
        (foreign, "label".to_owned()),
        (target, " ".into()),
        (target, "line\nbreak".into()),
        (target, "a".repeat(MAX_TREE_LABEL_BYTES + 1)),
    ] {
        assert!(matches!(
            store.execute(&set(node, Some(label), 1), 60),
            Err(StoreError::Invalid(_))
        ));
    }
    assert_eq!(last, store.last_event_sequence().unwrap());

    let label_text = "λ".repeat(MAX_TREE_LABEL_BYTES / 2);
    let label = set(target, Some(format!("  {label_text}  ")), 1);
    let clear_stale = set(target, None, 1);
    let applied = store.execute(&label, 61).unwrap();
    assert_eq!(store.execute(&label, 62).unwrap(), applied);
    let CommandResult::Node { node, branch } = &applied.result else {
        panic!("expected a label node")
    };
    assert!(matches!(
        &node.payload,
        NodePayload::ImportedMetadata(ImportedMetadata::Label { target: id, label })
            if *id == target && label.as_deref() == Some(label_text.as_str())
    ));
    assert!(matches!(
        store.execute(&clear_stale, 63),
        Err(StoreError::Conflict(_))
    ));
    drop(store);

    let mut store = Store::open(journal).unwrap();
    let label_for_target = |store: &Store| {
        store
            .read_session_tree(source.id, None, 10)
            .unwrap()
            .entries
            .into_iter()
            .find(|entry| entry.id == target)
            .unwrap()
    };
    let entry = label_for_target(&store);
    assert_eq!(entry.label.as_deref(), Some(label_text.as_str()));
    assert_eq!(entry.label_timestamp, Some(61));
    store
        .execute(&set(target, None, branch.context_revision), 64)
        .unwrap();
    let cleared = label_for_target(&store);
    assert_eq!(cleared.label, None);
    assert_eq!(cleared.label_timestamp, None);
}

#[test]
fn stats_pages_allow_interleaved_writes_without_mixing_snapshots() {
    let mut store = Store::in_memory().unwrap();
    let blobs = quip_store::BlobStore::in_memory();
    let session = new_session(&mut store);
    let other = new_session(&mut store);
    for i in 0..257 {
        if i % 40 == 0 {
            append(&mut store, &other, message(Role::User, "other chat"));
        }
        append(&mut store, &session, message(Role::User, "original"));
    }
    let incomplete = store.begin_session_stats(session.id).unwrap();
    assert!(matches!(
        incomplete.finish(&blobs),
        Err(StoreError::Invalid(_))
    ));
    let mut scan = store.begin_session_stats(session.id).unwrap();
    assert!(!scan.has_sources());
    let mut pages = 0;
    while scan.has_more() {
        append(&mut store, &session, message(Role::Assistant, "new reply"));
        scan = scan.advance(&store).unwrap();
        pages += 1;
        assert!(pages <= 3);
    }
    assert_eq!(pages, 3);
    let original = scan.finish(&blobs).unwrap();
    assert_eq!(
        (original.total_messages, original.user_messages),
        (257, 257)
    );
    let current = store.session_stats(session.id, &blobs).unwrap();
    assert_eq!(
        (current.total_messages, current.assistant_messages),
        (260, 3)
    );
}

#[test]
fn stats_count_every_native_branch_once_and_keep_cache_inside_prompt_volume() {
    let mut store = Store::in_memory().unwrap();
    let blobs = quip_store::BlobStore::in_memory();
    let unrelated = new_session(&mut store);
    append(&mut store, &unrelated, message(Role::User, "separate chat"));
    let session = new_session(&mut store);
    assert_eq!(
        store.session_stats(session.id, &blobs).unwrap(),
        SessionStats::default()
    );
    assert!(matches!(
        store.session_stats(SessionId::new(), &blobs),
        Err(StoreError::NotFound { .. })
    ));

    let question = append(&mut store, &session, message(Role::User, "abandoned"));
    let mut assistant = Message::text(Role::Assistant, "opening files");
    for call in ["a", "b"] {
        assistant.content.push(ContentBlock::ToolCall {
            call_id: call.into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            item: None,
        });
    }
    assistant.usage = Some(TokenUsage {
        input: 100,
        output: 8,
        cache_read: 50,
        cache_write: 20,
        generation: None,
    });
    append(&mut store, &session, NodePayload::Message(assistant));
    append(&mut store, &session, message(Role::Tool, "file"));
    let branch = store.get_branch(session.active_branch).unwrap();
    let CommandResult::Session(alternate) = execute(
        &mut store,
        Command::NavigateTree {
            session_id: session.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            node_id: question,
            branch_id: BranchId::new(),
        },
    ) else {
        panic!("expected alternate branch")
    };
    for _ in 0..105 {
        append(&mut store, &alternate, message(Role::User, "other path"));
    }
    let revision = store
        .get_branch(alternate.active_branch)
        .unwrap()
        .context_revision;
    append(
        &mut store,
        &alternate,
        NodePayload::Compaction {
            summary: "checkpoint".into(),
            first_kept: None,
            source_revision: revision,
            system_checkpoint: SystemPatch::default(),
            controller_notes: None,
        },
    );
    let stats = store.session_stats(session.id, &blobs).unwrap();
    let usage = TokenUsage {
        input: 100,
        output: 8,
        cache_read: 50,
        cache_write: 20,
        generation: None,
    };
    assert_eq!(
        stats,
        SessionStats {
            total_messages: 108,
            user_messages: 106,
            assistant_messages: 1,
            tool_calls: 2,
            tool_results: 1,
            by_model: vec![ModelUsage {
                requests: 1,
                usage: usage.clone(),
                ..Default::default()
            }],
            usage,
            cost_usd: 0.0,
        }
    );
}

/// Claude and Codex replies keep the cached part of the prompt apart from
/// their input, as session files do, so the statistics add it to their
/// input; a local model's input already holds it.
#[test]
fn stats_add_the_cache_to_the_input_of_claude_and_codex_replies() {
    let mut store = Store::in_memory().unwrap();
    let blobs = quip_store::BlobStore::in_memory();
    let session = new_session(&mut store);
    for (model, input, output, cache_read, cache_write) in [
        ("local-qwen4", 1_000, 50, 800, 0),
        ("claude/claude-opus-5-5", 14, 41, 4_096, 322),
        ("codex/gpt-5.5", 1_104, 58, 4_096, 0),
        // Only the reserved prefix with its slash names a provider.
        ("claude-opus-5-5", 600, 10, 400, 0),
    ] {
        append(&mut store, &session, message(Role::User, "a question"));
        let mut reply = Message::text(Role::Assistant, "an answer");
        reply.model = Some(model.into());
        reply.usage = Some(TokenUsage {
            input,
            output,
            cache_read,
            cache_write,
            generation: None,
        });
        append(&mut store, &session, NodePayload::Message(reply));
    }
    let stats = store.session_stats(session.id, &blobs).unwrap();
    let inputs: Vec<_> = stats.by_model.iter().map(|row| row.usage.input).collect();
    assert_eq!(inputs, [1_000, 4_432, 5_200, 600]);
    assert!(
        stats
            .by_model
            .iter()
            .all(|row| row.backend.is_none() && row.speed.samples == 0)
    );
    assert_eq!(
        stats.usage,
        TokenUsage {
            input: 1_000 + 4_432 + 5_200 + 600,
            output: 159,
            cache_read: 9_392,
            cache_write: 322,
            generation: None,
        }
    );
}

#[test]
fn stats_separate_effective_configurations_and_weight_measured_replies() {
    let mut store = Store::in_memory().unwrap();
    let session = new_session(&mut store);
    let blobs = quip_store::BlobStore::in_memory();
    for (model, backend, effort, context_tokens, micros) in [
        ("local", "llama.cpp", "high", 262_144, Some(1_000_000)),
        ("local", "oMLX", "high", 262_144, Some(500_000)),
        ("local", "llama.cpp", "low", 262_144, Some(500_000)),
        ("local", "llama.cpp", "high", 131_072, None),
        ("other", "llama.cpp", "high", 262_144, None),
        ("local", "llama.cpp", "high", 262_144, Some(3_000_000)),
    ] {
        let mut reply = Message::text(Role::Assistant, "answer");
        reply.model = Some(model.into());
        reply.usage = Some(TokenUsage {
            input: 100,
            cache_read: 60,
            output: 31,
            generation: Some(Box::new(GenerationSample {
                backend: backend.into(),
                effort: Some(effort.into()),
                context_tokens,
                first_output_ms: Some(28),
                decode_us: micros,
                thinking_finished_at: None,
                hardware: None,
            })),
            ..Default::default()
        });
        append(&mut store, &session, NodePayload::Message(reply));
    }
    // A standalone usage event has no reliable link to the preceding model.
    append(
        &mut store,
        &session,
        NodePayload::ImportedMetadata(ImportedMetadata::Usage(TokenUsage {
            input: 20,
            output: 3,
            cache_read: 4,
            cache_write: 2,
            generation: None,
        })),
    );
    let stats = store.session_stats(session.id, &blobs).unwrap();
    assert_eq!(stats.by_model.len(), 6);
    let row = &stats.by_model[0];
    assert_eq!(row.requests, 2);
    assert_eq!(
        (row.usage.input, row.usage.cache_read, row.usage.output),
        (200, 120, 62)
    );
    assert_eq!(row.speed.minimum(), Some(10.0));
    assert_eq!(row.speed.average(), Some(15.0));
    assert_eq!(row.speed.maximum(), Some(30.0));
    assert_eq!(row.speed.first_ms(), Some(28.0));
    assert_eq!(stats.by_model[3].speed.samples, 0);
    let anonymous = &stats.by_model[5];
    assert_eq!(anonymous.model, None);
    assert_eq!((anonymous.requests, anonymous.usage.input), (1, 26));
    assert_eq!((stats.usage.input, stats.usage.output), (626, 189));
    assert!(stats.usage.generation.is_none());
    assert!(
        stats
            .by_model
            .iter()
            .all(|row| row.usage.generation.is_none())
    );
}

#[test]
fn ancestry_pages_run_from_a_node_to_the_root_and_refuse_other_sessions_nodes() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let session = new_session(&mut store);
    let first = append(&mut store, &session, message(Role::User, "one"));
    let second = append(&mut store, &session, message(Role::Assistant, "two"));
    let third = append(&mut store, &session, message(Role::User, "three"));
    let ids = |nodes: Vec<ConversationNode>| nodes.iter().map(|node| node.id).collect::<Vec<_>>();
    assert_eq!(
        ids(store.read_ancestry(session.id, third, 100).unwrap()),
        [third, second, first]
    );
    // A middle node starts there, and a page continues from its last parent.
    assert_eq!(
        ids(store.read_ancestry(session.id, second, 1).unwrap()),
        [second]
    );
    assert_eq!(
        ids(store.read_ancestry(session.id, first, 100).unwrap()),
        [first]
    );
    // Another chat's node is refused.
    let other = new_session(&mut store);
    let foreign = append(&mut store, &other, message(Role::User, "elsewhere"));
    assert!(matches!(
        store.read_ancestry(session.id, foreign, 100),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn copied_history_points_back_to_the_original_session() {
    check_copied_head(false);
    check_copied_head(true);
}

fn check_copied_head(compact: bool) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("journal");
    let mut store = Store::open(&path).unwrap();
    let source = new_session(&mut store);
    append(&mut store, &source, message(Role::User, "source"));
    let branch = store.get_branch(source.active_branch).unwrap();
    let request = copy_request(&source, &branch, SessionForkTarget::ActiveLeaf);
    let CommandResult::Session(copy) = store.execute(&request, 51).unwrap().result else {
        panic!()
    };
    let address = if compact {
        let branch = store.get_branch(copy.active_branch).unwrap();
        let summary = quip_store::checkpoint_payload(
            "summary".into(),
            None,
            branch.context_revision,
            SystemPatch::default(),
        )
        .unwrap();
        let status = store
            .commit_compaction(
                &CompactionRequest {
                    id: CommandId::new(),
                    session_id: copy.id,
                    expected_revision: copy.metadata_revision,
                    expected_context_revision: branch.context_revision,
                    summary_node_id: NodeId::new(),
                    instructions: None,
                },
                Some(summary),
                52,
            )
            .unwrap();
        assert!(matches!(status, CompactionStatus::Completed(_)));
        "$.result.data.data.copied_from"
    } else {
        "$.result.data.copied_from"
    };
    store.check_consistency().unwrap();
    // The copy's head is a real node but belongs to a different session.
    let wrong_head = store.get_branch(copy.active_branch).unwrap().head.unwrap();
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE commands SET outcome=json_set(outcome, ?1 || '.head', ?2)
         WHERE json_type(outcome, ?1)='object'",
            [address, &wrong_head.to_string()],
        )
        .unwrap(),
        1
    );
    drop(db);
    assert!(matches!(Store::check_journal(&path),
        Err(StoreError::Corrupt(reason)) if reason.contains("missing record")));
}

mod context_pages {
    use super::*;
    use quip_store::{ContextCursor, ContextPages, ContextRead, ContextReader, ContextRequest};

    fn request(branch_id: BranchId, after: Option<&ContextCursor>) -> ContextRequest {
        ContextRequest {
            branch_id,
            max_text_bytes: usize::MAX,
            max_messages: usize::MAX,
            after: after.cloned(),
        }
    }

    fn read(store: &Store, id: BranchId, after: Option<&ContextCursor>) -> ContextPages {
        let ContextRead::Complete(pages) = store.read_context_pages(request(id, after)).unwrap()
        else {
            panic!("unbounded read hit a limit")
        };
        pages
    }

    fn hidden() -> NodePayload {
        NodePayload::UserShell(UserShellResult {
            command: "true".into(),
            output: "hidden".into(),
            exit_code: Some(0),
            cancelled: false,
            exclude_from_context: true,
            truncated: false,
        })
    }

    #[test]
    fn only_a_contiguous_append_can_reuse_a_cursor() {
        let mut store = Store::in_memory().unwrap();
        let session = new_session(&mut store);
        let id = session.active_branch;
        let root = append(&mut store, &session, message(Role::User, "initial"));
        let first = read(&store, id, None).cursor;
        let unchanged = read(&store, id, Some(&first));
        assert!(unchanged.appended);
        assert!(unchanged.nodes.is_empty());
        append(&mut store, &session, hidden());
        let reply = append(&mut store, &session, message(Role::Assistant, "answer"));
        let delta = read(&store, id, Some(&first));
        assert!(delta.appended);
        assert_eq!(delta.nodes.len(), 1);
        assert_eq!(delta.nodes[0].id, reply);

        // Neither a revision gap nor a head change at the same revision
        // proves an append, even if the old node remains an ancestor.
        let mut gap = delta.cursor.branch().clone();
        gap.context_revision += 1;
        let mut changed = first.branch().clone();
        changed.head = Some(reply);
        for branch in [gap, changed] {
            let mut reader = ContextReader::new(request(id, Some(&first)), branch).unwrap();
            for node in store.read_branch(id, None, 10).unwrap() {
                assert_eq!(reader.next_id(), Some(node.id));
                reader.push(node).unwrap();
            }
            let ContextRead::Complete(pages) = reader.finish().unwrap() else {
                panic!()
            };
            assert!(!pages.appended);
            assert_eq!(pages.nodes.len(), 2);
        }

        let CommandResult::Branch(sibling) = execute(
            &mut store,
            Command::ForkBranch {
                session_id: session.id,
                id: BranchId::new(),
                from: Some(root),
            },
        ) else {
            panic!()
        };
        let sibling_pages = read(&store, sibling.id, Some(&first));
        assert!(!sibling_pages.appended);
        assert_eq!(sibling_pages.nodes[0].id, root);
        let back = read(&store, id, Some(&sibling_pages.cursor));
        assert!(!back.appended);
        assert_eq!(back.nodes.len(), 2);

        append(
            &mut store,
            &session,
            NodePayload::ContextEdit {
                target: root,
                replacement: Some(vec![ContentBlock::text("changed")]),
            },
        );
        let edited = read(&store, id, Some(&back.cursor));
        assert!(!edited.appended);
        assert_eq!(edited.nodes.len(), 3);
        let copy = copy_request(
            &session,
            edited.cursor.branch(),
            SessionForkTarget::ActiveLeaf,
        );
        let CommandResult::Session(copied) = store.execute(&copy, 100).unwrap().result else {
            panic!()
        };
        let fork = read(&store, copied.active_branch, Some(&edited.cursor));
        assert!(!fork.appended);
        assert_eq!(fork.nodes.len(), 3);
        assert_ne!(fork.nodes[2].id, root);
        assert!(
            matches!(fork.nodes[0].payload, NodePayload::ContextEdit { target, .. } if target == fork.nodes[2].id)
        );
    }

    #[test]
    fn retained_system_records_charge_bytes_and_excluded_boundary_ends_the_walk() {
        let mut store = Store::in_memory().unwrap();
        let session = new_session(&mut store);
        let id = session.active_branch;
        append(&mut store, &session, message(Role::User, "discard"));
        let boundary = append(&mut store, &session, hidden());
        append(&mut store, &session, message(Role::System, "old prompt"));
        append(&mut store, &session, message(Role::User, "retained"));
        let cursor = read(&store, id, None).cursor;
        append(
            &mut store,
            &session,
            NodePayload::Compaction {
                summary: "summary".into(),
                first_kept: Some(boundary),
                source_revision: cursor.branch().context_revision,
                system_checkpoint: SystemPatch::default(),
                controller_notes: None,
            },
        );
        let compacted = read(&store, id, Some(&cursor));
        assert!(!compacted.appended);
        assert_eq!(compacted.nodes.len(), 3);
        append(&mut store, &session, message(Role::Assistant, "reply"));
        let delta = read(&store, id, Some(&compacted.cursor));
        assert!(delta.appended);
        assert_eq!(delta.nodes.len(), 1);
        let full = read(&store, id, None);
        let bytes = full
            .nodes
            .iter()
            .map(|node| serde_json::to_vec(node).unwrap().len())
            .sum();
        // A new tail message raises the maximum checked count to three,
        // reached on the retained system record.
        for after in [None, Some(&compacted.cursor), Some(&delta.cursor)] {
            let mut bounded = request(id, after);
            bounded.max_text_bytes = bytes;
            bounded.max_messages = 3;
            assert!(matches!(
                store.read_context_pages(bounded.clone()).unwrap(),
                ContextRead::Complete(_)
            ));
            bounded.max_messages -= 1;
            assert!(matches!(
                store.read_context_pages(bounded.clone()).unwrap(),
                ContextRead::MessageLimit
            ));
            bounded.max_text_bytes -= 1;
            assert!(matches!(
                store.read_context_pages(bounded).unwrap(),
                ContextRead::TextLimit
            ));
        }
    }

    #[test]
    fn incomplete_or_cyclic_ancestry_is_never_projected() {
        let mut store = Store::in_memory().unwrap();
        let session = new_session(&mut store);
        let id = session.active_branch;
        let root = append(&mut store, &session, hidden());
        let next = append(&mut store, &session, hidden());
        let branch = store.get_branch(id).unwrap();
        let start = || ContextReader::new(request(id, None), branch.clone()).unwrap();
        let mut path = store.read_branch(id, None, 2).unwrap();

        let mut reader = start();
        reader.push(path[0].clone()).unwrap();
        assert!(matches!(reader.finish(), Err(StoreError::Corrupt(_))));
        let mut reader = start();
        path[1].parent = Some(next);
        reader.push(path[0].clone()).unwrap();
        assert!((0..4).any(|index| matches!(
            reader.push(path[(index + 1) % 2].clone()),
            Err(StoreError::Corrupt(_))
        )));

        let mut reader = start();
        path[0].payload = NodePayload::Compaction {
            summary: "missing range".into(),
            source_revision: 1,
            system_checkpoint: SystemPatch::default(),
            first_kept: Some(NodeId::new()),
            controller_notes: None,
        };
        reader.push(path[0].clone()).unwrap();
        assert_eq!(reader.next_id(), Some(root));
        path[1].parent = None;
        assert!(matches!(
            reader.push(path[1].clone()),
            Err(StoreError::Corrupt(_))
        ));
    }

    #[test]
    fn restarting_reads_the_same_multi_page_history_and_one_more_append() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let session = new_session(&mut store);
        let id = session.active_branch;
        for _ in 0..=MAX_QUERY_ITEMS {
            append(&mut store, &session, message(Role::User, "past"));
        }
        let previous = read(&store, id, None);
        assert_eq!(previous.nodes.len(), MAX_QUERY_ITEMS as usize + 1);
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let restarted = read(&store, id, None);
        assert!(!restarted.appended);
        assert_eq!(restarted.nodes, previous.nodes);
        let head = append(&mut store, &session, message(Role::Assistant, "new"));
        let delta = read(&store, id, Some(&restarted.cursor));
        assert!(delta.appended);
        assert_eq!(delta.nodes.len(), 1);
        assert_eq!(delta.nodes[0].id, head);
    }
}

#[test]
fn anonymous_copy_keeps_only_active_context_and_owns_all_its_blobs() {
    use quip_store::BlobStore;
    let mut store = Store::in_memory().unwrap();
    let source = new_session(&mut store);
    let id = source.active_branch;
    let blobs = BlobStore::in_memory();
    let body = "the complete saved text";
    let text = blobs.put(body.as_bytes(), "text/plain", 100).unwrap();
    let section = blobs.put_section("checkpoint instructions").unwrap();
    let first = append(&mut store, &source, message(Role::User, "question"));
    let CommandResult::Branch(sibling) = execute(
        &mut store,
        Command::ForkBranch {
            session_id: source.id,
            id: BranchId::new(),
            from: Some(first),
        },
    ) else {
        panic!("expected branch")
    };
    append(
        &mut store,
        &Session {
            active_branch: sibling.id,
            ..source.clone()
        },
        message(Role::User, "unrelated branch"),
    );
    append(
        &mut store,
        &source,
        NodePayload::ContextEdit {
            target: first,
            replacement: Some(vec![ContentBlock::TextBlob {
                source: text.clone(),
                preview: "preview".into(),
                kind: TextBlobKind::Text,
                seal: None,
                item: None,
            }]),
        },
    );
    let revision = store.get_branch(id).unwrap().context_revision;
    append(
        &mut store,
        &source,
        NodePayload::Compaction {
            first_kept: Some(first),
            source_revision: revision,
            summary: "checkpoint".into(),
            system_checkpoint: SystemPatch {
                sections: vec![(
                    "intro".into(),
                    Some(SectionText::Blob {
                        blob: section.clone(),
                    }),
                )],
                ..Default::default()
            },
            controller_notes: None,
        },
    );
    store
        .set_chat_model_preferences(
            source.id,
            ChatModelPreferences {
                context_tokens: Some(262_144),
                ..Default::default()
            },
            43,
        )
        .unwrap();
    execute(
        &mut store,
        Command::SetChatTools {
            session_id: source.id,
            expected_revision: 0,
            flags: ToolFlags {
                no_tools: Some(NoTools::All),
                ..Default::default()
            },
        },
    );
    let active = store.get_branch(id).unwrap();
    let create = CommandRequest::new(Command::CreateSession {
        id: SessionId::new(),
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: "/tmp".into(),
        name: String::new(),
        environment: None,
        tools: None,
    });
    let cursor = store.last_event_sequence().unwrap();
    assert!(
        store
            .anonymous_copy(
                &store.get_branch(sibling.id).unwrap(),
                create.clone(),
                &blobs,
                45
            )
            .is_err()
    );
    assert!(
        store
            .anonymous_copy(&active, create.clone(), &BlobStore::in_memory(), 45)
            .is_err()
    );
    let (mut private, copied, receipt) = store.anonymous_copy(&active, create, &blobs, 45).unwrap();
    drop(blobs);
    assert!(copied.is_ephemeral());
    assert_eq!(copied.read_range(&text, 0, 100).unwrap(), body.as_bytes());
    assert_eq!(
        copied.read_range(&section, 0, 100).unwrap(),
        b"checkpoint instructions"
    );
    let CommandResult::Session(copy) = receipt.result else {
        panic!("expected a chat")
    };
    assert_eq!(
        private
            .chat_model_preferences(copy.id)
            .unwrap()
            .context_tokens,
        Some(262_144)
    );
    assert_eq!(
        private.chat_tool_flags(copy.id).unwrap().flags.no_tools,
        Some(NoTools::All)
    );
    let path = private.read_branch(copy.active_branch, None, 8).unwrap();
    assert_eq!(path.len(), 3);
    assert_ne!(path[2].id, first);
    assert!(
        matches!(path[0].payload, NodePayload::Compaction { first_kept: Some(node), .. } if node == path[2].id)
    );
    assert!(
        matches!(path[1].payload, NodePayload::ContextEdit { target, .. } if target == path[2].id)
    );
    append(&mut private, &copy, message(Role::User, "private only"));
    private.check_consistency().unwrap();
    assert!(private.get_session(source.id).is_err());
    assert!(store.get_session(copy.id).is_err());
    assert_eq!(store.last_event_sequence().unwrap(), cursor);
    assert_eq!(store.get_branch(id).unwrap(), active);
}

#[test]
fn activity_checks_only_new_nodes_and_detects_silent_branch_changes() {
    let mut store = Store::in_memory().unwrap();
    let first = new_session(&mut store);
    let other = new_session(&mut store);
    let start = store
        .session_activity(first.id, first.active_branch, None)
        .unwrap()
        .1;
    assert_eq!(start, UsageCursor::default());
    let common = append(&mut store, &first, message(Role::Assistant, "common"));
    append(&mut store, &first, message(Role::Assistant, "old tip"));
    let branch = store.get_branch(first.active_branch).unwrap();
    let CommandResult::Session(view) = execute(
        &mut store,
        Command::NavigateTree {
            session_id: first.id,
            expected_revision: first.metadata_revision,
            expected_context_revision: branch.context_revision,
            node_id: common,
            branch_id: BranchId::new(),
        },
    ) else {
        panic!("alternate branch")
    };
    assert_ne!(view.active_branch, first.active_branch);
    let check = |store: &Store, after| {
        store
            .session_activity(first.id, view.active_branch, after)
            .unwrap()
    };
    let (current, base, changed) = check(&store, None);
    assert_eq!(current, view);
    assert!(!changed);
    assert!(check(&store, Some(start)).2);
    append(
        &mut store,
        &other,
        message(Role::Assistant, "other session"),
    );
    assert_eq!(check(&store, Some(base)), (view.clone(), base, false));
    for _ in 0..128 {
        append(&mut store, &view, message(Role::User, "current"));
    }
    let (_, page, changed) = check(&store, Some(base));
    assert!(!changed);
    append(&mut store, &view, message(Role::Assistant, "over budget"));
    assert!(check(&store, Some(base)).2);
    let (_, next, changed) = check(&store, Some(page));
    assert!(!changed);
    let visible = store.get_branch(view.active_branch).unwrap();
    append(&mut store, &first, message(Role::Assistant, "other branch"));
    append(
        &mut store,
        &view,
        message(Role::Assistant, "another current reply"),
    );
    let (_, end, changed) = check(&store, Some(next));
    assert!(changed);
    assert_eq!(
        store
            .get_branch(view.active_branch)
            .unwrap()
            .context_revision,
        visible.context_revision + 1
    );
    assert!(!check(&store, Some(end)).2);
    assert!(
        check(
            &store,
            Some(UsageCursor {
                through: u64::MAX,
                ..end
            })
        )
        .2
    );
    assert!(
        store
            .session_activity(first.id, first.active_branch, Some(end))
            .unwrap()
            .2
    );
}
