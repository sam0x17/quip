//! Bounded Antigravity replays, Claude Code sessions and Codex rollouts.
//!
//! The crate reads no configuration and holds no secrets: callers pass the
//! store directories (`CLAUDE_CONFIG_DIR` or `CODEX_HOME`, resolved by
//! `quip-external-config`). Listing reads only a bounded head and tail of each
//! file. It follows a store's own `projects/`, `sessions/` or
//! `archived_sessions/` directory when that is a symlink, but never a symlink
//! below them.

pub mod acp_options;
pub mod antigravity;
pub mod bundle;
mod civil;
pub mod claude;
pub mod codex;
mod de;
pub mod fs;
pub mod lines;
pub mod sanitize;
pub mod scan;
#[cfg(test)]
mod test_support;

pub use civil::{LocalDateTime, format_rfc3339_ms, parse_rfc3339_ms};

use std::path::{Path, PathBuf};

/// Which sessions a listing covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Sessions recorded in this folder (a canonical path).
    Cwd(PathBuf),
    /// Every session in the store.
    All,
}

/// Bounds on how much of a store one listing visits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryLimits {
    /// Directories visited before the walk stops.
    pub max_directories: usize,
    /// Session files collected before the walk stops.
    pub max_files: usize,
    /// Files whose head and tail are read for one listing.
    pub max_scans: usize,
    /// Codex first lines read for one listing to rule out subagent and
    /// other-folder threads, each at most 1 MiB.
    pub max_first_lines: usize,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            max_directories: 50_000,
            max_files: 200_000,
            max_scans: 5_000,
            max_first_lines: 50_000,
        }
    }
}

/// Collapses whitespace runs to single spaces, drops control characters and
/// keeps at most `limit` characters.
pub fn one_line(text: &str, limit: usize) -> String {
    let mut line = String::new();
    let mut count = 0;
    for word in text.split_whitespace() {
        let word: String = word.chars().filter(|c| !c.is_control()).collect();
        if word.is_empty() {
            continue;
        }
        if !line.is_empty() {
            if count >= limit {
                break;
            }
            line.push(' ');
            count += 1;
        }
        for character in word.chars() {
            if count >= limit {
                break;
            }
            line.push(character);
            count += 1;
        }
    }
    line
}

/// Whether a cwd recorded in a transcript names the canonical folder,
/// directly or through `realpath`.
pub fn recorded_cwd_matches(recorded: Option<&str>, canonical: &Path) -> bool {
    let Some(recorded) = recorded else {
        return false;
    };
    Path::new(recorded) == canonical
        || std::fs::canonicalize(recorded).is_ok_and(|resolved| resolved == canonical)
}
