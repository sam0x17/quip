use crate::*;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

/// A child's context is independent of its parent's window. Keep one
/// string shape so constrained model decoders need no union grammar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ContextRequest {
    #[default]
    Default,
    Full,
    Tokens(u64),
}

impl std::str::FromStr for ContextRequest {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "default" => Ok(Self::Default),
            "full" => Ok(Self::Full),
            count
                if (5..=7).contains(&count.len())
                    && !count.starts_with('0')
                    && count.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                Ok(Self::Tokens(
                    count.parse().expect("up to seven ASCII digits"),
                ))
            }
            _ => Err("context must be default, full or a token count of five to seven digits"),
        }
    }
}

impl TryFrom<String> for ContextRequest {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<ContextRequest> for String {
    fn from(request: ContextRequest) -> Self {
        match request {
            ContextRequest::Default => "default".into(),
            ContextRequest::Full => "full".into(),
            ContextRequest::Tokens(value) => value.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextGrant {
    /// The full window came from a fallback rather than a host measurement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
    pub requested: ContextRequest,
    /// A stopped engine sizes the window on the first request.
    pub window_tokens: Option<u64>,
}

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

/// The destination selected for an agent, alongside the canonical id and
/// effort in its chat preferences. Only public catalog labels are stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentModelRoute {
    Local {
        provider: String,
    },
    External {
        provider_id: ExternalProviderId,
        wire_model: String,
        endpoint_label: String,
        billing: Billing,
        via: Option<String>,
    },
}

impl From<&ChatModel> for AgentModelRoute {
    fn from(row: &ChatModel) -> Self {
        match &row.external {
            None => Self::Local {
                provider: row.provider.clone(),
            },
            Some(info) => Self::External {
                provider_id: info.provider_id,
                wire_model: info.wire_model.clone(),
                endpoint_label: info.endpoint_label.clone(),
                billing: info.billing,
                via: info.via.clone(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextGrant>,
    /// Descendants need their own model approval, even if they inherit
    /// this agent's model. A grant for one child cannot authorize a tree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_approval_required: bool,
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
    /// Why a paused agent is paused. A paused agent recorded before causes
    /// existed reads as paused by the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_cause: Option<PauseCause>,
}

impl AgentRecord {
    /// The cause of a paused agent's pause, or `None` when it is not paused.
    pub fn paused_by(&self) -> Option<PauseCause> {
        (self.state == AgentState::Paused).then(|| self.pause_cause.unwrap_or(PauseCause::User))
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextRequest>,
    /// Requested reasoning effort. `max` means the chosen model's highest level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The caller's explanation for this choice. It grants no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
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
    /// A sender outside Quip, through `quip deliver`. The sender's label is
    /// self-reported and grants no authority. The message is from and to the
    /// recipient's own chat; `AgentMailContext::external` names the sender.
    External,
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
    /// Quiet mail never starts a turn. It waits for the next model request.
    /// A timer's own turn must read its reminder before it can finish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet: bool,
    /// A local scheduler requested prompt delivery of this external message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scheduled_wake: bool,
    /// The run an external message joined or waited on at acceptance.
    /// A retry cannot transfer a scheduled wake to a different run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_run: Option<RunId>,
    /// An answer Quip took from its sender's final message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub captured: bool,
    /// The assignment event of a completed or failed child whose parent
    /// explicitly requested a reply. Moving its worktree changes the record revision
    /// but leaves this assignment intact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reopened_assignment: Option<EventSequence>,
    /// Source of an automatic answer, if recorded. Only the sender's own
    /// public text can be returned to the recipient of this exact mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_node: Option<NodeId>,
    /// For external mail: the sender outside Quip, its message id and
    /// whether it expects a reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalMail>,
}

/// A message from outside Quip as its recipient's mail records it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalMail {
    /// The sender's self-reported label, checked by
    /// [`check_external_label`].
    pub label: String,
    /// The sender's own id for the message; with the recipient chat it keys
    /// duplicate detection.
    pub message_id: uuid::Uuid,
    /// The sender asks for a reply, which goes back through the sender's own
    /// tools: `agent_send` cannot reach it.
    #[serde(default)]
    pub expects_reply: bool,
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
            scheduled_wake: false,
            external_run: None,
            captured: false,
            reopened_assignment: None,
            captured_node: None,
            external: None,
        }
    }
}

/// The answer run a message was sent from, and how many answer runs led to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentFrom {
    pub answer_run: RunId,
    pub chain: u8,
}

/// The longest reason an agent's record keeps for its state, in bytes, such
/// as the reason a parent gives for pausing its child.
pub const AGENT_REASON_BYTES: usize = 4_096;

/// The reason a requested pause records when its requester gave none.
pub const REQUESTED_PAUSE_REASON: &str = "requested pause";

/// The reason a cancellation records when its requester gave none.
pub const REQUESTED_CANCELLATION_REASON: &str = "requested cancellation";

/// Why an agent was paused, from the strongest to the weakest claim on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseCause {
    User,
    Parent,
    Ancestor,
    System,
    /// Its chat could not run: the working directory is missing or the
    /// environment snapshot cannot be used. Quip resumes it once its chat
    /// can run again; the user or its parent may resume it before that. A
    /// build that predates it reads it as `Unknown`, a pause by the user.
    Environment,
    #[serde(other)]
    Unknown,
}

impl PauseCause {
    /// How strong a claim the cause has: a new pause never lowers it. A cause
    /// this build does not know is treated as the user's.
    pub fn rank(self) -> u8 {
        match self {
            Self::User | Self::Unknown => 3,
            Self::Parent => 2,
            Self::System | Self::Environment => 1,
            Self::Ancestor => 0,
        }
    }

    /// The stronger of two causes.
    pub fn max(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    /// The run pause reason a boundary pause for this cause records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User | Self::Unknown => "user",
            Self::Parent => "parent",
            Self::Ancestor => "ancestor",
            Self::System => "system",
            Self::Environment => "environment",
        }
    }

    /// The cause a run pause reason names, if it names one.
    pub fn from_pause_reason(reason: &str) -> Option<Self> {
        match reason {
            "user" => Some(Self::User),
            "parent" => Some(Self::Parent),
            "ancestor" => Some(Self::Ancestor),
            "system" => Some(Self::System),
            "environment" => Some(Self::Environment),
            _ => None,
        }
    }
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
    /// Mail the sender's correspondent sent is held: the sender stopped in
    /// a state that waits for the user.
    Held {
        mail: Vec<MailId>,
        reason: HoldReason,
    },
    /// The user settled a tool call whose outcome was unknown.
    Reconciled {
        tool: ToolInvocationId,
        name: String,
        succeeded: bool,
    },
    /// The user, acting as the recipient, sent `mail` of `mail_kind` to
    /// `peer`. The notice quotes it, so the recipient knows what was said
    /// for it.
    UserActed {
        mail: MailId,
        mail_kind: MailKind,
        peer: SessionId,
    },
    /// The recipient's own wait timed out before it resolved.
    WaitTimedOut {
        wait: AgentWait,
    },
    /// `question` is unanswered while its asker and its recipient each wait
    /// for the other. `path` runs from the asker to the recipient. Notices 1
    /// and 2 go to the recipient; notice 3 tells the recipient's parent, or
    /// the user when the recipient is a root chat.
    Cycle {
        question: MailId,
        path: Vec<SessionId>,
        notice: u8,
    },
    /// `question`, asked at `asked_at`, is still unanswered while its asker
    /// waits. There are two reminders.
    Reminder {
        question: MailId,
        asked_at: TimestampMs,
        notice: u8,
    },
    /// A bounded observation from a running command. The byte offset
    /// after this observation distinguishes equal readings on later ticks.
    Monitor {
        job: JobId,
        offset: u64,
    },
    /// A detached shell command still running at the time of this notice.
    JobRunning {
        job: JobId,
        elapsed_minutes: u64,
    },
    /// A background command the recipient's `bash` call detached into
    /// ended. `exit_code` is `None` when it could not be observed, as after
    /// a restart. `tail` is a filtered preview, empty after reattachment.
    /// `output` references the captured bytes when stored separately.
    JobExited {
        job: JobId,
        exit_code: Option<i32>,
        timed_out: bool,
        killed_by_user: bool,
        tail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<BlobRef>,
    },
    /// A background command the recipient's `bash` call detached into could
    /// not be found after Quip restarted: its outcome is unknown.
    JobLost {
        job: JobId,
    },
    /// An event this build does not know.
    #[serde(other)]
    Unknown,
}

impl MailEvent {
    /// Notices that never start or continue a turn by themselves.
    pub fn quiet(&self) -> bool {
        matches!(self, Self::Reconciled { .. } | Self::UserActed { .. })
    }

