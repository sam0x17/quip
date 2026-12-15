#![cfg(feature = "server")]

use quip_runtime::{
    RuntimePaths, StateGuard,
    migration::{
        AGENT_DIR, ChatImportSelection, ImportSessionRequest, InventoryLimits, LegacySource,
        ReviewedChatBatch, SessionImportError, bind_imported_session, list_imported_branches,
        write_imported_jsonl,
    },
};
use quip_store::{LegacyImportOutcome, Store, StoreError};
use quip_types::{
    BranchId, Command, CommandId, CommandRequest, ImportedMetadata, Message, NodeId, NodePayload,
    Role, RunId, SessionId,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink, path::Path};

const TIMESTAMP: &str = "2026-03-06T12:00:00Z";

struct Fixture {
    root: tempfile::TempDir,
    source: LegacySource,
    paths: RuntimePaths,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = LegacySource {
            runtime: root.path().join("source"),
            config: root.path().join("source-config"),
        };
        fs::create_dir_all(source.runtime.join(AGENT_DIR).join("sessions/project")).unwrap();
        let paths =
            RuntimePaths::new(root.path().join("quip"), root.path().join("config")).unwrap();
        Self {
            root,
            source,
            paths,
        }
    }

    fn write(&self, path: &str, id: &str, entries: &[Value]) -> String {
        let header = json!({"type":"session","version":3,"id":id,"timestamp":TIMESTAMP});
        let source: String = std::iter::once(&header)
            .chain(entries)
            .map(|entry| format!("{entry}\r\n"))
            .collect();
        fs::write(
            self.source
                .runtime
                .join(AGENT_DIR)
                .join("sessions")
                .join(path),
            &source,
        )
        .unwrap();
        source
    }

    fn digest(&self, path: &str) -> String {
        self.source
            .inventory(InventoryLimits::default())
            .unwrap()
            .sessions
            .into_iter()
            .find(|entry| {
                entry.path == Path::new(path)
                    || entry.aliases.iter().any(|alias| alias == Path::new(path))
            })
            .unwrap()
            .sha256
    }

    fn apply(
        &self,
        path: &str,
        sha256: &str,
        command_id: CommandId,
        expected_revision: Option<u64>,
    ) -> Result<LegacyImportOutcome, SessionImportError> {
        self.source.import_session(
            &self.paths,
            &ImportSessionRequest {
                path: Path::new(path),
                sha256,
                command_id,
                expected_revision,
                cwd_override: None,
            },
        )
    }

    fn selection(&self, path: &str, expected_revision: Option<u64>) -> ChatImportSelection {
        ChatImportSelection {
            path: path.into(),
            sha256: self.digest(path),
            expected_revision,
        }
    }

    fn review(
        &self,
        selections: Vec<ChatImportSelection>,
    ) -> Result<ReviewedChatBatch, SessionImportError> {
        self.source.review_chat_imports(
            &self.source.inventory(InventoryLimits::default())?,
            selections,
        )
    }
}

fn message(id: &str, parent: Option<&str>, text: &str) -> Value {
    json!({
        "type":"message","id":id,"parentId":parent,"timestamp":TIMESTAMP,
        "message":{"role":"user","content":[{"type":"text","text":text}]}
    })
}

