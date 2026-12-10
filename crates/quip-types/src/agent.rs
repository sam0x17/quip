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
    /// The journal event sequence when the current assignment began: at spawn,
    /// when a redirect reopened the finished child, and when the child read a
    /// redirect. Only `result` mail sent after it reports on this assignment.
    #[serde(default)]
    pub assignment_event: EventSequence,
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

/// Who wrote a message, on behalf of its `from` session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMailOrigin {
    /// The human, acting as the sender.
    User,
    /// The sender's model.
    Agent,
    /// Quip itself, reporting on the sender.
    System,
    /// An origin this build does not know.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMailContext {
    pub id: MailId,
    pub correlation_id: MailId,
    pub origin: AgentMailOrigin,
    /// What a `status` message reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<MailEvent>,
    /// Set on mail sent from a one-turn answer run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_from: Option<SentFrom>,
    /// Quiet mail never starts or continues a turn by itself; it is read at the
    /// recipient's next model request for another reason.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet: bool,
    /// An answer Quip took from its sender's final message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub captured: bool,
}

impl AgentMailContext {
    /// The context of an ordinary message, which correlates with itself
    /// unless it replies to earlier mail.
    pub fn new(id: MailId, correlation_id: MailId, origin: AgentMailOrigin) -> Self {
        Self {
            id,
            correlation_id,
            origin,
            event: None,
            sent_from: None,
            quiet: false,
            captured: false,
        }
    }
}

/// The answer run a message was sent from, and how many answer runs led to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentFrom {
    pub answer_run: RunId,
    pub chain: u8,
}

/// Why an agent was paused, from the strongest to the weakest claim on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseCause {
    User,
    Parent,
    Ancestor,
    System,
    #[serde(other)]
    Unknown,
}

/// What a `status` message reports about its sender.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailEvent {
    /// The sender finished its assignment. `result_mail` names the result
    /// message it sent, which the summary then does not repeat.
    Completed {
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_mail: Option<MailId>,
    },
    Failed {
        reason: String,
    },
    Cancelled {
        reason: String,
    },
    Paused {
        cause: PauseCause,
    },
    Resumed {
        by_user: bool,
    },
    /// Mail the recipient sent to the sender was never read, because the
    /// sender was cancelled or its chat deleted.
    Undelivered {
        recipient: SessionId,
        mail: Vec<MailId>,
        reason: String,
    },
    /// The user settled a tool call whose outcome was unknown.
    Reconciled {
        tool: ToolInvocationId,
        name: String,
        succeeded: bool,
    },
    /// An event this build does not know.
    #[serde(other)]
    Unknown,
}

impl MailEvent {
    /// Notices that never start or continue a turn by themselves.
    pub fn quiet(&self) -> bool {
        matches!(self, Self::Reconciled { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentMailEnvelope {
    pub item: MailItem,
    pub context: AgentMailContext,
    /// What acceptance decided for the message, as its sender was told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<MailDelivery>,
}

impl AgentMailEnvelope {
    /// The identity and mailbox position a sender's tool result records.
    pub fn receipt_details(&self) -> serde_json::Value {
        serde_json::json!([self.context, self.item.sequence])
    }

    /// The text of a sender's tool result: what its delivery decided, then
    /// the details.
    pub fn receipt_text(&self) -> String {
        let details = self.receipt_details().to_string();
        match &self.delivery {
            Some(delivery) => format!("{}\n{details}", delivery.text),
            None => details,
        }
    }
}

/// What accepting a message decided, and the sentence its sender reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailDelivery {
    pub decision: DeliveryDecision,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeliveryDecision {
    /// The recipient has a live turn and reads it before its next model
    /// request.
    Boundary,
    /// It starts a turn for the idle recipient.
    Wake,
    /// A rate limit holds that turn until `until`.
    Deferred { until: TimestampMs },
    /// It waits for a user action before any turn starts.
    Held { reason: HoldReason },
    /// It starts no turn by itself; the recipient reads it at its next turn.
    Queued,
    #[serde(other)]
    Unknown,
}

/// Why accepted mail waits for the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HoldReason {
    /// The engine is stopped or the daemon is not admitting work.
    EngineStopped,
    /// The recipient chat is paused by the user.
    UserPaused,
    /// The recipient chat waits for the user to reconcile a tool call.
    UnknownEffect,
    /// The recipient chat's turn is blocked.
    Blocked { reason: String },
    /// The recipient chat's turn was interrupted and waits to be resumed.
    Interrupted,
    #[serde(other)]
    Unknown,
}

/// Why a coordinated turn started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentTurnTrigger {
    Initial,
    ChildrenSettled,
    /// Unread mail woke the session. `mail` is the first message that did.
    Mailbox {
        sequence: MailSequence,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mail: Option<MailId>,
    },
    WaitResolved {
        wait: AgentWait,
    },
    /// An agent kept waiting for answers whose recipients can no longer reply.
    AnswerWaitEnded {
        questions: Vec<MailId>,
    },
    /// The session read this question and waits on its asker, which waits for
    /// the answer, so neither would run again. It is woken once to answer.
    AnswerOwed {
        question: MailId,
    },
}

/// A coordinated turn's kind: ordinary work, or a one-turn answer run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTurnKind {
    Work,
    Answer,
    #[serde(other)]
    Unknown,
}

/// What started a run that Quip started for an agent or a woken chat, rather
/// than for a user prompt. No user message is appended for such a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOrigin {
    pub trigger: AgentTurnTrigger,
    pub kind: AgentTurnKind,
    /// Whether unread mail started the turn.
    pub mail_started: bool,
    /// The sender of the first message that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<TimestampMs>,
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
    /// Reset the update-only exchange count on the edge between this child
    /// and its parent.
    Wake {
        id: AgentId,
    },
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
    pub permissions: Option<AgentPermissions>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSendArgs {
    /// Required unless `reply_to` names the message this replies to, whose
    /// other participant is then the recipient.
    #[serde(default)]
    pub recipient: Option<AgentId>,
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
    /// Let update and status mail on the edge with this child start turns
    /// again after an exchange of update-only turns stopped them.
    Wake {
        agent_id: AgentId,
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
