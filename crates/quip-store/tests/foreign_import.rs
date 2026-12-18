#![cfg(unix)]
//! The external import ledger and its commit transaction.
//! Every transcript here is synthetic.

use quip_store::{
    BlobStore, ForeignCheckpoint, ForeignEntryRole, ForeignImportDetails, ForeignImportRequest,
    ForeignSourceIdentity, PreparedForeignImport, PreparedForeignNode, Store, StoreError,
    inspect_session_export,
};
use quip_types::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const SOURCE: &[u8] =
    b"{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"synthetic\"}}\n";

struct Journal {
    temp: TempDir,
    store: Store,
    blobs: BlobStore,
}

fn journal() -> Journal {
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = Store::open(temp.path().join("journal.sqlite3")).unwrap();
    let blobs = BlobStore::open(temp.path().join("blobs")).unwrap();
    Journal { temp, store, blobs }
}

impl Journal {
    fn connection(&self) -> Connection {
        Connection::open_with_flags(
            self.temp.path().join("journal.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap()
    }

    fn version(&self) -> u32 {
        self.connection()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    fn backups(&self) -> usize {
        std::fs::read_dir(self.temp.path())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".pre-v")
            })
            .count()
    }
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn identity(consumed: &[u8]) -> ForeignSourceIdentity {
    ForeignSourceIdentity {
        format: ExternalAgent::ClaudeCode,
        external_session_id: "5b0e8c1e-2f4a-4c1e-9a53-0d6f2c7e9b11".into(),
        source_path_sha256: digest(b"/synthetic/projects/p/5b0e8c1e.jsonl"),
        consumed_sha256: digest(consumed),
        converter_version: 1,
    }
}

fn request() -> ForeignImportRequest {
    ForeignImportRequest {
        command_id: CommandId::new(),
        cwd: "/synthetic/project".into(),
        cwd_source: CwdSource::Client,
        environment: EnvironmentId::new(),
        policy: Some(FitPolicy::default()),
    }
}

fn node(
    key: &str,
    ordinal: u64,
    role: ForeignEntryRole,
    parent: Option<NodeId>,
    payload: NodePayload,
) -> PreparedForeignNode {
    PreparedForeignNode {
        source_key: key.into(),
        source_parent_key: None,
        source_ordinal: ordinal,
        source_sha256: digest(key.as_bytes()),
        role,
        provenance: None,
        id: NodeId::new(),
        parent,
        created_at: 1_000 + ordinal,
        payload,
    }
}

fn notice(text: String) -> NodePayload {
    NodePayload::CustomMessage {
        kind: IMPORT_BOUNDARY_KIND.into(),
        content: vec![ContentBlock::text(text)],
        display: true,
    }
}

/// Start notice, `turns` user and assistant pairs with a tool call and its
/// result, and the end notice.
fn history(turns: usize) -> Vec<PreparedForeignNode> {
    let mut entries: Vec<PreparedForeignNode> = Vec::with_capacity(turns * 4 + 2);
    let mut push = |key: String, ordinal, role, payload| {
        let parent = entries.last().map(|entry: &PreparedForeignNode| entry.id);
        entries.push(node(&key, ordinal, role, parent, payload));
    };
    push(
        "notice:start".into(),
        0,
        ForeignEntryRole::Notice,
        notice(import_start_notice(
            ExternalAgent::ClaudeCode,
            "5b0e8c1e.jsonl",
            "9f2c",
            "undated",
        )),
    );
    for turn in 0..turns {
        let line = turn as u64 * 3 + 1;
        let call = format!("imp_call{turn}");
        push(
            format!("u{turn}"),
            line,
            ForeignEntryRole::Message,
            NodePayload::Message(Message::text(
                Role::User,
                format!("synthetic prompt {turn}"),
            )),
        );
        push(
            format!("a{turn}"),
            line + 1,
            ForeignEntryRole::Merged,
            NodePayload::Message(Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::text("synthetic answer"),
                    ContentBlock::ToolCall {
                        call_id: call.clone(),
                        name: "bash".into(),
                        arguments: json!({"command": "echo synthetic"}),
                        item: None,
                    },
                ],
                tool_call_id: None,
                model: None,
                usage: None,
            }),
        );
        push(
            format!("r{turn}"),
            line + 2,
            ForeignEntryRole::ToolResult,
            NodePayload::Message(Message {
                role: Role::Tool,
                content: vec![ContentBlock::text("synthetic output")],
                tool_call_id: Some(call),
                model: None,
                usage: None,
            }),
        );
    }
    push(
        "notice:end".into(),
        0,
        ForeignEntryRole::Notice,
        notice(IMPORT_END_NOTICE.into()),
    );
    entries
}

