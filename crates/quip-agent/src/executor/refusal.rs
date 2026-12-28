//! Whether a call may run, decided before it starts, and the refusal that
//! names its cause when it may not.
//!
//! A refusal is an error result whose structured content says what was
//! refused and why, for the journal and the goal checks, never the model:
//! `{"permission_denied": {"capability": "shell", "source": "settings"},
//! "not_started": true}`, or for a tool the chat's tool selection leaves
//! out, `{"tool_selection_denied": {"tool": "bash", "source": "chat"},
//! "not_started": true}`. Its text tells the model the same in words, and
//! who can change it.

use super::browser::{is_browser_tool, is_extension_tool, is_mcp_tool};
use super::coordinated::ModelTool;
use super::{Ceiling, Executor, QUIP_PATHS_REFUSAL, ToolResult, settings_unreadable};
use quip_types::{AgentCapability, AgentPermissions, ToolFilter, ToolSettings};
use serde_json::{Value, json};

/// What a refusal names as its cause. When several restrictions exclude a
/// capability, the first in this order is named, so a refusal by `Settings`
/// is always one that a settings change lifts. An agent-comms answer run's
/// limits come before all of these, with their own refusal text, and a
/// chat's own tool selection between `Assignment` and `Settings`.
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
    permission_refusal_with(refusal_text(tool, &[capability], cause), capability, cause)
}

/// A refusal with a `text` of its own, recorded like [`permission_refusal`]:
/// for one decided outside the executor, such as the runtime's refusal of a
/// spawn whose permissions exceed the spawner's.
pub fn permission_refusal_with(
    text: impl Into<String>,
    capability: AgentCapability,
    cause: &Cause,
) -> ToolResult {
    not_started(
        text.into(),
        json!({"capability": capability, "source": cause.key()}),
    )
}

/// The refusal of a call that an agent-comms answer run does not allow,
/// with the run's own `text`. It names no capability: no permission change
/// lifts it, the end of the answer run does.
pub(super) fn answer_run_refusal(text: String) -> ToolResult {
    not_started(text, json!({"source": "answer_run"}))
}

/// The error result of a call refused before it did anything, with
/// `denied` as its `permission_denied` content, when it has one.
pub(super) fn not_started(text: String, denied: Value) -> ToolResult {
    let mut result = ToolResult::text(text);
    result.is_error = true;
    result.structured_content = if denied.is_null() {
        json!({"not_started": true})
    } else {
        json!({"permission_denied": denied, "not_started": true})
    };
    result
}

/// The refusal of a call to `tool`, which `filter` leaves out, or `None`
/// when it selects the tool. It names the chat's tool selection, its own or
/// an ancestor's saved flags, when they leave the tool out whatever the
/// settings say, since the settings never widen them. Otherwise it names
/// every settings key that leaves the tool out, so changing what it names
/// is enough: `tools.exclude` or `tools.default` when only that one does,
/// both when each does, or when only the two together do.
pub(super) fn tool_selection_refusal(tool: &str, filter: &ToolFilter) -> Option<ToolResult> {
    if filter.enables(tool) {
        return None;
    }
    let settings = filter.settings();
    let leaves_out =
        |settings: ToolSettings| !ToolFilter::resolve(&settings, filter.chain()).enables(tool);
    let (text, source) = if leaves_out(ToolSettings::default()) {
        (
            format!("{tool} is not in this chat's tool selection (--tools)."),
            "chat",
        )
    } else {
        let by_exclude = leaves_out(ToolSettings {
            default: None,
            ..settings.clone()
        });
        let by_default = leaves_out(ToolSettings {
            exclude: Vec::new(),
            ..settings.clone()
        });
        let keys = match (by_exclude, by_default) {
            (true, false) => "tools.exclude",
            (false, true) => "tools.default",
            _ => "tools.default and tools.exclude",
        };
        (
            format!("{tool} is turned off by {keys} in Quip settings."),
            "settings",
        )
    };
    let mut result = ToolResult::text(text);
    result.is_error = true;
    result.structured_content = json!({
        "tool_selection_denied": {"tool": tool, "source": source},
        "not_started": true,
    });
    Some(result)
}

/// Where the user changes the agent permissions.
const WHERE: &str = "with /permissions or in /settings, under Agent permissions and coordination";