    /// Notes a session gets about itself that start its turn, where its other
    /// notes to itself wait for a turn that starts for another reason.
    pub fn wakes_its_subject(&self) -> bool {
        matches!(
            self,
            Self::WaitTimedOut { .. }
                | Self::Monitor { .. }
                | Self::JobRunning { .. }
                | Self::JobExited { .. }
                | Self::JobLost { .. }
        )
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
        let guidance = if self.item.mail.kind == MailKind::Answer {
            " The answer was accepted. Do not repeat it. If your assignment is complete, finish now with a final message."
        } else {
            ""
        };
        match &self.delivery {
            Some(delivery) => format!("{}{guidance}\n{details}", delivery.text),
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
    /// The recipient's latest mail-started turn ended before it read its
    /// mail, so mail starts no turn for it until another turn starts.
    RecipientBroken { reason: String },
    /// The mail came from a chain of answer runs that reached its limit.
    ChainLimit,
    #[serde(other)]
    Unknown,
}

/// Which tools a one-turn answer run may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerTools {
    /// Read-only file tools and the agent read and mail tools.
    ReadAndMail,
    /// Only the agent read and mail tools; the agent's worktree is gone.
    MailOnly,
}

impl AnswerTools {
    /// Use the same list for the initial instructions and later refusals.
    pub fn description(self) -> &'static str {
        match self {
            Self::ReadAndMail => {
                "read, grep, find, ls, load_skill, read_history, agent_list, agent_result, agent_mail_read and agent_send (update, question, answer)"
            }
            Self::MailOnly => {
                "agent_send (update, question, answer), read_history, agent_list, agent_result and agent_mail_read"
            }
        }
    }
}

/// A one-turn run that lets a paused, finished or fenced agent read and
/// answer its mail without continuing its task, or a chat whose shared
/// directory is busy read and answer the mail that would start its turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerRun {
    /// The latest executor epoch of the answer, including after a restart.
    /// A later work turn can resume the same run under a different lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    /// How many answer runs led to this one, counting it.
    pub chain: u8,
    pub tools: AnswerTools,
    /// Model requests the run made; the executor bounds them.
    #[serde(default)]
    pub requests: u8,
    /// The state the run returns to when the answer run resumed a stopped
    /// run, or `None` when it began a new run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed: Option<RunReturn>,
    /// The end of the branch when the answer run began. Every node the
    /// answer run appends follows it, so its own final response is the one
    /// after it; `None` when the branch was empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<NodeId>,
    /// The run took the place of the work turn mail would have started,
    /// because a shared agent that changes files kept the chat's directory
    /// busy. When the run reads that mail and the user does not stop it, the
    /// chat gets the work turn once the directory is free.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
}

impl AnswerRun {
    /// The most answer runs one chain of mail starts.
    pub const CHAIN_LIMIT: u8 = 3;
    /// The most model requests one answer run makes.
    pub const REQUEST_LIMIT: u8 = 16;
}

/// Why the agent of a one-turn answer run is stopped, as the first sentence
/// of the run's framing states it. The store writes the framing from it and
/// the terminal reads it back to label the run, so the two cannot drift.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnswerCause {
    /// It finished its assignment, and failed when `failed`.
    Finished { failed: bool },
    /// It is paused: `why` says how, such as "paused by your parent".
    Paused { why: String },
    /// The chat's goal is blocked.
    GoalBlocked,
    /// The chat's directory is busy with other work: a shared agent that
    /// changes files works there alone, so the chat may only read and send
    /// mail until it is free.
    Busy,
}