fn prepared(journal: &Journal, consumed: &[u8], turns: usize) -> PreparedForeignImport {
    let stored = journal
        .blobs
        .put(SOURCE, "application/x-ndjson", SOURCE.len() as u64)
        .unwrap();
    PreparedForeignImport {
        identity: identity(consumed),
        source_file: "5b0e8c1e.jsonl".into(),
        consumed_bytes: consumed.len() as u64,
        stored,
        materialized_from_turn: 1,
        read_only: false,
        title: Some("Synthetic\ntitle".into()),
        source_cwd: Some("/synthetic/project".into()),
        created_at: Some(900),
        entries: history(turns),
        checkpoint: None,
        details: ForeignImportDetails {
            turns: turns as u64,
            ..ForeignImportDetails::default()
        },
    }
}

fn with_checkpoint(mut prepared: PreparedForeignImport) -> PreparedForeignImport {
    let first_kept = prepared.entries[prepared.entries.len() - 4].id;
    prepared.checkpoint = Some(ForeignCheckpoint {
        id: NodeId::new(),
        summary: "Synthetic summary of the earlier turns.".into(),
        first_kept: Some(first_kept),
        system_checkpoint: SystemPatch::default(),
    });
    prepared
}

fn ledger_rows(journal: &Journal, table: &str) -> i64 {
    journal
        .connection()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn an_import_commits_notices_history_and_checkpoint_together() {
    let mut journal = journal();
    let prepared = with_checkpoint(prepared(&journal, b"bytes v1\n", 3));
    let entry_ids: Vec<NodeId> = prepared.entries.iter().map(|entry| entry.id).collect();
    let checkpoint_id = prepared.checkpoint.as_ref().unwrap().id;
    let first_kept = prepared.checkpoint.as_ref().unwrap().first_kept;
    let request = request();
    let before = journal.store.last_event_sequence().unwrap();
    let outcome = journal
        .store
        .import_foreign(&request, prepared, 2_000)
        .unwrap();
    assert!(outcome.applied);
    let chat = outcome.session;
    assert_eq!(chat.cwd, "/synthetic/project");
    assert_eq!(chat.name, "Synthetic title");
    assert_eq!(chat.environment, Some(request.environment));

    let branch = journal.store.get_branch(chat.active_branch).unwrap();
    assert_eq!(branch.head, Some(checkpoint_id));
    assert_eq!(branch.context_revision, entry_ids.len() as u64 + 1);
    let mut nodes = journal.store.read_branch(branch.id, None, 1_000).unwrap();
    nodes.reverse();
    let mut ids: Vec<NodeId> = nodes.iter().map(|node| node.id).collect();
    assert_eq!(ids.pop(), Some(checkpoint_id));
    assert_eq!(ids, entry_ids);
    assert!(
        matches!(&nodes[0].payload, NodePayload::CustomMessage { kind, .. } if kind == IMPORT_BOUNDARY_KIND)
    );
    match &nodes.last().unwrap().payload {
        NodePayload::Compaction {
            summary,
            first_kept: kept,
            source_revision,
            ..
        } => {
            assert!(summary.starts_with("Synthetic summary"));
            assert_eq!(*kept, first_kept);
            assert_eq!(*source_revision, entry_ids.len() as u64);
        }
        other => panic!("expected a checkpoint, got {other:?}"),
    }

    // The ledger, its event and the receipt arrived with the chat.
    assert_eq!(outcome.revision.revision, 1);
    assert_eq!(outcome.revision.checkpoint, Some(checkpoint_id));
    assert_eq!(outcome.revision.imported_head, *entry_ids.last().unwrap());
    assert_eq!(ledger_rows(&journal, "foreign_import_sources"), 1);
    assert_eq!(ledger_rows(&journal, "foreign_import_revisions"), 1);
    assert_eq!(
        ledger_rows(&journal, "foreign_import_entries"),
        entry_ids.len() as i64 + 1
    );
    assert_eq!(ledger_rows(&journal, "foreign_import_receipts"), 1);
    let roles: Vec<(String, String, i64)> = {
        let connection = journal.connection();
        let mut statement = connection
            .prepare(
                "SELECT source_key, role, source_ordinal FROM foreign_import_entries ORDER BY rowid",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(roles[0], ("notice:start".into(), "notice".into(), 0));
    assert_eq!(roles[2], ("a0".into(), "merged".into(), 2));
    assert_eq!(
        roles.last().unwrap(),
        &("fit".into(), "checkpoint".into(), 0)
    );
    let events = journal.store.read_events(before, 1_000).unwrap();
    assert!(matches!(
        events.last().map(|event| &event.event),
        Some(Event::ForeignImportPublished { revision: 1, checkpoint: Some(id), read_only: false, .. })
            if *id == checkpoint_id
    ));
    assert_eq!(
        journal.store.session_foreign_import(chat.id).unwrap(),
        Some(outcome.revision)
    );
}

#[test]
fn receipts_replay_and_repeats_find_the_first_chat() {
    let mut journal = journal();
    let command = request();
    let first = journal
        .store
        .import_foreign(&command, prepared(&journal, b"bytes v1\n", 1), 2_000)
        .unwrap();
    assert!(first.applied);
    let events = journal.store.last_event_sequence().unwrap();

    // The same command returns its receipt, even before conversion.
    let replayed = journal
        .store
        .import_foreign(&command, prepared(&journal, b"bytes v1\n", 1), 2_100)
        .unwrap();
    assert!(!replayed.applied);
    assert_eq!(replayed.session.id, first.session.id);
    assert_eq!(
        journal
            .store
            .replay_foreign_import(&command, &identity(b"bytes v1\n"))
            .unwrap()
            .map(|outcome| outcome.session.id),
        Some(first.session.id)
    );
    // A command id cannot be reused for other input.
    let mut changed = command.clone();
    changed.cwd = "/synthetic/elsewhere".into();
    assert!(matches!(
        journal
            .store
            .import_foreign(&changed, prepared(&journal, b"bytes v1\n", 1), 2_200),
        Err(StoreError::Conflict(_))
    ));

    // A new command for the same bytes and path finds the first chat.
    let repeat = journal
        .store
        .import_foreign(&request(), prepared(&journal, b"bytes v1\n", 1), 2_300)
        .unwrap();
    assert!(!repeat.applied);
    assert_eq!(repeat.session.id, first.session.id);
    assert_eq!(journal.store.last_event_sequence().unwrap(), events);
    assert_eq!(
        journal
            .store
            .foreign_import_status(&identity(b"bytes v1\n"))
            .unwrap(),
        ReimportStatus::Unchanged {
            session: first.session.id
        }
    );

    // Grown bytes make a new chat; the ledger names the earlier one.
    assert_eq!(
        journal
            .store
            .foreign_import_status(&identity(b"bytes v1\nmore\n"))
            .unwrap(),
        ReimportStatus::EarlierImportExists {
            session: first.session.id
        }
    );
    let grown = journal
        .store
        .import_foreign(
            &request(),
            prepared(&journal, b"bytes v1\nmore\n", 2),
            2_400,
        )
        .unwrap();
    assert!(grown.applied);
    assert_ne!(grown.session.id, first.session.id);
    assert_eq!(ledger_rows(&journal, "foreign_import_sources"), 2);
    assert_eq!(ledger_rows(&journal, "foreign_import_receipts"), 3);
}

fn antigravity(journal: &Journal, data: &[u8]) -> PreparedForeignImport {
    let mut next = prepared(journal, data, 1);
    next.identity.format = ExternalAgent::Antigravity;
    next.entries[0].payload = notice(import_start_notice(
        ExternalAgent::Antigravity,
        &next.source_file,
        "9f2c",
        "undated",
    ));
    next
}

#[test]
fn an_antigravity_import_preserves_older_receipts_and_separates_identical_ids() {
    let mut journal = journal();
    let command = request();
    let data = b"same bytes";
    let first = journal
        .store
        .import_foreign(&command, prepared(&journal, data, 1), 2000)
        .unwrap();
    assert_eq!(journal.version(), 12);
    let before = journal.backups();
    // A sparse rowid makes accidental renumbering during the table copy
    // visible. The ledger uses it to break ties on the creation time.
    journal
        .connection()
        .execute("UPDATE foreign_import_sources SET rowid = 98", [])
        .unwrap();
    let second = journal
        .store
        .import_foreign(&request(), antigravity(&journal, data), 2100)
        .unwrap();
    assert!(second.applied);
    assert_ne!(first.session.id, second.session.id);
    assert_eq!((journal.version(), journal.backups()), (23, before + 1));
    let replay = journal
        .store
        .replay_foreign_import(&command, &identity(data))
        .unwrap()
        .unwrap();
    assert_eq!(replay.session.id, first.session.id);
    let duplicate = journal
        .store
        .import_foreign(&request(), antigravity(&journal, data), 2200)
        .unwrap();
    assert_eq!(duplicate.session.id, second.session.id);
    assert!(!duplicate.applied);
    assert_eq!(journal.backups(), before + 1);
    let conn = journal.connection();
    let rowid: i64 = conn
        .query_row(
            "SELECT rowid FROM foreign_import_sources WHERE session_id = ?1",
            [first.session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rowid, 98);
    let violations: i64 = conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
    assert!(
        conn.execute("DELETE FROM foreign_import_sources", [])
            .is_err()
    );
    assert!(
        conn.execute("DELETE FROM foreign_import_entries", [])
            .is_err()
    );
    assert!(
        conn.execute("DELETE FROM foreign_import_revisions", [])
            .is_err()
    );
    assert!(
        conn.execute("DELETE FROM foreign_import_receipts", [])
            .is_err()
    );
}

#[test]
fn the_ledger_is_append_only() {
    let mut journal = journal();
    journal
        .store
        .import_foreign(&request(), prepared(&journal, b"bytes v1\n", 1), 2_000)
        .unwrap();
    let connection = journal.connection();
    for statement in [
        "UPDATE foreign_import_revisions SET read_only = 1",
        "DELETE FROM foreign_import_revisions",
        "UPDATE foreign_import_entries SET role = 'synthetic'",
        "DELETE FROM foreign_import_entries",
        "UPDATE foreign_import_receipts SET request_hash = 'x'",
        "DELETE FROM foreign_import_receipts",
        "UPDATE foreign_import_sources SET session_id = 'x'",
        "UPDATE foreign_import_sources SET latest_revision = 1",
        "DELETE FROM foreign_import_sources",
    ] {
        let error = connection.execute(statement, []).unwrap_err().to_string();
        assert!(
            error.contains("immutable")
                || error.contains("append-only")
                || error.contains("only advance"),
            "{statement}: {error}"
        );
    }
    // Constraints refuse rows the importer never writes.
    let source: String = connection
        .query_row("SELECT id FROM foreign_import_sources", [], |row| {
            row.get(0)
        })
        .unwrap();
    let node: String = connection
        .query_row(
            "SELECT node_id FROM foreign_import_entries LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for (statement, values) in [
        (
            "INSERT INTO foreign_import_entries VALUES (?1, 1, 'new', NULL, 0, 'x', ?2, 'invented', NULL)",
            [source.clone(), node.clone()],
        ),
        (
            "INSERT INTO foreign_import_entries VALUES (?1, 2, 'new', NULL, 0, 'x', ?2, 'message', NULL)",
            [source.clone(), node.clone()],
        ),
        (
            "INSERT INTO foreign_import_entries VALUES (?1, 1, 'new', NULL, -1, 'x', ?2, 'message', NULL)",
            [source.clone(), node.clone()],
        ),
    ] {
        connection
            .pragma_update(None, "foreign_keys", true)
            .unwrap();
        assert!(
            connection.execute(statement, values).is_err(),
            "{statement}"
        );
    }
    assert!(
        connection
            .execute(
                "INSERT INTO foreign_import_sources VALUES ('s2', 'other', 'x', 'y', 'z', 0, 1)",
                [],
            )
            .is_err()
    );
}

#[test]
fn the_migration_waits_for_the_first_import() {
    let mut journal = journal();
    // Archiving a chat brings the journal to version 11 and no further.
    let chat = match journal
        .store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/synthetic/project".into(),
                name: "native".into(),
                environment: Some(EnvironmentId::new()),
                tools: None,
            }),
            1_000,
        )
        .unwrap()
        .result
    {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    };
    journal
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: chat.id,
                expected_revision: chat.metadata_revision,
            }),
            1_100,
        )
        .unwrap();
    assert_eq!(journal.version(), 11);
    let backups = journal.backups();

    // Lookups, exports and reads leave it there.
    assert_eq!(
        journal
            .store
            .foreign_import_status(&identity(b"x\n"))
            .unwrap(),
        ReimportStatus::New
    );
    assert_eq!(journal.store.session_foreign_import(chat.id).unwrap(), None);
    let mut bytes = Vec::new();
    journal
        .store
        .export_session_jsonl(chat.id, &journal.blobs, &mut bytes, 1_200)
        .unwrap();
    assert!(
        !String::from_utf8(bytes)
            .unwrap()
            .contains("foreign_imports")
    );
    assert_eq!(journal.version(), 11);

    // A refused import does not migrate either.
    let mut bad = prepared(&journal, b"x\n", 1);
    bad.entries[1].parent = None;
    assert!(matches!(
        journal.store.import_foreign(&request(), bad, 1_300),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!((journal.version(), journal.backups()), (11, backups));

    journal
        .store
        .import_foreign(&request(), prepared(&journal, b"x\n", 1), 1_400)
        .unwrap();
    assert_eq!((journal.version(), journal.backups()), (12, backups + 1));
}

#[test]
fn malformed_imports_are_refused_whole() {
    let mut journal = journal();
    let before = journal.store.last_event_sequence().unwrap();
    let mut cases: Vec<(&str, PreparedForeignImport)> = Vec::new();
    let mut duplicate = prepared(&journal, b"x\n", 2);
    duplicate.entries[2].source_key = duplicate.entries[1].source_key.clone();
    cases.push(("duplicate key", duplicate));
    let mut branching = prepared(&journal, b"x\n", 2);
    branching.entries[3].parent = Some(branching.entries[1].id);
    cases.push(("not linear", branching));
    let mut kept = with_checkpoint(prepared(&journal, b"x\n", 2));
    kept.checkpoint.as_mut().unwrap().first_kept = Some(NodeId::new());
    cases.push(("checkpoint outside", kept));
    let mut empty = with_checkpoint(prepared(&journal, b"x\n", 2));
    empty.checkpoint.as_mut().unwrap().summary = "  ".into();
    cases.push(("empty summary", empty));
    let mut read_only = with_checkpoint(prepared(&journal, b"x\n", 2));
    read_only.read_only = true;
    cases.push(("fitted read-only", read_only));
    // An import takes no system-blobs step, so its checkpoint holds text.
    let mut blob_section = with_checkpoint(prepared(&journal, b"x\n", 2));
    blob_section
        .checkpoint
        .as_mut()
        .unwrap()
        .system_checkpoint
        .sections = vec![(
        "custom_prompt".into(),
        Some(SectionText::Blob {
            blob: BlobRef {
                sha256: "a".repeat(64),
                byte_length: 70_000,
                media_type: SECTION_MEDIA_TYPE.into(),
            },
        }),
    )];
    cases.push(("blob section", blob_section));
    let mut path = prepared(&journal, b"x\n", 1);
    path.source_file = "../escape.jsonl".into();
    cases.push(("path as file name", path));
    let mut digest = prepared(&journal, b"x\n", 1);
    digest.identity.consumed_sha256 = "nope".into();
    cases.push(("bad digest", digest));
    for (name, case) in cases {
        let result = journal.store.import_foreign(&request(), case, 2_000);
        assert!(
            matches!(result, Err(StoreError::Invalid(_))),
            "{name}: {result:?}"
        );
    }
    let mut relative = request();
    relative.cwd = "relative/dir".into();
    assert!(
        journal
            .store
            .import_foreign(&relative, prepared(&journal, b"x\n", 1), 2_000)
            .is_err()
    );
    assert_eq!(journal.store.last_event_sequence().unwrap(), before);
    assert!(journal.store.list_sessions(10).unwrap().is_empty());
}

#[test]
fn imported_history_needs_a_new_user_turn_and_read_only_never_runs() {
    let mut journal = journal();
    let outcome = journal
        .store
        .import_foreign(&request(), prepared(&journal, b"x\n", 1), 2_000)
        .unwrap();
    let chat = outcome.session;
    let begin = CommandRequest::new(Command::BeginRun {
        id: RunId::new(),
        session_id: chat.id,
        branch_id: chat.active_branch,
    });
    assert!(matches!(
        journal.store.execute(&begin, 3_000),
        Err(StoreError::Conflict(message)) if message.contains("new user turn")
    ));
    let revision = journal
        .store
        .get_branch(chat.active_branch)
        .unwrap()
        .context_revision;
    journal
        .store
        .execute(
            &CommandRequest::new(Command::BeginTurn {
                id: RunId::new(),
                session_id: chat.id,
                branch_id: chat.active_branch,
                expected_revision: revision,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "continue here"),
                from_queue: None,
                supersede: None,
            }),
            3_100,
        )
        .unwrap();

    let mut read_only = prepared(&journal, b"y\n", 1);
    read_only.read_only = true;
    read_only.identity.external_session_id = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b".into();
    let locked = journal
        .store
        .import_foreign(&request(), read_only, 4_000)
        .unwrap()
        .session;
    let revision = journal
        .store
        .get_branch(locked.active_branch)
        .unwrap()
        .context_revision;
    assert!(matches!(
        journal.store.execute(
            &CommandRequest::new(Command::BeginTurn {
                id: RunId::new(),
                session_id: locked.id,
                branch_id: locked.active_branch,
                expected_revision: revision,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "continue here"),
                from_queue: None,
                supersede: None,
            }),
            4_100,
        ),
        Err(StoreError::Conflict(message)) if message.contains("read-only")
    ));
}

