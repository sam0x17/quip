use crate::{
    BlobStore, GOAL_STATE_MEDIA_TYPE, LegacyImportRequest, PreparedImport, Result, Store,
    StoreError, schema,
};
use quip_types::{
    BlobRef, BranchId, Command, CommandId, CommandRequest, CompactionRequest, GoalCheckpoint,
    GoalId, GoalSlot, GoalStatusKind, Message, NodeId, NodePayload, Role, SessionId, SystemPatch,
};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

const V2: &str = "CREATE TABLE v2(value INTEGER); INSERT INTO v2 VALUES (42);";
const V3: &str = "CREATE TABLE v3(value INTEGER);";
const FAIL_V3: &str = "CREATE TABLE v3(value INTEGER); INSERT INTO missing VALUES (1);";

#[test]
fn migration_backs_up_committed_wal_records_before_applying_each_step() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal with spaces.sqlite3");
    let mut original = open_v1(&path);
    original
        .connection
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    original
        .connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let before = fs::read(&path).unwrap();
    let (id, request) = create_session();
    let receipt = original.execute(&request, 50).unwrap();
    assert_eq!(&before, &fs::read(&path).unwrap(), "session is WAL-only");

    let mut migrated = Connection::open(&path).unwrap();
    schema::initialize_with_migrations(&mut migrated, Some(&path), &[V2, V3]).unwrap();
    assert_eq!(version(&migrated), 3);
    assert_eq!(
        migrated
            .query_row("SELECT value FROM v2", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        42
    );
    assert!(table_exists(&migrated, "v3"));
    let mut migrated = Store {
        queue_blobs: None,
        process_exited: None,
        connection: migrated,
        path: Some(path.clone()),
        limits: Default::default(),
    };
    assert_eq!(migrated.execute(&request, 99).unwrap(), receipt);

    let saved = backups(directory.path());
    assert_eq!(saved.len(), 1);
    let permissions = fs::metadata(&saved[0]).unwrap();
    assert_eq!(permissions.mode() & 0o077, 0);
    assert_eq!(permissions.uid(), rustix::process::geteuid().as_raw());
    let backup = schema::read_only(&saved[0]).unwrap();
    assert_eq!(version(&backup), 1);
    assert!(!table_exists(&backup, "v2"));
    assert!(!table_exists(&backup, "v3"));
    let backup = Store {
        queue_blobs: None,
        process_exited: None,
        connection: backup,
        path: Some(saved[0].clone()),
        limits: Default::default(),
    };
    assert_eq!(backup.get_session(id).unwrap().name, "WAL receipt");
    assert_eq!(backup.replay_command(&request).unwrap(), Some(receipt));

    drop(migrated);
    drop(original);
    let bytes = fs::read(&path).unwrap();
    let old_reader = schema::read_only(&path).unwrap();
    assert!(matches!(
        schema::validate(&old_reader, 1),
        Err(StoreError::UnsupportedSchema {
            found: 3,
            supported: 1
        })
    ));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(backups(directory.path()), saved);
}

#[test]
fn failed_upgrade_rolls_back_every_schema_step_and_keeps_the_backup() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let (id, request) = create_session();
    let mut original = open_v1(&path);
    original.execute(&request, 50).unwrap();
    let mut writer = original.connection;

    assert!(schema::initialize_with_migrations(&mut writer, Some(&path), &[V2, FAIL_V3]).is_err());
    drop(writer);
    let mut reopened = Connection::open(&path).unwrap();
    assert_eq!(version(&reopened), 1);
    assert!(!table_exists(&reopened, "v2"));
    assert!(!table_exists(&reopened, "v3"));
    let saved = backups(directory.path());
    assert_eq!(saved.len(), 1);
    let backup_bytes = fs::read(&saved[0]).unwrap();
    let backup = Store {
        queue_blobs: None,
        process_exited: None,
        connection: schema::read_only(&saved[0]).unwrap(),
        path: Some(saved[0].clone()),
        limits: Default::default(),
    };
    assert_eq!(backup.get_session(id).unwrap().name, "WAL receipt");
    drop(backup);

    schema::initialize_with_migrations(&mut reopened, Some(&path), &[V2, V3]).unwrap();
    assert_eq!(version(&reopened), 3);
    assert_eq!(fs::read(&saved[0]).unwrap(), backup_bytes);
    assert_eq!(backups(directory.path()).len(), 2);
}

