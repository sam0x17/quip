//! Finding Codex rollouts: by thread id, the latest for a folder, or all.
//!
//! Rollouts live under `sessions/YYYY/MM/DD/`; archived ones under
//! `archived_sessions/` (flat or dated). Compressed `.jsonl.zst` rollouts are
//! never opened here: they are listed from the file name and the session
//! index only, so a folder-scoped listing cannot place them and counts them
//! instead. Subagent threads are hidden. `sessions/` and
//! `archived_sessions/` themselves may be symlinks, but nothing below them is
//! followed; listings count the symlinked rollouts and directories they skip.

use super::{
    archived_root,
    filename::{RolloutName, parse_rollout_file_name},
    index::{self, SessionIndex},
    session_index_path, sessions_root, summary,
};
use crate::{DiscoveryLimits, Scope, scan::ScanStats};
use std::{
    cmp::Ordering,
    collections::{HashMap, hash_map::Entry},
    fs, io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// Dated directories are three levels deep; anything deeper is not Codex's.
const MAX_DEPTH: usize = 3;

/// One rollout file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexRolloutFile {
    pub name: RolloutName,
    pub path: PathBuf,
    /// Under `archived_sessions/`.
    pub archived: bool,
    pub size: u64,
    pub modified_ms: u64,
}

/// Where a listed rollout's title came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexTitleSource {
    ThreadName,
    FirstPrompt,
}

/// A listed rollout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexListed {
    pub file: CodexRolloutFile,
    /// Empty for a compressed rollout, which is not opened.
    pub summary: summary::RolloutSummary,
    pub title: Option<(String, CodexTitleSource)>,
    pub stats: ScanStats,
}

/// The result of a listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexListing {
    /// Newest first.
    pub sessions: Vec<CodexListed>,
    /// At least one more thread would have been listed past the limit.
    pub truncated: bool,
    /// A [`DiscoveryLimits`] bound stopped the listing, so older threads may
    /// be missing.
    pub bounded: bool,
    /// Files that could not be read.
    pub unreadable: u32,
    /// Symlinked rollouts and dated directories that were not followed.
    pub skipped_symlinks: u32,
    /// Compressed rollouts left out of a folder-scoped listing because their
    /// recorded folder is unknown without decompressing them.
    pub unmatched_compressed: u32,
    /// Subagent threads left out.
    pub hidden_subagents: u32,
    /// The roots that were walked.
    pub searched: Vec<PathBuf>,
    /// The session index was larger than its read limit.
    pub index_truncated: bool,
}

/// A thread id found in one or more rollout files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundById {
    /// The newest file by name time (a `_<rollout id>` rewrite is newer).
    pub newest: CodexRolloutFile,
    pub others: Vec<CodexRolloutFile>,
}

/// The roots a walk visits.
pub fn roots(home: &Path, include_archived: bool) -> Vec<(PathBuf, bool)> {
    let mut roots = vec![(sessions_root(home), false)];
    if include_archived {
        roots.push((archived_root(home), true));
    }
    roots
}

/// What a walk of the roots found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RolloutFiles {
    /// Every rollout file, unsorted.
    pub files: Vec<CodexRolloutFile>,
    /// A walk limit stopped the walk.
    pub bounded: bool,
    /// Symlinked rollouts and directories below the roots, not followed.
    pub symlinks: u32,
}

/// Every rollout file under the roots. A root that is a symlink to a
/// directory is walked; symlinks below the roots are not followed.
pub fn rollout_files(
    home: &Path,
    include_archived: bool,
    limits: DiscoveryLimits,
) -> io::Result<RolloutFiles> {
    let mut walk = Walk {
        found: RolloutFiles::default(),
        directories: 0,
        limits,
    };
    for (root, archived) in roots(home, include_archived) {
        match fs::metadata(&root) {
            Ok(metadata) if metadata.is_dir() => walk.visit(&root, archived, 0)?,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(walk.found)
}

struct Walk {
    found: RolloutFiles,
    directories: usize,
    limits: DiscoveryLimits,
}

impl Walk {
    fn visit(&mut self, directory: &Path, archived: bool, depth: usize) -> io::Result<()> {
        if self.directories >= self.limits.max_directories {
            self.found.bounded = true;
            return Ok(());
        }
        self.directories += 1;
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(_) if depth > 0 => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut subdirectories = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if depth < MAX_DEPTH {
                    subdirectories.push(entry.path());
                }
                continue;
            }
            if kind.is_symlink() {
                let rollout = entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| parse_rollout_file_name(name).is_some());
                if rollout || fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
                    self.found.symlinks += 1;
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            if self.found.files.len() >= self.limits.max_files {
                self.found.bounded = true;
                return Ok(());
            }
            let Some(name) = entry.file_name().to_str().and_then(parse_rollout_file_name) else {
                continue;
            };
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            self.found.files.push(CodexRolloutFile {
                name,
                path: entry.path(),
                archived,
                size: metadata.len(),
                modified_ms: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |elapsed| {
                        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                    }),
            });
        }
        subdirectories.sort();
        for subdirectory in subdirectories {
            self.visit(&subdirectory, archived, depth + 1)?;
        }
        Ok(())
    }
}

