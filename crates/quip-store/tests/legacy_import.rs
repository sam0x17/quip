use quip_store::{LegacyImportRequest, PreparedImport, PreparedImportEntry, Store, StoreError};
use quip_types::*;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;

const IDENTITY: &str = "legacy:synthetic";

fn request(expected_revision: Option<Revision>) -> LegacyImportRequest {
    LegacyImportRequest {
        command_id: CommandId::new(),
        expected_revision,
        cwd_override: None,
    }
}

fn entry(
    id: NodeId,
    source_id: &str,
    source_line: usize,
    parent: Option<(&str, NodeId)>,
) -> PreparedImportEntry {
    PreparedImportEntry {
        source_id: source_id.into(),
        source_parent_id: parent.map(|(id, _)| id.into()),
        source_line,
        source_sha256: "ab".repeat(32),
        id,
        parent: parent.map(|(_, id)| id),
        created_at: 10 + source_line as u64,
        payload: NodePayload::Message(Message::text(Role::User, source_id)),
    }
}

fn prepared(
    hash_byte: &str,
    entries: Vec<PreparedImportEntry>,
    reopened_head: Option<NodeId>,
    heads: Vec<NodeId>,
) -> PreparedImport {
    PreparedImport {
        source_identity: IDENTITY.into(),
        format_version: 3,
        converter_version: 1,
        source: BlobRef {
            sha256: hash_byte.repeat(32),
            byte_length: 257,
            media_type: "application/x-ndjson".into(),
        },
        original_session_id: "source-session-id".into(),
        name: Some("Imported chat".into()),
        source_cwd: Some("unresolved-relative-directory".into()),
        parent_session: Some("fork-source".into()),
        created_at: Some(9),
        entries,
        reopened_head,
        heads,
        issue_counts: BTreeMap::new(),
        read_only: false,
    }
}

