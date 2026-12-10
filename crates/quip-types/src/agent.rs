use crate::*;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

/// A coordinated agent keeps its session identity across turns and restarts.
pub type AgentId = SessionId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentFileAccess {
    None,
    Read,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPermissions {
    pub files: AgentFileAccess,
    pub shell: bool,
    pub browser: bool,
    pub spawn: bool,
}

impl AgentPermissions {
    pub const FULL: Self = Self {
        files: AgentFileAccess::ReadWrite,
        shell: true,
        browser: true,
        spawn: true,
    };

    pub const RESEARCH: Self = Self {
        files: AgentFileAccess::Read,
        shell: false,
        browser: true,
        spawn: true,
    };

    pub fn intersect(self, limit: Self) -> Self {
        let files = self.files.min(limit.files);
        Self {
            files,
            shell: files == AgentFileAccess::ReadWrite && self.shell && limit.shell,
            browser: self.browser && limit.browser,
            spawn: self.spawn && limit.spawn,
        }
    }

    pub fn allows(self, requested: Self) -> bool {
        requested.files <= self.files
            && (!requested.shell || self.shell)
            && (!requested.browser || self.browser)
            && (!requested.spawn || self.spawn)
    }

    /// What these permissions leave out of full access, in words, such as
    /// `read files, no shell commands`, or `full access`.
    pub fn summary(self) -> String {
        let mut parts = Vec::new();
        match self.files {
            AgentFileAccess::None => parts.push("no file access"),
            AgentFileAccess::Read => parts.push("read files"),
            AgentFileAccess::ReadWrite => {}
        }
        for (allowed, off) in [
            (self.shell, "no shell commands"),
            (self.browser, "no browser tools"),
            (self.spawn, "no sub-agents"),
        ] {
            if !allowed {
                parts.push(off);
            }
        }
        if parts.is_empty() {
            "full access".into()
        } else {
            parts.join(", ")
        }
    }

    /// Files, the browser and sub-agents, without shell commands.
    pub const NO_SHELL: Self = Self {
        shell: false,
        ..Self::FULL
    };

    /// The presets `/permissions` and `quip settings permissions` set, by
    /// name. `read-only` is [`AgentPermissions::RESEARCH`].
    pub const PRESETS: [(&'static str, Self); 3] = [
        ("full", Self::FULL),
        ("no-shell", Self::NO_SHELL),
        ("read-only", Self::RESEARCH),
    ];

    /// The preset called `name`.
    pub fn preset(name: &str) -> Option<Self> {
        Self::PRESETS
            .iter()
            .find(|(preset, _)| *preset == name)
            .map(|(_, permissions)| *permissions)
    }

    /// The name of the preset these permissions equal, if any.
    pub fn preset_name(self) -> Option<&'static str> {
        Self::PRESETS
            .iter()
            .find(|(_, permissions)| *permissions == self)
            .map(|(name, _)| *name)
    }

    /// What the user should know after setting these permissions in place
    /// of `previous` (`None` when those could not be read), as sentences:
    /// that a narrowing stops no command already running, and that goals
    /// cannot verify the files they change without shell commands. Empty
    /// when there is nothing to add.
    pub fn change_notes(self, previous: Option<Self>) -> String {
        let narrowed = previous.map_or(self != Self::FULL, |previous| !self.allows(previous));
        let mut notes = Vec::new();
        if narrowed {
            notes.push("Commands already running are not stopped.");
        }
        if self.files == AgentFileAccess::ReadWrite && !self.shell {
            notes.push("Goals that change files need shell commands to verify them.");
        }
        notes.join(" ")
    }

    /// What the user should know after setting these permissions in place
    /// of `previous` in a settings file this build cannot read whole, for
    /// the reason `problem`: until it is fixed, Quip allows no more than the
    /// last file it read whole. `None` for a narrowing, which applies at
    /// once.
    pub fn unread_note(self, previous: Option<Self>, problem: &str) -> Option<String> {
        let narrowed = previous.is_some_and(|previous| previous != self && previous.allows(self));
        (!narrowed).then(|| {
            format!(
                "Until settings.toml is fixed ({problem}; quip doctor shows where), Quip allows no more than the last valid file did."
            )
        })
    }
}

/// The permissions a spawn asks for. A field left out keeps the spawner's
/// own, within the child's workspace, so a spawn that names only
/// `{"shell": false}` restricts the shell and nothing else. A complete
/// request reads and writes as [`AgentPermissions`] does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPermissionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<AgentFileAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<bool>,
}