impl AnswerCause {
    /// What follows the first sentence of an answer run's framing.
    const WOKEN: &'static str = " Quip woke you for one turn to read and answer the mail below.";

    /// The first sentence of the framing.
    pub fn sentence(&self) -> String {
        match self {
            Self::Finished { failed } => format!(
                "You finished your assignment ({}); your recorded result stays as it is.",
                if *failed { "failed" } else { "complete" }
            ),
            Self::Paused { why } => format!("You are {why}."),
            Self::GoalBlocked => {
                "Your goal is blocked; it stays blocked until its blocker is resolved.".into()
            }
            Self::Busy => {
                "Your working directory is busy with other work, and you can work there again once it is free.".into()
            }
        }
    }

    /// The framing that opens an answer run's mail: why the agent is
    /// stopped, that it answers in one turn, and `tools`, the tools it may
    /// use.
    pub fn framing(&self, tools: &str) -> String {
        self.framing_with(tools, None)
    }

    /// Like `framing`, with `note`, such as why the agent's parent paused
    /// it, after the sentence that says it answers in one turn.
    pub fn framing_with(&self, tools: &str, note: Option<&str>) -> String {
        let note = note.map(|note| format!(" {note}")).unwrap_or_default();
        format!(
            "{}{}{note} Do not continue your task. You can use {tools}. End your turn when you have replied.",
            self.sentence(),
            Self::WOKEN
        )
    }

    /// The cause `framing` states, when Quip wrote it.
    pub fn parse(framing: &str) -> Option<Self> {
        let (first, _) = framing.split_once(Self::WOKEN)?;
        if let Some(rest) = first.strip_prefix("You finished your assignment (") {
            return match rest.split_once(')')?.0 {
                "complete" => Some(Self::Finished { failed: false }),
                "failed" => Some(Self::Finished { failed: true }),
                _ => None,
            };
        }
        for cause in [Self::GoalBlocked, Self::Busy] {
            if first == cause.sentence() {
                return Some(cause);
            }
        }
        let why = first.strip_prefix("You are ")?.strip_suffix('.')?;
        Some(Self::Paused { why: why.into() })
    }

    /// The state the agent returns to once the run ends.
    pub fn returns_to(&self) -> &'static str {
        match self {
            Self::Finished { failed: false } => "complete",
            Self::Finished { failed: true } => "failed",
            Self::Paused { .. } => "paused",
            Self::GoalBlocked => "blocked",
            Self::Busy => "waiting for the directory",
        }
    }
}

