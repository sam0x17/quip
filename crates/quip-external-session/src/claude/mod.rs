//! Claude Code session files: `<config>/projects/<slug>/<sessionId>.jsonl`.

pub mod discover;
pub mod read;
pub mod sidecars;
pub mod summary;
pub mod write;

use std::{
    io,
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

/// Claude Code keeps slugs up to this length as they are. Longer slugs are cut
/// to this length and given a runtime-specific hash suffix.
pub const MAX_SLUG_LEN: usize = 200;

/// User text that starts with these is Claude Code harness text, such as a
/// slash-command expansion or a reminder, not a request.
pub const HARNESS_PREFIXES: [&str; 4] = [
    "<command-name>",
    "<command-message>",
    "<local-command-stdout>",
    "<system-reminder>",
];

/// Whether user text is harness text rather than something the user typed.
pub fn is_harness_text(text: &str) -> bool {
    let text = text.trim_start();
    HARNESS_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

/// `<config dir>/projects`.
pub fn projects_root(config_dir: &Path) -> PathBuf {
    config_dir.join("projects")
}

/// Why a folder has no slug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlugError {
    /// `realpath` failed, usually because the folder does not exist.
    Canonicalize(io::ErrorKind),
    /// The canonical path is not valid Unicode.
    NotUnicode,
}

impl std::fmt::Display for SlugError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Canonicalize(kind) => write!(f, "cannot resolve the folder ({kind})"),
            Self::NotUnicode => f.write_str("the folder's path is not valid Unicode"),
        }
    }
}

impl std::error::Error for SlugError {}

/// The slug of an already canonical path: NFC, then every character outside
/// `[A-Za-z0-9]` becomes `-`. Claude Code runs this replacement on UTF-16 code
/// units, so a character outside the Basic Multilingual Plane becomes `--`.
/// The result is not shortened.
pub fn slug_for(canonical: &str) -> String {
    let mut slug = String::with_capacity(canonical.len());
    for character in canonical.nfc() {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
        } else {
            for _ in 0..character.len_utf16() {
                slug.push('-');
            }
        }
    }
    slug
}

/// The full slug of `realpath(cwd)`. On macOS `/tmp/x` becomes
/// `-private-tmp-x`.
pub fn slug(cwd: &Path) -> Result<String, SlugError> {
    let canonical =
        std::fs::canonicalize(cwd).map_err(|error| SlugError::Canonicalize(error.kind()))?;
    canonical
        .to_str()
        .map(slug_for)
        .ok_or(SlugError::NotUnicode)
}

/// Where a folder's sessions live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectsDir {
    /// The slug fits: `projects/<slug>`, which may not exist yet.
    Exact { slug: String, path: PathBuf },
    /// A long slug whose hashed directories already exist. Several folders
    /// can share the 200-character prefix, so callers check the recorded cwd.
    Existing { prefix: String, paths: Vec<PathBuf> },
    /// A long slug with no directory yet. Quip cannot compute Claude Code's
    /// hash suffix, so writers use a directory of their own.
    Unresolved { prefix: String },
}

impl ProjectsDir {
    /// The directories that may hold this folder's sessions.
    pub fn candidates(&self) -> Vec<PathBuf> {
        match self {
            Self::Exact { path, .. } => vec![path.clone()],
            Self::Existing { paths, .. } => paths.clone(),
            Self::Unresolved { .. } => Vec::new(),
        }
    }

    /// Whether sessions found here must also match on their recorded cwd.
    pub fn shared(&self) -> bool {
        !matches!(self, Self::Exact { .. })
    }
}

/// Finds `cwd`'s projects directory under `config_dir`. A slug of at most 200
/// characters is exact; a longer one reuses existing directories named
/// `slug[..200] + "-…"`.
pub fn projects_dir(config_dir: &Path, cwd: &Path) -> Result<ProjectsDir, SlugError> {
    let slug = slug(cwd)?;
    let root = projects_root(config_dir);
    if slug.len() <= MAX_SLUG_LEN {
        return Ok(ProjectsDir::Exact {
            path: root.join(&slug),
            slug,
        });
    }
    let prefix = format!("{}-", &slug[..MAX_SLUG_LEN]);
    let mut paths: Vec<PathBuf> = match std::fs::read_dir(&root) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix) && name.len() > prefix.len())
            })
            .map(|entry| entry.path())
            .collect(),
        Err(_) => Vec::new(),
    };
    paths.sort();
    Ok(if paths.is_empty() {
        ProjectsDir::Unresolved { prefix }
    } else {
        ProjectsDir::Existing { prefix, paths }
    })
}

/// Whether `stem` is a Claude session id: a hyphenated UUID.
pub fn is_session_id(stem: &str) -> bool {
    stem.len() == 36 && uuid::Uuid::try_parse(stem).is_ok()
}
