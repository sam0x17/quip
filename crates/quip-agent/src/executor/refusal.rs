//! Whether a call may run, decided before it starts, and the refusal that
//! names its cause when it may not.
//!
//! A refusal is an error result whose structured content says what was
//! refused and why, for the journal and the goal checks, never the model:
//! `{"permission_denied": {"capability": "shell", "source": "settings"},
//! "not_started": true}`. Its text tells the model the same in words, and
//! who can change it.

use super::browser::{is_browser_tool, is_extension_tool, is_mcp_tool};
use super::coordinated::ModelTool;
use super::{Ceiling, Executor, ToolResult, settings_unreadable};
use quip_types::{AgentCapability, AgentPermissions};
use serde_json::{Value, json};

/// What a refusal names as its cause. When several restrictions exclude a
/// capability, the first in this order is named, so a refusal by `Settings`
/// is always one that a settings change lifts. An agent-comms answer run
/// comes before all of these, and a chat's own tool selection between
/// `Assignment` and `Settings`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The session works in a read-only research workspace.
    Workspace,
    /// The permissions the agent's parent gave it.
    Assignment,
    /// The agent permissions in Quip settings.
    Settings,
    /// The settings cannot be read, for these keys, never values.
    SettingsUnreadable(String),
}

impl Cause {
    /// The `source` a refusal's structured content records.
    pub const fn key(&self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Assignment => "assignment",
            Self::Settings => "settings",
            Self::SettingsUnreadable(_) => "settings_unreadable",
        }
    }
}

/// The error result of a call to `tool`, which needs `capability`, refused
/// for `cause` before it did anything.
pub fn permission_refusal(tool: &str, capability: AgentCapability, cause: &Cause) -> ToolResult {
    not_started(
        refusal_text(tool, capability, cause),
        json!({"capability": capability, "source": cause.key()}),
    )
}

/// The error result of a call refused before it did anything, with
/// `denied` as its `permission_denied` content, when it has one.
fn not_started(text: String, denied: Value) -> ToolResult {
    let mut result = ToolResult::text(text);
    result.is_error = true;
    result.structured_content = if denied.is_null() {
        json!({"not_started": true})
    } else {
        json!({"permission_denied": denied, "not_started": true})
    };
    result
}

/// Where the user changes the agent permissions.
const WHERE: &str = "in /settings, under Agent permissions and coordination";

fn refusal_text(tool: &str, capability: AgentCapability, cause: &Cause) -> String {
    let (subject, verb, pronoun) = match capability {
        AgentCapability::FileRead => ("Reading files", "is", "it"),
        AgentCapability::FileWrite => ("File writes", "are", "them"),
        AgentCapability::Shell => ("Shell commands", "are", "them"),
        AgentCapability::Browser => ("Browser tools", "are", "them"),
        AgentCapability::Spawn => ("Starting sub-agents", "is", "it"),
        AgentCapability::FullAccess => ("MCP and extension tools", "are", "them"),
    };
    // A redirect can restart a finished child, so it needs sub-agents; the
    // tool itself stays in the list for other kinds of mail.
    let redirect = tool == "agent_send";
    match cause {
        Cause::SettingsUnreadable(keys) => settings_unreadable(keys),
        Cause::Workspace => format!(
            "This agent works in a read-only research workspace, so {} {verb} not available.",
            lower_first(subject)
        ),
        Cause::Assignment if redirect => "Redirecting a child can restart it, and starting \
             sub-agents is outside the permissions your parent gave you. Use kind update to \
             message a running child."
            .into(),
        Cause::Assignment => format!(
            "{subject} {verb} outside the permissions your parent gave you. Ask your parent \
             with agent_send if you need {pronoun}."
        ),
        Cause::Settings if redirect => format!(
            "Redirecting a child can restart it, and starting sub-agents is turned off in \
             Quip's agent permissions. Use kind update to message a running child, or ask the \
             user to turn sub-agents on {WHERE}."
        ),
        Cause::Settings if capability == AgentCapability::FullAccess => {
            let family = if is_mcp_tool(tool) {
                "MCP"
            } else if is_extension_tool(tool) {
                "Extension"
            } else {
                "MCP and extension"
            };
            format!(
                "{family} tools need full agent permissions in Quip settings. The user can allow \
                 everything {WHERE}."
            )
        }
        Cause::Settings => format!(
            "{subject} {verb} turned off in Quip's agent permissions. The user can turn \
             {pronoun} on at any time {WHERE}; {tool} then appears in your tool list."
        ),
    }
}