#[test]
fn only_a_committed_first_import_advances_an_existing_v1_journal() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("journal.sqlite3");
    let open_read_only = |path: &std::path::Path| {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
    };
    let version = |db: &Connection| {
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap()
    };
    let backups = || {
        std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains(".pre-v1-"))
            .collect::<Vec<_>>()
    };

    let session = SessionId::new();
    let branch = BranchId::new();
    let native = NodeId::new();
    let native_request = CommandRequest::new(Command::AppendNode {
        session_id: session,
        branch_id: branch,
        expected_revision: 0,
        id: native,
        payload: NodePayload::Message(Message::text(Role::User, "v1 history")),
        lease: None,
        consume_mail: None,
    });
    let mut store = Store::open(&path).unwrap();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session,
                branch_id: branch,
                parent_id: None,
                cwd: "/tmp".into(),
                name: "v1 chat".into(),
                environment: None,
                tools: None,
            }),
            1,
        )
        .unwrap();
    let receipt = store.execute(&native_request, 2).unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(version(&open_read_only(&path)), 1);
    assert!(backups().is_empty());
    assert!(store.latest_legacy_import(IDENTITY).unwrap().is_none());
    assert!(matches!(
        store.get_legacy_import(IDENTITY, 1),
        Err(StoreError::NotFound { .. })
    ));

    let attempt = request(None);
    let input = |node| {
        prepared(
            "aa",
            vec![entry(node, "imported root", 2, None)],
            Some(node),
            vec![node],
        )
    };
    // This graph is valid, but publishing collides with an unrelated native
    // node after the schema step. The import and migration must both roll back.
    assert!(matches!(
        store.import_legacy(&attempt, input(native), 3),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(version(&open_read_only(&path)), 1);
    assert_eq!(store.last_event_sequence().unwrap(), receipt.last_event);
    let before_retry = backups();
    assert_eq!(before_retry.len(), 1);
    assert_eq!(version(&open_read_only(&before_retry[0])), 1);

    let restored = store
        .import_legacy(&attempt, input(NodeId::new()), 4)
        .unwrap();
    assert!(restored.applied);
    assert_eq!(version(&open_read_only(&path)), 2);
    assert_eq!(backups().len(), 2);
    for path in backups() {
        let backup = open_read_only(&path);
        assert_eq!(version(&backup), 1);
        assert_eq!(
            backup
                .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.replay_command(&native_request).unwrap(),
        Some(receipt)
    );
    assert_eq!(
        store.latest_legacy_import(IDENTITY).unwrap(),
        Some(restored.revision)
    );
    assert_eq!(backups().len(), 2);
}

#[test]
fn import_preserves_tree_serialization_order_and_receipts_after_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let root = NodeId::new();
    let child = NodeId::new();
    let sibling = NodeId::new();
    let make = || {
        prepared(
            "aa",
            vec![
                entry(root, "root", 4, None),
                entry(child, "child", 2, Some(("root", root))),
                entry(sibling, "sibling", 3, Some(("root", root))),
            ],
            Some(root),
            vec![child, sibling],
        )
    };
    let first_request = request(None);
    let first = store.import_legacy(&first_request, make(), 70).unwrap();
    store.check_consistency().unwrap();
    let imported = first.revision;
    assert!(first.applied);
    assert_eq!(imported.first_event, 1);
    assert_eq!(imported.entry_count, 3);
    assert_eq!(
        imported.original_parent_session.as_deref(),
        Some("fork-source")
    );
    assert_eq!(
        imported.source_cwd.as_deref(),
        Some("unresolved-relative-directory")
    );
    let chat = store.get_session(imported.session_id).unwrap();
    assert_eq!(chat.name, "Imported chat");
    assert_eq!(chat.created_at, 9);
    assert_eq!(chat.active_branch, imported.reopened_branch);
    assert_eq!(chat.environment, None);
    assert!(chat.cwd.is_empty());
    assert_eq!(
        store.get_branch(chat.active_branch).unwrap().head,
        Some(root)
    );
    assert!(store.active_run(chat.id).unwrap().is_none());

    drop(store);
    let mut store = Store::open(&path).unwrap();
    let replay = store.import_legacy(&first_request, make(), 90).unwrap();
    assert!(!replay.applied);
    assert_eq!(replay.revision, imported);

    // A new command and new converter-generated candidate IDs still deduplicate
    // by source digest, not by an attempt's native IDs.
    let other_request = request(None);
    let fresh_id = NodeId::new();
    let duplicate = store
        .import_legacy(
            &other_request,
            prepared(
                "aa",
                vec![entry(fresh_id, "new-id", 2, None)],
                Some(fresh_id),
                vec![fresh_id],
            ),
            100,
        )
        .unwrap();
    assert!(!duplicate.applied);
    assert_eq!(duplicate.revision, imported);
    let failed = store.import_legacy(&other_request, prepared("cc", vec![], None, vec![]), 101);
    assert!(matches!(failed, Err(StoreError::Conflict(_))));
    assert_eq!(store.last_event_sequence().unwrap(), imported.last_event);

    let mappings = store.legacy_import_entry_mappings(IDENTITY, 1).unwrap();
    assert_eq!(
        mappings
            .iter()
            .map(|entry| entry.node_id)
            .collect::<Vec<_>>(),
        [child, sibling, root]
    );
    let branches = store.legacy_import_branches(IDENTITY, 1, None, 10).unwrap();
    let heads: Vec<_> = branches
        .iter()
        .map(|branch| store.get_branch(branch.branch_id).unwrap().head)
        .collect();
    assert_eq!(heads, [Some(root), Some(child), Some(sibling)]);
    let continuation = store
        .legacy_import_branches(IDENTITY, 1, Some(0), 1)
        .unwrap();
    assert_eq!(continuation, branches[1..2]);
    let nodes = store.read_branch(branches[1].branch_id, None, 10).unwrap();
    assert_eq!(
        nodes
            .iter()
            .find(|node| node.id == child)
            .unwrap()
            .created_at,
        12
    );
    assert!(nodes.iter().any(|node| node.id == root));
}

#[test]
fn later_revision_preserves_native_branch_and_reuses_verified_ancestor() {
    let mut store = Store::in_memory().unwrap();
    let root = NodeId::new();
    let original = store
        .import_legacy(
            &request(None),
            prepared(
                "aa",
                vec![entry(root, "root", 2, None)],
                Some(root),
                vec![root],
            ),
            70,
        )
        .unwrap()
        .revision;
    let native = NodeId::new();
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: original.session_id,
                branch_id: original.reopened_branch,
                expected_revision: 1,
                id: native,
                payload: NodePayload::Message(Message::text(Role::User, "native work")),
                lease: None,
                consume_mail: None,
            }),
            80,
        )
        .unwrap();

    let child = NodeId::new();
    let make = || {
        prepared(
            "bb",
            vec![
                entry(root, "root", 2, None),
                entry(child, "child", 3, Some(("root", root))),
            ],
            Some(child),
            vec![child],
        )
    };
    assert!(matches!(
        store.import_legacy(&request(None), make(), 89),
        Err(StoreError::Conflict(_))
    ));
    let second = store
        .import_legacy(&request(Some(1)), make(), 90)
        .unwrap()
        .revision;
    assert_eq!(second.revision, 2);
    assert_eq!(second.session_id, original.session_id);
    let chat = store.get_session(original.session_id).unwrap();
    assert_eq!(chat.active_branch, original.reopened_branch);
    assert_eq!(chat.updated_at, 80);
    assert_eq!(
        store.get_branch(chat.active_branch).unwrap().head,
        Some(native)
    );
    assert_eq!(original.reopened_head, Some(root));
    assert_eq!(second.reopened_head, Some(child));
    assert_eq!(
        store.legacy_import_branches(IDENTITY, 1, None, 1).unwrap()[0].imported_head,
        Some(root)
    );
    let nodes = store.read_branch(second.reopened_branch, None, 10).unwrap();
    assert_eq!(nodes.len(), 2);
    assert!(
        nodes
            .iter()
            .any(|node| node.id == root && node.branch_id == original.reopened_branch)
    );
    assert!(
        nodes
            .iter()
            .any(|node| node.id == child && node.parent == Some(root))
    );
    let original_nodes = store.read_branch(chat.active_branch, None, 10).unwrap();
    assert!(
        original_nodes
            .iter()
            .any(|node| node.id == native && node.parent == Some(root))
    );
    assert!(!original_nodes.iter().any(|node| node.id == child));
    let events = store.read_events(original.last_event, 10).unwrap();
    assert!(events.iter().any(|event| matches!(
        event.event,
        Event::LegacyImportPublished {
            created_nodes: 1,
            entry_count: 2,
            ..
        }
    )));
    assert_eq!(store.latest_legacy_import(IDENTITY).unwrap(), Some(second));
}

