//! Back up a committed SQLite snapshot before a schema upgrade touches it.

use crate::{Result, StoreError, schema};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{File, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
};

/// The caller holds an immediate transaction on the live journal and has
/// checked its schema. A separate reader sees the last committed snapshot,
/// including records SQLite still holds in the WAL.
pub(super) fn backup(path: &Path, version: u32) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    let mut filename = path
        .file_name()
        .ok_or_else(|| StoreError::Invalid("journal backup requires a filename".into()))?
        .to_os_string();
    filename.push(format!(".pre-v{version}-{}.sqlite3", uuid::Uuid::now_v7()));

    let source = schema::read_only(path)?;
    require_version(&source, version)?;
    let temporary = tempfile::Builder::new()
        .prefix(".strapon-backup-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&parent)?;
    let open_target = || {
        Connection::open_with_flags(
            temporary.path(),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    };
    let mut target = open_target()?;
    target.pragma_update(None, "synchronous", "FULL")?;
    if Backup::new(&source, &mut target)?.step(-1)? != StepResult::Done {
        return Err(StoreError::Busy(
            "could not take a complete journal backup".into(),
        ));
    }
    target.close().map_err(|(_, error)| error)?;

    // SQLite copies the source's WAL mode header. Reopen the snapshot and
    // switch modes so the published file can be restored without sidecars.
    let saved = open_target()?;
    saved.pragma_update(None, "synchronous", "FULL")?;
    let journal_mode: String =
        saved.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    if journal_mode != "delete" {
        return Err(StoreError::Busy(
            "could not finalize standalone journal backup".into(),
        ));
    }
    require_version(&saved, version)?;
    let integrity: String = saved.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    if integrity != "ok" || saved.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(StoreError::Corrupt(
            "journal backup verification failed".into(),
        ));
    }
    saved.close().map_err(|(_, error)| error)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(parent.join(filename))
        .map_err(|error| error.error)?;
    File::open(&parent)?.sync_all()?;
    Ok(())
}

fn require_version(connection: &Connection, expected: u32) -> Result<()> {
    if schema::validate(connection, expected)? != expected {
        return Err(StoreError::Conflict(
            "journal schema changed during backup".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "migration_tests.rs"]
mod tests;
