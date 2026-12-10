//! Finding Claude Code sessions: by id, the latest for a folder, or all.
//!
//! Sessions are `projects/<slug>/<uuid>.jsonl`, one level below the projects
//! root. Subagent transcripts (`<uuid>/subagents/…`) sit deeper and are never
//! visited; a file whose first chain line is a sidechain is skipped too.
//! `projects/` itself may be a symlink, but nothing below it is followed:
//! listing a folder, the whole store and lookup by id all skip a symlinked
//! slug directory or session file, and listings count what they skipped.

use super::{SlugError, is_session_id, projects_dir, projects_root, summary};
use crate::{DiscoveryLimits, Scope, recorded_cwd_matches, scan::ScanStats};
use std::{
    fs::{self, DirEntry},
    io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// One `<uuid>.jsonl` file in a projects directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeSessionFile {
    pub session_id: String,
    pub path: PathBuf,
    /// The projects directory's name (the slug, possibly hash-suffixed).
    pub project_dir: String,
    pub size: u64,
    pub modified_ms: u64,
}

/// A listed session: the file and what its head and tail say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeListed {
    pub file: ClaudeSessionFile,
    pub summary: summary::LineSummary,
    pub stats: ScanStats,
}

/// The result of a listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeListing {
    /// Newest first.
    pub sessions: Vec<ClaudeListed>,
    /// At least one more session would have been listed past the limit.
    pub truncated: bool,
    /// A [`DiscoveryLimits`] bound stopped the listing, so older sessions
    /// may be missing.
    pub bounded: bool,
    /// Files that could not be read (permissions, races with a writer).
    pub unreadable: u32,
    /// Symlinked slug directories and session files that were not followed.
    pub skipped_symlinks: u32,
    /// The projects directories that were searched.
    pub searched: Vec<PathBuf>,
}

/// Why a listing failed.
#[derive(Debug)]
pub enum ListError {
    /// The folder has no slug.
    Slug(SlugError),
    /// The projects root exists but cannot be read.
    Io(io::Error),
}

impl std::fmt::Display for ListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Slug(error) => error.fmt(f),
            Self::Io(error) => write!(f, "cannot read the projects directory ({})", error.kind()),
        }
    }
}

impl std::error::Error for ListError {}

impl From<SlugError> for ListError {
    fn from(error: SlugError) -> Self {
        Self::Slug(error)
    }
}

impl From<io::Error> for ListError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A session id found in one or more projects directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundById {
    /// The newest copy by modification time.
    pub newest: ClaudeSessionFile,
    /// Older copies of the same id in other projects directories.
    pub others: Vec<ClaudeSessionFile>,
}

/// Finds `projects/*/<id>.jsonl`, matching the stem exactly. When several
/// projects directories hold the id, the newest modification time wins.
pub fn find_by_id(
    config_dir: &Path,
    id: &str,
    limits: DiscoveryLimits,
) -> io::Result<Option<FoundById>> {
    if !is_session_id(id) {
        return Ok(None);
    }
    let root = projects_root(config_dir);
    let mut found = Vec::new();
    let file_name = format!("{id}.jsonl");
    for directory in project_dirs(&root, limits)?.directories {
        let path = directory.join(&file_name);
        if let Some(file) = session_file(&path, &directory) {
            found.push(file);
        }
    }
    sort_newest_first(&mut found);
    let mut found = found.into_iter();
    Ok(found.next().map(|newest| FoundById {
        newest,
        others: found.collect(),
    }))
}

/// The newest non-subagent session recorded in `cwd`, if any.
pub fn latest_for_cwd(
    config_dir: &Path,
    cwd: &Path,
    limits: DiscoveryLimits,
) -> Result<Option<ClaudeListed>, ListError> {
    Ok(list(config_dir, &Scope::Cwd(cwd.to_path_buf()), 1, limits)?
        .sessions
        .into_iter()
        .next())
}

