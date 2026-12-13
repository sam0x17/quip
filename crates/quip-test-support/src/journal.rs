//! SQLite faults shared by all connections to a test journal.

use rusqlite::{Connection, OpenFlags};
use std::{fmt::Display, path::Path};

/// A trigger that aborts matching writes until dropped. The predicate is
/// trusted test SQL and can use SQLite's NEW and (for updates) OLD rows.
#[must_use = "dropping the guard removes the trigger"]
pub struct TriggerFault {
    connection: Connection,
    name: String,
}

impl TriggerFault {
    pub fn fail_insert(db: &Path, table: &str, when_sql: &str) -> Self {
        Self::install(db, "INSERT", table, when_sql)
    }

    pub fn fail_update(db: &Path, table: &str, when_sql: &str) -> Self {
        Self::install(db, "UPDATE", table, when_sql)
    }

    pub fn fail_receipt(db: &Path, command_id: impl Display) -> Self {
        let id = command_id.to_string().replace('\'', "''");
        Self::fail_insert(db, "commands", &format!("NEW.id = '{id}'"))
    }

    fn install(db: &Path, operation: &str, table: &str, when_sql: &str) -> Self {
        let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .expect("open the test journal");
        let name = format!("fault_{}", uuid::Uuid::now_v7().simple());
        let table = table.replace('"', "\"\"");
        connection
            .execute_batch(&format!(
                "CREATE TRIGGER {name} BEFORE {operation} ON \"{table}\" WHEN ({when_sql})
             BEGIN SELECT RAISE(ABORT, 'injected'); END;"
            ))
            .expect("install the fault trigger");
        Self { connection, name }
    }
}

impl Drop for TriggerFault {
    fn drop(&mut self) {
        if let Err(error) = self
            .connection
            .execute_batch(&format!("DROP TRIGGER {}", self.name))
            && !std::thread::panicking()
        {
            panic!("remove the fault trigger: {error}");
        }
    }
}

/// Check an existing journal in a single read-only snapshot, without opening
/// it through the store or running migrations.
pub fn integrity(db: &Path) -> Result<(), String> {
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| error.to_string())?;
    let snapshot = connection
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let result: String = snapshot
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if result != "ok" {
        return Err("integrity_check failed".into());
    }
    let bad_key: bool = snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if bad_key {
        return Err("foreign_key_check failed".into());
    }
    Ok(())
}
