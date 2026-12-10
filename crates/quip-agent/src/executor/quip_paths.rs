//! An agent whose permissions are narrower than full access cannot write
//! Quip's settings or state. The settings apply at the next check, so a
//! write there would widen the agent's own permissions; the state holds its
//! journal. Without shell commands, `write` and `edit` are the only file
//! writers, so they are the ones checked; with shell commands the agent can
//! run anything anyway. Under full access nothing is checked.

use super::refusal::Dispatch;
use super::{Executor, ExecutorError};
use quip_tools::native::Cancellation;
use quip_types::AgentPermissions;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Quip's own directories, as the runtime names them.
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
}

/// What a restricted agent's write inside Quip's settings or state reads.
pub const QUIP_PATHS_REFUSAL: &str = "Quip's settings and state cannot be changed by the agent \
     while its permissions are restricted. Ask the user.";

impl QuipPaths {
    /// Whether `target`, with every symlink followed, is inside Quip's
    /// settings or state and not inside a checkout in `worktrees`.
    fn contain(&self, target: &Path) -> bool {
        let real = quip_tools::real_path;
        let checkout = target
            .strip_prefix(real(&self.worktrees))
            .is_ok_and(|inside| inside.components().count() > 1);
        (target.starts_with(real(&self.config)) || target.starts_with(real(&self.state)))
            && !checkout
    }
}

impl Executor {
    /// Whether a call to `name` with `arguments` writes inside Quip's
    /// settings or state while `permissions`, the effective ones, are
    /// narrower than full access. A path the tool cannot resolve is left
    /// to the tool, which refuses it.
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
        cancellation: &Cancellation,
    ) -> Result<Option<Dispatch>, ExecutorError> {
        if self.quip_paths.is_none() || !matches!(name, "write" | "edit") {
            return Ok(Some(self.dispatch_check(name, arguments)));
        }
        let owner = self.clone();
        let (name, arguments) = (name.to_owned(), arguments.clone());
        let check = tokio::task::spawn_blocking(move || owner.dispatch_check(&name, &arguments));
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Ok(None),
            decided = check => decided
                .map(Some)
                .map_err(|error| ExecutorError::Worker(error.to_string())),
        }
    }
}
