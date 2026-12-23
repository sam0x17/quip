//! The daemon looks for an installed Gent when it reads the servers.
//! Listing servers makes no executable probe or change to the settings file.
//! A separate task checks native chat discovery on the trusted node.
mod registration;
pub(crate) use registration::Registration;

#[cfg(test)]
mod tests;
use super::{McpConnectionScope, McpServerSettings, ServerSettings};
use crate::settings::McpSettings;
use quip_types::ToolDefinition;
use std::{
    collections::{HashMap, btree_map::Entry},
    env,
    ffi::OsStr,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Identify native Gent by its capabilities, even under a custom server
/// name. Keep the server's schema and scheduling instructions intact.
pub(super) fn configure_wakes(
    raw: &HashMap<&str, &str>,
    tools: &mut Vec<ToolDefinition>,
    ephemeral: bool,
) {
    if raw.values().any(|&name| name == "gent_file_paths")
        && raw.values().any(|&name| name == "gent_identity")
    {
        // A private chat cannot receive a scheduled wake after it closes.
        // A custom name must not bypass the ordinary Gent exclusion.
        if ephemeral {
            tools.retain(|tool| raw.get(tool.name.as_str()).copied() != Some("gent_wake_schedule"));
        }
        for tool in tools {
            match raw.get(tool.name.as_str()).copied() {
                Some("gent_wake_schedule") => tool.description.insert_str(0,
                    "Use this for requested Gent dashboard refreshes in the publishing chat. Otherwise prefer Quip's wake_timer. Never schedule the same check with both.\n"),
                Some("gent_wake_schedules") => tool.description = "List this chat's Gent jobs, including dashboard refreshes. A queued message does not prove delivery. Before a requested move, check wake_timer list, capacity and compatibility. If unclear or duplicated, ask first.".into(),
                Some("gent_wake_unschedule") => tool.description = "Remove one named Gent job on request. A queued wake may still arrive. When migrating, verify removal before scheduling one matching check with wake_timer.".into(),
                _ => {}
            }
        }
    }
}

/// Only the daemon supplies locations. A chat or project can supply
/// neither an executable nor the Gent node the connection talks to.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Discovery {
    node: PathBuf,
    bins: Arc<[PathBuf]>,
    home: Option<PathBuf>,
}

impl Discovery {
    pub(crate) fn installed() -> Self {
        // An installed server can contact a live node even from a daemon
        // with a temporary state directory. Offline tests inject their own
        // server locations and must never discover the host's installation.
        if quip_models::external::egress::non_loopback_denied() {
            return Self::default();
        }
        let Some(home) = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        else {
            return Self::default();
        };
        let node = env::var_os("GENT_HOME").map_or_else(|| home.join(".gent"), PathBuf::from);
        let cargo = env::var_os("CARGO_HOME").map_or_else(|| home.join(".cargo"), PathBuf::from);
        let mut discovery = Self::from_paths(
            node,
            &env::var_os("PATH").unwrap_or_default(),
            vec![
                cargo.join("bin"),
                home.join(".local/bin"),
                home.join("bin"),
                "/opt/homebrew/bin".into(),
                "/usr/local/bin".into(),
                "/usr/bin".into(),
            ],
        );
        discovery.home = Some(home);
        discovery
    }

    /// PATH only orders known installation directories. A service may
    /// have a minimal PATH that omits Cargo entirely.
    pub(crate) fn from_paths(node: PathBuf, path: &OsStr, mut bins: Vec<PathBuf>) -> Self {
        bins.retain(|dir| dir.is_absolute());
        bins.sort_by_key(|dir| {
            env::split_paths(path)
                .position(|item| item == *dir)
                .unwrap_or(usize::MAX)
        });
        Self {
            node,
            bins: bins.into(),
            home: None,
        }
    }

    pub(super) fn servers(&self, mut mcp: McpSettings) -> ServerSettings {
        if let Entry::Vacant(slot) = mcp.servers.entry("gent".to_owned())
            && let Some(server) = self.server(mcp.auto_gent)
        {
            slot.insert(server);
        }
        mcp.servers
    }

    fn server(&self, enabled: bool) -> Option<McpServerSettings> {
        // Gent requires a private node. Never initialize one for the user.
        if !self.node.is_absolute() {
            return None;
        }
        let node = fs::symlink_metadata(&self.node).ok()?;
        if !node.is_dir()
            || node.uid() != rustix::process::geteuid().as_raw()
            || node.mode() & 0o077 != 0
            || !trusted_parents(&self.node)
        {
            return None;
        }
        let executable = self.bins.iter().map(|dir| dir.join("gent")).find(|file| {
            fs::symlink_metadata(file).is_ok_and(|meta| {
                meta.is_file()
                    && trusted_owner(&meta)
                    && meta.mode() & 0o022 == 0
                    && meta.mode() & 0o111 != 0
                    && trusted_parents(file)
            })
        })?;
        Some(McpServerSettings::Stdio {
            enabled,
            executable,
            cwd: self.node.clone(),
            args: [
                "--home",
                self.node.to_str()?,
                "mcp",
                "serve",
                "--host",
                "quip",
            ]
            .map(str::to_owned)
            .into(),
            // Quip supplies its own identity variables independently of
            // the allowlist. No chat PATH, credentials or loader variables.
            inherit_environment: Some(vec!["HOME".into()]),
            connection_scope: McpConnectionScope::Chat,
        })
    }
}

fn trusted_owner(meta: &fs::Metadata) -> bool {
    meta.uid() == 0 || meta.uid() == rustix::process::geteuid().as_raw()
}

fn trusted_parents(path: &Path) -> bool {
    path.ancestors().skip(1).all(|dir| {
        fs::symlink_metadata(dir).is_ok_and(|meta| {
            // A sticky parent such as /tmp protects the next owned
            // directory from being replaced by another user.
            meta.is_dir()
                && trusted_owner(&meta)
                && (meta.mode() & 0o022 == 0
                    || meta.mode() & 0o1000 != 0
                    // Cargo commonly creates ~/.cargo with mode 0775
                    // under a per-user primary group and umask 0002.
                    || (meta.mode() & 0o002 == 0
                        && meta.uid() == rustix::process::geteuid().as_raw()
                        && meta.gid() == rustix::process::getegid().as_raw()))
        })
    })
}