#[test]
fn chat_batch_recovers_an_acknowledgement_without_rereading_the_committed_source() {
    let fixture = Fixture::new();
    let mut original = Vec::new();
    for path in ["a.jsonl", "b.jsonl", "c.jsonl"] {
        original.push(fixture.write(path, path, &[]));
    }
    let reviewed = fixture
        .review(
            ["a.jsonl", "b.jsonl", "c.jsonl"]
                .into_iter()
                .map(|path| fixture.selection(path, None))
                .collect(),
        )
        .unwrap();
    assert!(matches!(
        reviewed.open(&fixture.paths),
        Err(SessionImportError::Io(_))
    ));
    assert!(!fixture.paths.state.exists());

    let guard = StateGuard::acquire(&fixture.paths).unwrap();
    let mut store = Store::open(guard.paths.database()).unwrap();
    let native = SessionId::new();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: native,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: fixture.root.path().to_string_lossy().into_owned(),
                name: "existing Quip chat".into(),
                environment: None,
                tools: None,
            }),
            1,
        )
        .unwrap();
    drop(store);
    assert!(matches!(
        reviewed.open(&fixture.paths),
        Err(SessionImportError::Runtime(_))
    ));
    drop(guard);

    let recovery_record = serde_json::to_vec(&reviewed).unwrap();
    let mut writer = reviewed.open(&fixture.paths).unwrap();
    let first = writer.apply(&reviewed, 0).unwrap();
    assert!(first.applied);
    assert_eq!(first.revision.entry_count, 0);
    assert!(StateGuard::acquire(&fixture.paths).is_err());
    drop(writer);

    let changed = fixture.write(
        "a.jsonl",
        "a.jsonl",
        &[message("root", None, "new revision")],
    );
    let changed_before_commit = fixture.write(
        "c.jsonl",
        "c.jsonl",
        &[message("root", None, "unreviewed revision")],
    );
    let recovered: ReviewedChatBatch = serde_json::from_slice(&recovery_record).unwrap();
    let mut writer = recovered.open(&fixture.paths).unwrap();
    let replay = writer.apply(&recovered, 0).unwrap();
    assert!(!replay.applied);
    assert_eq!(replay.revision, first.revision);
    let second = writer.apply(&recovered, 1).unwrap();
    assert!(second.applied);
    assert_eq!(second.revision.entry_count, 0);
    assert!(matches!(
        writer.apply(&recovered, 2),
        Err(SessionImportError::Inventory(_))
    ));
    drop(writer);

    let store = Store::open(fixture.paths.database()).unwrap();
    assert_eq!(store.list_sessions(10).unwrap().len(), 3);
    assert_eq!(
        store.get_session(native).unwrap().name,
        "existing Quip chat"
    );
    assert!(
        store
            .get_session(second.revision.session_id)
            .unwrap()
            .environment
            .is_none()
    );
    drop(store);
    for (outcome, reviewed_bytes) in [first, second].iter().zip(&original) {
        let mut exported = Vec::new();
        write_imported_jsonl(
            &fixture.paths,
            &outcome.revision.source_identity,
            outcome.revision.revision,
            &mut exported,
        )
        .unwrap();
        assert_eq!(exported, reviewed_bytes.as_bytes());
    }
    let sessions = fixture.source.runtime.join(AGENT_DIR).join("sessions");
    assert_eq!(
        fs::read_to_string(sessions.join("a.jsonl")).unwrap(),
        changed
    );
    assert_eq!(
        fs::read_to_string(sessions.join("b.jsonl")).unwrap(),
        original[1]
    );
    assert_eq!(
        fs::read_to_string(sessions.join("c.jsonl")).unwrap(),
        changed_before_commit
    );
    assert_eq!(fs::read_dir(sessions).unwrap().count(), 4);
}

#[test]
fn selected_aliases_stay_digest_bound_and_distinct_revisions_require_explicit_cas() {
    let fixture = Fixture::new();
    let first = "project/a.jsonl";
    let alias = "project/alias.jsonl";
    let different = "project/b.jsonl";
    for path in [first, alias] {
        fixture.write(path, "same", &[message("root", None, "original")]);
    }
    fixture.write(different, "same", &[message("root", None, "different")]);
    let review = fixture
        .source
        .inventory(InventoryLimits::default())
        .unwrap();
    let selected = fixture.selection(alias, None);
    assert!(matches!(
        fixture.review(vec![selected.clone(), fixture.selection(first, None)]),
        Err(SessionImportError::DuplicateChat(_))
    ));
    let initial = fixture
        .apply(first, &fixture.digest(first), CommandId::new(), None)
        .unwrap();
    assert!(initial.applied);
    let different_snapshot = fixture.selection(different, None);
    let missing_revision = fixture.review(vec![different_snapshot.clone()]).unwrap();
    assert!(matches!(
        missing_revision
            .open(&fixture.paths)
            .unwrap()
            .apply(&missing_revision, 0),
        Err(SessionImportError::Store(StoreError::Conflict(_)))
    ));
    let reviewed = fixture
        .review(vec![ChatImportSelection {
            expected_revision: Some(initial.revision.revision),
            ..different_snapshot
        }])
        .unwrap();
    let revised = reviewed
        .open(&fixture.paths)
        .unwrap()
        .apply(&reviewed, 0)
        .unwrap();
    assert_eq!(revised.revision.revision, 2);
    fixture.write(alias, "same", &[message("root", None, "changed alias")]);
    assert!(matches!(
        fixture.source.review_chat_imports(&review, vec![selected]),
        Err(SessionImportError::Inventory(_))
    ));
}

