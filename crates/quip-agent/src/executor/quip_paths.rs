//! An agent whose permissions are narrower than full access cannot write
//! Quip's settings or state, or the Lightpanda program its browser tools
//! start. The settings apply at the next check, so a write there would widen
//! the agent's own permissions; the state holds its journal; and Lightpanda
//! runs with the daemon's rights, which can write the settings. Without
//! shell commands, `write` and `edit` are the agent's only file writers, so
//! they are the ones checked; with shell commands the agent can run anything
//! anyway. Under full access nothing is checked.
//!
//! This is no sandbox: a write can still replace a program that Quip or the
//! user runs later, such as an MCP server's or an extension's, a Git hook or
//! a shell startup file.
//!
//! A target is compared by the device and inode of itself and of each
//! directory that leads to it, where they exist, not by its path: macOS
//! also names a directory `/System/Volumes/Data/...`, `/.nofollow/...` or
//! `/.resolve/1/...`, and canonicalizing keeps those names. Only the part of
//! a guarded path that does not exist yet is compared by name.

use super::refusal::Dispatch;
use super::{Executor, ExecutorError};
use quip_tools::native::Cancellation;
use quip_types::{AgentPermissions, ToolFilter};
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Quip's own directories and programs, as the runtime names them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuipPaths {
    /// Where `settings.toml` lives.
    pub config: PathBuf,
    /// Where the journal and the rest of the daemon's state live.
    pub state: PathBuf,
    /// The directory in `state` that holds the sub-agents' Git checkouts,
    /// one directory each. A sub-agent without shell commands still writes
    /// its own.
    pub worktrees: PathBuf,
    /// Programs the daemon starts for a chat's tools from outside `config`
    /// and `state`: the Lightpanda executable the browser tools run.
    pub programs: Vec<PathBuf>,
}

/// What a restricted agent's write inside Quip's settings, state or
/// programs reads.
pub const QUIP_PATHS_REFUSAL: &str = "Quip's settings, state and browser cannot be changed by \
     the agent while its permissions are restricted. Ask the user.";

/// A device and inode.
type Identity = (u64, u64);

fn identity(path: &Path) -> Option<Identity> {
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

/// A guarded directory or file as the file system identifies it: its
/// deepest part that exists, and the names below that part that a write
/// would create, folded (see [`fold`]). While it exists, `rest` is empty.
struct Place {
    anchor: Identity,
    rest: Vec<String>,
}

impl Place {
    /// The place `path` names, with every symlink followed. `None` for a
    /// relative path that does not exist.
    fn of(path: &Path) -> Option<Self> {
        let path = quip_tools::real_path(path);
        path.ancestors().find_map(|ancestor| {
            Some(Self {
                anchor: identity(ancestor)?,
                rest: names_below(&path, ancestor),
            })
        })
    }

    /// Whether a target whose part identified as `part` has `below` under
    /// it is at or inside this place.
    fn holds(&self, part: Identity, below: &[String]) -> bool {
        self.anchor == part && below.starts_with(&self.rest)
    }
}

/// The names in `path` below its `ancestor`, folded.
fn names_below(path: &Path, ancestor: &Path) -> Vec<String> {
    path.strip_prefix(ancestor)
        .map(|rest| {
            rest.components()
                .map(|part| fold(part.as_os_str()))
                .collect()
        })
        .unwrap_or_default()
}

/// `name` with its case folded. Only a name that does not exist yet is
/// compared by name, and a case-insensitive file system, as macOS's is by
/// default, creates the same directory for it in any case. On a
/// case-sensitive one this refuses at most a name that differs only in case.
fn fold(name: &OsStr) -> String {
    name.to_string_lossy()
        .chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

impl QuipPaths {
    /// Whether `target`, with every symlink followed, is at or inside
    /// Quip's settings, state or programs and not inside a checkout in
    /// `worktrees`. The target and each directory that leads to it are
    /// identified where they exist, nearest first.
    fn contain(&self, target: &Path) -> bool {
        let guarded: Vec<Place> = [&self.config, &self.state]
            .into_iter()
            .chain(&self.programs)
            .filter_map(|path| Place::of(path))
            .collect();
        let worktrees = identity(&self.worktrees);
        for ancestor in target.ancestors() {
            let Some(part) = identity(ancestor) else {
                continue;
            };
            let below = names_below(target, ancestor);
            if worktrees == Some(part) && below.len() > 1 {
                return false;
            }
            if guarded.iter().any(|place| place.holds(part, &below)) {
                return true;
            }
        }
        false
    }
}

impl Executor {
    /// Whether a call to `name` with `arguments` writes inside Quip's
    /// settings, state or programs while `permissions`, the effective ones,
    /// are narrower than full access. A path the tool cannot resolve is
    /// left to the tool, which refuses it.
    pub(super) fn writes_quip_paths(
        &self,
        name: &str,
        arguments: &Value,
        permissions: AgentPermissions,
    ) -> bool {
        let Some(paths) = &self.quip_paths else {
            return false;
        };
        if permissions == AgentPermissions::FULL || !matches!(name, "write" | "edit") {
            return false;
        }
        arguments["path"]
            .as_str()
            .and_then(|path| quip_tools::write_target(&self.tool_context, path).ok())
            .is_some_and(|target| paths.contain(&target))
    }

    /// [`Executor::dispatch_check`] before a call starts, from the async
    /// runtime. Checking a `write` or `edit` against Quip's paths reads the
    /// file system, which can stall on a mount that stopped responding, so
    /// that check runs on a blocking thread and `cancellation` ends the
    /// wait. `None` is a cancellation.
    pub(super) async fn check_before_start(
        &self,
        name: &str,
        arguments: &Value,
        filter: &ToolFilter,
        cancellation: &Cancellation,
    ) -> Result<Option<Dispatch>, ExecutorError> {
        if self.quip_paths.is_none() || !matches!(name, "write" | "edit") {
            return Ok(Some(self.dispatch_check(name, arguments, filter)));
        }
        let owner = self.clone();
        let (name, arguments, filter) = (name.to_owned(), arguments.clone(), filter.clone());
        let check =
            tokio::task::spawn_blocking(move || owner.dispatch_check(&name, &arguments, &filter));
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Ok(None),
            decided = check => decided
                .map(Some)
                .map_err(|error| ExecutorError::Worker(error.to_string())),
        }
    }
}
