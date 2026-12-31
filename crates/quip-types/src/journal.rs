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
    /// Written by the first environment refresh or directory override. A
    /// chat without one is at revision 1 with a source derived from its
    /// parent; see [`Session::environment_source`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SessionBinding>,
}

impl Session {
    /// 1 until the chat's environment is first refreshed.
    pub fn environment_revision(&self) -> u64 {
        self.binding
            .as_ref()
            .map_or(1, |binding| binding.environment_revision)
    }

    /// The stored source, or the one implied by how the chat was created: an
    /// agent child inherits its parent's snapshot, any other chat captured its own.
    pub fn environment_source(&self) -> EnvironmentSource {
        match (&self.binding, self.parent_id) {
            (Some(binding), _) => binding.environment_source.clone(),
            (None, Some(from)) => EnvironmentSource::Inherited { from },
            (None, None) => EnvironmentSource::Created,
        }
    }

    /// Where execution runs: the override chosen when the stored directory
    /// was missing, else the stored `cwd`. The stored `cwd` stays the chat's
    /// identity for listings, `continue` matching and exports.
    pub fn effective_cwd(&self) -> &str {
        self.binding
            .as_ref()
            .and_then(|binding| binding.cwd_override.as_deref())
            .unwrap_or(&self.cwd)
    }
}

/// The revision, time and source of a chat's environment snapshot, and the
/// directory that execution uses in place of a missing stored one. Holds no
/// environment names or values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBinding {
    /// 1 at capture; each refresh that rebinds this chat, its own or an
    /// ancestor's, adds 1.
    pub environment_revision: u64,
    pub environment_bound_at: TimestampMs,
    pub environment_source: EnvironmentSource,
    /// The "Continue in" choice: execution runs here while `cwd` stays the
    /// stored identity, so the next attach asks again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_override: Option<String>,
}

/// How a chat's current environment snapshot was bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnvironmentSource {
    /// Captured from the client that created the chat.
    Created,
    /// The first binding of an imported chat that had none.
    Imported,
    /// Replaced by an explicit refresh of this chat.
    Refreshed,
    /// Rebound by a refresh of an ancestor whose snapshot this chat shared.
    Inherited { from: SessionId },
    /// A source written by a newer build.
    #[serde(other)]
    Unknown,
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
    /// Observed thinking, tool execution or compaction time. Absent when
    /// unmeasured. Never projected into a model message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_ms: Option<u64>,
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
    /// Wall time at the start of this execution attempt. Explicit resume
    /// starts a new attempt. Waiting and model retries keep the same one.
    /// Absent on records from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_started_at: Option<TimestampMs>,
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

    /// The queue may be restored after a pause receipt, even if cleanup
    /// fenced the attempt once while the client was stopping children.
    pub fn matches_pause(&self, lease: RunLease) -> bool {
        self.id == lease.run_id
            && self.pause_requested
            && match self.state {
                RunState::Running | RunState::Waiting => self.epoch == lease.epoch,
                RunState::Paused | RunState::Blocked | RunState::Interrupted => {
                    lease.epoch.checked_add(1) == Some(self.epoch)
                }
                RunState::Cancelled | RunState::Completed => false,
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

/// Expand the native edit shorthand before dispatch or when checking the
/// index in a refusal recorded by an older build. Validation follows this step.
pub fn normalize_edit_arguments(mut arguments: Value) -> Value {
    let Some(object) = arguments.as_object_mut() else {
        return arguments;
    };
    if let Some(Value::String(encoded)) = object.get("edits")
        && let Ok(parsed) = serde_json::from_str::<Value>(encoded)
        && (parsed.is_array() || parsed.is_object())
    {
        object.insert("edits".into(), parsed);
    }
    if object.get("edits").is_some_and(Value::is_object) {
        let edit = object.remove("edits").expect("existing edit");
        object.insert("edits".into(), Value::Array(vec![edit]));
    }
    if object.get("oldText").is_some_and(Value::is_string)
        && object.get("newText").is_some_and(Value::is_string)
    {
        let old = object.remove("oldText").expect("existing old text");
        let new = object.remove("newText").expect("existing new text");
        let edits = object
            .entry("edits")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(edits) = edits.as_array_mut() {
            edits.push(serde_json::json!({"oldText":old,"newText":new}));
        }
    }
    arguments
}

/// Guidance shared by live edit refusals and recovered pre-write mismatches.
pub const EDIT_RETRY_GUIDANCE: &str = "No edits in this call were applied. Use read on the target file. Copy short, unique oldText exactly, including whitespace. Retry all needed edits against that same pre-edit version.";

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

/// Deliver steering first. At the end of a turn, both kinds can share
/// one transaction when both modes are [`QueueMode::All`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueDelivery {
    pub steering: QueueMode,
    pub follow_up: QueueMode,
    /// The most bytes of text a mid-turn [`QueueMode::All`] delivery appends: the
    /// longest run of queued inputs, oldest first, whose texts and attached
    /// text files fit, and always at least the first one, however long. An
    /// input with an image goes alone. The rest stay queued for the next
    /// delivery point. At the end of a turn, All takes the entire eligible
    /// batch, including images, in a single transaction.
    pub max_batch_bytes: u64,
}

impl QueueDelivery {
    pub fn new(modes: QueueModes, max_batch_bytes: u64) -> Self {
        Self {
            steering: modes.steering,
            follow_up: modes.follow_up,
            max_batch_bytes,
        }
    }

    /// The mode for one kind of queued input.
    pub fn mode(&self, kind: QueuedInputKind) -> QueueMode {
        match kind {
            QueuedInputKind::Steering => self.steering,
            QueuedInputKind::FollowUp => self.follow_up,
        }
    }
}

impl Default for QueueDelivery {
    /// One input at a time, as Quip delivered queued input before the modes.
    fn default() -> Self {
        Self::new(
            QueueModes {
                steering: QueueMode::OneAtATime,
                follow_up: QueueMode::OneAtATime,
            },
            u64::MAX,
        )
    }
}

/// The queue entry and blocked goal seen when reopening a saved chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedDraftId {
    pub goal_id: GoalId,
    pub input_id: NodeId,
}

