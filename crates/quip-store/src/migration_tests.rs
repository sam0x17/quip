use crate::{Store, StoreError, schema};
use quip_types::{BranchId, Command, CommandRequest, SessionId};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::MetadataExt,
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
        connection: migrated,
        path: Some(path.clone()),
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
        connection: backup,
        path: Some(saved[0].clone()),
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
        connection: schema::read_only(&saved[0]).unwrap(),
        path: Some(saved[0].clone()),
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

fn open_v1(path: &Path) -> Store {
    let mut connection = Connection::open(path).unwrap();
    schema::initialize_with_migrations(&mut connection, Some(path), &[]).unwrap();
    Store {
        connection,
        path: Some(path.to_owned()),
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