#[test]
fn conflict_after_writing_a_node_rolls_back_entire_revision_and_receipt() {
    let mut store = Store::in_memory().unwrap();
    let root = NodeId::new();
    let original = store
        .import_legacy(
            &request(None),
            prepared(
                "aa",
                vec![entry(root, "root", 2, None)],
                Some(root),
                vec![root],
            ),
            70,
        )
        .unwrap()
        .revision;
    let fresh = NodeId::new();
    let next_request = request(Some(1));
    let mut changed = entry(root, "root", 2, None);
    changed.source_sha256 = "cd".repeat(32);
    let failed = store.import_legacy(
        &next_request,
        prepared(
            "bb",
            vec![entry(fresh, "fresh", 3, None), changed],
            Some(fresh),
            vec![root, fresh],
        ),
        80,
    );
    assert!(matches!(failed, Err(StoreError::Conflict(_))));
    assert_eq!(store.last_event_sequence().unwrap(), original.last_event);
    assert_eq!(
        store.latest_legacy_import(IDENTITY).unwrap(),
        Some(original)
    );

    // The same ID and the earlier staged node can be used on retry.
    let retried = store
        .import_legacy(
            &next_request,
            prepared(
                "bb",
                vec![entry(fresh, "fresh", 3, None), entry(root, "root", 2, None)],
                Some(fresh),
                vec![root, fresh],
            ),
            81,
        )
        .unwrap();
    assert!(retried.applied);
    assert_eq!(retried.revision.revision, 2);
}

#[test]
fn imported_run_needs_environment_and_can_resume_after_an_unrelated_read_only_revision() {
    let mut store = Store::in_memory().unwrap();
    let first = store
        .import_legacy(&request(None), prepared("aa", vec![], None, vec![]), 70)
        .unwrap()
        .revision;
    let run_id = RunId::new();
    let begin = CommandRequest::new(Command::BeginRun {
        id: run_id,
        session_id: first.session_id,
        branch_id: first.reopened_branch,
    });
    assert!(matches!(
        store.execute(&begin, 71),
        Err(StoreError::Conflict(_))
    ));
    let env = EnvironmentId::new();
    let chat = store
        .bind_imported_environment(first.session_id, 0, "/tmp", env, 72)
        .unwrap();
    assert_eq!(chat.metadata_revision, 1);
    assert_eq!(chat.environment, Some(env));
    assert_eq!(chat.cwd, "/tmp");
    assert!(matches!(
        store.bind_imported_environment(chat.id, 0, "/tmp", env, 73),
        Err(StoreError::Conflict(_))
    ));
    assert!(
        matches!(store.execute(&begin, 74), Err(StoreError::Conflict(message)) if message.contains("new user turn"))
    );
    let begin = CommandRequest::new(Command::BeginTurn {
        id: run_id,
        session_id: first.session_id,
        branch_id: first.reopened_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "new user turn"),
        from_queue: None,
        supersede: None,
    });
    store.execute(&begin, 74).unwrap();
    let blocked = store.import_legacy(&request(Some(1)), prepared("bb", vec![], None, vec![]), 75);
    assert!(matches!(blocked, Err(StoreError::Busy(_))));
    let run = store.get_run(run_id).unwrap();
    store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Paused,
                reason: None,
            }),
            76,
        )
        .unwrap();

    let node = NodeId::new();
    let mut unknown = entry(node, "opaque", 2, None);
    unknown.payload = NodePayload::ImportedOpaque {
        source_format: quip_types::LEGACY_SOURCE_FORMAT.into(),
        original: serde_json::json!({"type":"unknown-executable-history"}),
    };
    let mut unsupported = prepared("bb", vec![unknown], Some(node), vec![node]);
    unsupported.read_only = true;
    unsupported.issue_counts.insert("unknown_entry".into(), 1);
    let imported = store
        .import_legacy(&request(Some(1)), unsupported, 80)
        .unwrap()
        .revision;
    assert!(imported.read_only);
    assert_eq!(
        store.get_session(chat.id).unwrap().active_branch,
        first.reopened_branch
    );
    let paused = store.get_run(run_id).unwrap();
    let resume = CommandRequest::new(Command::ResumeRun {
        run_id,
        expected_epoch: paused.epoch,
    });
    store.execute(&resume, 81).unwrap();
    let resumed = store.get_run(run_id).unwrap();
    assert_eq!(resumed.state, RunState::Running);
    assert_eq!(resumed.branch_id, first.reopened_branch);
    assert_eq!(resumed.epoch, paused.epoch + 1);
}

