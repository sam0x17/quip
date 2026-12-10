//! Requests about the environment snapshot files in the state directory, as
//! opposed to one chat's binding. Every type here holds IDs and counts only,
//! never a variable's name or value.

use crate::EnvironmentId;
use serde::{Deserialize, Serialize};

/// The shortest grace period a purge accepts: a snapshot a client wrote less
/// than this long ago may be about to be named by the command it was written
/// for.
pub const MIN_PURGE_GRACE_MS: u64 = 5 * 60 * 1000;
/// The grace period clients use when none is given.
pub const DEFAULT_PURGE_GRACE_MS: u64 = 60 * 60 * 1000;

/// `ClientAction::Environments`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EnvironmentAction {
    /// Delete the snapshot files that no chat names, deleted and agent chats
    /// included, and that were last modified at least `grace_ms` ago, at
    /// least [`MIN_PURGE_GRACE_MS`]. Temporary files left by an interrupted
    /// capture go too, after the same grace period. `dry_run` deletes
    /// nothing and reports what would go.
    Purge { grace_ms: u64, dry_run: bool },
}

/// What a purge deleted, or with `dry_run` would delete, and what it kept.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReport {
    pub dry_run: bool,
    /// The snapshots deleted, in ID order.
    pub deleted: Vec<EnvironmentId>,
    /// Temporary files of interrupted captures removed.
    pub temporaries_removed: u32,
    /// Snapshots kept because a chat names them.
    pub kept_referenced: u32,
    /// Snapshot and temporary files kept because they are newer than the
    /// grace period, or dated in the future.
    pub kept_recent: u32,
    /// Entries that are not a snapshot or temporary file name, or not a
    /// private regular file of this user, such as symbolic links. They are
    /// never deleted and never named.
    pub skipped: u32,
    /// Snapshot and temporary files due to go that could not be checked
    /// again or deleted, such as a file made immutable. They are kept, and
    /// the purge went on with the others; a later purge tries them again.
    pub failed: u32,
}