/// The stopped state an answer run restores when it ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReturn {
    pub state: RunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    #[serde(default)]
    pub pause_requested: bool,
    /// The work run's final response before the answer run, which the
    /// answer run's own final response must not replace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_response: Option<NodeId>,
    /// The work run's automatic model-retry record. The answer run's own
    /// requests retry with a fresh budget, and the work run gets its record
    /// back when the answer run ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_retry: Option<ModelRetry>,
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
    /// The chat read its mail in a one-turn answer run while its shared
    /// directory was busy; this is the turn that mail would have started,
    /// now that the directory is free.
    DirectoryFree,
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
    /// When the message was accepted. Inbox reads fill it; mail nodes never
    /// carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<TimestampMs>,
    /// Where the message stands now. Inbox reads fill it; mail nodes never
    /// carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<MailState>,
}

impl AgentInboxItem {
    /// A quiet status Quip delivered to the chat about itself. A scheduled
    /// wake also uses this channel and still carries a task for the model.
    pub fn quiet_status(&self) -> Option<&MailEvent> {
        let mail = &self.item.mail;
        let context = self.context.as_ref()?;
        if mail.from == mail.to
            && mail.kind == MailKind::Status
            && context.origin == AgentMailOrigin::System
            && context.quiet
        {
            return context.event.as_ref();
        }
        None
    }

    /// A monitor sample saved for context that cannot wake its recipient.
    pub fn quiet_monitor_job(&self) -> Option<JobId> {
        match self.quiet_status()? {
            MailEvent::Monitor { job, .. } => Some(*job),
            _ => None,
        }
    }

    /// An item as a mail node records it: the message and its provenance.
    pub fn new(item: MailItem, context: Option<AgentMailContext>) -> Self {
        Self {
            item,
            context,
            accepted_at: None,
            state: None,
        }
    }
}

/// Where a message in a mailbox stands, as an inbox read reports it. A
/// message is unread until its recipient's model answers after reading it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailState {
    /// Unread. The recipient reads it before its next model request, or in
    /// the turn it starts.
    Pending,
    /// Unread. It starts no turn by itself; the recipient reads it at its
    /// next turn.
    Queued,
    /// Unread. It waits for a user action before any turn starts.
    Held { reason: HoldReason },
    /// Unread. A rate limit holds the turn it starts until `until`.
    Deferred { until: TimestampMs },
    /// A turn has it in context and its model has not answered yet.
    Staged,
    /// The recipient's model answered after reading it.
    Read,
    /// A question that has an answer.
    Answered { answer: MailId },
    /// Never read: its recipient was cancelled or its chat deleted first.
    Undelivered { cause: UndeliveredCause },
    #[serde(other)]
    Unknown,
}

impl MailState {
    /// Whether the message still waits for its recipient's model to read
    /// it. Mail that will never be read does not.
    pub fn unread(&self) -> bool {
        !matches!(
            self,
            Self::Read | Self::Answered { .. } | Self::Undelivered { .. } | Self::Unknown
        )
    }
}

/// Why accepted mail will never be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndeliveredCause {
    /// Its recipient agent was cancelled.
    Cancelled,
    /// Its recipient's chat was deleted.
    Deleted,
    #[serde(other)]
    Unknown,
}

/// Local generators that a root chat can offer to install.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Music,
}