#[test]
fn incompatible_revision_and_forks_from_unvetted_nodes_are_read_only() {
    let mut store = Store::in_memory().unwrap();
    let shared = NodeId::new();
    let first = store
        .import_legacy(
            &request(None),
            prepared(
                "aa",
                vec![entry(shared, "shared", 2, None)],
                Some(shared),
                vec![shared],
            ),
            70,
        )
        .unwrap()
        .revision;
    let chat = store
        .bind_imported_environment(first.session_id, 0, "/tmp", EnvironmentId::new(), 71)
        .unwrap();

    // An issue can make a legacy revision read-only without producing an opaque
    // node. A fork must keep that verdict until its exact node is verified.
    let unvetted = NodeId::new();
    let mut reused = entry(shared, "shared", 2, None);
    reused.source_line = 3;
    let mut unsupported = prepared(
        "bb",
        vec![
            reused,
            entry(unvetted, "unvetted", 2, Some(("shared", shared))),
        ],
        Some(shared),
        vec![unvetted],
    );
    unsupported.read_only = true;
    unsupported
        .issue_counts
        .insert("invalid_reference".into(), 1);
    let second = store
        .import_legacy(&request(Some(1)), unsupported, 72)
        .unwrap()
        .revision;
    assert_eq!(second.reopened_head, Some(shared));

    let fork = |store: &mut Store, from| {
        let id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::ForkBranch {
                    session_id: chat.id,
                    id,
                    from: Some(from),
                }),
                73,
            )
            .unwrap();
        id
    };
    let unvetted_fork = fork(&mut store, unvetted);
    let compatible_fork = fork(&mut store, shared);
    let append = |branch_id, expected_revision| {
        CommandRequest::new(Command::AppendNode {
            session_id: chat.id,
            branch_id,
            expected_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, "native work")),
            lease: None,
            consume_mail: None,
        })
    };
    let branches = [(second.reopened_branch, 1), (unvetted_fork, 0)];
    for (metadata_revision, (id, revision)) in (chat.metadata_revision..).zip(branches) {
        assert!(
            matches!(store.execute(&append(id, revision), 74), Err(StoreError::Conflict(message)) if message.contains("read-only"))
        );
        store
            .execute(
                &CommandRequest::new(Command::SelectBranch {
                    session_id: chat.id,
                    expected_revision: metadata_revision,
                    branch_id: id,
                }),
                75,
            )
            .unwrap();
        let begin = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: chat.id,
            branch_id: id,
            expected_revision: revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "new user turn"),
            from_queue: None,
            supersede: None,
        });
        assert!(
            matches!(store.execute(&begin, 76), Err(StoreError::Conflict(message)) if message.contains("read-only"))
        );
        let label = CommandRequest::new(Command::SetTreeLabel {
            session_id: chat.id,
            node_id: shared,
            label: Some("Add label".into()),
            expected_revision: metadata_revision + 1,
            expected_context_revision: revision,
        });
        assert!(
            matches!(store.execute(&label, 76), Err(StoreError::Conflict(message)) if message.contains("read-only"))
        );
        let summary = BranchSummaryRequest {
            id: CommandId::new(),
            session_id: chat.id,
            expected_revision: metadata_revision + 1,
            expected_context_revision: revision,
            node_id: shared,
            branch_id: BranchId::new(),
            summary_node_id: NodeId::new(),
            instructions: None,
        };
        assert!(
            matches!(store.prepare_branch_summary(&summary), Err(StoreError::Conflict(message)) if message.contains("read-only"))
        );
    }
    assert!(store.active_run(chat.id).unwrap().is_none());
    store
        .execute(&append(first.reopened_branch, 1), 77)
        .unwrap();
    store.execute(&append(compatible_fork, 0), 78).unwrap();
}