#[test]
fn quip_exports_carry_foreign_records_as_metadata_only() {
    let mut journal = journal();
    let outcome = journal
        .store
        .import_foreign(
            &request(),
            with_checkpoint(prepared(&journal, b"bytes v1\n", 2)),
            2_000,
        )
        .unwrap();
    let mut bytes = Vec::new();
    journal
        .store
        .export_session_jsonl(outcome.session.id, &journal.blobs, &mut bytes, 3_000)
        .unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records[0]["counts"]["foreign_imports"], 1);
    let foreign: Vec<&Value> = records
        .iter()
        .filter(|record| record["type"] == "foreign_import")
        .collect();
    assert_eq!(foreign.len(), 1);
    assert_eq!(foreign[0]["format"], "claude_code");
    assert_eq!(foreign[0]["consumed_sha256"], digest(b"bytes v1\n"));
    assert_eq!(foreign[0]["stored_sha256"], digest(SOURCE));
    assert_eq!(foreign[0]["checkpoint"], true);
    // Neither the stored source, nor its path, nor the folder travels.
    assert!(
        !records
            .iter()
            .any(|record| record["type"] == "blob" && record["sha256"] == digest(SOURCE))
    );
    assert!(!text.contains(&digest(b"/synthetic/projects/p/5b0e8c1e.jsonl")));
    assert!(!text.contains("source_path"));
    assert!(!text.contains("source_file"));

    // Another journal imports it and keeps the record as provenance.
    let mut target = self::journal();
    let inspected = inspect_session_export(&bytes[..]).unwrap();
    let (copy, applied) = target
        .store
        .import_session_export(
            &bytes[..],
            &target.blobs,
            quip_store::SessionImportRequest {
                export: &inspected,
                cwd: "/synthetic/copy",
                environment: EnvironmentId::new(),
            },
            4_000,
        )
        .unwrap();
    assert!(applied);
    let provenance: String = target
        .connection()
        .query_row(
            "SELECT record FROM session_imports WHERE session_id = ?1",
            [copy.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let provenance: Value = serde_json::from_str(&provenance).unwrap();
    assert_eq!(
        provenance["foreign_imports"][0]["external_session_id"],
        "5b0e8c1e-2f4a-4c1e-9a53-0d6f2c7e9b11"
    );

    // A record that breaks its rules is refused.
    let tampered = text.replace("\"converter_version\":1", "\"converter_version\":0");
    let tampered = reseal(&tampered);
    assert!(inspect_session_export(tampered.as_bytes()).is_err());
}

/// Starts a turn on a chat's active branch.
fn begin_turn(store: &mut Store, chat: &Session) -> quip_store::Result<CommandOutcome> {
    let revision = store.get_branch(chat.active_branch)?.context_revision;
    store.execute(
        &CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: chat.id,
            branch_id: chat.active_branch,
            expected_revision: revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "continue here"),
            from_queue: None,
            supersede: None,
        }),
        5_000,
    )
}