/// Orders one thread's files, the file that represents it first: the newest
/// name time (a `_<rollout id>` rewrite is newer), then the newest
/// modification time, then the path. Lookup by id and listing both use it,
/// so a listed row is the file an import by that id reads.
pub fn newest_first(a: &CodexRolloutFile, b: &CodexRolloutFile) -> Ordering {
    b.name
        .local
        .cmp(&a.name.local)
        .then(b.modified_ms.cmp(&a.modified_ms))
        .then_with(|| a.path.cmp(&b.path))
}

/// Finds the rollout files of `thread_id`, ordered by [`newest_first`].
pub fn find_by_id(
    home: &Path,
    thread_id: &str,
    include_archived: bool,
    limits: DiscoveryLimits,
) -> io::Result<Option<FoundById>> {
    let mut found: Vec<_> = rollout_files(home, include_archived, limits)?
        .files
        .into_iter()
        .filter(|file| file.name.thread_id.eq_ignore_ascii_case(thread_id))
        .collect();
    found.sort_by(newest_first);
    let mut found = found.into_iter();
    Ok(found.next().map(|newest| FoundById {
        newest,
        others: found.collect(),
    }))
}

/// The newest non-subagent rollout recorded in `cwd`, if any.
pub fn latest_for_cwd(
    home: &Path,
    cwd: &Path,
    include_archived: bool,
    limits: DiscoveryLimits,
) -> io::Result<Option<CodexListed>> {
    Ok(list(
        home,
        &Scope::Cwd(cwd.to_path_buf()),
        include_archived,
        1,
        limits,
    )?
    .sessions
    .into_iter()
    .next())
}

/// Lists rollouts newest first by modification time, one row per thread id
/// (its first file by [`newest_first`]), at most `limit` rows. Rows modified
/// in the same millisecond go by the newer name time, then by path, so the
/// order never depends on the directory read order. Missing roots are empty.
pub fn list(
    home: &Path,
    scope: &Scope,
    include_archived: bool,
    limit: usize,
    limits: DiscoveryLimits,
) -> io::Result<CodexListing> {
    let RolloutFiles {
        files,
        bounded,
        symlinks,
    } = rollout_files(home, include_archived, limits)?;
    let mut listing = CodexListing {
        bounded,
        skipped_symlinks: symlinks,
        searched: roots(home, include_archived)
            .into_iter()
            .map(|(root, _)| root)
            .collect(),
        ..CodexListing::default()
    };
    let index = index::load(&session_index_path(home)).unwrap_or_else(|_| {
        listing.unreadable += 1;
        SessionIndex::default()
    });
    listing.index_truncated = index.truncated;
    let canonical = match scope {
        Scope::Cwd(cwd) => Some(fs::canonicalize(cwd)?),
        Scope::All => None,
    };
    let mut threads: HashMap<String, CodexRolloutFile> = HashMap::new();
    for file in files {
        match threads.entry(file.name.thread_id.to_ascii_lowercase()) {
            Entry::Occupied(mut slot) => {
                if newest_first(&file, slot.get()) == Ordering::Less {
                    slot.insert(file);
                }
            }
            Entry::Vacant(slot) => {
                slot.insert(file);
            }
        }
    }
    let mut files: Vec<CodexRolloutFile> = threads.into_values().collect();
    files.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then(b.name.local.cmp(&a.name.local))
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut cwd_matches = HashMap::new();
    let mut scans = 0;
    let mut first_lines = 0;
    for file in files {
        // Past the limit, files are read only to learn whether another
        // thread would have been listed.
        let full = listing.sessions.len() >= limit;
        if file.name.compressed {
            if canonical.is_some() {
                listing.unmatched_compressed += 1;
                continue;
            }
            if full {
                listing.truncated = true;
                break;
            }
            let name_title = index
                .name(&file.name.thread_id)
                .map(|name| (name.to_owned(), CodexTitleSource::ThreadName));
            listing.sessions.push(CodexListed {
                file,
                summary: summary::RolloutSummary::default(),
                title: name_title,
                stats: ScanStats::default(),
            });
            continue;
        }
        // Most rollouts on a busy install are subagent threads; the first
        // line alone rules them, and threads from other folders, out.
        if first_lines >= limits.max_first_lines {
            listing.bounded = true;
            break;
        }
        first_lines += 1;
        let Ok(meta) = summary::read_meta(&file.path) else {
            listing.unreadable += 1;
            continue;
        };
        if meta.subagent {
            listing.hidden_subagents += 1;
            continue;
        }
        if let Some(canonical) = &canonical {
            let Some(cwd) = meta.cwd else { continue };
            let matches = *cwd_matches
                .entry(cwd)
                .or_insert_with_key(|cwd| crate::recorded_cwd_matches(Some(cwd), canonical));
            if !matches {
                continue;
            }
        }
        if full {
            listing.truncated = true;
            break;
        }
        if scans >= limits.max_scans {
            listing.bounded = true;
            break;
        }
        scans += 1;
        let Ok(scanned) = summary::summarize(&file.path) else {
            listing.unreadable += 1;
            continue;
        };
        let rollout = scanned.summary;
        let name_title = index
            .name(&file.name.thread_id)
            .map(|name| (name.to_owned(), CodexTitleSource::ThreadName));
        let title = name_title.or_else(|| {
            rollout
                .first_prompt
                .clone()
                .map(|prompt| (prompt, CodexTitleSource::FirstPrompt))
        });
        listing.sessions.push(CodexListed {
            file: CodexRolloutFile {
                size: scanned.size,
                modified_ms: scanned.modified_ms,
                ..file
            },
            summary: rollout,
            title,
            stats: scanned.stats,
        });
    }
    Ok(listing)
}