#[test]
fn import_refuses_cross_branch_edits_and_forged_executable_opaque_history() {
    let mut store = Store::in_memory().unwrap();
    let target = NodeId::new();
    let other = NodeId::new();
    let mut edit = entry(other, "other", 3, None);
    edit.payload = NodePayload::ContextEdit {
        target,
        replacement: None,
    };
    let request = request(None);
    let cross_branch = prepared(
        "aa",
        vec![entry(target, "target", 2, None), edit],
        Some(other),
        vec![target, other],
    );
    assert!(matches!(
        store.import_legacy(&request, cross_branch, 75),
        Err(StoreError::Invalid(_))
    ));

    let mut opaque = entry(other, "other", 2, None);
    opaque.payload = NodePayload::ImportedOpaque {
        source_format: quip_types::LEGACY_SOURCE_FORMAT.into(),
        original: serde_json::json!({"type":"unknown"}),
    };
    let claimed_compatible = prepared("aa", vec![opaque], Some(other), vec![other]);
    assert!(matches!(
        store.import_legacy(&request, claimed_compatible, 76),
        Err(StoreError::Invalid(_))
    ));
    assert!(store.latest_legacy_import(IDENTITY).unwrap().is_none());
    assert_eq!(store.last_event_sequence().unwrap(), 0);
    assert!(store.list_sessions(10).unwrap().is_empty());
}

#[test]
fn duplicate_source_cannot_silently_discard_a_new_cwd_override() {
    let mut store = Store::in_memory().unwrap();
    let first_request = LegacyImportRequest {
        cwd_override: Some("/tmp/original-project".into()),
        ..request(None)
    };
    let make = || prepared("aa", vec![], None, vec![]);
    let first = store
        .import_legacy(&first_request, make(), 70)
        .unwrap()
        .revision;
    let overwrite = LegacyImportRequest {
        cwd_override: Some("/tmp/different-project".into()),
        ..request(None)
    };
    assert!(matches!(
        store.import_legacy(&overwrite, make(), 71),
        Err(StoreError::Conflict(message)) if message.contains("environment binding")
    ));
    assert_eq!(
        store.get_session(first.session_id).unwrap().cwd,
        "/tmp/original-project"
    );
    assert_eq!(
        store
            .import_legacy(&request(None), make(), 72)
            .unwrap()
            .revision,
        first
    );
    let update = LegacyImportRequest {
        cwd_override: Some("/tmp/different-project".into()),
        ..request(Some(1))
    };
    assert!(matches!(
        store.import_legacy(&update, prepared("bb", vec![], None, vec![]), 73),
        Err(StoreError::Conflict(message)) if message.contains("first import")
    ));
    assert_eq!(store.last_event_sequence().unwrap(), first.last_event);
}

