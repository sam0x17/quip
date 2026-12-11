use crate::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub root_id: SessionId,
    pub parent_id: Option<SessionId>,
    /// History copied into this independent chat. This does not link agent lifecycles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_from: Option<SessionCopySource>,
    pub cwd: String,
    pub name: String,
    pub environment: Option<EnvironmentId>,
    pub active_branch: BranchId,
    pub metadata_revision: Revision,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
    pub archived: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCopySource {
    pub session_id: SessionId,
    pub head: Option<NodeId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    pub id: BranchId,
    pub session_id: SessionId,
    pub head: Option<NodeId>,
    pub context_revision: Revision,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConversationNode {
    pub id: NodeId,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub parent: Option<NodeId>,
    pub payload: NodePayload,
    pub created_at: TimestampMs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLease {
    pub run_id: RunId,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Waiting,
    Paused,
    Blocked,
    Interrupted,
    Completed,
    Cancelled,
}

impl RunState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub epoch: u64,
    pub state: RunState,
    pub reason: Option<String>,
    /// Durable user intent; execution cleanup fences the epoch separately.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pause_requested: bool,
    /// A deliberate runtime stop keeps its reason through cleanup and recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    /// The latest final response this run appended: an assistant message
    /// without tool calls. An executor that resumes with this node at the end
    /// of its context checks the run's final boundary instead of replying to
    /// itself again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_response: Option<NodeId>,
    /// Automatic retry state of the pending model request. Older journals and
    /// clients omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_retry: Option<ModelRetry>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Run {
    pub fn lease(&self) -> RunLease {
        RunLease {
            run_id: self.id,
            epoch: self.epoch,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    ReadOnly,
    Mutating,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    Prepared,
    Started,
    Settled,
    OutcomeUnknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_identity: String,
    pub boot_identity: String,
    pub process_group: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    /// Exit/timeout/cancellation details and other machine-readable evidence.
    /// These values are journaled without being injected into model context.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub structured_content: Value,
}

impl ToolOutcome {
    /// Machine-readable evidence remains on the outcome, outside model context.
    pub fn message(&self, call_id: String) -> Message {
        let mut content = Vec::new();
        if self.is_error {
            content.push(ContentBlock::text("Tool reported an error:\n"));
        }
        content.extend(self.content.clone());
        Message {
            role: Role::Tool,
            content,
            tool_call_id: Some(call_id),
            model: None,
            usage: None,
        }
    }

    /// Whether this is the refusal of a call decided before it started,
    /// marked `"not_started": true`. Only such an outcome settles a prepared
    /// invocation, which never reached the dispatch boundary.
    pub fn not_started(&self) -> bool {
        self.is_error && self.structured_content.get(NOT_STARTED) == Some(&Value::Bool(true))
    }
}

/// The structured-content key that marks a refusal decided before the call
/// started.
pub const NOT_STARTED: &str = "not_started";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub id: ToolInvocationId,
    pub run_id: RunId,
    pub session_id: SessionId,
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub effect: EffectKind,
    pub state: ToolState,
    pub process: Option<ProcessIdentity>,
    pub outcome: Option<ToolOutcome>,
    /// The atomically appended conversation result, if one has been recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_node_id: Option<NodeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailKind {
    Update,
    Question,
    Answer,
    Redirect,
    Result,
    /// A notice Quip sends on behalf of its sender about the sender's state,
    /// such as a child completing. Models cannot send it.
    Status,
    /// A kind this build does not know, from a newer journal or peer.
    #[serde(other)]
    Unknown,
}

impl MailKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Question => "question",
            Self::Answer => "answer",
            Self::Redirect => "redirect",
            Self::Result => "result",
            Self::Status => "status",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentMail {
    pub id: MailId,
    pub from: SessionId,
    pub to: SessionId,
    pub reply_to: Option<MailId>,
    pub kind: MailKind,
    pub body: String,
    #[serde(default)]
    pub attachments: Vec<BlobRef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MailItem {
    pub sequence: MailSequence,
    pub mail: AgentMail,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxCursor {
    pub accepted: MailSequence,
    pub delivered: MailSequence,
    pub consumed: MailSequence,
    /// Consumed mail that a model response has followed. Only coordinated
    /// agent journals record it; elsewhere it stays 0.
    #[serde(default)]
    pub read: MailSequence,
}

/// A captured contiguous batch. New arrivals after `through` remain unread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailConsumption {
    pub expected_consumed: MailSequence,
    pub through: MailSequence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedInputKind {
    Steering,
    FollowUp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedInput {
    pub id: NodeId,
    pub kind: QueuedInputKind,
    /// Editable draft including the original template invocation and file labels.
    pub text: String,
    /// Body frozen when the template was accepted into the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<InputAttachment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputAttachment {
    /// The visible editor text identifying this attachment.
    pub label: String,
    pub source: BlobRef,
}

impl InputAttachment {
    /// Keep an edited filename from selecting an attachment whose path is only a prefix.
    pub fn selected_by(&self, text: &str) -> bool {
        text.match_indices(&self.label).any(|(index, label)| {
            let before = text[..index].chars().next_back();
            let after = text[index + label.len()..].chars().next();
            before.is_none_or(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '('))
                && after.is_none_or(Self::ends_label)
        })
    }

    pub fn starts(&self, text: &str) -> bool {
        text.strip_prefix(&self.label)
            .is_some_and(|rest| rest.chars().next().is_none_or(Self::ends_label))
    }

    fn ends_label(ch: char) -> bool {
        ch.is_whitespace() || matches!(ch, '"' | '\'' | ')')
    }

    pub fn block(&self) -> ContentBlock {
        if self.source.media_type == "text/plain" {
            ContentBlock::TextBlob {
                source: self.source.clone(),
                preview: self.label.clone(),
                kind: TextBlobKind::Text,
            }
        } else {
            ContentBlock::Image {
                source: self.source.clone(),
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedInputPreview {
    pub kind: QueuedInputKind,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JournalEvent {
    pub version: u32,
    pub sequence: EventSequence,
    pub recorded_at: TimestampMs,
    pub session_id: SessionId,
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Event {
    AgentChanged(Box<AgentRecord>),
    AgentMailLinked(AgentMailContext),
    GoalChanged(GoalRevision),
    SessionCreated(Session),
    ChatModelsChanged {
        preferences: ChatModelPreferences,
    },
    SessionRenamed {
        name: String,
        metadata_revision: Revision,
    },
    SessionArchived {
        metadata_revision: Revision,
    },
    SessionUnarchived {
        metadata_revision: Revision,
    },
    SessionEnvironmentBound {
        environment: EnvironmentId,
        cwd: String,
        metadata_revision: Revision,
    },
    BranchCreated(Branch),
    BranchSelected {
        branch_id: BranchId,
        metadata_revision: Revision,
    },
    NodeAppended {
        node: ConversationNode,
        context_revision: Revision,
    },
    PiImportPublished {
        revision: Revision,
        source_sha256: String,
        format_version: u32,
        reopened_branch: BranchId,
        entry_count: u64,
        created_nodes: u64,
        read_only: bool,
    },
    /// A Claude Code session or Codex rollout became a new chat. Nothing in
    /// it was executed.
    ForeignImportPublished {
        source_id: String,
        revision: Revision,
        agent: crate::ExternalAgent,
        external_session_id: String,
        consumed_sha256: String,
        entry_count: u64,
        checkpoint: Option<NodeId>,
        read_only: bool,
    },
    /// A native export became a new chat. Nothing in it was executed.
    SessionImported {
        sha256: String,
        format_version: u32,
        branches: u64,
        nodes: u64,
    },
    RunChanged(Run),
    InputQueueChanged {
        branch_id: BranchId,
    },
    ToolChanged(ToolInvocation),
    MailAccepted(MailItem),
    MailDelivered {
        through: MailSequence,
    },
    MailConsumed {
        through: MailSequence,
    },
}
