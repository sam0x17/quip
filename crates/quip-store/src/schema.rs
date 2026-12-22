use crate::{Result, StoreError, migration};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use std::path::Path;

const BASE_SCHEMA_VERSION: u32 = 1;
// Each entry advances the version once. Keep shipped migrations in this list
// so a store can open a journal written by any supported older release.
const MIGRATIONS: &[&str] = &[
    include_str!("legacy_import/schema.sql"),
    include_str!("goals/schema.sql"),
    include_str!("agents/schema.sql"),
    include_str!("ephemeral/schema.sql"),
    include_str!("input_queue.sql"),
    include_str!("user_shell.sql"),
    include_str!("chat_models.sql"),
    include_str!("legacy_import/reconversion.sql"),
    include_str!("transfer/schema.sql"),
    include_str!("archive.sql"),
    include_str!("foreign_import/schema.sql"),
    include_str!("agents/comms.sql"),
    include_str!("agents/waits.sql"),
    include_str!("agents/jobs.sql"),
    include_str!("agents/owed.sql"),
    include_str!("environment_binding.sql"),
    include_str!("chat_tools.sql"),
    include_str!("system_blobs.sql"),
    include_str!("goal_inputs.sql"),
    include_str!("queued_bodies.sql"),
    include_str!("agents/timers.sql"),
    include_str!("foreign_import/antigravity.sql"),
    include_str!("agents/wake_timers.sql"),
];
pub const SCHEMA_VERSION: u32 = BASE_SCHEMA_VERSION + MIGRATIONS.len() as u32;
pub(super) const LEGACY_IMPORT_SCHEMA_VERSION: u32 = 2;
pub(super) const GOAL_SCHEMA_VERSION: u32 = 3;
pub(super) const AGENT_SCHEMA_VERSION: u32 = 4;
pub(super) const EPHEMERAL_EFFECT_SCHEMA_VERSION: u32 = 5;
pub(super) const INPUT_QUEUE_SCHEMA_VERSION: u32 = 6;
pub(super) const USER_SHELL_SCHEMA_VERSION: u32 = 7;
pub(super) const CHAT_MODELS_SCHEMA_VERSION: u32 = 8;
pub(super) const LEGACY_RECONVERSION_SCHEMA_VERSION: u32 = 9;
pub(super) const SESSION_TRANSFER_SCHEMA_VERSION: u32 = 10;
pub(super) const ARCHIVE_SCHEMA_VERSION: u32 = 11;
pub(super) const INTERCHANGE_SCHEMA_VERSION: u32 = 12;
pub(super) const AGENT_COMMS_SCHEMA_VERSION: u32 = 13;
// Step 14 adds wait timeouts.
/// Detached shell jobs.
pub(super) const JOB_SCHEMA_VERSION: u32 = 15;
/// Work turns that one-turn answer runs owe. Every journal with agents or
/// jobs takes the waking-mail, wait timeout, jobs and owed-turn steps
/// together, so agent code may rely on all of them.
pub(super) const AGENT_OWED_TURN_SCHEMA_VERSION: u32 = 16;
/// Each chat's environment binding: its snapshot's revision and source and
/// its directory override.
pub(super) const ENVIRONMENT_BINDING_SCHEMA_VERSION: u32 = 17;
/// Each chat's saved tool flags.
pub(super) const CHAT_TOOLS_SCHEMA_VERSION: u32 = 18;
/// System sections stored as blobs: records may hold a section as a blob
/// reference.
pub(super) const SYSTEM_BLOBS_SCHEMA_VERSION: u32 = 19;
pub(super) const GOAL_INPUTS_SCHEMA_VERSION: u32 = 20;
pub(super) const QUEUED_BODIES_SCHEMA_VERSION: u32 = 21;
pub(super) const TIMER_SCHEMA_VERSION: u32 = 22;
pub(super) const ANTIGRAVITY_SCHEMA_VERSION: u32 = 23;
pub(super) const WAKE_TIMER_SCHEMA_VERSION: u32 = 24;
const APPLICATION_ID: u32 = 0x5354_5250;
const FORMAT: &str = "strapon-sqlite-journal";

/// Read-only preflight deliberately precedes chmod, WAL setup, and schema writes.
pub fn preflight(path: &Path) -> Result<()> {
    validate(&read_only(path)?, SCHEMA_VERSION).map(|_| ())
}

pub(super) fn read_only(path: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}