/// The words for a call to `tool` refused for `cause`, which excludes the
/// call's `excluded` needs, at least one. It names them all, so turning on
/// what it names is enough for the tool to return.
fn refusal_text(tool: &str, excluded: &[AgentCapability], cause: &Cause) -> String {
    let phrase = |capability| match capability {
        AgentCapability::FileRead => ("Reading files", "is", "it"),
        AgentCapability::FileWrite => ("File writes", "are", "them"),
        AgentCapability::Shell => ("Shell commands", "are", "them"),
        AgentCapability::Browser => ("Browser tools", "are", "them"),
        AgentCapability::Spawn => ("Starting sub-agents", "is", "it"),
        AgentCapability::FullAccess if super::secret::reserved(tool) => {
            ("Secret requests", "are", "them")
        }
        AgentCapability::FullAccess => ("MCP and extension tools", "are", "them"),
    };
    let capability = excluded[0];
    let (subject, verb, pronoun) = match excluded {
        [one] => {
            let (subject, verb, pronoun) = phrase(*one);
            (subject.to_owned(), verb, pronoun)
        }
        [first, rest @ .., last] => {
            let mut subject = phrase(*first).0.to_owned();
            for need in rest {
                subject = format!("{subject}, {}", lower_first(phrase(*need).0));
            }
            let subject = format!("{subject} and {}", lower_first(phrase(*last).0));
            (subject, "are", "them")
        }
        [] => unreachable!("a refusal excludes at least one need"),
    };
    // A redirect can restart a finished child, so it needs sub-agents; the
    // tool itself stays in the list for other kinds of mail.
    let redirect = tool == "agent_send";
    match cause {
        Cause::SettingsUnreadable(keys) => settings_unreadable(keys),
        Cause::Workspace => format!(
            "This agent works in a read-only research workspace, so {} {verb} not available.",
            lower_first(&subject)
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
            let family = if super::secret::reserved(tool) {
                "Secret"
            } else if is_mcp_tool(tool) {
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
            // Only the pinned working file passes the migration checks below.
            "read_history" | "write" | "edit" | super::memory::FINISH_REVIEW
                if self.memory_migration() =>
            {
                &[FileRead]
            }
            "agent_spawn" if arguments.is_some_and(|args| args["inherit_memory"] == true) => {
                &[Spawn, FileRead]
            }
            "write" | "edit" => &[FileWrite],
            "media_setup" => &[FullAccess],
            "bash" | "background_jobs" | "git_integrate" | "git_worktree" => &[Shell, FileWrite],
            "agent_spawn" | "agent_follow_up" => &[Spawn],
            "agent_send" if arguments.is_some_and(|arguments| arguments["kind"] == "redirect") => {
                &[Spawn]
            }
            _ if super::secret::reserved(name) => &[FullAccess],
            _ if ModelTool::named(name).is_some() => &[],
            _ if is_browser_tool(name) => &[Browser],
            _ if is_mcp_tool(name) && self.mcp.is_some() => &[FullAccess],
            _ if is_extension_tool(name) && self.extensions.is_some() => &[FullAccess],
            _ => return None,
        })
    }

    /// Decides a call before it starts, and again as its worker begins.
    /// The most deliberate restriction that excludes what the call needs
    /// names the refusal (see [`Cause`]); the chat's tool selection,
    /// `filter`, ranks between its assignment and the settings. The
    /// settings' permissions are consulted last, so while they cannot be
    /// read, only a call that nothing else refuses and that needs a
    /// permission is held. Under permissions narrower than full access, a
    /// `write` or `edit` of Quip's settings, state or programs is refused
    /// last, without naming a permission (see [`super::QuipPaths`]).
    pub(super) fn dispatch_check(
        &self,
        name: &str,
        arguments: &Value,
        filter: &ToolFilter,
    ) -> Dispatch {
        if self.expired_notes_path(name, arguments) {
            return Dispatch::Refuse(not_started(
                "That temporary MEMORY.md belongs to another turn. Read the current Quip chat memory file before editing. If no path is available, report the unsaved change.".into(),
                Value::Null,
            ));
        }
        // Check this even for an unrestricted SDK executor. A stale tool
        // schema or a model-supplied target can never grant a checkpoint.
        if name == super::memory::FINISH_REVIEW {
            let refusal = if self.permits_review_call(name, arguments) {
                super::memory::summary_error(arguments, self.secrets.as_deref())
            } else {
                Some(
                    "Only a dedicated reviewer with approval for a final checkpoint can submit a summary.",
                )
            };
            if let Some(reason) = refusal {
                return Dispatch::Refuse(not_started(reason.into(), Value::Null));
            }
            if let Some(reason) = super::memory::size_error(arguments, self.policy) {
                return Dispatch::Refuse(not_started(reason, Value::Null));
            }
        } else if self.memory_migration() && !self.permits_review_call(name, arguments) {
            return Dispatch::Refuse(not_started(
                "Review only the approved history and the exact MEMORY.md working path, then finish with a short report.".into(),
                Value::Null,
            ));
        }
        if name == "agent_spawn" && arguments["inherit_memory"] == true && !self.supports_memory() {
            return Dispatch::Refuse(not_started(
                "Memory inheritance is unavailable for this turn.".into(),
                Value::Null,
            ));
        }
        // A targeted history read also reveals assignment status. Recheck
        // both channel tools even if the call used an older schema.
        if name == "read_history" && arguments.get("agent_id").is_some() {
            if self.private || self.coordinated.is_none() || self.memory_migration() {
                return Dispatch::Refuse(not_started(
                    "Child history is unavailable in this chat.".into(),
                    Value::Null,
                ));
            }
            for channel in ["agent_list", "agent_result"] {
                if let Some(refusal) = tool_selection_refusal(channel, filter) {
                    return Dispatch::Refuse(refusal);
                }
            }
        }
        let ceiling = self.permission_ceiling.as_ref().map(|current| current());
        if self.permissions.is_none() && !self.research_workspace && ceiling.is_none() {
            return tool_selection_refusal(name, filter).map_or(Dispatch::Run, Dispatch::Refuse);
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
            if cause == Cause::Settings
                && let Some(refused) = tool_selection_refusal(name, filter)
            {
                return Dispatch::Refuse(refused);
            }
            let Some(limit) = limit else { continue };
            if cause == Cause::Settings
                && self.memory_migration()
                && name != "agent_send"
                && limit != AgentPermissions::FULL
            {
                return Dispatch::Refuse(permission_refusal_with(
                    "Reviewing another chat's history or notes requires full permissions in Quip settings.",
                    AgentCapability::FullAccess,
                    &cause,
                ));
            }
            let excluded: Vec<_> = needs
                .iter()
                .copied()
                .filter(|need| !need.allowed_by(limit))
                .collect();
            let Some(&capability) = excluded.first() else {
                continue;
            };
            let mut text = refusal_text(name, &excluded, &cause);
            // A widening the user saved may be what waits.
            if cause == Cause::Settings
                && let Some(Ceiling::Limited { unread, .. }) = &ceiling
            {
                text.push_str(&format!(
                    " Part of Quip's settings file cannot be read (settings.toml: {unread}), so \
                     a change that allows more waits until the user fixes it; quip doctor shows \
                     the problem."
                ));
            }
            return Dispatch::Refuse(permission_refusal_with(text, capability, &cause));
        }
        match (ceiling, needs.first()) {
            (Some(Ceiling::Held { keys }), Some(&capability)) => {
                Dispatch::Hold { capability, keys }
            }
            _ if self.writes_quip_paths(
                name,
                arguments,
                self.cap()
                    .unwrap_or(AgentPermissions::FULL)
                    .intersect(settings.unwrap_or(AgentPermissions::FULL)),
            ) =>
            {
                Dispatch::Refuse(not_started(QUIP_PATHS_REFUSAL.into(), Value::Null))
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
        let text = |tool, capability, cause| refusal_text(tool, &[capability], &cause);
        assert_eq!(
            text("bash", AgentCapability::Shell, Cause::Settings),
            "Shell commands are turned off in Quip's agent permissions. The user can turn them on \
             at any time with /permissions or in /settings, under Agent permissions and \
             coordination; bash then appears in your tool list."
        );
        assert_eq!(
            text("read", AgentCapability::FileRead, Cause::Settings),
            "Reading files is turned off in Quip's agent permissions. The user can turn it on at \
             any time with /permissions or in /settings, under Agent permissions and coordination; \
             read then appears in your tool list."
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
            "MCP tools need full agent permissions in Quip settings. The user can allow everything \
             with /permissions or in /settings, under Agent permissions and coordination."
        );
        assert_eq!(
            text(
                "ext__hello__greet",
                AgentCapability::FullAccess,
                Cause::Settings
            ),
            "Extension tools need full agent permissions in Quip settings. The user can allow \
             everything with /permissions or in /settings, under Agent permissions and \
             coordination."
        );
        assert_eq!(
            text("agent_send", AgentCapability::Spawn, Cause::Settings),
            "Redirecting a child can restart it, and starting sub-agents is turned off in Quip's \
             agent permissions. Use kind update to message a running child, or ask the user to \
             turn sub-agents on with /permissions or in /settings, under Agent permissions and \
             coordination."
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

    /// When one cause excludes several of a call's needs, the text names
    /// them all, so the change it asks for is enough.
    #[test]
    fn texts_name_every_need_the_cause_excludes() {
        let both = [AgentCapability::Shell, AgentCapability::FileWrite];
        assert_eq!(
            refusal_text("bash", &both, &Cause::Settings),
            "Shell commands and file writes are turned off in Quip's agent permissions. The user \
             can turn them on at any time with /permissions or in /settings, under Agent \
             permissions and coordination; bash then appears in your tool list."
        );
        assert_eq!(
            refusal_text("git_worktree", &both, &Cause::Assignment),
            "Shell commands and file writes are outside the permissions your parent gave you. \
             Ask your parent with agent_send if you need them."
        );
        assert_eq!(
            refusal_text("bash", &both, &Cause::Workspace),
            "This agent works in a read-only research workspace, so shell commands and file \
             writes are not available."
        );
        assert_eq!(
            refusal_text(
                "bash",
                &[
                    AgentCapability::FileRead,
                    AgentCapability::Shell,
                    AgentCapability::Spawn
                ],
                &Cause::Settings
            ),
            "Reading files, shell commands and starting sub-agents are turned off in Quip's agent \
             permissions. The user can turn them on at any time with /permissions or in /settings, \
             under Agent permissions and coordination; bash then appears in your tool list."
        );
    }

    /// A tool selection refusal names the chat's flags whenever they leave
    /// the tool out, else the settings key without which it would be
    /// selected, also for `load_skill`, which follows `read` and `bash`.
    #[test]
    fn selection_refusals_name_the_flags_or_the_settings_key() {
        use quip_types::{ContentBlock, ToolFlags};
        let strings = |entries: &[&str]| entries.iter().map(|entry| (*entry).to_owned()).collect();
        let exclude = |entries: &[&str]| ToolFlags {
            exclude: strings(entries),
            ..ToolFlags::default()
        };
        let settings = |default: Option<&[&str]>, exclude: &[&str]| ToolSettings {
            default: default.map(strings),
            exclude: strings(exclude),
        };
        let refusal = |settings: &ToolSettings, chain: &[Option<ToolFlags>], tool: &str| {
            tool_selection_refusal(tool, &ToolFilter::resolve(settings, chain)).map(|result| {
                assert!(result.is_error);
                let [ContentBlock::Text { text, .. }] = result.content.as_slice() else {
                    panic!("one text block");
                };
                assert_eq!(
                    result.structured_content["tool_selection_denied"]["tool"],
                    tool
                );
                assert_eq!(result.structured_content["not_started"], true);
                (
                    text.clone(),
                    result.structured_content["tool_selection_denied"]["source"].clone(),
                )
            })
        };
        let none = ToolSettings::default();
        assert_eq!(refusal(&none, &[], "bash"), None);
        assert_eq!(refusal(&none, &[Some(exclude(&["read"]))], "bash"), None);
        let chat = |tool: &str| {
            Some((
                format!("{tool} is not in this chat's tool selection (--tools)."),
                json!("chat"),
            ))
        };
        let by = |tool: &str, key: &str| {
            Some((
                format!("{tool} is turned off by {key} in Quip settings."),
                json!("settings"),
            ))
        };
        assert_eq!(
            refusal(&none, &[Some(exclude(&["bash"]))], "bash"),
            chat("bash")
        );
        // An ancestor's flags are the chat's selection too.
        let child = [None, Some(exclude(&["b*"]))];
        assert_eq!(refusal(&none, &child, "bash"), chat("bash"));
        let no_bash = settings(None, &["bash"]);
        assert_eq!(refusal(&no_bash, &[], "bash"), by("bash", "tools.exclude"));
        assert_eq!(
            refusal(&no_bash, &[Some(exclude(&["bash"]))], "bash"),
            chat("bash")
        );
        let only_read = settings(Some(&["read"]), &[]);
        assert_eq!(
            refusal(&only_read, &[], "bash"),
            by("bash", "tools.default")
        );
        let no_files = settings(None, &["read", "bash"]);
        assert_eq!(
            refusal(&no_files, &[], "load_skill"),
            by("load_skill", "tools.exclude")
        );
        let only_grep = settings(Some(&["grep"]), &[]);
        assert_eq!(
            refusal(&only_grep, &[], "load_skill"),
            by("load_skill", "tools.default")
        );
        // Both keys leave bash out, so turning on one alone would not be
        // enough: both are named.
        let read_without_bash = settings(Some(&["read"]), &["bash"]);
        assert_eq!(
            refusal(&read_without_bash, &[], "bash"),
            by("bash", "tools.default and tools.exclude")
        );
        // Only together do they leave load_skill out (default keeps bash,
        // exclude removes it); changing either one is enough.
        let bash_excluded = settings(Some(&["bash"]), &["bash"]);
        assert_eq!(
            refusal(&bash_excluded, &[], "load_skill"),
            by("load_skill", "tools.default and tools.exclude")
        );
        // The default alone leaves grep out; the exclusion of bash is beside
        // the point.
        assert_eq!(
            refusal(&read_without_bash, &[], "grep"),
            by("grep", "tools.default")
        );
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