#[test]
fn stats_use_original_entries_once_across_revisions_and_copied_sessions() {
    use quip_store::BlobStore;
    let blobs = BlobStore::in_memory();
    let mut store = Store::in_memory().unwrap();
    let user = NodeId::new();
    let assistant = NodeId::new();
    let abandoned = NodeId::new();
    let compact = NodeId::new();
    let shell = NodeId::new();
    let usage = NodeId::new();
    let summary = NodeId::new();
    let prepared_source = |entries: Vec<PreparedImportEntry>, source: &str| {
        let head = entries.last().unwrap().id;
        let mut data = prepared("aa", entries, Some(head), vec![head]);
        data.source = blobs
            .put(source.as_bytes(), "application/x-ndjson", 4096)
            .unwrap();
        data
    };
    let prefix = || {
        vec![
            entry(user, "user", 2, None),
            entry(assistant, "assistant", 3, Some(("user", user))),
        ]
    };
    let raw = concat!(
        "{\"type\":\"session\"}\n",
        "{\"type\":\"message\",\"message\":{\"role\":\"user\"}}\n",
        "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"toolCall\"}],",
        "\"usage\":{\"input\":4,\"output\":3,\"cacheRead\":2,\"cacheWrite\":1,\"cost\":{\"total\":0.125}}}}\n",
    );
    let mut first = prefix();
    first.push(entry(
        abandoned,
        "abandoned",
        4,
        Some(("assistant", assistant)),
    ));
    let first_raw = format!(
        r#"{raw}{{"type":"message","message":{{"role":"toolResult","usage":{{"input":8,"cacheRead":2,"cost":{{"total":0.25}}}}}}}}"#
    );
    store
        .import_legacy(&request(None), prepared_source(first, &first_raw), 42)
        .unwrap();

    let mut second = prefix();
    second.extend([
        entry(compact, "checkpoint", 4, Some(("assistant", assistant))),
        entry(shell, "shell", 5, Some(("checkpoint", compact))),
        entry(usage, "usage", 6, Some(("shell", shell))),
        entry(summary, "summary", 7, Some(("usage", usage))),
    ]);
    let second_raw = format!(
        "{raw}{}",
        concat!(
            "{\"type\":\"compaction\",\"usage\":{\"input\":16,\"cacheRead\":4,\"cacheWrite\":2,\"cost\":{\"total\":0.5}}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"bashExecution\",\"excludeFromContext\":true}}\n",
            "{\"type\":\"usage\",\"usage\":{\"input\":8,\"output\":1}}\n",
            "{\"type\":\"branch_summary\",\"usage\":{\"input\":3,\"output\":2,\"cost\":{\"total\":-1.0}}}\n",
        )
    );
    let revision = store
        .import_legacy(&request(Some(1)), prepared_source(second, &second_raw), 43)
        .unwrap()
        .revision;

    let expected_usage = TokenUsage {
        input: 50,
        output: 6,
        cache_read: 8,
        cache_write: 3,
        generation: None,
    };
    let expected = SessionStats {
        total_messages: 4,
        user_messages: 1,
        assistant_messages: 1,
        tool_results: 1,
        tool_calls: 1,
        by_model: vec![ModelUsage {
            requests: 5,
            usage: expected_usage.clone(),
            ..Default::default()
        }],
        usage: expected_usage,
        cost_usd: 0.875,
    };
    assert_eq!(
        store.session_stats(revision.session_id, &blobs).unwrap(),
        expected
    );
    let source = store.get_session(revision.session_id).unwrap();
    let mut session = store
        .bind_imported_environment(
            source.id,
            source.metadata_revision,
            "/tmp",
            EnvironmentId::new(),
            44,
        )
        .unwrap();
    // The first revision remains active. Continue it with one native OpenAI
    // record whose cache reads are already included in its 64 prompt tokens.
    let active = store.get_branch(session.active_branch).unwrap();
    let mut continuation = Message::text(Role::Assistant, "continued");
    continuation.usage = Some(TokenUsage {
        input: 64,
        output: 8,
        cache_read: 32,
        cache_write: 0,
        generation: None,
    });
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: session.id,
                branch_id: active.id,
                expected_revision: active.context_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(continuation),
                lease: None,
                consume_mail: None,
            }),
            45,
        )
        .unwrap();
    let full = store.session_stats(session.id, &blobs).unwrap();
    assert_eq!(
        (full.total_messages, full.usage.input, full.usage.cache_read),
        (5, 114, 40)
    );
    let copy_usage = TokenUsage {
        input: 81,
        output: 11,
        cache_read: 36,
        cache_write: 1,
        generation: None,
    };
    let copy_expected = SessionStats {
        total_messages: 4,
        user_messages: 1,
        assistant_messages: 2,
        tool_results: 1,
        tool_calls: 1,
        by_model: vec![ModelUsage {
            requests: 3,
            usage: copy_usage.clone(),
            ..Default::default()
        }],
        usage: copy_usage,
        cost_usd: 0.375,
    };
    for _ in 0..2 {
        let branch = store.get_branch(session.active_branch).unwrap();
        let CommandResult::Session(copy) = store
            .execute(
                &CommandRequest::new(Command::ForkSession {
                    source_session_id: session.id,
                    expected_revision: session.metadata_revision,
                    expected_context_revision: branch.context_revision,
                    target: SessionForkTarget::ActiveLeaf,
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    cwd: None,
                    environment: None,
                }),
                45,
            )
            .unwrap()
            .result
        else {
            panic!("expected clone")
        };
        session = copy;
        assert_eq!(
            store.session_stats(session.id, &blobs).unwrap(),
            copy_expected
        );
    }
}

