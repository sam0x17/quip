//! Requests about the environment snapshot files in the state directory, as
//! opposed to one chat's binding. Every type here holds IDs and counts only,
//! never a variable's name or value.

use crate::{EnvironmentId, SessionId, TimestampMs};
use serde::{Deserialize, Serialize};

/// The shortest grace period a purge accepts: a snapshot a client wrote less
/// than this long ago may be about to be named by the command it was written
/// for.
pub const MIN_PURGE_GRACE_MS: u64 = 5 * 60 * 1000;
/// The grace period clients use when none is given.
pub const DEFAULT_PURGE_GRACE_MS: u64 = 60 * 60 * 1000;
/// The most snapshots one [`EnvironmentAction::List`] page covers.
pub const MAX_ENVIRONMENT_PAGE: u16 = 500;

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
    /// List the snapshots in ID order after `after`, at most `limit` of
    /// them, from 1 to [`MAX_ENVIRONMENT_PAGE`]: the snapshot files, and the
    /// snapshots that chats name but whose file is gone or is not a private
    /// regular file. Files are never opened.
    List {
        after: Option<EnvironmentId>,
        limit: u16,
    },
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

/// One page of [`EnvironmentAction::List`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentPage {
    /// The snapshot files on this page, in ID order: private regular files
    /// of this user named as the store names snapshots. Other entries are
    /// not listed.
    pub items: Vec<EnvironmentSummary>,
    /// The last snapshot ID on this page when more follow; the next page
    /// starts after it.
    pub next: Option<EnvironmentId>,
    /// For each snapshot on this page that chats name but whose file is
    /// gone, the chats to refresh: each chat naming it that is not deleted
    /// and has no ancestor that names it too, since refreshing that
    /// ancestor rebinds the agent chats below it. In snapshot, then chat ID
    /// order. A snapshot only deleted chats name is not listed.
    pub missing: Vec<SnapshotHolder>,
    /// The same for each snapshot on this page that chats name whose entry
    /// is not a private regular file of this user, such as a file others
    /// can read, another user's file, a link or a directory. Those chats
    /// cannot load it either. Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<SnapshotHolder>,
}

/// One snapshot file, from its metadata alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentSummary {
    pub id: EnvironmentId,
    pub bytes: u64,
    /// When the file was last modified.
    pub modified_at: TimestampMs,
    /// Chats that name the snapshot and are not deleted, agent chats
    /// included.
    pub sessions: u32,
    /// Of `sessions`, the root chats, which are not agent chats.
    pub root_sessions: u32,
    /// Deleted chats that name the snapshot. They keep it from a purge.
    pub archived_sessions: u32,
}

/// A chat to refresh and the snapshot it names, which it cannot load.
/// Ordered by snapshot, then chat, as a page lists them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SnapshotHolder {
    pub environment: EnvironmentId,
    pub session_id: SessionId,
}