impl MediaKind {
    pub fn question(self) -> &'static str {
        match self {
            Self::Image => {
                "Install Z-Image-Turbo and ComfyUI on the daemon host? Download 20.7 GB of weights plus Python and dependencies. Enable local generation on demand for full-access chats. It shares memory with your chat model."
            }
            Self::Music => {
                "Install ACE Music v1 Flash on the daemon host? Download about 13 GB of weights plus Python and dependencies. Enable local generation on demand for full-access chats. It shares memory with your chat model. Yes accepts the Community License and use policy at https://huggingface.co/ACE-Music/ACE-Music-V1-Flash/blob/24af681c6be59f85cca8213a898de2e0b854ea04/LICENSE"
            }
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Music => "music",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaReview {
    pub id: CommandId,
    pub kind: MediaKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProgress {
    pub kind: MediaKind,
    pub stage: String,
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// A single pending child model decision. It exists only while the
/// corresponding tool is waiting and is never added to the model prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildModelReview {
    pub id: CommandId,
    pub model: String,
    pub effort: String,
    pub endpoint: String,
    pub cost: String,
    pub task: String,
}

/// A direct child's current activity. Excludes messages, objectives and
/// tool arguments, which belong in the child's timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveAgent {
    pub agent_id: AgentId,
    /// Stable across phase changes, replaced on a new assignment. Older
    /// daemons lack this field and cannot accept a keyboard cancellation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_event: Option<EventSequence>,
    pub name: String,
    pub model: Option<String>,
    /// Selected local thinking level or provider effort, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// This child's context window in tokens, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    pub run_id: Option<RunId>,
    pub started_at_ms: TimestampMs,
    /// Start of the current uninterrupted model wait, independent of
    /// the run's age. Absent on older daemons and outside this phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_wait_started_at_ms: Option<TimestampMs>,
    pub phase: Option<TurnPhase>,
    pub state: AgentState,
}

/// Bounded summaries for the pending area. At most one activity entry
/// per direct child, up to the maximum permitted fan-out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_review: Option<MediaReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_progress: Option<MediaProgress>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_agents: Vec<ActiveAgent>,
    /// Recent decode throughput of this chat and its working children.
    /// Present only with a measured child. Overlaps count once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combined_milli_tokens_per_second: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_model_review: Option<ChildModelReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gent_secret: Option<Box<GentSecretReview>>,
    pub cursor: MailboxCursor,
    /// Unanswered questions this chat was asked, oldest first, at most
    /// [`MailboxSummary::LINES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<MailLine>,
    /// How many questions this chat owes answers to.
    #[serde(default)]
    pub open_questions: u32,
    /// Unread messages that are not questions, newest first, at most
    /// [`MailboxSummary::LINES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<MailLine>,
    /// How many messages this chat has not read.
    #[serde(default)]
    pub unread_count: u32,
    /// Why unread mail waits for the user, when it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<MailHold>,
    /// When a rate limit lets unread mail start a turn, when it holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<MailDeferral>,
    /// Messages the user wrote on this chat's edges in the last few minutes
    /// or still unread, newest first, with whether each was read. For a
    /// completed or failed assignment, only a question that reopens it
    /// stays beyond those few minutes while unread. Mail
    /// whose recipient was cancelled or deleted before reading it stays for
    /// the same few minutes after that, as not delivered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent: Vec<MailLine>,
    /// Total running background jobs in this chat, including those beyond
    /// the preview limit. Older daemons only report the previews.
    #[serde(default)]
    pub running_jobs: u32,
    /// The first queued goal while an ordinary chat still owns the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_goal: Option<GoalId>,
    /// Oldest first, up to the standard per-chat job limit. Monitors
    /// share that limit with other background commands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<BackgroundJob>,
    /// Timing for the oldest scheduled monitor, or the oldest stream.
    /// These jobs also count toward `running_jobs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<MonitorProgress>,
    /// Up to 120 pending readings in chronological order, including
    /// quiet observations awaiting the next conversation step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monitor_readings: Vec<MonitorReading>,
    /// The unclaimed timer of an idle root chat. A cancellation must name
    /// this exact invocation so a stale terminal cannot cancel a later wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer: Option<ToolInvocationId>,
    /// Named reminders independent of the current turn and its waits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wake_timers: Vec<WakeTimer>,
}

/// A live command monitor's timing, without its command, label or output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorProgress {
    pub job: JobId,
    /// All running monitors in this chat, including this one.
    pub count: u32,
    pub started_at: TimestampMs,
    pub timeout_at: TimestampMs,
    /// Streams have no scheduled interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_seconds: Option<u32>,
    /// The latest observation in recent mail, even if it needed no reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reading_at: Option<TimestampMs>,
}

/// A reading awaiting consumption. Its mail ID also identifies the
/// matching item once it reaches the saved conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorReading {
    pub id: MailId,
    pub job: JobId,
    pub offset: u64,
    pub body: String,
    pub accepted_at: TimestampMs,
}

/// One future prompt on the branch where the user requested it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeTimer {
    pub invocation: ToolInvocationId,
    pub name: String,
    pub prompt: String,
    pub next_at: TimestampMs,
    pub every_seconds: Option<u32>,
}

/// The native wake_timer tool never parks an active model turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum WakeTimerAction {
    Schedule {
        name: String,
        prompt: String,
        after_seconds: Option<u32>,
        every_seconds: Option<u32>,
    },
    List,
    Cancel {
        name: String,
    },
}

impl WakeTimerAction {
    pub fn validate(&self) -> Result<(), &'static str> {
        let name = match self {
            Self::Schedule {
                name,
                prompt,
                after_seconds,
                every_seconds,
            } => {
                if prompt.trim().is_empty() || prompt.len() > 4096 || prompt.contains('\0') {
                    return Err("Give the wake timer a prompt of 1 to 4096 bytes.");
                }
                if !matches!(
                    (after_seconds, every_seconds),
                    (Some(1..), None) | (None, Some(1..))
                ) {
                    return Err(
                        "Set exactly one positive delay in after_seconds or every_seconds.",
                    );
                }
                name
            }
            Self::List => return Ok(()),
            Self::Cancel { name } => name,
        };
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("Use 1 to 64 letters, digits, underscores or hyphens for the timer name.");
        }
        Ok(())
    }
}

impl MailboxSummary {
    /// The most lines of each kind of mail a summary carries.
    pub const LINES: usize = 2;
    /// The most characters of a message a line previews.
    pub const PREVIEW: usize = 96;
}