/// Lists sessions newest first, at most `limit` of them.
///
/// For [`Scope::Cwd`], the folder's projects directory is searched and each
/// session's recorded cwd is checked (see [`CwdFilter`]): different folders
/// can share a slug (`/w/a-b` and `/w/a/b`), and slugs longer than 200
/// characters share directories by prefix. A missing projects root is an
/// empty listing; the caller decides whether a missing config directory is
/// an error.
pub fn list(
    config_dir: &Path,
    scope: &Scope,
    limit: usize,
    limits: DiscoveryLimits,
) -> Result<ClaudeListing, ListError> {
    let root = projects_root(config_dir);
    let mut listing = ClaudeListing::default();
    let (directories, cwd_filter) = match scope {
        Scope::All => {
            let found = project_dirs(&root, limits)?;
            listing.bounded |= found.bounded;
            listing.skipped_symlinks += found.symlinks;
            (found.directories, None)
        }
        Scope::Cwd(cwd) => {
            let dir = projects_dir(config_dir, cwd)?;
            let canonical =
                fs::canonicalize(cwd).map_err(|error| SlugError::Canonicalize(error.kind()))?;
            let filter = CwdFilter {
                canonical,
                shared: dir.shared(),
            };
            (dir.candidates(), Some(filter))
        }
    };
    let mut files = Vec::new();
    for directory in &directories {
        if files.len() >= limits.max_files {
            listing.bounded = true;
            break;
        }
        // The folder's own slug directory is skipped like any other symlink
        // below `projects/`, so all three lookups agree.
        if fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_symlink()) {
            listing.skipped_symlinks += 1;
            continue;
        }
        match session_files(directory, limits.max_files - files.len()) {
            Ok(found) => {
                listing.bounded |= found.bounded;
                listing.skipped_symlinks += found.symlinks;
                files.extend(found.files);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => listing.unreadable += 1,
        }
    }
    listing.searched = directories;
    sort_newest_first(&mut files);
    for (scans, file) in files.into_iter().enumerate() {
        if scans >= limits.max_scans {
            listing.bounded = true;
            break;
        }
        let Ok(scanned) = summary::summarize(&file.path) else {
            listing.unreadable += 1;
            continue;
        };
        let lines = scanned.lines;
        if !lines.has_chain || lines.sidechain {
            continue;
        }
        if let Some(filter) = &cwd_filter
            && !filter.admits(lines.cwd.as_deref())
        {
            continue;
        }
        // Past the limit, scanning goes on only to learn whether another
        // session would have been listed.
        if listing.sessions.len() >= limit {
            listing.truncated = true;
            break;
        }
        listing.sessions.push(ClaudeListed {
            file: ClaudeSessionFile {
                size: scanned.size,
                modified_ms: scanned.modified_ms,
                ..file
            },
            summary: lines,
            stats: scanned.stats,
        });
    }
    Ok(listing)
}

/// Which sessions in a folder's projects directory belong to that folder.
pub struct CwdFilter {
    /// The folder, canonical.
    pub canonical: PathBuf,
    /// A long slug's prefix-shared directory ([`super::ProjectsDir::shared`]).
    pub shared: bool,
}

impl CwdFilter {
    /// In a prefix-shared directory the recorded cwd must be the folder. An
    /// exact slug directory can also hold another folder's sessions, because
    /// `/w/a-b` and `/w/a/b` share a slug, so a recorded cwd that is neither
    /// the folder nor below it is refused there. Below it is a session started
    /// here whose agent changed directory, since a folder below has a longer
    /// slug of its own; a session with no recorded cwd is kept.
    pub fn admits(&self, recorded: Option<&str>) -> bool {
        if self.shared {
            return recorded_cwd_matches(recorded, &self.canonical);
        }
        let Some(recorded) = recorded else {
            return true;
        };
        let path = Path::new(recorded);
        path.starts_with(&self.canonical)
            || fs::canonicalize(path).is_ok_and(|resolved| resolved.starts_with(&self.canonical))
    }
}

/// The directories found under the projects root.
#[derive(Default)]
struct ProjectDirs {
    /// Real (non-symlink) directories, sorted.
    directories: Vec<PathBuf>,
    /// `max_directories` stopped the read.
    bounded: bool,
    /// Symlinks to directories that were not followed.
    symlinks: u32,
}

fn project_dirs(root: &Path, limits: DiscoveryLimits) -> io::Result<ProjectDirs> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ProjectDirs::default());
        }
        Err(error) => return Err(error),
    };
    let mut found = ProjectDirs::default();
    for entry in entries.filter_map(Result::ok) {
        if found.directories.len() >= limits.max_directories {
            found.bounded = true;
            break;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            found.directories.push(entry.path());
        } else if kind.is_symlink() && fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
            found.symlinks += 1;
        }
    }
    found.directories.sort();
    Ok(found)
}

/// The session files found directly in one projects directory.
struct SessionFiles {
    files: Vec<ClaudeSessionFile>,
    /// The `max` files were reached.
    bounded: bool,
    /// Symlinks named like session files that were not followed.
    symlinks: u32,
}

/// The `<uuid>.jsonl` regular files directly in `directory`.
fn session_files(directory: &Path, max: usize) -> io::Result<SessionFiles> {
    let mut found = SessionFiles {
        files: Vec::new(),
        bounded: false,
        symlinks: 0,
    };
    for entry in fs::read_dir(directory)?.filter_map(Result::ok) {
        if found.files.len() >= max {
            found.bounded = true;
            break;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            if is_session_file_name(&entry) {
                found.symlinks += 1;
            }
            continue;
        }
        if let Some(file) = entry_file(&entry, kind, directory) {
            found.files.push(file);
        }
    }
    Ok(found)
}

fn is_session_file_name(entry: &DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .and_then(|name| name.strip_suffix(".jsonl"))
        .is_some_and(is_session_id)
}

fn entry_file(entry: &DirEntry, kind: fs::FileType, directory: &Path) -> Option<ClaudeSessionFile> {
    if !kind.is_file() {
        return None;
    }
    session_file(&entry.path(), directory)
}

fn session_file(path: &Path, directory: &Path) -> Option<ClaudeSessionFile> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    if !is_session_id(stem) {
        return None;
    }
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(ClaudeSessionFile {
        session_id: stem.to_owned(),
        path: path.to_path_buf(),
        project_dir: directory.file_name()?.to_string_lossy().into_owned(),
        size: metadata.len(),
        modified_ms: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            }),
    })
}

fn sort_newest_first(files: &mut [ClaudeSessionFile]) {
    files.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| a.path.cmp(&b.path))
    });
}
