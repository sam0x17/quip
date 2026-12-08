use crate::*;
use serde::{Deserialize, Serialize};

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

    pub fn allows(self, requested: Self) -> bool {
        requested.files <= self.files
            && (!requested.shell || self.shell)
            && (!requested.browser || self.browser)
            && (!requested.spawn || self.spawn)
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