#[test]
fn invalid_backup_blocks_upgrade_before_any_schema_step() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut original = open_v1(&path).connection;
    original
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO mailbox_cursors (session_id) VALUES ('missing-session');",
        )
        .unwrap();
    assert!(matches!(
        schema::initialize_with_migrations(&mut original, Some(&path), &[V2]),
        Err(StoreError::Corrupt(_))
    ));
    assert_eq!(version(&original), 1);
    assert!(!table_exists(&original, "v2"));
    assert!(backups(directory.path()).is_empty());
}

#[test]
fn a_new_journal_uses_the_current_schema_without_producing_a_backup() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut database = Connection::open(&path).unwrap();
    schema::initialize_with_migrations(&mut database, Some(&path), &[V2]).unwrap();
    assert_eq!(version(&database), 2);
    assert!(table_exists(&database, "v2"));
    assert!(backups(directory.path()).is_empty());
    schema::initialize_with_migrations(&mut database, Some(&path), &[V2]).unwrap();
    assert!(backups(directory.path()).is_empty());
}

#[test]
fn goal_schema_upgrade_retains_existing_legacy_records_and_receipts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut connection = Connection::open(&path).unwrap();
    schema::initialize_with_migrations(
        &mut connection,
        Some(&path),
        &[include_str!("legacy_import/schema.sql")],
    )
    .unwrap();
    assert_eq!(version(&connection), 2);
    let mut original = Store {
        queue_blobs: None,
        process_exited: None,
        connection,
        path: Some(path.clone()),
        limits: Default::default(),
    };
    let (session, request) = create_session();
    let receipt = original.execute(&request, 1).unwrap();
    let source_identity = "legacy:goal-migration-fixture";
    let legacy_request = LegacyImportRequest {
        command_id: CommandId::new(),
        expected_revision: None,
        cwd_override: None,
    };
    let prepared = || PreparedImport {
        source_identity: source_identity.into(),
        format_version: 3,
        converter_version: 1,
        source: BlobRef {
            sha256: "ab".repeat(32),
            byte_length: 64,
            media_type: "application/x-ndjson".into(),
        },
        original_session_id: "legacy-fixture".into(),
        name: Some("Imported before goals".into()),
        source_cwd: Some("/tmp".into()),
        parent_session: None,
        created_at: Some(2),
        entries: Vec::new(),
        reopened_head: None,
        heads: Vec::new(),
        issue_counts: Default::default(),
        read_only: false,
    };
    let legacy_receipt = original
        .import_legacy(&legacy_request, prepared(), 2)
        .unwrap();
    let cursor = original.last_event_sequence().unwrap();
    drop(original);

    let mut migrated = Store::open(&path).unwrap();
    assert_eq!(version(&migrated.connection), 2);
    assert!(backups(directory.path()).is_empty());
    assert_eq!(migrated.last_event_sequence().unwrap(), cursor);
    assert_eq!(migrated.replay_command(&request).unwrap(), Some(receipt));
    let replayed = migrated
        .import_legacy(&legacy_request, prepared(), 3)
        .unwrap();
    assert!(!replayed.applied);
    assert_eq!(replayed.revision, legacy_receipt.revision);
    assert!(migrated.active_goal(session).unwrap().is_none());
    assert!(migrated.active_goals(None, 10).unwrap().is_empty());
    assert!(migrated.goal_attempts(None, 10).unwrap().is_empty());

    let (blobs, checkpoint) = goal_fixture(directory.path());
    let goal = GoalId::new();
    migrated
        .execute_goal_operation(&blobs, CommandId::new(), &"create goal", 4, |tx| {
            tx.create_goal(goal, session, GoalSlot::Active, checkpoint)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(version(&migrated.connection), 3);
    assert_eq!(migrated.last_event_sequence().unwrap(), cursor + 1);
    assert_eq!(migrated.active_goal(session).unwrap().unwrap().id, goal);
    assert_eq!(
        migrated.latest_legacy_import(source_identity).unwrap(),
        Some(legacy_receipt.revision.clone()),
    );

    let backup = backups(directory.path());
    assert_eq!(backup.len(), 1);
    let backup = schema::read_only(&backup[0]).unwrap();
    assert_eq!(version(&backup), 2);
    assert!(!table_exists(&backup, "goal_heads"));
    let backup = Store {
        queue_blobs: None,
        process_exited: None,
        connection: backup,
        path: None,
        limits: Default::default(),
    };
    assert_eq!(backup.last_event_sequence().unwrap(), cursor);
    assert_eq!(
        backup.latest_legacy_import(source_identity).unwrap(),
        Some(legacy_receipt.revision),
    );
}

#[test]
fn first_goal_that_rolls_back_does_not_activate_schema_three() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let (session, request) = create_session();
    store.execute(&request, 1).unwrap();
    let before = store.last_event_sequence().unwrap();
    let (blobs, checkpoint) = goal_fixture(directory.path());
    let goal = GoalId::new();
    let attempt = store.execute_goal_operation(&blobs, CommandId::new(), &"aborted", 2, |tx| {
        tx.create_goal(goal, session, GoalSlot::Active, checkpoint)?;
        Err(StoreError::Invalid("abort after first goal insert".into()))
    });
    assert!(matches!(attempt, Err(StoreError::Invalid(_))));
    drop(store);

    let reopened = Store::open(&path).unwrap();
    assert_eq!(version(&reopened.connection), 1);
    assert_eq!(reopened.last_event_sequence().unwrap(), before);
    assert!(reopened.active_goal(session).unwrap().is_none());
    assert!(!table_exists(&reopened.connection, "goal_heads"));
    assert!(!table_exists(
        &reopened.connection,
        crate::legacy_import::SOURCES
    ));
    assert_eq!(backups(directory.path()).len(), 1);
}