/// One message in a [`MailboxSummary`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailLine {
    pub id: MailId,
    pub kind: MailKind,
    pub origin: AgentMailOrigin,
    pub from: SessionId,
    pub from_name: String,
    pub to: SessionId,
    pub to_name: String,
    /// The start of the body on one line.
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<TimestampMs>,
    /// The recipient's model answered after reading it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read: bool,
    /// Why an unread message will never be read: its recipient was
    /// cancelled or its chat deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undelivered: Option<UndeliveredCause>,
    /// For a question: its asker waits for the answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
    /// For external mail: who sent it from outside Quip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalMail>,
}

/// Unread mail that waits for the user, and what would release it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailHold {
    pub reason: HoldReason,
    /// How many unread messages wait.
    pub messages: u32,
    /// For a tool call with an unknown outcome: its tool and the start of
    /// its command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Unread mail whose turn a rate limit holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailDeferral {
    pub until: TimestampMs,
    /// Who sent the mail that waits.
    pub senders: Vec<String>,
}

/// What a `bash` call that detached into a background job tells its model.
pub const JOB_DETACHED_NOTE: &str = "This is a background job. Its exit arrives automatically. \
    Use background_jobs if available to check running jobs. Reserve agent_result for child agents.";

/// Avoid disclosing whether an unknown ID belongs to a job in any chat.
pub const AGENT_RESULT_TARGET_HINT: &str = "Not read. agent_result needs a full child ID from agent_list. \
    For shell jobs, background_jobs lists running jobs when available. Exit notices arrive automatically.";

/// A tool process that keeps running in the background.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJob {
    pub id: JobId,
    /// The start of its command.
    pub label: String,
    pub started_at: TimestampMs,
    /// Live display only. Never included in the stored record or model input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_line: Option<String>,
    /// A bounded output window for the expanded terminal view.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_lines: Vec<String>,
}

/// A `bash` command that detached into a background job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: JobId,
    pub session_id: SessionId,
    pub run_id: RunId,
    pub tool_id: ToolInvocationId,
    pub command: String,
    /// The identity recorded when the command started, which a restarted
    /// daemon re-attaches by.
    pub process: ProcessIdentity,
    pub started_at: TimestampMs,
    /// When the call’s timeout stops it, or [Self::NO_TIMEOUT] for an unlimited job.
    pub timeout_at: TimestampMs,
    pub state: JobState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Captured output saved separately, possibly incomplete after interruption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<TimestampMs>,
}

impl JobRecord {
    /// The largest timestamp the existing SQLite integer column accepts.
    pub const NO_TIMEOUT: TimestampMs = i64::MAX as u64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Exited,
    /// The call's timeout stopped it.
    TimedOut,
    /// The user, a cancellation or a deletion stopped it.
    Killed,
    /// A restarted daemon could not find it: its outcome is unknown.
    Lost,
    #[serde(other)]
    Unknown,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::TimedOut => "timed_out",
            Self::Killed => "killed",
            Self::Lost => "lost",
            Self::Unknown => "unknown",
        }
    }
}

/// What `quip resume` shows beside a chat about its agent mail.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailBadges {
    /// Unread messages that wait for the user.
    #[serde(default)]
    pub held: u32,
    /// Questions this chat owes answers to.
    #[serde(default)]
    pub open_questions: u32,
    /// Unread messages whose turn a rate limit holds.
    #[serde(default)]
    pub deferred: u32,
    /// Turns that agent mail started since the user last wrote here.
    #[serde(default)]
    pub mail_turns: u32,
}

impl MailBadges {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// What a mail node of format 2 or 3 shows beside its messages: who they
/// are from, when they arrived and what the recipient owes and awaits. It is
/// captured when the node is staged, so the node's text never changes.
/// Nodes without it render as format 1. Format 3 names messages by the last
/// eight characters of their IDs, which are random; format 2 named them by
/// the first eight, which are the time an ID was made and are shared by IDs
/// made within about a minute.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailEnvelope {
    pub format: u8,
    pub staged_at: TimestampMs,
    /// The sessions the messages and obligations name, as the recipient
    /// sees them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parties: Vec<MailParty>,
    /// When each message was accepted, where that is known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted: Vec<MailTime>,
    /// Questions in this batch that were already answered when it was staged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answered: Vec<MailId>,
    /// Questions the recipient owes answers to, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owed: Vec<MailObligation>,
    /// Questions the recipient asked and still has no answer to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub awaited: Vec<MailObligation>,
    /// Which part of the recipient's run staged the batch. Nodes staged
    /// before it was recorded have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging: Option<MailStaging>,
}

impl MailEnvelope {
    pub const FORMAT: u8 = 3;
}

/// Which part of its recipient's run staged a mail node, so that a
/// transcript can tell the turns apart without guessing from its nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailStaging {
    /// A work run, before one of its model requests: the mail opens a turn
    /// when the run's earlier turn ended, and is read within it otherwise.
    Turn,
    /// A work run at its final boundary: the mail continues the turn whose
    /// final response comes before it, rather than starting one.
    FinalBoundary,
    /// A one-turn answer run.
    AnswerRun,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailParty {
    pub id: SessionId,
    pub name: String,
    pub relation: MailRelation,
}