#[test]
fn reviewed_import_is_idempotent_and_retains_exact_source() {
    let fixture = Fixture::new();
    let path = "project/current.jsonl";
    let alias = "project/copy.jsonl";
    let original = fixture.write(path, "source-id", &[message("root", None, "private text")]);
    fixture.write(alias, "source-id", &[message("root", None, "private text")]);
    let sha256 = fixture.digest(path);
    let invalid = "a".repeat(64);
    assert!(matches!(
        fixture.apply(path, &invalid, CommandId::new(), None),
        Err(SessionImportError::Inventory(_))
    ));
    assert!(!fixture.paths.state.exists());

    let id = CommandId::new();
    let first = fixture.apply(path, &sha256, id, None).unwrap();
    assert!(first.applied);
    let retried = fixture.apply(alias, &sha256, id, None).unwrap();
    let duplicate = fixture
        .apply(path, &sha256, CommandId::new(), None)
        .unwrap();
    for outcome in [retried, duplicate] {
        assert!(!outcome.applied);
        assert_eq!(outcome.revision, first.revision);
    }
    let revision = &first.revision;
    let store = Store::open(fixture.paths.database()).unwrap();
    assert_eq!(store.list_sessions(10).unwrap().len(), 1);
    assert!(
        store
            .read_events(revision.last_event, 10)
            .unwrap()
            .is_empty()
    );
    drop(store);
    let branches = list_imported_branches(
        &fixture.paths,
        &revision.source_identity,
        revision.revision,
        None,
        10,
    )
    .unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0].branch_id, revision.reopened_branch);
    let mut exported = Vec::new();
    write_imported_jsonl(
        &fixture.paths,
        &revision.source_identity,
        revision.revision,
        &mut exported,
    )
    .unwrap();
    assert_eq!(exported, original.as_bytes());
    assert_eq!(
        fs::read(
            fixture
                .source
                .runtime
                .join(AGENT_DIR)
                .join("sessions")
                .join(path)
        )
        .unwrap(),
        exported
    );
    assert!(
        !serde_json::to_string(&first)
            .unwrap()
            .contains("private text")
    );
}

#[test]
fn divergent_source_revision_keeps_native_branch_and_updates_cross_branch_references() {
    let fixture = Fixture::new();
    let first_path = "project/a.jsonl";
    let second_path = "project/b.jsonl";
    let label = json!({
        "type":"label","id":"label","parentId":"left","targetId":"right",
        "timestamp":TIMESTAMP,"label":"other branch"
    });
    let entries = |right: &str| {
        [
            message("root", None, "shared"),
            message("left", Some("root"), "left"),
            label.clone(),
            message("right", Some("root"), right),
        ]
    };
    fixture.write(first_path, "same-id", &entries("original"));
    fixture.write(second_path, "same-id", &entries("revised"));
    let first_digest = fixture.digest(first_path);
    let second_digest = fixture.digest(second_path);
    let id = CommandId::new();
    let first = fixture
        .apply(first_path, &first_digest, id, None)
        .unwrap()
        .revision;
    assert!(!first.read_only, "{:?}", first.issue_counts);
    assert!(matches!(
        fixture.apply(second_path, &second_digest, id, Some(first.revision)),
        Err(SessionImportError::Store(StoreError::Conflict(_)))
    ));
    assert!(matches!(
        fixture.apply(second_path, &second_digest, CommandId::new(), None),
        Err(SessionImportError::Store(StoreError::Conflict(_)))
    ));

    let mut store = Store::open(fixture.paths.database()).unwrap();
    let native = NodeId::new();
    let branch = store.get_branch(first.reopened_branch).unwrap();
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: first.session_id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id: native,
                payload: NodePayload::Message(Message::text(Role::User, "native edit")),
                lease: None,
                consume_mail: None,
            }),
            10,
        )
        .unwrap();
    drop(store);
    let second = fixture
        .apply(
            second_path,
            &second_digest,
            CommandId::new(),
            Some(first.revision),
        )
        .unwrap()
        .revision;
    assert_eq!(second.session_id, first.session_id);
    assert_ne!(second.reopened_branch, first.reopened_branch);
    assert!(!second.read_only, "{:?}", second.issue_counts);
    let store = Store::open(fixture.paths.database()).unwrap();
    let chat = store.get_session(first.session_id).unwrap();
    assert_eq!(chat.active_branch, first.reopened_branch);
    assert_eq!(
        store.get_branch(chat.active_branch).unwrap().head,
        Some(native)
    );
    let mapping = |revision| {
        store
            .legacy_import_entry_mappings(&first.source_identity, revision)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.source_id, entry.node_id))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = mapping(first.revision);
    let after = mapping(second.revision);
    assert_eq!(before["root"], after["root"]);
    assert_eq!(before["left"], after["left"]);
    assert_ne!(before["right"], after["right"]);
    assert_ne!(before["label"], after["label"]);
    let branches = store
        .legacy_import_branches(&second.source_identity, second.revision, None, 10)
        .unwrap();
    let label_branch = branches
        .iter()
        .find(|branch| branch.imported_head == Some(after["label"]))
        .unwrap();
    assert!(matches!(
        &store.read_branch(label_branch.branch_id, None, 10).unwrap().first().unwrap().payload,
        NodePayload::ImportedMetadata(ImportedMetadata::Label { target, .. })
            if *target == after["right"]
    ));
}