/// Exports a chat and imports it into another journal.
fn copy_to(source: &Journal, chat: SessionId, target: &mut Journal) -> Session {
    let mut bytes = Vec::new();
    source
        .store
        .export_session_jsonl(chat, &source.blobs, &mut bytes, 3_000)
        .unwrap();
    let inspected = inspect_session_export(&bytes[..]).unwrap();
    target
        .store
        .import_session_export(
            &bytes[..],
            &target.blobs,
            quip_store::SessionImportRequest {
                export: &inspected,
                cwd: "/synthetic/copy",
                environment: EnvironmentId::new(),
            },
            4_000,
        )
        .unwrap()
        .0
}

#[test]
fn native_copies_take_the_new_schema_only_for_antigravity_provenance() {
    let mut source = journal();
    let older = source
        .store
        .import_foreign(&request(), prepared(&source, SOURCE, 1), 2_000)
        .unwrap();
    let newer = source
        .store
        .import_foreign(&request(), antigravity(&source, SOURCE), 2_100)
        .unwrap();
    let mut target = journal();
    copy_to(&source, older.session.id, &mut target);
    assert_eq!(target.version(), 10);
    let backups = target.backups();

    // A stale inspection with a replaced public digest must not allow
    // the new source to be recorded under the old schema.
    let mut bytes = Vec::new();
    source
        .store
        .export_session_jsonl(older.session.id, &source.blobs, &mut bytes, 3_000)
        .unwrap();
    let mut stale = inspect_session_export(&bytes[..]).unwrap();
    bytes.clear();
    source
        .store
        .export_session_jsonl(newer.session.id, &source.blobs, &mut bytes, 3_000)
        .unwrap();
    stale.sha256 = digest(&bytes);
    let refused = target.store.import_session_export(
        &bytes[..],
        &target.blobs,
        quip_store::SessionImportRequest {
            export: &stale,
            cwd: "/synthetic/copy",
            environment: EnvironmentId::new(),
        },
        4_000,
    );
    assert!(matches!(refused, Err(StoreError::Invalid(_))));
    assert_eq!((target.version(), target.backups()), (10, backups));
    assert_eq!(ledger_rows(&target, "session_imports"), 1);

    let copy = copy_to(&source, newer.session.id, &mut target);
    assert_eq!((target.version(), target.backups()), (23, backups + 1));
    assert_eq!(ledger_rows(&target, "foreign_import_sources"), 0);
    let again = copy_to(&source, newer.session.id, &mut target);
    assert_eq!(again.id, copy.id);
    assert_eq!(target.backups(), backups + 1);

    // Copies of copies carry the same metadata into fresh journals.
    let mut fresh = journal();
    let next = copy_to(&target, copy.id, &mut fresh);
    assert_eq!((fresh.version(), fresh.backups()), (23, 1));
    let format: String = fresh
        .connection()
        .query_row(
            "SELECT json_extract(record, '$.foreign_imports[0].format')
             FROM session_imports WHERE session_id = ?1",
            [next.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(format, "antigravity");
    begin_turn(&mut fresh.store, &next).unwrap();
}

#[test]
fn a_read_only_import_stays_read_only_when_copied() {
    let mut journal = journal();
    let mut read_only = prepared(&journal, b"locked\n", 2);
    read_only.read_only = true;
    let locked = journal
        .store
        .import_foreign(&request(), read_only, 2_000)
        .unwrap()
        .session;
    let editable = journal
        .store
        .import_foreign(&request(), prepared(&journal, b"open\n", 2), 2_000)
        .unwrap()
        .session;

    // Copies of copies keep the verdict, in journals that never imported a
    // Claude Code or Codex session themselves.
    let mut first = self::journal();
    let copy = copy_to(&journal, locked.id, &mut first);
    assert!(first.version() < journal.version());
    let mut second = self::journal();
    let copy_of_copy = copy_to(&first, copy.id, &mut second);
    for (store, chat) in [
        (&mut first.store, &copy),
        (&mut second.store, &copy_of_copy),
    ] {
        assert!(
            matches!(
                begin_turn(store, chat),
                Err(StoreError::Conflict(message)) if message.contains("read-only")
            ),
            "a copied read-only chat accepted a turn"
        );
    }

    // A copy of an editable import is editable.
    let open = copy_to(&journal, editable.id, &mut first);
    begin_turn(&mut first.store, &open).unwrap();
}

/// Recomputes the trailer of an edited export./// Recomputes the trailer of an edited export.
fn reseal(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    lines.pop();
    let mut body = lines.join("\n");
    body.push('\n');
    let end = json!({"type": "end", "sha256": digest(body.as_bytes())});
    format!("{body}{end}\n")
}

/// The import transaction at its maximum, [`quip_store::MAX_FOREIGN_NODES`]
/// nodes, must commit in under 2 s: an import holds the journal, and every
/// chat waits for it. An optimized build checks that target in wall time,
/// which is how long the journal is held, including the commit's wait for
/// the disk: `cargo test --release -p quip-store --test foreign_import
/// a_maximum`, run by hand on an otherwise idle machine. It has little room
/// to spare: at load averages of 19 to 30 on an Apple M5 Max, the optimized
/// import used 1.24 to 1.99 s of CPU time, and its wall time reached 8.4 s.
///
/// Unoptimized builds, which CI runs, commit a tenth of the maximum and
/// must stay within the same rate allowing for an unoptimized SQLite
/// ([`DEBUG_SLOWDOWN`]), so a slower transaction fails there too. That limit
/// applies to the CPU time of the thread that runs the import, which does
/// all of its work. Wall time also counts waiting for a core and for the
/// disk, which grows with the machine's load rather than with the
/// transaction: at a load average near 50, the same unoptimized import took
/// from 0.6 to 3 s while its CPU time stayed between 0.51 and 0.55 s.
///
/// CPU time grows with load too, though less: it includes the kernel's work
/// for the thread and its waits for memory, and in a Linux virtual machine
/// whose kernel reports no steal time, as Docker's on a Mac, the time the
/// host gives the thread's processor to others. An import that misses the
/// limit is therefore also measured against [`reference_work`], the same
/// number of rows inserted into a fresh database on the same thread just
/// after it, which a busy machine slows as well. The import costs 3.4 to 4
/// times the reference on an idle Apple M5 Max and in a Linux container, so
/// [`REFERENCE_FACTOR`] times it is about the CPU limit there; under load
/// the import stayed under 4.9 times it while its CPU time rose to 0.8 s.
///
/// Either way the best of three runs counts, since a moment of load
/// lengthens the wall time and a slower core uses more CPU time for the
/// same work.
#[test]
fn a_maximum_import_commits_in_one_short_transaction() {
    const DEBUG_SLOWDOWN: u32 = 8;
    const REFERENCE_FACTOR: u32 = 12;
    let optimized = !cfg!(debug_assertions);
    let nodes = if optimized {
        quip_store::MAX_FOREIGN_NODES
    } else {
        quip_store::MAX_FOREIGN_NODES / 10
    };
    let limit = if optimized {
        std::time::Duration::from_secs(2)
    } else {
        std::time::Duration::from_secs(2) / 10 * DEBUG_SLOWDOWN
    };
    let mut attempts = Vec::new();
    for _ in 0..3 {
        let mut journal = journal();
        // Two notices and three nodes per turn.
        let prepared = prepared(&journal, b"maximum\n", (nodes - 2) / 3);
        let count = prepared.entries.len();
        assert!(count > nodes - 3 && count <= nodes);
        let started = std::time::Instant::now();
        let cpu_started = thread_cpu_time();
        let outcome = journal
            .store
            .import_foreign(&request(), prepared, 2_000)
            .unwrap();
        let work = thread_cpu_time() - cpu_started;
        let elapsed = started.elapsed();
        eprintln!("committed {count} imported nodes in {work:?} of CPU time, {elapsed:?} in all");
        assert_eq!(outcome.revision.entry_count, count as u64);
        if optimized {
            if elapsed < limit {
                return;
            }
            attempts.push(format!("{elapsed:?}"));
            continue;
        }
        if work < limit {
            return;
        }
        let reference = reference_work(count);
        eprintln!("the reference took {reference:?} of CPU time");
        if work < reference * REFERENCE_FACTOR {
            return;
        }
        attempts.push(format!("{work:?} of CPU time, the reference {reference:?}"));
    }
    let over = if optimized {
        format!("{limit:?}")
    } else {
        format!("{limit:?} and {REFERENCE_FACTOR} times the reference")
    };
    panic!(
        "the import transaction took {}, over {over}",
        attempts.join("; ")
    );
}

/// The CPU time this thread takes to insert `rows` rows of 512 bytes, each
/// under a unique key, into a fresh database in one transaction, committed
/// as the journal commits.
fn reference_work(rows: usize) -> std::time::Duration {
    let temp = tempfile::tempdir().unwrap();
    let started = thread_cpu_time();
    let mut connection = Connection::open(temp.path().join("reference.sqlite3")).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE rows(id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE, body BLOB NOT NULL);",
        )
        .unwrap();
    let transaction = connection.transaction().unwrap();
    {
        let mut insert = transaction
            .prepare("INSERT INTO rows(key, body) VALUES (?1, ?2)")
            .unwrap();
        let mut body = [0_u8; 512];
        for row in 0..rows {
            body[..8].copy_from_slice(&u64::try_from(row).unwrap().to_le_bytes());
            insert
                .execute(rusqlite::params![digest(&body), &body[..]])
                .unwrap();
        }
    }
    transaction.commit().unwrap();
    drop(connection);
    thread_cpu_time() - started
}

/// The CPU time the calling thread has used.
fn thread_cpu_time() -> std::time::Duration {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    std::time::Duration::new(
        u64::try_from(time.tv_sec).unwrap(),
        u32::try_from(time.tv_nsec).unwrap(),
    )
}

#[test]
fn consistency_checks_foreign_replay_identity_and_revision_events() {
    let mut journal = journal();
    journal
        .store
        .import_foreign(&request(), prepared(&journal, b"bytes v1\n", 1), 2_000)
        .unwrap();
    journal.store.check_consistency().unwrap();
    let db = journal.connection();
    db.execute_batch(
        "DROP TRIGGER foreign_import_receipts_no_update;
                      DROP TRIGGER foreign_import_revisions_no_update",
    )
    .unwrap();
    let original: String = db
        .query_row("SELECT result FROM foreign_import_receipts", [], |row| {
            row.get(0)
        })
        .unwrap();
    for (field, value) in [
        ("session_id", json!(SessionId::new())),
        ("source_id", json!("other")),
        ("revision", json!(2)),
        ("revision", json!("1")),
    ] {
        let mut changed: Value = serde_json::from_str(&original).unwrap();
        changed[field] = value;
        assert_eq!(
            db.execute(
                "UPDATE foreign_import_receipts SET result=?1",
                [changed.to_string()]
            )
            .unwrap(),
            1
        );
        assert!(matches!(
            journal.store.check_consistency(),
            Err(StoreError::Corrupt(reason)) if reason.contains("foreign import receipt")
        ));
    }
    // The first value matches the ledger. Replay still rejects the second.
    let duplicate =
        original.strip_suffix('}').unwrap().to_owned() + r#","revision":"private detail"}"#;
    db.execute("UPDATE foreign_import_receipts SET result=?1", [duplicate])
        .unwrap();
    assert!(matches!(
        journal.store.check_consistency(),
        Err(StoreError::Corrupt(reason)) if reason == "invalid foreign import receipt identity"
    ));
    db.execute("UPDATE foreign_import_receipts SET result=?1", [original])
        .unwrap();
    journal.store.check_consistency().unwrap();
    let original: String = db
        .query_row("SELECT record FROM foreign_import_revisions", [], |row| {
            row.get(0)
        })
        .unwrap();
    for field in ["imported_head", "checkpoint"] {
        let mut changed: Value = serde_json::from_str(&original).unwrap();
        changed[field] = json!(NodeId::new());
        assert_eq!(
            db.execute(
                "UPDATE foreign_import_revisions SET record=?1",
                [changed.to_string()]
            )
            .unwrap(),
            1
        );
        assert!(matches!(journal.store.check_consistency(),
            Err(StoreError::Corrupt(reason)) if reason.contains("import revision")
        ));
    }
    db.execute("UPDATE foreign_import_revisions SET record=?1", [original])
        .unwrap();
    db.execute(
        "UPDATE foreign_import_revisions SET record=json_set(record, '$.last_event', 10000)",
        [],
    )
    .unwrap();
    assert!(matches!(
        journal.store.check_consistency(),
        Err(StoreError::Corrupt(reason)) if reason.contains("import event range")
    ));
}