fn goal_fixture(directory: &Path) -> (BlobStore, GoalCheckpoint) {
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    let blobs = BlobStore::open(directory.join("blobs")).unwrap();
    let state = blobs
        .put(b"{}".as_slice(), GOAL_STATE_MEDIA_TYPE, 2)
        .unwrap();
    let checkpoint = GoalCheckpoint {
        controller_revision: 1,
        status: GoalStatusKind::Running,
        wake_at: Some(4),
        attempt: None,
        state,
    };
    (blobs, checkpoint)
}

fn open_v1(path: &Path) -> Store {
    let mut connection = Connection::open(path).unwrap();
    schema::initialize_with_migrations(&mut connection, Some(path), &[]).unwrap();
    Store {
        queue_blobs: None,
        process_exited: None,
        connection,
        path: Some(path.to_owned()),
        limits: Default::default(),
    }
}

fn create_session() -> (SessionId, CommandRequest) {
    let id = SessionId::new();
    let request = CommandRequest::new(Command::CreateSession {
        id,
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: "/tmp".into(),
        name: "WAL receipt".into(),
        environment: None,
        tools: None,
    });
    (id, request)
}

fn backups(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .contains(".pre-v")
        })
        .collect()
}

fn version(connection: &Connection) -> u32 {
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

fn table_exists(connection: &Connection, name: &str) -> bool {
    connection
        .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1")
        .unwrap()
        .exists([name])
        .unwrap()
}

/// A write that would change an import record of the shipped schema is
/// refused by the trigger the journal keeps, and the store's error gives
/// the refusal in Quip's words.
#[test]
fn a_refused_change_of_an_import_record_is_reported_in_quips_words() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let request = LegacyImportRequest {
        command_id: CommandId::new(),
        expected_revision: None,
        cwd_override: None,
    };
    let prepared = PreparedImport {
        source_identity: "legacy:trigger-fixture".into(),
        format_version: 3,
        converter_version: 1,
        source: BlobRef {
            sha256: "cd".repeat(32),
            byte_length: 64,
            media_type: "application/x-ndjson".into(),
        },
        original_session_id: "trigger-fixture".into(),
        name: None,
        source_cwd: Some("/tmp".into()),
        parent_session: None,
        created_at: Some(1),
        entries: Vec::new(),
        reopened_head: None,
        heads: Vec::new(),
        issue_counts: Default::default(),
        read_only: false,
    };
    store.import_legacy(&request, prepared, 1).unwrap();
    let revisions = crate::legacy_import::REVISIONS;
    for (statement, message) in [
        (
            format!("UPDATE {revisions} SET read_only = read_only"),
            "Imported session revisions are immutable",
        ),
        (
            format!("DELETE FROM {revisions}"),
            "Imported session revisions are append-only",
        ),
    ] {
        let error = StoreError::from(store.connection.execute(&statement, []).unwrap_err());
        assert!(
            matches!(
                error,
                StoreError::Database(rusqlite::Error::SqliteFailure(..))
            ),
            "{error:?}"
        );
        assert_eq!(error.to_string(), format!("database error: {message}"));
    }
    // Other database errors keep their own message.
    let error = StoreError::from(
        store
            .connection
            .execute("INSERT INTO missing VALUES (1)", [])
            .unwrap_err(),
    );
    assert_eq!(error.to_string(), "database error: no such table: missing");
}