impl AgentPermissionRequest {
    /// The permissions asked for, with each field left out taken from
    /// `limit`. A shell needs file writes, so a request for narrower file
    /// access that leaves the shell out gets none.
    pub fn within(self, limit: AgentPermissions) -> AgentPermissions {
        let files = self.files.unwrap_or(limit.files);
        AgentPermissions {
            files,
            shell: self
                .shell
                .unwrap_or(limit.shell && files == AgentFileAccess::ReadWrite),
            browser: self.browser.unwrap_or(limit.browser),
            spawn: self.spawn.unwrap_or(limit.spawn),
        }
    }

    /// The cap a spawn stores for this request: the request
    /// [`within`](Self::within) `limit`, except that a field that only
    /// repeats what `settings` already take away keeps `limit`'s value. The
    /// settings are never written into a cap, so a child whose request
    /// copied them still widens with them; only a restriction below the
    /// settings stays. A shell without file writes stays as asked, for the
    /// checks to refuse.
    pub fn cap(self, limit: AgentPermissions, settings: AgentPermissions) -> AgentPermissions {
        let requested = self.within(limit);
        if requested.shell && requested.files != AgentFileAccess::ReadWrite {
            return requested;
        }
        let live = limit.intersect(settings);
        let files = if requested.files == live.files {
            limit.files
        } else {
            requested.files
        };
        let repeated = |requested: bool, live: bool, limit: bool| !requested && !live && limit;
        AgentPermissions {
            files,
            shell: requested.shell
                || (repeated(requested.shell, live.shell, limit.shell)
                    && files == AgentFileAccess::ReadWrite),
            browser: requested.browser || repeated(requested.browser, live.browser, limit.browser),
            spawn: requested.spawn || repeated(requested.spawn, live.spawn, limit.spawn),
        }
    }

    /// Whether `cap` may be what a spawn stored for this request: it has
    /// each field the request names, or more where the request repeated
    /// the settings.
    pub fn admits(self, cap: AgentPermissions) -> bool {
        cap.allows(self.within(cap))
    }
}

impl From<AgentPermissions> for AgentPermissionRequest {
    fn from(permissions: AgentPermissions) -> Self {
        Self {
            files: Some(permissions.files),
            shell: Some(permissions.shell),
            browser: Some(permissions.browser),
            spawn: Some(permissions.spawn),
        }
    }
}

/// One thing the agent permissions allow or not, as a refusal names it.
/// Serialized as its [`key`](Self::key).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCapability {
    FileRead,
    FileWrite,
    /// The shell flag alone. Running a command also needs `FileWrite`.
    Shell,
    Browser,
    Spawn,
    /// MCP and extension tools, which need every permission.
    FullAccess,
}