pub(super) fn validate(connection: &Connection, supported: u32) -> Result<u32> {
    let application_id: u32 =
        connection.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if application_id != APPLICATION_ID {
        return Err(StoreError::ForeignDatabase);
    }
    let version = version(connection)?;
    if !(BASE_SCHEMA_VERSION..=supported).contains(&version) {
        return Err(StoreError::UnsupportedSchema {
            found: version,
            supported,
        });
    }
    let marker: Option<String> = connection
        .query_row(
            "SELECT value FROM strapon_meta WHERE key = 'format'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| StoreError::ForeignDatabase)?;
    if marker.as_deref() != Some(FORMAT) {
        return Err(StoreError::ForeignDatabase);
    }
    Ok(version)
}

pub(super) fn version(connection: &Connection) -> Result<u32> {
    // Each card checks several optional features. Reuse the statement
    // while reading the current version even across lazy migrations.
    Ok(connection
        .prepare_cached("PRAGMA user_version")?
        .query_row([], |row| row.get(0))?)
}

/// Initialize an empty journal or open a supported one without advancing it,
/// except that a journal whose agents predate the later agent steps, or that
/// took only some of them, takes the rest now: the scheduler and every agent
/// command read their tables.
pub(super) fn initialize(connection: &mut Connection, path: Option<&Path>) -> Result<()> {
    let (tx, existing) = open_base(connection, SCHEMA_VERSION)?;
    if let Some(version) = existing
        && (AGENT_SCHEMA_VERSION..AGENT_OWED_TURN_SCHEMA_VERSION).contains(&version)
        && (version >= AGENT_COMMS_SCHEMA_VERSION
            || tx.query_row("SELECT EXISTS(SELECT 1 FROM agents)", [], |row| {
                row.get::<_, bool>(0)
            })?)
    {
        apply_steps(
            &tx,
            path,
            version,
            AGENT_OWED_TURN_SCHEMA_VERSION,
            MIGRATIONS,
        )?;
    }
    crate::txn::commit(tx, "schema.initialize", path)?;
    Ok(())
}

#[cfg(test)]
pub(super) fn initialize_with_migrations(
    connection: &mut Connection,
    path: Option<&Path>,
    migrations: &[&str],
) -> Result<()> {
    let supported = BASE_SCHEMA_VERSION + migrations.len() as u32;
    let (tx, existing) = open_base(connection, supported)?;
    apply_steps(
        &tx,
        existing.and(path),
        existing.unwrap_or(BASE_SCHEMA_VERSION),
        supported,
        migrations,
    )?;
    crate::txn::commit(tx, "schema.initialize", path)?;
    Ok(())
}

pub(super) fn activate_legacy_import(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        LEGACY_IMPORT_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_legacy_reconversion(
    tx: &Transaction<'_>,
    path: Option<&Path>,
) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        LEGACY_RECONVERSION_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_session_transfer(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        SESSION_TRANSFER_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

fn activate_archive(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        ARCHIVE_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

/// Only the first Antigravity import needs the wider source constraint.
pub(super) fn activate_interchange(
    tx: &Transaction<'_>,
    path: Option<&Path>,
    target: u32,
) -> Result<()> {
    apply_steps(tx, path, validate(tx, SCHEMA_VERSION)?, target, MIGRATIONS)
}

/// Whether the journal has taken the environment-binding step, so its
/// session records may hold a binding.
pub(super) fn environment_binding_active(connection: &Connection) -> Result<bool> {
    Ok(version(connection)? >= ENVIRONMENT_BINDING_SCHEMA_VERSION)
}

pub(super) fn activate_environment_binding(
    tx: &Transaction<'_>,
    path: Option<&Path>,
) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        ENVIRONMENT_BINDING_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

/// Back up the journal before an offline directory move rewrites its chats.
/// A journal below the environment-binding step takes it, which writes the
/// backup; one at or above it is backed up as it stands.
pub(super) fn back_up_for_directory_move(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    let version = validate(tx, SCHEMA_VERSION)?;
    if version < ENVIRONMENT_BINDING_SCHEMA_VERSION {
        return activate_environment_binding(tx, path);
    }
    if let Some(path) = path {
        migration::backup(path, version)?;
    }
    Ok(())
}

/// A request's write transaction and the journal path its schema step backs
/// up. A command whose records older builds cannot read takes its step
/// through this once its own checks pass, so a refused command leaves the
/// journal at its schema and writes no backup.
#[derive(Clone, Copy)]
pub(super) struct Steps<'a> {
    tx: &'a Transaction<'a>,
    path: Option<&'a Path>,
}

impl<'a> Steps<'a> {
    pub(super) fn new(tx: &'a Transaction<'a>, path: Option<&'a Path>) -> Self {
        Self { tx, path }
    }

    pub(super) fn archive(self) -> Result<()> {
        activate_archive(self.tx, self.path)
    }

    pub(super) fn environment_binding(self) -> Result<()> {
        activate_environment_binding(self.tx, self.path)
    }

    pub(super) fn chat_tools(self) -> Result<()> {
        apply_steps(
            self.tx,
            self.path,
            validate(self.tx, SCHEMA_VERSION)?,
            CHAT_TOOLS_SCHEMA_VERSION,
            MIGRATIONS,
        )
    }

    pub(super) fn input_queue(self, goal: bool, stored: bool) -> Result<()> {
        if stored {
            apply_steps(
                self.tx,
                self.path,
                validate(self.tx, SCHEMA_VERSION)?,
                QUEUED_BODIES_SCHEMA_VERSION,
                MIGRATIONS,
            )
        } else if goal {
            activate_goal_inputs(self.tx, self.path)
        } else {
            activate_input_queue(self.tx, self.path)
        }
    }

    pub(super) fn system_blobs(self) -> Result<()> {
        activate_system_blobs(self.tx, self.path)
    }
}

/// Whether the journal has taken the system-blobs step, so its records may
/// hold a system section as a blob reference.
pub(super) fn system_blobs_active(connection: &Connection) -> Result<bool> {
    Ok(version(connection)? >= SYSTEM_BLOBS_SCHEMA_VERSION)
}

/// The first record with a system section stored as a blob takes this step.
pub(super) fn activate_system_blobs(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        SYSTEM_BLOBS_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_goals(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        GOAL_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

/// The first agent takes the journal through waking mail, wait timeouts,
/// jobs and owed turns as well, which every agent command and the scheduler
/// need.
pub(super) fn activate_agents(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        AGENT_OWED_TURN_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

/// Timer records are only readable starting with this step. Ordinary agent
/// and job activity continues to use the earlier coordination schema.
pub(super) fn activate_timers(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        TIMER_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

/// The first named timer tool call needs durable schedules and receipts.
pub(super) fn activate_wake_timers(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        WAKE_TIMER_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

/// The first detached job takes the journal through every agent step: its
/// end reaches its chat as agent mail.
pub(super) fn activate_jobs(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        AGENT_OWED_TURN_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_ephemeral_effects(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        EPHEMERAL_EFFECT_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_input_queue(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        INPUT_QUEUE_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_goal_inputs(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        GOAL_INPUTS_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_chat_models(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        CHAT_MODELS_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

pub(super) fn activate_user_shell(tx: &Transaction<'_>, path: Option<&Path>) -> Result<()> {
    apply_steps(
        tx,
        path,
        validate(tx, SCHEMA_VERSION)?,
        USER_SHELL_SCHEMA_VERSION,
        MIGRATIONS,
    )
}

fn apply_steps(
    tx: &Transaction<'_>,
    path: Option<&Path>,
    version: u32,
    target: u32,
    migrations: &[&str],
) -> Result<()> {
    if version >= target {
        return Ok(());
    }
    if let Some(path) = path {
        // The write reservation prevents a competing commit between the
        // backup snapshot and this transaction's first schema change.
        migration::backup(path, version)?;
    }
    for sql in &migrations
        [(version - BASE_SCHEMA_VERSION) as usize..(target - BASE_SCHEMA_VERSION) as usize]
    {
        tx.execute_batch(sql)?;
    }
    tx.pragma_update(None, "user_version", target)?;
    Ok(())
}

fn open_base(
    connection: &mut Connection,
    supported: u32,
) -> Result<(Transaction<'_>, Option<u32>)> {
    connection.set_limit(
        rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
        (crate::MAX_RECORD_BYTES * 2) as i32,
    )?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    let _: String = connection.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let application_id: u32 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let table_count: i64 = tx.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |r| r.get(0),
    )?;
    let version = if application_id == 0 && table_count == 0 {
        if version(&tx)? != 0 {
            return Err(StoreError::ForeignDatabase);
        }
        tx.execute_batch(SCHEMA)?;
        tx.execute(
            "INSERT INTO strapon_meta(key, value) VALUES ('format', ?1)",
            [FORMAT],
        )?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", BASE_SCHEMA_VERSION)?;
        None
    } else {
        Some(validate(&tx, supported)?)
    };
    // Additive indexes also apply to existing v1 databases. Their ordering lets
    // cursor queries stop at the page byte limit without sorting record payloads.
    // The mail indexes keep reply and open-question lookups, which run on every
    // scheduler pass and turn end, from scanning the append-only mail table.
    // Tool summaries look calls up by chat; a chat's tools since a time are a
    // range of its UUIDv7 IDs.
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS runs_session_id ON runs(session_id, id);
         CREATE INDEX IF NOT EXISTS runs_executing_id ON runs(id)
             WHERE state IN ('running','waiting');
         CREATE INDEX IF NOT EXISTS tools_run_id ON tools(run_id, id);
         CREATE INDEX IF NOT EXISTS mail_reply_to ON mail(reply_to)
             WHERE reply_to IS NOT NULL;
         CREATE INDEX IF NOT EXISTS mail_sender ON mail(sender, recipient);
         CREATE INDEX IF NOT EXISTS tools_session_call ON tools(session_id, call_id);
         CREATE INDEX IF NOT EXISTS tools_session_id ON tools(session_id, id);",
    )?;
    Ok((tx, version))
}

const SCHEMA: &str = r#"
CREATE TABLE strapon_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    root_id TEXT NOT NULL REFERENCES sessions(id) DEFERRABLE INITIALLY DEFERRED,
    parent_id TEXT REFERENCES sessions(id),
    active_branch TEXT NOT NULL,
    metadata_revision INTEGER NOT NULL CHECK(metadata_revision >= 0),
    updated_at INTEGER NOT NULL CHECK(updated_at >= 0),
    archived INTEGER NOT NULL CHECK(archived IN (0,1)),
    record TEXT NOT NULL CHECK(json_valid(record)),
    FOREIGN KEY(active_branch, id) REFERENCES branches(id, session_id) DEFERRABLE INITIALLY DEFERRED
) STRICT;
CREATE INDEX sessions_recent ON sessions(archived, updated_at DESC, id DESC);
CREATE INDEX sessions_root ON sessions(root_id, parent_id);
CREATE TABLE branches (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    head TEXT,
    context_revision INTEGER NOT NULL CHECK(context_revision >= 0),
    record TEXT NOT NULL CHECK(json_valid(record)),
    UNIQUE(id, session_id),
    FOREIGN KEY(head, session_id) REFERENCES nodes(id, session_id) DEFERRABLE INITIALLY DEFERRED
) STRICT;
CREATE TABLE nodes (
    ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    branch_id TEXT NOT NULL,
    parent_id TEXT,
    record TEXT NOT NULL CHECK(json_valid(record)),
    UNIQUE(id, session_id),
    FOREIGN KEY(branch_id, session_id) REFERENCES branches(id, session_id),
    FOREIGN KEY(parent_id, session_id) REFERENCES nodes(id, session_id)
) STRICT;
CREATE INDEX nodes_session ON nodes(session_id, ordinal);
CREATE TRIGGER nodes_parent_exists BEFORE INSERT ON nodes
WHEN NEW.parent_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM nodes WHERE id = NEW.parent_id AND session_id = NEW.session_id
)
BEGIN SELECT RAISE(ABORT, 'node parent must already exist in the same session'); END;
CREATE TRIGGER nodes_no_update BEFORE UPDATE ON nodes
BEGIN SELECT RAISE(ABORT, 'conversation nodes are immutable'); END;
CREATE TRIGGER nodes_no_delete BEFORE DELETE ON nodes
BEGIN SELECT RAISE(ABORT, 'conversation nodes are append-only'); END;
CREATE TABLE events (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    version INTEGER NOT NULL,
    recorded_at INTEGER NOT NULL CHECK(recorded_at >= 0),
    session_id TEXT NOT NULL REFERENCES sessions(id),
    event TEXT NOT NULL CHECK(json_valid(event))
) STRICT;
CREATE INDEX events_session ON events(session_id, sequence);
CREATE TRIGGER events_no_update BEFORE UPDATE ON events
BEGIN SELECT RAISE(ABORT, 'journal events are immutable'); END;
CREATE TRIGGER events_no_delete BEFORE DELETE ON events
BEGIN SELECT RAISE(ABORT, 'journal events are append-only'); END;
CREATE TABLE commands (
    id TEXT PRIMARY KEY,
    request_hash TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(json_valid(outcome))
) STRICT;
CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    branch_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK(epoch > 0),
    state TEXT NOT NULL CHECK(state IN ('running','waiting','paused','blocked','interrupted','completed','cancelled')),
    record TEXT NOT NULL CHECK(json_valid(record)),
    UNIQUE(id, session_id),
    FOREIGN KEY(branch_id, session_id) REFERENCES branches(id, session_id)
) STRICT;
CREATE UNIQUE INDEX runs_one_live_session ON runs(session_id)
WHERE state NOT IN ('completed','cancelled');
CREATE TABLE tools (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    call_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('prepared','started','settled','outcome_unknown')),
    record TEXT NOT NULL CHECK(json_valid(record)),
    UNIQUE(run_id, call_id),
    FOREIGN KEY(run_id, session_id) REFERENCES runs(id, session_id)
) STRICT;
CREATE INDEX tools_run_state ON tools(run_id, state);
CREATE TABLE mailbox_cursors (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    accepted INTEGER NOT NULL DEFAULT 0,
    delivered INTEGER NOT NULL DEFAULT 0,
    consumed INTEGER NOT NULL DEFAULT 0,
    CHECK(0 <= consumed AND consumed <= delivered AND delivered <= accepted)
) STRICT;
CREATE TABLE mail (
    id TEXT PRIMARY KEY,
    recipient TEXT NOT NULL REFERENCES sessions(id),
    sender TEXT NOT NULL REFERENCES sessions(id),
    sequence INTEGER NOT NULL CHECK(sequence > 0),
    reply_to TEXT REFERENCES mail(id),
    record TEXT NOT NULL CHECK(json_valid(record)),
    UNIQUE(recipient, sequence)
) STRICT;
CREATE TRIGGER mail_no_update BEFORE UPDATE ON mail
BEGIN SELECT RAISE(ABORT, 'mail is immutable'); END;
CREATE TRIGGER mail_no_delete BEFORE DELETE ON mail
BEGIN SELECT RAISE(ABORT, 'mail is append-only'); END;
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use quip_types::*;

    #[test]
    fn cached_version_query_tracks_upgrade_and_rollback() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize(&mut connection, None).unwrap();
        assert_eq!(version(&connection).unwrap(), BASE_SCHEMA_VERSION);
        let tx = connection.transaction().unwrap();
        activate_goals(&tx, None).unwrap();
        assert_eq!(version(&tx).unwrap(), GOAL_SCHEMA_VERSION);
        tx.rollback().unwrap();
        assert_eq!(version(&connection).unwrap(), BASE_SCHEMA_VERSION);
    }

    #[test]
    fn chat_models_upgrade_the_user_shell_journal() {
        let mut connection = Connection::open_in_memory().unwrap();
        let legacy_count = (USER_SHELL_SCHEMA_VERSION - BASE_SCHEMA_VERSION) as usize;
        initialize_with_migrations(&mut connection, None, &MIGRATIONS[..legacy_count]).unwrap();
        let mut store = Store::from_connection(connection, None);
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Legacy shell chat".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO user_shells(id, session_id, branch_id, state, record)
                 VALUES ('legacy-operation', ?1, ?2, 'published', 'legacy-shell-receipt')",
                rusqlite::params![session_id.to_string(), branch_id.to_string()],
            )
            .unwrap();

        assert_eq!(
            version(&store.connection).unwrap(),
            USER_SHELL_SCHEMA_VERSION
        );
        assert_eq!(
            store.chat_model_preferences(session_id).unwrap().revision,
            0
        );
        let preferences = store
            .set_chat_model_preferences(
                session_id,
                ChatModelPreferences {
                    model: Some("local-qwen4".into()),
                    ..ChatModelPreferences::default()
                },
                2,
            )
            .unwrap();
        assert_eq!(
            version(&store.connection).unwrap(),
            CHAT_MODELS_SCHEMA_VERSION
        );
        assert_eq!(
            store.chat_model_preferences(session_id).unwrap(),
            preferences
        );
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT record FROM user_shells WHERE id = 'legacy-operation'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "legacy-shell-receipt",
        );
    }
    /// A journal at the schema the previous release ships (9) gets a per-chat
    /// context ceiling, which needs no schema step. The first deletion takes it
    /// to schema 11 with one backup, so a schema 9 build refuses it instead of
    /// failing on the deletion event. A later import needs no further step.
    #[test]
    fn deleting_a_chat_upgrades_a_schema_9_journal_once() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("journal.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        let released = (LEGACY_RECONVERSION_SCHEMA_VERSION - BASE_SCHEMA_VERSION) as usize;
        initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..released]).unwrap();
        assert_eq!(
            version(&connection).unwrap(),
            LEGACY_RECONVERSION_SCHEMA_VERSION
        );
        let mut store = Store::from_connection(connection, Some(path.clone()));
        let blobs = crate::BlobStore::open(directory.path().join("blobs")).unwrap();
        let create = |store: &mut Store, name: &str| {
            let CommandResult::Session(session) = store
                .execute(
                    &CommandRequest::new(Command::CreateSession {
                        id: SessionId::new(),
                        branch_id: BranchId::new(),
                        parent_id: None,
                        cwd: "/project".into(),
                        name: name.into(),
                        environment: Some(EnvironmentId::new()),
                        tools: None,
                    }),
                    1,
                )
                .unwrap()
                .result
            else {
                panic!("expected a session");
            };
            session
        };
        let kept = create(&mut store, "Kept chat");
        let deleted = create(&mut store, "Deleted chat");
        let backups = || -> Vec<String> {
            std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".pre-v"))
                .collect()
        };
        let ceiling = store
            .set_chat_model_preferences(
                kept.id,
                ChatModelPreferences {
                    context_tokens: Some(65_536),
                    ..ChatModelPreferences::default()
                },
                2,
            )
            .unwrap();
        let CommandResult::Session(deleted) = store
            .execute(
                &CommandRequest::new(Command::ArchiveSession {
                    session_id: deleted.id,
                    expected_revision: deleted.metadata_revision,
                }),
                3,
            )
            .unwrap()
            .result
        else {
            panic!("expected the deleted chat");
        };
        assert!(deleted.archived);
        assert_eq!(version(&store.connection).unwrap(), ARCHIVE_SCHEMA_VERSION);
        let saved = backups();
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(saved[0].starts_with("journal.sqlite3.pre-v9-"), "{saved:?}");
        assert!(matches!(
            validate(&store.connection, LEGACY_RECONVERSION_SCHEMA_VERSION),
            Err(StoreError::UnsupportedSchema {
                found: ARCHIVE_SCHEMA_VERSION,
                supported: LEGACY_RECONVERSION_SCHEMA_VERSION,
            })
        ));

        // A deleted chat can still be exported, and its import is a new chat.
        let mut bytes = Vec::new();
        store
            .export_session_jsonl(deleted.id, &blobs, &mut bytes, 4)
            .unwrap();
        let inspected = crate::inspect_session_export(&bytes[..]).unwrap();
        let request = || crate::SessionImportRequest {
            export: &inspected,
            cwd: "/here",
            environment: EnvironmentId::new(),
        };
        let (imported, applied) = store
            .import_session_export(&bytes[..], &blobs, request(), 5)
            .unwrap();
        assert!(applied && !imported.archived && imported.id != deleted.id);
        assert_eq!(version(&store.connection).unwrap(), ARCHIVE_SCHEMA_VERSION);
        assert_eq!(backups(), saved);

        assert!(store.get_session(deleted.id).unwrap().archived);
        let archived = store.list_archived_sessions_page(None, 10).unwrap();
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].id, deleted.id);
        let listed: Vec<_> = store
            .list_sessions(10)
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();
        assert!(listed.contains(&kept.id) && listed.contains(&imported.id));
        assert!(!listed.contains(&deleted.id));
        assert_eq!(store.chat_model_preferences(kept.id).unwrap(), ceiling);
        let (again, applied) = store
            .import_session_export(&bytes[..], &blobs, request(), 6)
            .unwrap();
        assert!(!applied);
        assert_eq!(again.id, imported.id);
    }

    /// Waking mail adds journal content that older builds cannot decode, so a
    /// journal takes migration 13 lazily: when it already has agents, as soon
    /// as it is opened, with one backup; otherwise at its first spawn. A
    /// journal from before the import ledger takes that step on the way.
    #[test]
    fn opening_a_journal_with_agents_takes_the_waking_mail_step() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let journal = |name: &str, from: u32, agents: bool| {
            let path = directory.path().join(name);
            let mut connection = Connection::open(&path).unwrap();
            let released = (from - BASE_SCHEMA_VERSION) as usize;
            initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..released])
                .unwrap();
            let mut store = Store::from_connection(connection, Some(path.clone()));
            let create = |store: &mut Store, parent_id| {
                let CommandResult::Session(session) = store
                    .execute(
                        &CommandRequest::new(Command::CreateSession {
                            id: SessionId::new(),
                            branch_id: BranchId::new(),
                            parent_id,
                            cwd: "/project".into(),
                            name: "Chat".into(),
                            environment: None,
                            tools: None,
                        }),
                        1,
                    )
                    .unwrap()
                    .result
                else {
                    panic!("expected a session");
                };
                session
            };
            let root = create(&mut store, None);
            let child = create(&mut store, Some(root.id));
            store
                .execute(
                    &CommandRequest::new(Command::SendMail {
                        mail: AgentMail {
                            id: MailId::new(),
                            from: root.id,
                            to: child.id,
                            reply_to: None,
                            kind: MailKind::Update,
                            body: "Read before the upgrade.".into(),
                            attachments: Vec::new(),
                        },
                        lease: None,
                    }),
                    2,
                )
                .unwrap();
            store
                .connection
                .execute(
                    "UPDATE mailbox_cursors SET delivered = 1, consumed = 1 WHERE session_id = ?1",
                    [child.id.to_string()],
                )
                .unwrap();
            if agents {
                let agent = AgentRecord {
                    model_approval_required: false,
                    context: None,
                    id: child.id,
                    parent_id: root.id,
                    root_id: root.id,
                    branch_id: child.active_branch,
                    parent_goal: None,
                    depth: 1,
                    objective: "Keep working.".into(),
                    model: "fixture".into(),
                    permissions: AgentPermissions::FULL,
                    workspace: AgentWorkspace::Shared,
                    state: AgentState::Waiting,
                    reason: None,
                    result: None,
                    revision: 1,
                    created_at: 1,
                    updated_at: 1,
                    assignment_event: 1,
                    pause_cause: None,
                };
                store
                    .connection
                    .execute(
                        "INSERT INTO agents(id, parent_id, root_id, branch_id, depth, state, revision, record)
                         VALUES (?1, ?2, ?2, ?3, 1, 'waiting', 1, ?4)",
                        rusqlite::params![
                            child.id.to_string(),
                            root.id.to_string(),
                            child.active_branch.to_string(),
                            serde_json::to_string(&agent).unwrap()
                        ],
                    )
                    .unwrap();
            }
            drop(store);
            (path, child.id)
        };
        let backups = |name: &str| {
            std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|file| file.starts_with(&format!("{name}.pre-v")))
                .collect::<Vec<_>>()
        };

        for (name, from) in [
            ("agents.sqlite3", INTERCHANGE_SCHEMA_VERSION),
            ("older.sqlite3", ARCHIVE_SCHEMA_VERSION),
        ] {
            let (path, child) = journal(name, from, true);
            let store = Store::open(&path).unwrap();
            assert_eq!(
                version(&store.connection).unwrap(),
                AGENT_OWED_TURN_SCHEMA_VERSION
            );
            let saved = backups(name);
            assert_eq!(saved.len(), 1, "{saved:?}");
            assert!(
                saved[0].starts_with(&format!("{name}.pre-v{from}-")),
                "{saved:?}"
            );
            // What was consumed before the upgrade counts as read.
            assert_eq!(store.mailbox_cursor(child).unwrap().read, 1);
            assert_eq!(store.get_agent(child).unwrap().state, AgentState::Waiting);
            assert!(store.agent_candidates(None, 10).unwrap().is_empty());
            let ledger: bool = store
                .connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'foreign_import_sources')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(ledger);
            drop(store);
            Store::open(&path).unwrap();
            assert_eq!(backups(name), saved);
        }

        let (path, child) = journal("plain.sqlite3", INTERCHANGE_SCHEMA_VERSION, false);
        let store = Store::open(&path).unwrap();
        assert_eq!(
            version(&store.connection).unwrap(),
            INTERCHANGE_SCHEMA_VERSION
        );
        assert!(backups("plain.sqlite3").is_empty());
        assert_eq!(store.mailbox_cursor(child).unwrap().read, 1);
    }

    /// A journal that took only some of the agent steps, as the builds before
    /// the owed-turn step left it, takes the rest when it is opened, whether
    /// or not it has agents: agent code relies on all of them.
    #[test]
    fn a_journal_part_way_through_the_agent_steps_takes_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for from in [JOB_SCHEMA_VERSION - 1, JOB_SCHEMA_VERSION] {
            let path = directory.path().join(format!("journal-{from}.sqlite3"));
            let mut connection = Connection::open(&path).unwrap();
            let taken = (from - BASE_SCHEMA_VERSION) as usize;
            initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..taken]).unwrap();
            drop(connection);
            let store = Store::open(&path).unwrap();
            assert_eq!(
                version(&store.connection).unwrap(),
                AGENT_OWED_TURN_SCHEMA_VERSION
            );
            let owed: i64 = store
                .connection
                .query_row(
                    "SELECT count(*) FROM agent_turns WHERE owes_turn = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(owed, 0);
            assert!(store.agent_candidates(None, 10).unwrap().is_empty());
        }
    }

    /// A journal whose agents predate wait timeouts takes that step when it
    /// is opened. Its live wait keeps going and never times out.
    #[test]
    fn opening_a_journal_with_agents_takes_the_wait_timeout_step() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("journal.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        let released = (AGENT_COMMS_SCHEMA_VERSION - BASE_SCHEMA_VERSION) as usize;
        initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..released]).unwrap();
        let mut store = Store::from_connection(connection, Some(path.clone()));
        let mut create = |parent_id| {
            let CommandResult::Session(session) = store
                .execute(
                    &CommandRequest::new(Command::CreateSession {
                        id: SessionId::new(),
                        branch_id: BranchId::new(),
                        parent_id,
                        cwd: "/project".into(),
                        name: "Chat".into(),
                        environment: None,
                        tools: None,
                    }),
                    1,
                )
                .unwrap()
                .result
            else {
                panic!("expected a session");
            };
            session
        };
        let root = create(None);
        let child = create(Some(root.id));
        let agent = AgentRecord {
            model_approval_required: false,
            context: None,
            id: child.id,
            parent_id: root.id,
            root_id: root.id,
            branch_id: child.active_branch,
            parent_goal: None,
            depth: 1,
            objective: "Keep working.".into(),
            model: "fixture".into(),
            permissions: AgentPermissions::FULL,
            workspace: AgentWorkspace::Shared,
            state: AgentState::Running,
            reason: None,
            result: None,
            revision: 1,
            created_at: 1,
            updated_at: 1,
            assignment_event: 1,
            pause_cause: None,
        };
        store
            .connection
            .execute(
                "INSERT INTO agents(id, parent_id, root_id, branch_id, depth, state, revision, record)
                 VALUES (?1, ?2, ?2, ?3, 1, 'running', 1, ?4)",
                rusqlite::params![
                    child.id.to_string(),
                    root.id.to_string(),
                    child.active_branch.to_string(),
                    serde_json::to_string(&agent).unwrap()
                ],
            )
            .unwrap();
        let CommandResult::Run(run) = store
            .execute(
                &CommandRequest::new(Command::BeginRun {
                    id: RunId::new(),
                    session_id: root.id,
                    branch_id: root.active_branch,
                }),
                2,
            )
            .unwrap()
            .result
        else {
            panic!("expected a run");
        };
        let wait = AgentWait::Child {
            agent_id: child.id,
            timeout_seconds: None,
        };
        let invocation = ToolInvocationId::new();
        store
            .execute(
                &CommandRequest::new(Command::PrepareTool {
                    lease: run.lease(),
                    id: invocation,
                    call_id: "wait".into(),
                    name: "agent_wait".into(),
                    arguments: serde_json::to_value(wait).unwrap(),
                    effect: EffectKind::ReadOnly,
                }),
                2,
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO agent_waits(session_id, run_id, epoch, invocation_id, dependency_id, wait, retired)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                rusqlite::params![
                    root.id.to_string(),
                    run.id.to_string(),
                    run.epoch as i64,
                    invocation.to_string(),
                    child.id.to_string(),
                    serde_json::to_string(&wait).unwrap()
                ],
            )
            .unwrap();
        drop(store);

        let mut store = Store::open(&path).unwrap();
        assert_eq!(
            version(&store.connection).unwrap(),
            AGENT_OWED_TURN_SCHEMA_VERSION
        );
        let backups = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|file| file.starts_with("journal.sqlite3.pre-v"))
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1, "{backups:?}");
        assert!(
            backups[0].starts_with(&format!(
                "journal.sqlite3.pre-v{AGENT_COMMS_SCHEMA_VERSION}-"
            )),
            "{backups:?}"
        );
        assert_eq!(store.agent_wait(root.id).unwrap(), Some(wait));
        let (registered, timeout): (Option<i64>, Option<i64>) = store
            .connection
            .query_row(
                "SELECT registered_at, timeout_at FROM agent_waits WHERE session_id = ?1",
                [root.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((registered, timeout), (None, None));
        assert_eq!(store.send_due_agent_notices(u64::MAX >> 2).unwrap(), None);
        assert_eq!(store.agent_wait(root.id).unwrap(), Some(wait));
    }

    /// Mail left unread across the waking-mail upgrade keeps the rule it was
    /// accepted under: a question, answer, redirect or result, or a reply to
    /// a question its recipient still waits on, wakes it, and an old update
    /// does not start a turn in a chat nobody is using.
    #[test]
    fn unread_mail_from_before_waking_mail_keeps_its_wake_rule() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("journal.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        let released = (INTERCHANGE_SCHEMA_VERSION - BASE_SCHEMA_VERSION) as usize;
        initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..released]).unwrap();
        let mut store = Store::from_connection(connection, Some(path.clone()));
        let create = |store: &mut Store, parent_id| {
            let CommandResult::Session(session) = store
                .execute(
                    &CommandRequest::new(Command::CreateSession {
                        id: SessionId::new(),
                        branch_id: BranchId::new(),
                        parent_id,
                        cwd: "/project".into(),
                        name: "Chat".into(),
                        environment: None,
                        tools: None,
                    }),
                    1,
                )
                .unwrap()
                .result
            else {
                panic!("expected a session");
            };
            session
        };
        // Typed agent mail as the previous release wrote it: no acceptance
        // time, delivery decision or quiet flag.
        let mail = |store: &mut Store,
                    from: SessionId,
                    to: SessionId,
                    kind: MailKind,
                    reply_to: Option<MailId>| {
            let id = MailId::new();
            store
                .execute(
                    &CommandRequest::new(Command::SendMail {
                        mail: AgentMail {
                            id,
                            from,
                            to,
                            reply_to,
                            kind,
                            body: "Sent before the upgrade.".into(),
                            attachments: Vec::new(),
                        },
                        lease: None,
                    }),
                    2,
                )
                .unwrap();
            let context = AgentMailContext::new(id, id, AgentMailOrigin::Agent);
            store
                .connection
                .execute(
                    "INSERT INTO agent_mail(id, correlation_id, first_event, last_event, record)
                     SELECT ?1, ?1, max(sequence), max(sequence), ?2 FROM events",
                    rusqlite::params![id.to_string(), serde_json::to_string(&context).unwrap()],
                )
                .unwrap();
            id
        };
        let agent = |store: &mut Store, child: &Session, reason: Option<&str>| {
            let record = AgentRecord {
                model_approval_required: false,
                context: None,
                id: child.id,
                parent_id: child.parent_id.unwrap(),
                root_id: child.parent_id.unwrap(),
                branch_id: child.active_branch,
                parent_goal: None,
                depth: 1,
                objective: "Keep working.".into(),
                model: "fixture".into(),
                permissions: AgentPermissions::FULL,
                workspace: AgentWorkspace::Shared,
                state: AgentState::Waiting,
                reason: reason.map(Into::into),
                result: None,
                revision: 1,
                created_at: 1,
                updated_at: 1,
                assignment_event: 1,
                pause_cause: None,
            };
            store
                .connection
                .execute(
                    "INSERT INTO agents(id, parent_id, root_id, branch_id, depth, state, revision, record)
                     VALUES (?1, ?2, ?2, ?3, 1, 'waiting', 1, ?4)",
                    rusqlite::params![
                        record.id.to_string(),
                        record.parent_id.to_string(),
                        record.branch_id.to_string(),
                        serde_json::to_string(&record).unwrap()
                    ],
                )
                .unwrap();
        };
        let root = create(&mut store, None);
        let updated = create(&mut store, Some(root.id));
        let asker = create(&mut store, Some(root.id));
        let asked = create(&mut store, Some(root.id));
        agent(&mut store, &updated, None);
        agent(&mut store, &asker, Some("awaiting answer"));
        agent(&mut store, &asked, None);
        // The root read the asker's question and replied with an update.
        let question = mail(&mut store, asker.id, root.id, MailKind::Question, None);
        store
            .connection
            .execute(
                "UPDATE mailbox_cursors SET delivered = 1, consumed = 1 WHERE session_id = ?1",
                [root.id.to_string()],
            )
            .unwrap();
        mail(
            &mut store,
            root.id,
            asker.id,
            MailKind::Update,
            Some(question),
        );
        // Updates both ways between the root and a child, and a question to
        // another child, are unread.
        mail(&mut store, updated.id, root.id, MailKind::Update, None);
        mail(&mut store, root.id, updated.id, MailKind::Update, None);
        mail(&mut store, root.id, asked.id, MailKind::Question, None);
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(
            version(&store.connection).unwrap(),
            AGENT_OWED_TURN_SCHEMA_VERSION
        );
        let mut woken = store.agent_candidates(None, 10).unwrap();
        woken.sort();
        let mut expected = vec![asker.id, asked.id];
        expected.sort();
        assert_eq!(woken, expected);
        assert!(!store.agent_wake_pending(updated.id).unwrap());
        assert!(store.agent_wake_pending(asker.id).unwrap());
    }

    /// A journal at the schema chat deletion ships (11) stays there through a
    /// fork into another directory and snapshot, a count of snapshot
    /// references and a turn that replaces a paused one. It takes the binding step on the
    /// first directory override, with one backup, and a schema 11 build then
    /// refuses it, without changing the file, instead of dropping the binding
    /// from session records it rewrites.
    #[test]
    fn the_first_binding_change_upgrades_a_schema_11_journal_once() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("journal.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        let released = (ARCHIVE_SCHEMA_VERSION - BASE_SCHEMA_VERSION) as usize;
        initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..released]).unwrap();
        let mut store = Store::from_connection(connection, Some(path.clone()));
        let id = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Chat".into(),
                    environment: Some(EnvironmentId::new()),
                    tools: None,
                }),
                1,
            )
            .unwrap();
        assert_eq!(version(&store.connection).unwrap(), ARCHIVE_SCHEMA_VERSION);
        // A fork into another directory and snapshot writes no binding.
        let branch = store.get_session(id).unwrap().active_branch;
        store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: id,
                    branch_id: branch,
                    expected_revision: 0,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(Role::User, "copy me")),
                    lease: None,
                    consume_mail: None,
                }),
                1,
            )
            .unwrap();
        store
            .execute(
                &CommandRequest::new(Command::ForkSession {
                    source_session_id: id,
                    expected_revision: 0,
                    expected_context_revision: 1,
                    target: SessionForkTarget::ActiveLeaf,
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    cwd: Some("/elsewhere".into()),
                    environment: Some(EnvironmentId::new()),
                }),
                1,
            )
            .unwrap();
        assert_eq!(version(&store.connection).unwrap(), ARCHIVE_SCHEMA_VERSION);
        // Neither counting references nor a turn that replaces a paused one
        // takes a step.
        assert_eq!(store.environment_references().unwrap().len(), 2);
        let CommandResult::Run(run) = store
            .execute(
                &CommandRequest::new(Command::BeginRun {
                    id: RunId::new(),
                    session_id: id,
                    branch_id: branch,
                }),
                1,
            )
            .unwrap()
            .result
        else {
            panic!("expected a run");
        };
        let CommandResult::Run(paused) = store
            .execute(
                &CommandRequest::new(Command::SetRunState {
                    lease: run.lease(),
                    state: RunState::Paused,
                    reason: None,
                }),
                1,
            )
            .unwrap()
            .result
        else {
            panic!("expected a run");
        };
        let supersede = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: id,
            branch_id: branch,
            expected_revision: 1,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "start over"),
            from_queue: None,
            supersede: Some(paused.lease()),
        });
        let CommandResult::Run(replacing) = store.execute(&supersede, 1).unwrap().result else {
            panic!("expected the new run");
        };
        assert_eq!(store.get_run(run.id).unwrap().state, RunState::Cancelled);
        assert_eq!(version(&store.connection).unwrap(), ARCHIVE_SCHEMA_VERSION);
        store
            .execute(
                &CommandRequest::new(Command::SetRunState {
                    lease: replacing.lease(),
                    state: RunState::Completed,
                    reason: None,
                }),
                1,
            )
            .unwrap();
        let index = |store: &Store| -> bool {
            store
                .connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                     WHERE type = 'index' AND name = 'sessions_environment')",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(!index(&store));
        let backups = || -> Vec<String> {
            std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".pre-v"))
                .collect()
        };
        for (revision, cwd) in [(0, Some("/elsewhere")), (1, None)] {
            store
                .execute(
                    &CommandRequest::new(Command::SetSessionCwdOverride {
                        session_id: id,
                        expected_revision: revision,
                        cwd: cwd.map(str::to_owned),
                        descendants: true,
                    }),
                    2,
                )
                .unwrap();
            assert_eq!(
                version(&store.connection).unwrap(),
                ENVIRONMENT_BINDING_SCHEMA_VERSION
            );
        }
        assert!(index(&store));
        let saved = backups();
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(
            saved[0].starts_with("journal.sqlite3.pre-v11-"),
            "{saved:?}"
        );
        let backup = read_only(&directory.path().join(&saved[0])).unwrap();
        assert_eq!(version(&backup).unwrap(), ARCHIVE_SCHEMA_VERSION);
        drop(backup);

        // A schema 11 build checks the version through a read-only connection
        // before it writes anything, so its refusal leaves the file as it was.
        drop(store);
        let bytes = std::fs::read(&path).unwrap();
        let old_reader = read_only(&path).unwrap();
        assert!(matches!(
            validate(&old_reader, ARCHIVE_SCHEMA_VERSION),
            Err(StoreError::UnsupportedSchema {
                found: ENVIRONMENT_BINDING_SCHEMA_VERSION,
                supported: ARCHIVE_SCHEMA_VERSION,
            })
        ));
        drop(old_reader);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(backups(), saved);
    }

    /// A refused deletion leaves the journal at its schema and writes no
    /// backup.
    #[test]
    fn a_refused_deletion_takes_no_schema_step() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("journal.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        let released = (LEGACY_RECONVERSION_SCHEMA_VERSION - BASE_SCHEMA_VERSION) as usize;
        initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..released]).unwrap();
        let mut store = Store::from_connection(connection, Some(path));
        let id = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Chat".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        for command in [
            Command::ArchiveSession {
                session_id: id,
                expected_revision: 99,
            },
            Command::UnarchiveSession {
                session_id: id,
                expected_revision: 0,
            },
        ] {
            assert!(store.execute(&CommandRequest::new(command), 2).is_err());
            assert_eq!(
                version(&store.connection).unwrap(),
                LEGACY_RECONVERSION_SCHEMA_VERSION
            );
        }
        let backups: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".pre-v"))
            .collect();
        assert!(backups.is_empty(), "{backups:?}");
    }

    #[test]
    fn wake_timers_fence_earlier_readers_only_after_a_verified_backup() {
        let earlier = ANTIGRAVITY_SCHEMA_VERSION;
        let released = Released::at(earlier);
        let mut store = Store::open(&released.path).unwrap();
        assert_eq!(version(&store.connection).unwrap(), earlier);
        assert!(store.agent_candidates(None, 1).unwrap().is_empty());
        assert_eq!(store.send_due_agent_notices(1).unwrap(), None);
        assert!(released.backups().is_empty());
        let tx = store.connection.transaction().unwrap();
        activate_wake_timers(&tx, Some(&released.path)).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            schema_objects(&store.connection),
            schema_objects_at(WAKE_TIMER_SCHEMA_VERSION)
        );
        let backups = released.backups();
        assert_eq!(backups.len(), 1);
        let backup = read_only(&released.directory.path().join(&backups[0])).unwrap();
        assert_eq!(validate(&backup, earlier).unwrap(), earlier);
        assert!(matches!(
            validate(&store.connection, earlier),
            Err(StoreError::UnsupportedSchema {
                found: WAKE_TIMER_SCHEMA_VERSION,
                ..
            })
        ));
    }

    #[test]
    fn timer_waits_fence_earlier_readers_only_after_a_verified_backup() {
        let earlier = QUEUED_BODIES_SCHEMA_VERSION;
        let released = Released::at(earlier);
        let mut store = Store::open(&released.path).unwrap();
        assert_eq!(version(&store.connection).unwrap(), earlier);
        assert!(released.backups().is_empty());
        let tx = store.connection.transaction().unwrap();
        activate_timers(&tx, Some(&released.path)).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            schema_objects(&store.connection),
            schema_objects_at(TIMER_SCHEMA_VERSION)
        );
        let backups = released.backups();
        assert_eq!(backups.len(), 1);
        let backup = read_only(&released.directory.path().join(&backups[0])).unwrap();
        assert_eq!(validate(&backup, earlier).unwrap(), earlier);
        assert!(matches!(
            validate(&store.connection, earlier),
            Err(StoreError::UnsupportedSchema {
                found: TIMER_SCHEMA_VERSION,
                ..
            })
        ));
    }

    #[test]
    fn queued_bodies_back_up_the_previous_release_before_fencing_its_readers() {
        let earlier = GOAL_INPUTS_SCHEMA_VERSION;
        let released = Released::at(earlier);
        let mut store = Store::open(&released.path).unwrap();
        assert!(released.backups().is_empty());
        let tx = store.connection.transaction().unwrap();
        Steps::new(&tx, Some(&released.path))
            .input_queue(false, true)
            .unwrap();
        tx.commit().unwrap();
        let backups = released.backups();
        assert_eq!(backups.len(), 1);
        let backup = read_only(&released.directory.path().join(&backups[0])).unwrap();
        assert_eq!(validate(&backup, earlier).unwrap(), earlier);
        assert!(matches!(
            validate(&store.connection, earlier),
            Err(StoreError::UnsupportedSchema {
                found: QUEUED_BODIES_SCHEMA_VERSION,
                ..
            })
        ));
    }

    #[test]
    fn goal_input_ownership_keeps_older_readers_out_after_a_verified_backup() {
        let earlier = SYSTEM_BLOBS_SCHEMA_VERSION;
        let released = Released::at(earlier);
        let mut store = Store::open(&released.path).unwrap();
        assert_eq!(version(&store.connection).unwrap(), earlier);
        assert!(released.backups().is_empty());
        let tx = store.connection.transaction().unwrap();
        activate_goal_inputs(&tx, Some(&released.path)).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            version(&store.connection).unwrap(),
            GOAL_INPUTS_SCHEMA_VERSION
        );
        let saved = released.backups();
        assert_eq!(saved.len(), 1);
        let backup = read_only(&released.directory.path().join(&saved[0])).unwrap();
        assert_eq!(validate(&backup, earlier).unwrap(), earlier);
        drop(store);
        assert!(
            matches!(validate(&read_only(&released.path).unwrap(),earlier),
            Err(StoreError::UnsupportedSchema { found, supported })
            if found == GOAL_INPUTS_SCHEMA_VERSION && supported == earlier)
        );
    }

    fn tool_flags(tools: &[&str]) -> ToolFlags {
        ToolFlags {
            tools: Some(tools.iter().map(|tool| (*tool).to_owned()).collect()),
            ..ToolFlags::default()
        }
    }

    /// A private directory holding a journal at a released schema version,
    /// with the backups that later steps write beside it.
    struct Released {
        directory: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    impl Released {
        fn at(version: u32) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let directory = tempfile::tempdir().unwrap();
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let path = directory.path().join("journal.sqlite3");
            let mut connection = Connection::open(&path).unwrap();
            let steps = (version - BASE_SCHEMA_VERSION) as usize;
            initialize_with_migrations(&mut connection, Some(&path), &MIGRATIONS[..steps]).unwrap();
            Self { directory, path }
        }

        fn backups(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".pre-v"))
                .collect();
            names.sort();
            names
        }
    }

    /// Every table, index and trigger, as a journal created by this build
    /// has them.
    fn schema_objects(connection: &Connection) -> Vec<(String, String)> {
        connection
            .prepare("SELECT type, name FROM sqlite_schema ORDER BY type, name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Lazy activation creates only the objects of the requested step
    /// and its predecessors. Later indexes may not exist yet.
    fn schema_objects_at(version: u32) -> Vec<(String, String)> {
        let mut connection = Connection::open_in_memory().unwrap();
        let steps = (version - BASE_SCHEMA_VERSION) as usize;
        initialize_with_migrations(&mut connection, None, &MIGRATIONS[..steps]).unwrap();
        schema_objects(&connection)
    }

    #[test]
    fn the_tool_flag_step_is_the_chat_tools_migration() {
        const {
            assert!(SCHEMA_VERSION >= CHAT_TOOLS_SCHEMA_VERSION);
            assert!(CHAT_TOOLS_SCHEMA_VERSION > ENVIRONMENT_BINDING_SCHEMA_VERSION);
        }
        assert_eq!(
            MIGRATIONS[(CHAT_TOOLS_SCHEMA_VERSION - BASE_SCHEMA_VERSION - 1) as usize],
            include_str!("chat_tools.sql")
        );
    }

    /// The step before the tool flag step is the newest one every earlier
    /// table belongs to. Only the first non-default flags take the new step,
    /// once, after a backup; nothing refused, unchanged or default does. A
    /// build from before the step refuses the journal without changing it.
    #[test]
    fn the_first_saved_tool_flags_upgrade_the_previous_journal_once() {
        let released = Released::at(ENVIRONMENT_BINDING_SCHEMA_VERSION);
        let mut store = Store::open(&released.path).unwrap();
        let earlier = ENVIRONMENT_BINDING_SCHEMA_VERSION;
        assert_eq!(version(&store.connection).unwrap(), earlier);
        let create = |tools: Option<ToolFlags>| {
            CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/project".into(),
                name: "Chat".into(),
                environment: Some(EnvironmentId::new()),
                tools,
            })
        };
        let CommandResult::Session(chat) = store.execute(&create(None), 1).unwrap().result else {
            panic!("expected a chat");
        };
        let CommandResult::Session(deleted) = store
            .execute(&create(Some(ToolFlags::default())), 1)
            .unwrap()
            .result
        else {
            panic!("expected a chat");
        };
        store
            .execute(
                &CommandRequest::new(Command::ArchiveSession {
                    session_id: deleted.id,
                    expected_revision: 0,
                }),
                1,
            )
            .unwrap();
        let set = |id, expected_revision, flags| {
            CommandRequest::new(Command::SetChatTools {
                session_id: id,
                expected_revision,
                flags,
            })
        };
        // Reads, default flags and refused changes stay below the step.
        assert_eq!(
            store.chat_tool_flags(chat.id).unwrap(),
            ToolFlagRecord::default()
        );
        assert_eq!(store.tool_flag_chain(chat.id).unwrap(), vec![None]);
        store
            .execute(&set(chat.id, 0, ToolFlags::default()), 2)
            .unwrap();
        for refused in [
            set(chat.id, 1, tool_flags(&["read"])),
            set(chat.id, 0, tool_flags(&["read", "-bash"])),
            set(deleted.id, 0, tool_flags(&["read"])),
            set(SessionId::new(), 0, tool_flags(&["read"])),
        ] {
            assert!(store.execute(&refused, 2).is_err());
        }
        let duplicate = Command::CreateSession {
            id: chat.id,
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/project".into(),
            name: "Chat".into(),
            environment: None,
            tools: Some(tool_flags(&["read"])),
        };
        assert!(store.execute(&CommandRequest::new(duplicate), 2).is_err());
        assert_eq!(version(&store.connection).unwrap(), earlier);
        assert!(released.backups().is_empty());

        let saved = store
            .execute(&set(chat.id, 0, tool_flags(&["read"])), 3)
            .unwrap();
        assert_eq!(
            saved.result,
            CommandResult::ChatTools(ToolFlagRecord {
                revision: 1,
                flags: tool_flags(&["read"]),
            })
        );
        assert_eq!(
            version(&store.connection).unwrap(),
            CHAT_TOOLS_SCHEMA_VERSION
        );
        assert_eq!(
            schema_objects(&store.connection),
            schema_objects_at(CHAT_TOOLS_SCHEMA_VERSION)
        );
        store
            .execute(&set(chat.id, 1, ToolFlags::default()), 4)
            .unwrap();
        store
            .execute(&set(chat.id, 2, tool_flags(&["bash"])), 4)
            .unwrap();
        let saved = released.backups();
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(
            saved[0].starts_with(&format!("journal.sqlite3.pre-v{earlier}-")),
            "{saved:?}"
        );
        let backup = read_only(&released.directory.path().join(&saved[0])).unwrap();
        assert_eq!(version(&backup).unwrap(), earlier);
        drop(backup);

        // The previous build checks the version read-only before it writes
        // anything, and its full initialization refuses the journal too.
        drop(store);
        let bytes = std::fs::read(&released.path).unwrap();
        assert!(matches!(
            validate(&read_only(&released.path).unwrap(), earlier),
            Err(StoreError::UnsupportedSchema { found, supported })
                if found == CHAT_TOOLS_SCHEMA_VERSION && supported == earlier
        ));
        assert_eq!(std::fs::read(&released.path).unwrap(), bytes);
        let mut connection = Connection::open(&released.path).unwrap();
        let steps = (earlier - BASE_SCHEMA_VERSION) as usize;
        assert!(matches!(
            initialize_with_migrations(&mut connection, Some(&released.path), &MIGRATIONS[..steps]),
            Err(StoreError::UnsupportedSchema { found, .. }) if found == CHAT_TOOLS_SCHEMA_VERSION
        ));
        drop(connection);
        assert_eq!(released.backups(), saved);
        let store = Store::open(&released.path).unwrap();
        assert_eq!(
            store.chat_tool_flags(chat.id).unwrap(),
            ToolFlagRecord {
                revision: 3,
                flags: tool_flags(&["bash"]),
            }
        );
    }

    #[test]
    fn the_system_blobs_step_is_the_system_blobs_migration() {
        const {
            assert!(SCHEMA_VERSION >= SYSTEM_BLOBS_SCHEMA_VERSION);
            assert!(SYSTEM_BLOBS_SCHEMA_VERSION > CHAT_TOOLS_SCHEMA_VERSION);
        }
        assert_eq!(
            MIGRATIONS[(SYSTEM_BLOBS_SCHEMA_VERSION - BASE_SCHEMA_VERSION - 1) as usize],
            include_str!("system_blobs.sql")
        );
    }

    /// Only the first record with a system section stored as a blob takes
    /// the system-blobs step, once, after a backup; text sections and a
    /// refused reference take none. A build from before the step refuses
    /// the journal without changing it.
    #[test]
    fn the_first_blob_section_upgrades_the_previous_journal_once() {
        let released = Released::at(CHAT_TOOLS_SCHEMA_VERSION);
        let mut store = Store::open(&released.path).unwrap();
        let earlier = CHAT_TOOLS_SCHEMA_VERSION;
        let CommandResult::Session(chat) = store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Chat".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap()
            .result
        else {
            panic!("expected a chat");
        };
        let blob = |media_type: &str| SectionText::Blob {
            blob: BlobRef {
                sha256: "a".repeat(64),
                byte_length: 70_000,
                media_type: media_type.into(),
            },
        };
        let mut revision = 0;
        let mut append = |store: &mut Store, text: SectionText| {
            let appended = store.execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: chat.id,
                    branch_id: chat.active_branch,
                    expected_revision: revision,
                    id: NodeId::new(),
                    payload: NodePayload::SystemPatch(SystemPatch {
                        sections: vec![("custom_prompt".into(), Some(text))],
                        ..SystemPatch::default()
                    }),
                    lease: None,
                    consume_mail: None,
                }),
                2,
            );
            if appended.is_ok() {
                revision += 1;
            }
            appended
        };
        append(&mut store, "short".into()).unwrap();
        assert!(matches!(
            append(&mut store, blob("text/plain")),
            Err(StoreError::Invalid(message)) if message.contains("stored as a blob")
        ));
        assert_eq!(version(&store.connection).unwrap(), earlier);
        assert!(released.backups().is_empty());

        append(&mut store, blob(SECTION_MEDIA_TYPE)).unwrap();
        assert_eq!(
            version(&store.connection).unwrap(),
            SYSTEM_BLOBS_SCHEMA_VERSION
        );
        assert_eq!(
            schema_objects(&store.connection),
            schema_objects_at(SYSTEM_BLOBS_SCHEMA_VERSION)
        );
        append(&mut store, blob(SECTION_MEDIA_TYPE)).unwrap();
        let saved = released.backups();
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(
            saved[0].starts_with(&format!("journal.sqlite3.pre-v{earlier}-")),
            "{saved:?}"
        );

        drop(store);
        let bytes = std::fs::read(&released.path).unwrap();
        assert!(matches!(
            validate(&read_only(&released.path).unwrap(), earlier),
            Err(StoreError::UnsupportedSchema { found, supported })
                if found == SYSTEM_BLOBS_SCHEMA_VERSION && supported == earlier
        ));
        assert_eq!(std::fs::read(&released.path).unwrap(), bytes);
        let store = Store::open(&released.path).unwrap();
        assert_eq!(
            store
                .read_branch(chat.active_branch, None, 10)
                .unwrap()
                .len(),
            3
        );
    }

    /// A new chat with tool flags takes every step a journal lacks, from a
    /// release before most of them, in the command that creates it.
    #[test]
    fn a_new_chat_with_tool_flags_takes_every_missing_step() {
        let released = Released::at(ARCHIVE_SCHEMA_VERSION);
        let mut store = Store::open(&released.path).unwrap();
        let id = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Chat".into(),
                    environment: None,
                    tools: Some(ToolFlags {
                        no_tools: Some(NoTools::Builtin),
                        ..ToolFlags::default()
                    }),
                }),
                1,
            )
            .unwrap();
        assert_eq!(
            version(&store.connection).unwrap(),
            CHAT_TOOLS_SCHEMA_VERSION
        );
        assert_eq!(
            schema_objects(&store.connection),
            schema_objects_at(CHAT_TOOLS_SCHEMA_VERSION)
        );
        assert_eq!(
            store.chat_tool_flags(id).unwrap().flags.no_tools,
            Some(NoTools::Builtin)
        );
        let saved = released.backups();
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(
            saved[0].starts_with(&format!("journal.sqlite3.pre-v{ARCHIVE_SCHEMA_VERSION}-")),
            "{saved:?}"
        );
    }
}