/// `subject` mid-sentence: an acronym such as "MCP" keeps its case.
fn lower_first(subject: &str) -> String {
    let mut chars = subject.chars();
    match (chars.next(), chars.next()) {
        (Some(first), Some(second)) if second.is_lowercase() => first
            .to_lowercase()
            .chain(subject[first.len_utf8()..].chars())
            .collect(),
        _ => subject.to_owned(),
    }
}

/// What the check before a call decided.
pub(super) enum Dispatch {
    Run,
    /// An error result to settle the call with; nothing started.
    Refuse(ToolResult),
    /// Only the settings, which cannot be read for `keys`, can decide.
    Hold {
        capability: AgentCapability,
        keys: String,
    },
}

impl Executor {
    /// The chat's cap: the permissions it was given, within its research
    /// workspace's limits. `None` is a chat with no cap.
    pub(super) fn cap(&self) -> Option<AgentPermissions> {
        if self.research_workspace {
            Some(
                self.permissions
                    .unwrap_or(AgentPermissions::FULL)
                    .intersect(AgentPermissions::RESEARCH),
            )
        } else {
            self.permissions
        }
    }

    /// What a call to `name` needs from the agent permissions, or `None`
    /// for a tool this chat does not have. Without `arguments`, as for
    /// offering a tool, `agent_send` needs nothing; with them, a redirect
    /// needs `Spawn`, since it can restart a finished child.
    pub(super) fn needs(
        &self,
        name: &str,
        arguments: Option<&Value>,
    ) -> Option<&'static [AgentCapability]> {
        use AgentCapability::*;
        Some(match name {
            "read" | "grep" | "find" | "ls" | "load_skill" => &[FileRead],
            "write" | "edit" => &[FileWrite],
            "bash" | "git_integrate" | "git_worktree" => &[Shell, FileWrite],
            "agent_spawn" | "agent_follow_up" => &[Spawn],
            "agent_send" if arguments.is_some_and(|arguments| arguments["kind"] == "redirect") => {
                &[Spawn]
            }
            _ if ModelTool::named(name).is_some() => &[],
            _ if is_browser_tool(name) => &[Browser],
            _ if is_mcp_tool(name) && self.mcp.is_some() => &[FullAccess],
            _ if is_extension_tool(name) && self.extensions.is_some() => &[FullAccess],
            _ => return None,
        })
    }

    /// Decides a call before it starts, and again as its worker begins.
    /// The most deliberate restriction that excludes what the call needs
    /// names the refusal (see [`Cause`]). The settings are consulted last,
    /// so while they cannot be read, only a call that nothing else refuses
    /// and that needs a permission is held.
    pub(super) fn dispatch_check(&self, name: &str, arguments: &Value) -> Dispatch {
        let ceiling = self.permission_ceiling.as_ref().map(|current| current());
        if self.permissions.is_none() && !self.research_workspace && ceiling.is_none() {
            return Dispatch::Run;
        }
        let Some(needs) = self.needs(name, Some(arguments)) else {
            return Dispatch::Refuse(not_started(
                format!("Tool {name} is not available in this chat."),
                Value::Null,
            ));
        };
        let settings = match &ceiling {
            None => Some(AgentPermissions::FULL),
            Some(Ceiling::Ready(permissions) | Ceiling::Limited { permissions, .. }) => {
                Some(*permissions)
            }
            Some(Ceiling::Held { .. }) => None,
        };
        let limits = [
            (
                Cause::Workspace,
                self.research_workspace
                    .then_some(AgentPermissions::RESEARCH),
            ),
            (Cause::Assignment, self.permissions),
            (Cause::Settings, settings),
        ];
        for (cause, limit) in limits {
            if let Some(limit) = limit
                && let Some(&capability) = needs.iter().find(|need| !need.allowed_by(limit))
            {
                return Dispatch::Refuse(permission_refusal(name, capability, &cause));
            }
        }
        match (ceiling, needs.first()) {
            (Some(Ceiling::Held { keys }), Some(&capability)) => {
                Dispatch::Hold { capability, keys }
            }
            _ => Dispatch::Run,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_name_the_cause_and_who_can_change_it() {
        let text = |tool, capability, cause| refusal_text(tool, capability, &cause);
        assert_eq!(
            text("bash", AgentCapability::Shell, Cause::Settings),
            "Shell commands are turned off in Quip's agent permissions. The user can turn them \
             on at any time in /settings, under Agent permissions and coordination; bash then \
             appears in your tool list."
        );
        assert_eq!(
            text("read", AgentCapability::FileRead, Cause::Settings),
            "Reading files is turned off in Quip's agent permissions. The user can turn it on \
             at any time in /settings, under Agent permissions and coordination; read then \
             appears in your tool list."
        );
        assert_eq!(
            text("bash", AgentCapability::Shell, Cause::Assignment),
            "Shell commands are outside the permissions your parent gave you. Ask your parent \
             with agent_send if you need them."
        );
        assert_eq!(
            text("bash", AgentCapability::Shell, Cause::Workspace),
            "This agent works in a read-only research workspace, so shell commands are not \
             available."
        );
        assert_eq!(
            text(
                "mcp__notes__write",
                AgentCapability::FullAccess,
                Cause::Settings
            ),
            "MCP tools need full agent permissions in Quip settings. The user can allow \
             everything in /settings, under Agent permissions and coordination."
        );
        assert_eq!(
            text(
                "ext__hello__greet",
                AgentCapability::FullAccess,
                Cause::Settings
            ),
            "Extension tools need full agent permissions in Quip settings. The user can allow \
             everything in /settings, under Agent permissions and coordination."
        );
        assert_eq!(
            text("agent_send", AgentCapability::Spawn, Cause::Settings),
            "Redirecting a child can restart it, and starting sub-agents is turned off in \
             Quip's agent permissions. Use kind update to message a running child, or ask the \
             user to turn sub-agents on in /settings, under Agent permissions and coordination."
        );
        assert_eq!(
            text(
                "write",
                AgentCapability::FileWrite,
                Cause::SettingsUnreadable("agents.permissions".into())
            ),
            settings_unreadable("agents.permissions")
        );
        assert_eq!(
            lower_first("MCP and extension tools"),
            "MCP and extension tools"
        );
        assert_eq!(lower_first("Starting sub-agents"), "starting sub-agents");
    }

    #[test]
    fn structured_content_names_capability_and_source_and_marks_not_started() {
        let result = permission_refusal("bash", AgentCapability::Shell, &Cause::Assignment);
        assert!(result.is_error);
        assert_eq!(
            result.structured_content,
            json!({
                "permission_denied": {"capability": "shell", "source": "assignment"},
                "not_started": true
            })
        );
        let outcome = crate::bridge::tool_outcome(result);
        assert!(outcome.not_started());
        for (cause, key) in [
            (Cause::Workspace, "workspace"),
            (Cause::Assignment, "assignment"),
            (Cause::Settings, "settings"),
            (
                Cause::SettingsUnreadable("agents".into()),
                "settings_unreadable",
            ),
        ] {
            assert_eq!(cause.key(), key);
        }
    }
}