impl AgentCapability {
    pub const fn key(self) -> &'static str {
        match self {
            Self::FileRead => "file_read",
            Self::FileWrite => "file_write",
            Self::Shell => "shell",
            Self::Browser => "browser",
            Self::Spawn => "spawn",
            Self::FullAccess => "full_access",
        }
    }

    /// What the capability lets an agent use, in a sentence's words.
    pub const fn label(self) -> &'static str {
        match self {
            Self::FileRead => "reading files",
            Self::FileWrite => "file writes",
            Self::Shell => "shell commands",
            Self::Browser => "browser tools",
            Self::Spawn => "sub-agents",
            Self::FullAccess => "MCP and extension tools",
        }
    }

    pub fn allowed_by(self, permissions: AgentPermissions) -> bool {
        match self {
            Self::FileRead => permissions.files >= AgentFileAccess::Read,
            Self::FileWrite => permissions.files == AgentFileAccess::ReadWrite,
            Self::Shell => permissions.shell,
            Self::Browser => permissions.browser,
            Self::Spawn => permissions.spawn,
            Self::FullAccess => permissions == AgentPermissions::FULL,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentWorkspace {
    Research,
    Shared,
    Worktree {
        directory: String,
        branch: String,
        base_commit: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Pending,
    Running,
    Waiting,
    Paused,
    Complete,
    Failed,
    Cancelled,
}

impl AgentState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCheck {
    pub command: String,
    pub exit_code: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentResult {
    pub summary: String,
    pub commit: Option<String>,
    pub diff: Option<BlobRef>,
    pub checks: Vec<AgentCheck>,
    pub changed_paths: Vec<String>,
    pub unresolved: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRecord {
    pub id: AgentId,
    pub parent_id: SessionId,
    pub root_id: SessionId,
    pub branch_id: BranchId,
    pub parent_goal: Option<GoalId>,
    pub depth: u16,
    pub objective: String,
    pub model: String,
    pub permissions: AgentPermissions,
    pub workspace: AgentWorkspace,
    pub state: AgentState,
    pub reason: Option<String>,
    pub result: Option<AgentResult>,
    pub revision: Revision,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

/// A bounded preview for interactive session lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCard {
    pub objective: String,
    pub state: AgentState,
    pub model: String,
    pub updated_at: TimestampMs,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgent {
    pub id: AgentId,
    pub parent_id: SessionId,
    pub branch_id: BranchId,
    pub parent_goal: Option<GoalId>,
    pub name: String,
    pub objective: String,
    pub model: Option<String>,
    pub permissions: AgentPermissions,
    pub workspace: AgentWorkspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMailOrigin {
    User,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMailContext {
    pub id: MailId,
    pub correlation_id: MailId,
    pub origin: AgentMailOrigin,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentMailEnvelope {
    pub item: MailItem,
    pub context: AgentMailContext,
}

/// Older mail positions have no coordinated-agent provenance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInboxItem {
    pub item: MailItem,
    pub context: Option<AgentMailContext>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AgentCommand {
    Spawn(Box<SpawnAgent>),
    Update {
        id: AgentId,
        expected_revision: Revision,
        state: AgentState,
        reason: Option<String>,
        result: Option<Box<AgentResult>>,
    },
    SendMail(Box<AgentMail>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentRequest {
    pub id: CommandId,
    pub command: AgentCommand,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum AgentCommandResult {
    Agent(Box<AgentRecord>),
    Mail(Box<AgentMailEnvelope>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentOutcome {
    pub command_id: CommandId,
    pub first_event: EventSequence,
    pub last_event: EventSequence,
    pub result: AgentCommandResult,
}

/// Workspace selection before the daemon resolves the checkout identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWorkspaceChoice {
    #[default]
    Worktree,
    Shared,
    Research,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSettings {
    pub max_fan_out: NonZeroU16,
    pub max_depth: NonZeroU16,
    pub permissions: AgentPermissions,
    pub default_workspace: AgentWorkspaceChoice,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            max_fan_out: NonZeroU16::new(4).unwrap(),
            max_depth: NonZeroU16::new(2).unwrap(),
            permissions: AgentPermissions::FULL,
            default_workspace: AgentWorkspaceChoice::Worktree,
        }
    }
}

impl AgentSettings {
    pub const MAX_FAN_OUT: u16 = 64;
    pub const MAX_DEPTH: u16 = 16;

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn valid(self) -> bool {
        self.max_fan_out.get() <= Self::MAX_FAN_OUT
            && self.max_depth.get() <= Self::MAX_DEPTH
            && (!self.permissions.shell || self.permissions.files == AgentFileAccess::ReadWrite)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpawnArgs {
    pub name: Option<String>,
    pub objective: String,
    pub model: Option<String>,
    pub workspace: Option<AgentWorkspaceChoice>,
    /// Left out, the child gets the spawner's own permissions within its
    /// workspace, and the settings limit it live like any agent.
    pub permissions: Option<AgentPermissionRequest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSendArgs {
    pub recipient: AgentId,
    pub kind: MailKind,
    pub body: String,
    pub reply_to: Option<MailId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<BlobRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentWait {
    Child { agent_id: AgentId },
    Answer { correlation_id: MailId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWorkspaceChangeKind {
    Integrate,
    Cleanup,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentWorkspaceChange {
    pub kind: AgentWorkspaceChangeKind,
    pub source_commit: String,
    pub target_branch: String,
    pub target_commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AgentUserCommand {
    Spawn(Box<AgentSpawnArgs>),
    Send(Box<AgentSendArgs>),
    Pause {
        agent_id: AgentId,
        expected_revision: Revision,
    },
    Resume {
        agent_id: AgentId,
        expected_revision: Revision,
    },
    Cancel {
        agent_id: AgentId,
        expected_revision: Revision,
    },
    Workspace {
        agent_id: AgentId,
        change: AgentWorkspaceChange,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentControlRequest {
    pub id: CommandId,
    pub session_id: SessionId,
    pub command: AgentUserCommand,
}
