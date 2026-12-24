//! The daemon looks for an installed Gent when it reads the servers.
//! Listing servers makes no executable probe or change to the settings file.
//! A separate task checks native chat discovery on the trusted node.
mod entry;
pub(super) use entry::{Transfer, UNAVAILABLE, reserved, secret_tool};
mod registration;
pub(in crate::mcp) mod reviews;
pub(super) mod secrets;
pub(crate) use registration::Registration;

#[cfg(test)]
mod tests;
use super::{McpConnectionScope, McpServerSettings, ServerSettings};
use crate::settings::McpSettings;
use quip_types::ToolDefinition;
use std::collections::{HashMap, btree_map::Entry};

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
                Some("gent_secret_request") => tool.description = "Only when the user offers a secret. Supply a fresh UUIDv7 from gent_request_ids and a short public purpose. For another chat obtain direct user authorization, then use its prepared request_id, recipient chat ID and purpose. Quip offers private entry on the user's terminal. Never run the helper, request the value in chat or read a secret file. Retry with identical arguments for status. Only installed identifies a private file, readable by same-user tools. Verify application use separately.".into(),
                Some("gent_wake_schedule") => tool.description.insert_str(0,
                    "Use this for requested Gent dashboard refreshes in the publishing chat. Otherwise prefer Quip's wake_timer. Never schedule the same check with both.\n"),
                Some("gent_wake_schedules") => tool.description = "List this chat's Gent jobs, including dashboard refreshes. A queued message does not prove delivery. Before a requested move, check wake_timer list, capacity and compatibility. If unclear or duplicated, ask first.".into(),
                Some("gent_wake_unschedule") => tool.description = "Remove one named Gent job on request. A queued wake may still arrive. When migrating, verify removal before scheduling one matching check with wake_timer.".into(),
                _ => {}
            }
        }
    }
}

pub(crate) use crate::gent_paths::Discovery;

impl Discovery {
    pub(super) fn servers(&self, mut mcp: McpSettings) -> ServerSettings {
        if let Entry::Vacant(slot) = mcp.servers.entry("gent".to_owned())
            && let Some(server) = self.server(mcp.auto_gent)
        {
            slot.insert(server);
        }
        mcp.servers
    }

    fn server(&self, enabled: bool) -> Option<McpServerSettings> {
        let executable = self.executable()?;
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