#[test]
fn reconversion_counts_each_original_record_once_as_the_source_grows() {
    use quip_store::BlobStore;
    let blobs = BlobStore::in_memory();
    let mut store = Store::in_memory().unwrap();
    let prepare = |converter, nodes: &[(NodeId, &str, u64)], blank: bool| {
        let mut text = String::from("{\"type\":\"session\"}\n");
        if blank {
            text.push('\n');
        }
        let mut entries = Vec::new();
        let mut parent = None;
        for (i, &(id, name, output)) in nodes.iter().enumerate() {
            let raw = serde_json::json!({
                "id": name, "type": "message",
                "message": { "role": "assistant", "usage": { "output": output } }
            })
            .to_string();
            let mut item = entry(id, name, 2 + usize::from(blank) + i, parent);
            item.created_at = (i + 1) as u64;
            item.source_sha256 = blobs
                .put(raw.as_bytes(), "application/json", 4096)
                .unwrap()
                .sha256;
            entries.push(item);
            parent = Some((name, id));
            text.push_str(&raw);
            text.push('\n');
        }
        let head = nodes.last().unwrap().0;
        let mut input = prepared("aa", entries, Some(head), vec![head]);
        input.source = blobs
            .put(text.as_bytes(), "application/x-ndjson", 4096)
            .unwrap();
        input.converter_version = converter;
        input
    };
    let old = NodeId::new();
    let new = NodeId::new();
    let mut first = prepare(1, &[(old, "a", 3)], false);
    first.read_only = true;
    first
        .issue_counts
        .insert("unsupported_imported_node".into(), 1);
    let chat = store
        .import_legacy(&request(None), first, 1)
        .unwrap()
        .revision
        .session_id;
    store
        .reconvert_legacy(&request(Some(1)), prepare(2, &[(new, "a", 3)], false), 2)
        .unwrap();
    let totals = |s: &Store| {
        let stats = s.session_stats(chat, &blobs).unwrap();
        (stats.assistant_messages, stats.usage.output)
    };
    assert_eq!(totals(&store), (1, 3));
    let extra = NodeId::new();
    store
        .import_legacy(
            &request(Some(2)),
            prepare(2, &[(new, "a", 3), (extra, "b", 5)], true),
            3,
        )
        .unwrap();
    assert_eq!(totals(&store), (2, 8));
    // A different source record with the same session entry ID is distinct history.
    store
        .import_legacy(
            &request(Some(3)),
            prepare(2, &[(NodeId::new(), "a", 7)], false),
            4,
        )
        .unwrap();
    assert_eq!(totals(&store), (3, 15));
}

#[test]
fn inspection_detects_a_missing_reopened_head_in_the_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("journal");
    let mut store = Store::open(&path).unwrap();
    let node = NodeId::new();
    let input = prepared(
        "aa",
        vec![entry(node, "imported root", 2, None)],
        Some(node),
        vec![node],
    );
    store.import_legacy(&request(None), input, 70).unwrap();
    store.check_consistency().unwrap();
    drop(store);
    let db = Connection::open(&path).unwrap();
    // Resolve the original table name through the existing update trigger.
    let (trigger, table): (String, String) = db
        .query_row(
            "SELECT name, tbl_name FROM sqlite_schema WHERE type='trigger'
         AND name GLOB '*_import_revisions_no_update' AND name NOT GLOB 'foreign_*'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    db.execute_batch(&format!("DROP TRIGGER {trigger}"))
        .unwrap();
    assert_eq!(
        db.execute(
            &format!("UPDATE {table} SET record=json_set(record, '$.reopened_head', ?1)"),
            [NodeId::new().to_string()],
        )
        .unwrap(),
        1
    );
    drop(db);
    assert!(matches!(Store::check_journal(&path),
        Err(StoreError::Corrupt(reason)) if reason.contains("import revision")));
}