/// A queue record keeps short strings as written by earlier builds.
/// Stored text uses a bounded preview for display. Only replies to an
/// editor carry restored text, encoded to bound JSON escaping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum QueuedBody {
    Inline(String),
    Stored {
        source: Box<BlobRef>,
        preview: String,
    },
    Restored {
        #[serde(with = "crate::protocol::prompt_text")]
        text_base64: String,
    },
}

impl From<String> for QueuedBody {
    fn from(value: String) -> Self {
        Self::Inline(value)
    }
}

impl From<&str> for QueuedBody {
    fn from(value: &str) -> Self {
        Self::Inline(value.to_owned())
    }
}

impl QueuedBody {
    pub fn preview(text: &str) -> String {
        text.chars().take(256).collect()
    }

    /// Never let a preview stand in for editable text.
    pub fn complete(&self) -> Option<&str> {
        match self {
            Self::Inline(text) | Self::Restored { text_base64: text } => Some(text),
            Self::Stored { .. } => None,
        }
    }

    pub fn byte_length(&self) -> u64 {
        match self {
            Self::Inline(text) | Self::Restored { text_base64: text } => text.len() as u64,
            Self::Stored { source, .. } => source.byte_length,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedInput {
    pub id: NodeId,
    pub kind: QueuedInputKind,
    /// Editable draft including the original template invocation and file labels.
    pub text: QueuedBody,
    /// Body frozen when the template was accepted into the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<QueuedBody>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<InputAttachment>,
}

impl QueuedInput {
    /// Deliver the frozen body and the original attachment references.
    /// The store verifies these before delivery. Restored text belongs
    /// in the editor and must be prepared again before submission.
    pub fn into_message(self) -> Option<Message> {
        let mut message = match self.expanded.unwrap_or(self.text) {
            QueuedBody::Inline(text) => Message::text(Role::User, text),
            QueuedBody::Stored { source, preview } => {
                let mut msg = Message::text(Role::User, "");
                msg.content = vec![ContentBlock::TextBlob {
                    source: *source,
                    preview,
                    kind: TextBlobKind::Text,
                    seal: None,
                    item: None,
                }];
                msg
            }
            QueuedBody::Restored { .. } => return None,
        };
        message
            .content
            .extend(self.attachments.iter().map(InputAttachment::block));
        Some(message)
    }

    /// True only when an editor can use the full original and frozen text.
    pub fn complete(&self) -> bool {
        self.text.complete().is_some()
            && self
                .expanded
                .as_ref()
                .is_none_or(|body| body.complete().is_some())
    }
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
                seal: None,
                item: None,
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
    /// Saved for automatic delivery when a shared checkout becomes available.
    #[serde(default, skip_serializing_if = "is_false")]
    pub waiting_for_workspace: bool,
    /// Stable identity for operations on the displayed message. Older
    /// daemons only supply the preview and kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<NodeId>,
    /// Only explicitly addressed follow-ups wait for a particular goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<GoalId>,
    pub kind: QueuedInputKind,
    pub preview: String,
    /// Up to four recent image attachments in message order. Older
    /// daemons send only the text preview. The bytes stay in blob storage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<BlobRef>,
    /// The stored observer receipt belongs to this input. Wording alone
    /// never identifies the speaker, including on older daemons.
    #[serde(default, skip_serializing_if = "is_false")]
    pub observer_reply: bool,
    /// Present once the message was answered during a tool call. An empty
    /// string means a later message in the batch carries their shared reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_during_tool: Option<String>,
}

impl QueuedInputPreview {
    /// Keep the local receipt and subsequent queue snapshots in the same order.
    pub fn recent_images(sources: impl DoubleEndedIterator<Item = BlobRef>) -> Vec<BlobRef> {
        let mut images: Vec<_> = sources
            .rev()
            .filter(|source| source.media_type.starts_with("image/"))
            .take(4)
            .collect();
        images.reverse();
        images
    }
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
    /// The chat's saved tool flags changed.
    ChatToolsChanged {
        record: ToolFlagRecord,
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
        /// Absent when an imported chat is bound offline, as before bindings
        /// had revisions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<SessionBinding>,
    },
    /// The stored directory or its override changed without a new snapshot.
    SessionDirectoryChanged {
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd_override: Option<String>,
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
    // Journals keep the event's first name.
    #[serde(rename = "pi_import_published")]
    LegacyImportPublished {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(parent_id: Option<SessionId>) -> Session {
        let id = SessionId::new();
        Session {
            id,
            root_id: parent_id.unwrap_or(id),
            parent_id,
            copied_from: None,
            cwd: "/project".into(),
            name: String::new(),
            environment: Some(EnvironmentId::new()),
            active_branch: BranchId::new(),
            metadata_revision: 0,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        }
    }

    #[test]
    fn records_without_a_binding_keep_their_shape_and_derive_one() {
        let root = chat(None);
        let value = serde_json::to_value(&root).unwrap();
        assert!(value.get("binding").is_none());
        assert_eq!(serde_json::from_value::<Session>(value).unwrap(), root);
        assert_eq!(root.environment_revision(), 1);
        assert_eq!(root.environment_source(), EnvironmentSource::Created);
        assert_eq!(root.effective_cwd(), "/project");
        let child = chat(Some(root.id));
        assert_eq!(
            child.environment_source(),
            EnvironmentSource::Inherited { from: root.id }
        );
    }

    #[test]
    fn a_stored_binding_wins_and_an_override_moves_execution_only() {
        let mut child = chat(Some(SessionId::new()));
        child.binding = Some(SessionBinding {
            environment_revision: 4,
            environment_bound_at: 9,
            environment_source: EnvironmentSource::Refreshed,
            cwd_override: Some("/elsewhere".into()),
        });
        assert_eq!(child.environment_revision(), 4);
        assert_eq!(child.environment_source(), EnvironmentSource::Refreshed);
        assert_eq!(child.effective_cwd(), "/elsewhere");
        assert_eq!(child.cwd, "/project");
        let value = serde_json::to_value(&child).unwrap();
        assert_eq!(
            value["binding"],
            serde_json::json!({
                "environment_revision": 4,
                "environment_bound_at": 9,
                "environment_source": {"kind": "refreshed"},
                "cwd_override": "/elsewhere",
            })
        );
        assert_eq!(serde_json::from_value::<Session>(value).unwrap(), child);
    }

    #[test]
    fn a_source_from_a_newer_build_reads_as_unknown() {
        let source: EnvironmentSource =
            serde_json::from_value(serde_json::json!({"kind": "rebound", "from": "x"})).unwrap();
        assert_eq!(source, EnvironmentSource::Unknown);
        let from = SessionId::new();
        let inherited = EnvironmentSource::Inherited { from };
        assert_eq!(
            serde_json::to_value(&inherited).unwrap(),
            serde_json::json!({"kind": "inherited", "from": from})
        );
    }
}