#[test]
fn imported_turn_requires_explicit_binding_and_daemon_lock() {
    let fixture = Fixture::new();
    let path = "empty.jsonl";
    fixture.write(path, "empty", &[]);
    let digest = fixture.digest(path);
    let guard = StateGuard::acquire(&fixture.paths).unwrap();
    assert!(matches!(
        fixture.apply(path, &digest, CommandId::new(), None),
        Err(SessionImportError::Runtime(_))
    ));
    assert!(!fixture.paths.database().exists());
    drop(guard);

    let imported = fixture
        .apply(path, &digest, CommandId::new(), None)
        .unwrap()
        .revision;
    let request = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: imported.session_id,
        branch_id: imported.reopened_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "new turn"),
        from_queue: None,
        supersede: None,
    });
    let mut store = Store::open(fixture.paths.database()).unwrap();
    assert!(matches!(
        store.execute(&request, 1),
        Err(StoreError::Conflict(_))
    ));
    let before = store.get_session(imported.session_id).unwrap();
    assert_eq!(before.cwd, "");
    assert!(before.environment.is_none());
    drop(store);
    let bound = bind_imported_session(
        &fixture.paths,
        imported.session_id,
        before.metadata_revision,
        fixture.root.path(),
    )
    .unwrap();
    assert_eq!(
        bound.cwd,
        fixture
            .root
            .path()
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    assert!(bound.environment.is_some());
    assert!(matches!(
        bind_imported_session(
            &fixture.paths,
            imported.session_id,
            before.metadata_revision,
            fixture.root.path(),
        ),
        Err(SessionImportError::Store(StoreError::Conflict(_)))
    ));
    assert!(
        Store::open(fixture.paths.database())
            .unwrap()
            .execute(&request, 2)
            .is_ok()
    );
}

#[test]
fn import_refuses_destination_inside_source_via_symlink() {
    let mut fixture = Fixture::new();
    let path = "empty.jsonl";
    fixture.write(path, "empty", &[]);
    let digest = fixture.digest(path);
    let alias = fixture.root.path().join("source-link");
    symlink(&fixture.source.runtime, &alias).unwrap();
    fixture.paths.state = alias.join("future-state");
    assert!(matches!(
        fixture.apply(path, &digest, CommandId::new(), None),
        Err(SessionImportError::OverlappingSource)
    ));
    assert!(!fixture.source.runtime.join("future-state").exists());
}

#[test]
fn offline_import_and_bind_do_not_replace_a_lost_journal() {
    let fixture = Fixture::new();
    let path = "before.jsonl";
    fixture.write(path, "before", &[]);
    let digest = fixture.digest(path);
    let first = fixture
        .apply(path, &digest, CommandId::new(), None)
        .unwrap();
    let snapshots = quip_runtime::EnvironmentStore::open(&fixture.paths.state).unwrap();
    let id = snapshots.save([]).unwrap();
    let database = fixture.paths.database();
    let backup = database.with_extension("saved");
    fs::rename(&database, &backup).unwrap();

    let import = || fixture.apply(path, &digest, CommandId::new(), None);
    let refusal = import().unwrap_err();
    assert!(
        refusal.to_string().contains("restore journal.sqlite3"),
        "{refusal}"
    );
    assert!(!database.exists());
    let bind = || {
        bind_imported_session(
            &fixture.paths,
            first.revision.session_id,
            0,
            fixture.root.path(),
        )
        .unwrap_err()
    };
    let refusal = bind();
    assert!(
        refusal.to_string().contains("restore journal.sqlite3"),
        "{refusal}"
    );
    assert!(!database.exists());
    fs::write(&database, []).unwrap();
    let refusal = bind();
    assert!(
        refusal.to_string().contains("restore journal.sqlite3"),
        "{refusal}"
    );
    assert!(fs::read(&database).unwrap().is_empty());
    assert!(snapshots.load(id).is_ok());

    fs::rename(backup, &database).unwrap();
    assert!(!import().unwrap().applied);
}