#[test]
fn paged_import_stats_freeze_reused_lines_and_nested_copies() {
    use quip_store::BlobStore;

    fn fork(store: &mut Store, source: &Session, target: SessionForkTarget) -> Session {
        let branch = store.get_branch(source.active_branch).unwrap();
        let CommandResult::Session(copy) = store
            .execute(
                &CommandRequest::new(Command::ForkSession {
                    source_session_id: source.id,
                    expected_revision: source.metadata_revision,
                    expected_context_revision: branch.context_revision,
                    target,
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    cwd: None,
                    environment: None,
                }),
                4,
            )
            .unwrap()
            .result
        else {
            panic!("expected clone")
        };
        copy
    }

    fn append(store: &mut Store, copy: &Session) {
        let branch = store.get_branch(copy.active_branch).unwrap();
        store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: copy.id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(Role::User, "native")),
                    lease: None,
                    consume_mail: None,
                }),
                5,
            )
            .unwrap();
    }

    // The same source lines move by one in the new revision, with no new
    // node ordinals. Separate stores expose even a single wrong blob read.
    let old = BlobStore::in_memory();
    let new = BlobStore::in_memory();
    let ids: Vec<_> = (0..259).map(|_| NodeId::new()).collect();
    let prepare = |blobs: &BlobStore, shifted: bool| {
        let mut body = String::from("{\"type\":\"session\"}\n");
        if shifted {
            body.push('\n');
        }
        let mut entries: Vec<PreparedImportEntry> = Vec::new();
        for (i, &id) in ids.iter().enumerate() {
            let parent = entries.last().map(|e| (e.source_id.as_str(), e.id));
            // All entries share a digest. Distinguish even maximum-length
            // source IDs whose only difference is at the end.
            let name = format!("{}{:04}", "é".repeat(510), i);
            let mut item = entry(id, &name, i + 2, parent);
            item.source_line += usize::from(shifted);
            if i == 128 {
                item.payload = NodePayload::ImportedMetadata(ImportedMetadata::Label {
                    target: entries[127].id,
                    label: Some("copied separately".into()),
                });
                body.push_str("{\"type\":\"label\"}\n");
            } else {
                // The source carries original assistant usage while the
                // converted native payload is a user message.
                body.push_str("{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"usage\":{\"output\":3}}}\n");
            }
            entries.push(item);
        }
        let head = entries.last().unwrap().id;
        let mut input = prepared("aa", entries, Some(head), vec![head]);
        input.source = blobs
            .put(body.as_bytes(), "application/x-ndjson", 64 * 1024)
            .unwrap();
        input
    };
    let mut store = Store::in_memory().unwrap();
    let id = store
        .import_legacy(&request(None), prepare(&old, false), 1)
        .unwrap()
        .revision
        .session_id;
    let source = store
        .bind_imported_environment(id, 0, "/tmp", EnvironmentId::new(), 2)
        .unwrap();
    let empty = fork(&mut store, &source, SessionForkTarget::BeforeUser(ids[0]));
    let scan = store.begin_session_stats(empty.id).unwrap();
    assert!(!scan.has_sources());
    assert!(!scan.has_more());
    assert_eq!(scan.finish(&old).unwrap(), SessionStats::default());
    append(&mut store, &empty);
    let empty = store.get_session(empty.id).unwrap();
    let native = fork(&mut store, &empty, SessionForkTarget::ActiveLeaf);
    let scan = store.begin_session_stats(native.id).unwrap();
    let scan = scan.advance_interactive(&store).unwrap();
    assert!(!scan.has_sources(), "stop at the empty copy boundary");
    let scan = scan.advance_interactive(&store).unwrap();
    assert_eq!(
        scan.finish(&BlobStore::in_memory()).unwrap().user_messages,
        1
    );

    let child = fork(&mut store, &source, SessionForkTarget::ActiveLeaf);
    append(&mut store, &child);
    let child = store.get_session(child.id).unwrap();
    let nested = fork(&mut store, &child, SessionForkTarget::ActiveLeaf);

    let initial = store
        .begin_session_stats(id)
        .unwrap()
        .advance(&store)
        .unwrap();
    let copied = store.begin_session_stats(nested.id).unwrap();
    let cancelled = store
        .begin_session_stats(id)
        .unwrap()
        .advance(&store)
        .unwrap();
    drop(cancelled);
    let cursors = [&source, &nested].map(|chat| {
        store
            .session_activity(chat.id, chat.active_branch, None)
            .unwrap()
            .1
    });
    store
        .import_legacy(&request(Some(1)), prepare(&new, true), 6)
        .unwrap();
    for (chat, before) in [&source, &nested].into_iter().zip(cursors) {
        let (_, after, recount) = store
            .session_activity(chat.id, chat.active_branch, Some(before))
            .unwrap();
        assert_eq!(before.through, after.through);
        assert_ne!(before.imports, after.imports);
        assert!(recount);
    }
    append(&mut store, &nested);

    // The 259 entry keys take at least three more pages to release.
    for (mut scan, expected_users, min_pages) in [(initial, 0, 11), (copied, 1, 26)] {
        let mut pages = 0;
        while scan.has_more() {
            scan = scan.advance(&store).unwrap();
            pages += 1;
            assert!(pages < 40);
        }
        assert!(pages >= min_pages, "mapping must also yield");
        assert!(scan.has_sources());
        let stats = scan.finish(&old).unwrap();
        assert_eq!(
            (stats.assistant_messages, stats.user_messages),
            (258, expected_users)
        );
        assert_eq!(stats.usage.output, 774);
    }
    let current = store.session_stats(nested.id, &new).unwrap();
    assert_eq!(
        (current.assistant_messages, current.user_messages),
        (258, 2)
    );
    assert_eq!(current.usage.output, 774);
}
