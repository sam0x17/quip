//! Project resource trust.
//!
//! A project folder can define executables that Quip would start for a chat:
//! MCP servers in `.quip/mcp.json` or the legacy project directory's
//! `mcp.json`, and native extensions in `.quip/extensions/`. None of them may
//! start until a trust decision admits that exact resource, so a decision
//! binds to each definition as written and to the identity of every file the
//! launch opens. This module records those
//! identities, saves decisions in `<state>/trust/projects.json` and resolves
//! them for a chat. The daemon does not read project definitions or saved
//! decisions yet, and it refuses the protocol's trust requests.

mod evaluate;
mod identity;
mod mcp_config;
mod scan;
mod store;

pub use evaluate::{
    BaselineChat, BaselineOutcome, ChoiceChat, ChoiceOutcome, EvaluatedEntry, Evaluation,
    apply_choice, baseline_diagnostic, baseline_new_chat, child_directory, evaluate,
    evaluate_child, evaluate_directory, folder_decision,
};
pub use identity::{FileRef, IdentityCache};
pub use scan::{
    EntryState, ProjectEntry, ProjectLaunch, ProjectScan, ResolvedEntry, ScanError, ScanInput,
    discovery_root, project_base, scan_directory,
};
pub use store::{
    ApprovedEntry, ApprovedManifest, Change, ChatPresence, DecidedBy, Decider, Grant,
    MAX_DERIVED_RECORDS, MAX_ENTRY_BYTES, MAX_EXPLICIT_RECORDS, MAX_GRANTS, MAX_STORE_BYTES,
    Record, STORE_VERSION, Snapshot, StoreFile, TrustError, TrustStore,
};

use quip_types::{ErrorCode, ProtocolError};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

/// The daemon's answer to `GetProjectTrust` and `SetProjectTrust` until it
/// evaluates project trust. No project resource starts in the meantime.
pub(crate) fn not_available() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::InvalidRequest,
        "project trust is not available in this daemon yet",
    )
}

/// What a project resource starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    /// An MCP server the daemon starts as a process and speaks to over stdio.
    McpStdio,
    /// An MCP server the daemon reaches over Streamable HTTP.
    McpHttp,
    /// A native extension executable.
    Extension,
}

/// A path as a decision records it: relative to the project base when the
/// path is inside it, so a worktree checkout of the same project records the
/// same paths, and absolute otherwise.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathRef {
    /// Components below the project base, joined with `/`.
    Project(String),
    /// An absolute path outside the project base.
    Absolute(String),
}

impl PathRef {
    /// Records an absolute `path` relative to `base` when it is inside it.
    /// `.` components are dropped; `..` components are kept, as the kernel
    /// resolves them. Paths must be UTF-8, as chat directories are.
    pub fn new(path: &Path, base: &Path) -> Result<Self, NotUtf8> {
        let text = |path: &Path| {
            let mut text = String::new();
            for component in path.components() {
                let part = match component {
                    Component::RootDir => {
                        text.push('/');
                        continue;
                    }
                    Component::CurDir => continue,
                    Component::ParentDir => "..",
                    Component::Normal(part) => part.to_str().ok_or(NotUtf8)?,
                    Component::Prefix(_) => return Err(NotUtf8),
                };
                if !text.is_empty() && !text.ends_with('/') {
                    text.push('/');
                }
                text.push_str(part);
            }
            Ok(text)
        };
        match path.strip_prefix(base) {
            Ok(relative) => text(relative).map(Self::Project),
            Err(_) => text(path).map(Self::Absolute),
        }
    }
}

/// A path that is not valid UTF-8, which a decision cannot record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("path is not valid UTF-8")]
pub struct NotUtf8;

/// A resource name as an entry shows it in its `id`, `name` and `source`: a
/// name with a character that `{:?}` escapes, such as a control character,
/// is written as `{:?}` writes it, without the quotes. Only an invalid entry
/// can have such a name. Distinct names stay distinct, because `\` is
/// escaped too.
fn display_name(name: &str) -> String {
    let quoted = format!("{name:?}");
    quoted[1..quoted.len() - 1].to_owned()
}

/// Text for a diagnostic, an invalid entry's reason or a summary: control
/// characters become U+FFFD, and text longer than `max` bytes is cut at a
/// character boundary and ends with `…`.
fn display_text(text: &str, max: usize) -> String {
    let mut output: String = text
        .chars()
        .map(|character| {
            if character.is_control() {
                char::REPLACEMENT_CHARACTER
            } else {
                character
            }
        })
        .collect();
    if output.len() > max {
        let mut end = max.saturating_sub('…'.len_utf8());
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
        output.push('…');
    }
    output
}

#[cfg(test)]
mod tests;