fn section_blob(blobs: &BlobStore, text: &str) -> BlobRef {
    blobs
        .put(
            text.as_bytes(),
            quip_types::SECTION_MEDIA_TYPE,
            quip_types::MAX_SECTION_BLOB_BYTES as u64,
        )
        .unwrap()
}

fn append(store: &mut Store, session: SessionId, payload: NodePayload, now: u64) -> Result<()> {
    let session = store.get_session(session).unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: session.id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload,
                lease: None,
                consume_mail: None,
            }),
            now,
        )
        .map(|_| ())
}

/// A compaction checkpoint that keeps a blob section's reference takes the
/// step as a system patch does.
#[test]
fn a_checkpoint_with_a_blob_section_takes_the_system_blobs_step() {
    let directory = tempfile::tempdir().unwrap();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let path = directory.path().join("journal.sqlite3");
    let blobs = BlobStore::open(directory.path().join("blobs")).unwrap();
    let mut store = Store::open(&path).unwrap();
    let (session, request) = create_session();
    store.execute(&request, 1).unwrap();
    append(
        &mut store,
        session,
        NodePayload::Message(Message::text(Role::User, "history")),
        2,
    )
    .unwrap();
    let before = version(&store.connection);
    let request = CompactionRequest {
        id: CommandId::new(),
        session_id: session,
        expected_revision: 0,
        expected_context_revision: 1,
        summary_node_id: NodeId::new(),
        instructions: None,
    };
    store.prepare_compaction(&request).unwrap();
    let checkpoint = NodePayload::Compaction {
        summary: "So far".into(),
        first_kept: None,
        source_revision: 1,
        system_checkpoint: SystemPatch {
            sections: vec![(
                "rules".into(),
                Some(quip_types::SectionText::Blob {
                    blob: section_blob(&blobs, "large rules"),
                }),
            )],
            ..SystemPatch::default()
        },
        controller_notes: None,
    };
    assert!(matches!(
        store
            .commit_compaction(&request, Some(checkpoint), 3)
            .unwrap(),
        quip_types::CompactionStatus::Completed(_)
    ));
    assert_eq!(
        version(&store.connection),
        schema::SYSTEM_BLOBS_SCHEMA_VERSION
    );
    assert!(
        backups(directory.path())[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!("journal.sqlite3.pre-v{before}-"))
    );
}