/// How a mail recipient is related to a session its mail names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailRelation {
    /// The recipient itself.
    Own,
    Parent,
    Child,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailTime {
    pub mail: MailId,
    pub at: TimestampMs,
    /// Set when staging new mail. Older nodes retain their original time of day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<MailClock>,
}

/// The receiving host's clock at staging, with the offset that applied
/// when this message arrived. Replaying a node never consults the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailClock {
    pub offset_seconds: i32,
    pub twelve_hour: bool,
}

/// A question between the recipient and `peer`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailObligation {
    pub question: MailId,
    pub peer: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_at: Option<TimestampMs>,
    /// The asker waits for the answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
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
    /// A parent resumes a child it paused, reopens a finished child, or
    /// redirects a live one. A redirect supplies a new objective. A
    /// question reopens just one reply without replacing the result.
    FollowUp {
        id: AgentId,
        mail: Option<Box<AgentMail>>,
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
    /// A separate limit on the direct children of a root chat. Without
    /// a pin the active inference plan determines the limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_fan_out: Option<NonZeroU16>,
    pub max_depth: NonZeroU16,
    pub permissions: AgentPermissions,
    pub default_workspace: AgentWorkspaceChoice,
    /// Show a side-agent capacity hint unless the chat has its own preference.
    #[serde(skip_serializing_if = "crate::preferences::is_true")]
    pub encourage_side_agents: bool,
    /// Remind a chat while a background shell job is running. Zero disables
    /// periodic reminders without suppressing the job's exit notice.
    #[serde(skip_serializing_if = "AgentSettings::default_job_reminder")]
    pub job_reminder_minutes: u16,
    #[serde(skip_serializing_if = "AgentMailSettings::is_default")]
    pub mail: AgentMailSettings,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            max_fan_out: NonZeroU16::new(4).unwrap(),
            root_fan_out: None,
            max_depth: NonZeroU16::new(2).unwrap(),
            permissions: AgentPermissions::FULL,
            default_workspace: AgentWorkspaceChoice::Worktree,
            encourage_side_agents: true,
            job_reminder_minutes: Self::DEFAULT_JOB_REMINDER_MINUTES,
            mail: AgentMailSettings::default(),
        }
    }
}

/// How agent mail treats its recipients.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentMailSettings {
    pub paused_root: PausedRootMail,
}

impl AgentMailSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// What child mail does to a root chat the user paused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PausedRootMail {
    /// Hold it, visibly, until the user resumes the chat.
    #[default]
    Hold,
    /// Wake the chat for one turn to answer, leaving it paused.
    OneTurn,
}

impl AgentSettings {
    pub const MAX_FAN_OUT: u16 = 64;
    pub const MAX_DEPTH: u16 = 16;
    pub const DEFAULT_JOB_REMINDER_MINUTES: u16 = 30;

    fn default_job_reminder(minutes: &u16) -> bool {
        *minutes == Self::DEFAULT_JOB_REMINDER_MINUTES
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Allow a second set of children to work on tools while the first
    /// uses the model. Respect an explicitly reduced child limit.
    pub fn root_children(self, sequences: u32) -> NonZeroU16 {
        self.root_fan_out.unwrap_or_else(|| {
            if self.max_fan_out.get() < 4 {
                return self.max_fan_out;
            }
            let limit = u32::from(self.max_fan_out.get())
                .max(sequences.saturating_mul(2))
                .min(32);
            NonZeroU16::new(limit as u16).expect("at least four children")
        })
    }

    /// Bound the whole tree independently of its depth.
    pub fn root_descendants(sequences: u32) -> NonZeroU16 {
        let limit = sequences.saturating_mul(2).clamp(20, 64);
        NonZeroU16::new(limit as u16).expect("at least twenty descendants")
    }

    pub fn valid(self) -> bool {
        self.max_fan_out.get() <= Self::MAX_FAN_OUT
            && self
                .root_fan_out
                .is_none_or(|n| n.get() <= Self::MAX_FAN_OUT)
            && self.max_depth.get() <= Self::MAX_DEPTH
            && (!self.permissions.shell || self.permissions.files == AgentFileAccess::ReadWrite)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpawnArgs {
    /// Copy the parent's current chat notes once. Never link live notes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inherit_memory: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextRequest>,
    /// Requested reasoning effort. `max` means the chosen model's highest level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The caller's explanation for this choice. It grants no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub name: Option<String>,
    pub objective: String,
    pub model: Option<String>,
    pub workspace: Option<AgentWorkspaceChoice>,
    /// Left out, the child gets the spawner's own permissions within its
    /// workspace, and the settings limit it live like any agent.
    pub permissions: Option<AgentPermissionRequest>,
}

impl AgentSpawnArgs {
    pub const MAX_EFFORT_CHARS: usize = 32;
    pub const MAX_REASON_CHARS: usize = 500;
}

/// Check new spawn arguments before asking for approval or starting work.
/// These limits count Unicode characters, like JSON Schema's maxLength.
/// The selected model determines which effort levels are available.
pub fn validate_agent_model_options(
    effort: Option<&str>,
    reason: Option<&str>,
) -> Result<(), &'static str> {
    if effort.is_some_and(|value| {
        value.is_empty()
            || value.chars().count() > AgentSpawnArgs::MAX_EFFORT_CHARS
            || value.chars().any(|c| c.is_whitespace() || c.is_control())
    }) {
        return Err("Use one effort level of 1–32 characters, such as max.");
    }
    if reason.is_some_and(|value| {
        value.trim().is_empty()
            || value.chars().count() > AgentSpawnArgs::MAX_REASON_CHARS
            || value.chars().any(char::is_control)
    }) {
        return Err("Give a brief reason on one line of 1–500 characters.");
    }
    Ok(())
}

/// New calls record their mode before execution. Only legacy records omit
/// it, so the deserialization fallback must remain a resumable pause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentInterruptMode {
    #[default]
    Pause,
    Close,
}

impl AgentInterruptMode {
    pub fn state(self) -> AgentState {
        match self {
            Self::Pause => AgentState::Paused,
            Self::Close => AgentState::Cancelled,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentInterruptArgs {
    pub agent_id: AgentId,
    #[serde(default)]
    pub mode: AgentInterruptMode,
    #[serde(default)]
    pub reason: Option<String>,
}

impl AgentInterruptArgs {
    /// Dispatch and restart recovery must reconstruct the same command.
    pub fn into_update(self, expected_revision: Revision) -> AgentCommand {
        let fallback = match self.mode {
            AgentInterruptMode::Pause => REQUESTED_PAUSE_REASON,
            AgentInterruptMode::Close => REQUESTED_CANCELLATION_REASON,
        };
        AgentCommand::Update {
            id: self.agent_id,
            expected_revision,
            state: self.mode.state(),
            reason: Some(self.reason.unwrap_or_else(|| fallback.into())),
            result: None,
        }
    }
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

/// What an `agent_wait` call waits for. With `timeout_seconds`, the wait
/// also ends that long after it was registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentWait {
    /// A one-shot reminder. The first new input or waking event ends
    /// the wait early. Never reserve a shell process for the delay.
    Timer { timeout_seconds: u32 },
    Child {
        agent_id: AgentId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u32>,
    },
    Answer {
        correlation_id: MailId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u32>,
    },
}

impl AgentWait {
    /// The longest timeout a wait accepts: one day.
    pub const MAX_TIMEOUT_SECONDS: u32 = 86_400;

    pub fn timeout_seconds(&self) -> Option<u32> {
        match self {
            Self::Timer { timeout_seconds } => Some(*timeout_seconds),
            Self::Child {
                timeout_seconds, ..
            }
            | Self::Answer {
                timeout_seconds, ..
            } => *timeout_seconds,
        }
    }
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
    /// A response from the terminal that received this particular offer.
    DecideMedia {
        review: CommandId,
        allow: bool,
    },
    /// One terminal decision, valid only on a connection that displayed it.
    DecideModel {
        review: CommandId,
        allow: bool,
    },
    Spawn(Box<AgentSpawnArgs>),
    Send(Box<AgentSendArgs>),
    /// Pause at the agent's next boundary; `stop` aborts its turn now, as
    /// Esc does.
    Pause {
        agent_id: AgentId,
        expected_revision: Revision,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stop: bool,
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

/// File identity at the time of the native Gent registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GentFileStamp {
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

#[cfg(unix)]
impl From<std::fs::Metadata> for GentFileStamp {
    fn from(file: std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: file.dev(),
            inode: file.ino(),
            size: file.size(),
            changed: (file.ctime(), file.ctime_nsec()),
        }
    }
}

/// Local helper arguments from the authenticated native Gent binding.
/// These identify a request. The helper alone reads the submitted value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GentSecretLaunch {
    pub binary: GentFileStamp,
    pub executable: std::path::PathBuf,
    pub home: std::path::PathBuf,
    pub request_id: String,
    pub chat_id: String,
    pub registration_generation: u64,
    pub node_id: String,
    pub expires_at: u64,
}

/// Transient review for one native Gent request on its submitting connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GentSecretReview {
    pub id: CommandId,
    pub request_id: String,
    pub purpose: String,
    pub chat_id: String,
    pub node_id: String,
    pub node_name: String,
    pub registration_generation: u64,
    pub expires_at: u64,
    pub recipient: Option<String>,
    /// True only before a collector asks Gent to send to another chat.
    pub authorize: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GentSecretDecision {
    Allow,
    Open,
    Skip,
    /// Check status on the original connection, including after cancellation.
    Done,
}
