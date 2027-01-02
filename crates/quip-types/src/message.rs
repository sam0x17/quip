use crate::{NodeId, Revision};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Largest complete executable skill body. Journal entries retain its blob reference.
pub const MAX_SKILL_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TEXT_BLOB_PREVIEW_BYTES: usize = 16 * 1024;

/// Recognize the four inline image formats accepted by Quip's model providers.
pub fn image_media_type(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if header.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextBlobKind {
    Text,
    Thinking,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub sha256: String,
    pub byte_length: u64,
    pub media_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
        /// Only in an assistant message: what the Responses output item
        /// that held the text carried besides it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_item"
        )]
        item: Option<Box<ItemTag>>,
    },
    /// The preview is for display only; context uses the complete verified body.
    TextBlob {
        source: BlobRef,
        preview: String,
        kind: TextBlobKind,
        /// Only with `kind = Thinking`: the seal of a long thinking block
        /// stored as a blob, which moves here with its text.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_seal"
        )]
        seal: Option<Box<ReasoningSeal>>,
        /// Only with `kind = Text` in an assistant message: the item tag of
        /// a long text block stored as a blob, which moves here with its
        /// text.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_item"
        )]
        item: Option<Box<ItemTag>>,
    },
    Thinking {
        text: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_seal"
        )]
        seal: Option<Box<ReasoningSeal>>,
    },
    Image {
        source: BlobRef,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
        /// What the Responses output item of the call carried besides it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_item"
        )]
        item: Option<Box<ItemTag>>,
    },
    Resource {
        source: BlobRef,
        description: String,
    },
    /// A deliberately loaded skill body, verified and expanded only for context.
    Skill {
        name: String,
        source_path: String,
        source: BlobRef,
    },
}

impl ContentBlock {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text {
            text: value.into(),
            item: None,
        }
    }

    /// A tool call without an item tag.
    pub fn tool_call(
        call_id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Self {
        Self::ToolCall {
            call_id: call_id.into(),
            name: name.into(),
            arguments,
            item: None,
        }
    }

    /// Readable reasoning without a seal, as local models produce it.
    pub fn thinking(value: impl Into<String>) -> Self {
        Self::Thinking {
            text: value.into(),
            seal: None,
        }
    }

    /// The reasoning seal this block carries, if any.
    pub fn seal(&self) -> Option<&ReasoningSeal> {
        match self {
            Self::Thinking { seal, .. } | Self::TextBlob { seal, .. } => seal.as_deref(),
            _ => None,
        }
    }

    /// The item tag this block carries, if any.
    pub fn item(&self) -> Option<&ItemTag> {
        match self {
            Self::Text { item, .. } | Self::TextBlob { item, .. } | Self::ToolCall { item, .. } => {
                item.as_deref()
            }
            _ => None,
        }
    }
}

/// What an OpenAI Responses output item carried besides its text or call,
/// kept so that a later request can send the item back as the API returned
/// it (EP §5.3.1): the item's id (`msg_…`, `fc_…`), which goes back only
/// with the reasoning item that led to it, and a message's `phase`, such as
/// `commentary` for a preamble or `final_answer`. Other providers never set
/// one, and every other target leaves it out.
///
/// A tag is optional history, like a seal: an older Quip ignores the field,
/// and a tag this build cannot read loads as none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemTag {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// The item as a Codex pipe received it, when Quip's own replay of the
    /// block would send it differently (CP §6.3). An older Quip ignores it,
    /// and one this build cannot read loads as none, keeping the id and
    /// phase.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_replay"
    )]
    pub replay: Option<Box<ItemReplay>>,
}

impl ItemTag {
    /// The tag, or `None` when it holds nothing.
    pub fn boxed(self) -> Option<Box<Self>> {
        (self.id.is_some() || self.phase.is_some() || self.replay.is_some()).then(|| Box::new(self))
    }

    /// Bytes the tag adds to its message, for storage bounds.
    pub fn byte_length(&self) -> usize {
        self.id.as_ref().map_or(0, String::len)
            + self.phase.as_ref().map_or(0, String::len)
            + self
                .replay
                .as_ref()
                .map_or(0, |replay| replay.byte_length())
    }
}

/// Largest [`ItemReplay::raw`] kept: a larger record is not kept, and the
/// block replays as Quip projects it.
pub const MAX_ITEM_REPLAY_BYTES: usize = 64 * 1024;

/// What a Codex pipe received for an output item that the block alone
/// doesn't hold (CP §6.3): the model-visible field exactly as the backend
/// sent it, such as a call's arguments with the model's own spacing or a
/// message's content parts with their annotations. Only the endpoint and
/// model that produced it replay it, as with a seal; every other target
/// projects the block as usual.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemReplay {
    /// The endpoint's key, as a seal's.
    pub endpoint: String,
    /// The wire model id that produced the item.
    pub model: String,
    /// The field as JSON text: a message's `content` array, or a call's
    /// `arguments` string.
    pub raw: String,
}

impl ItemReplay {
    pub fn byte_length(&self) -> usize {
        self.endpoint.len() + self.model.len() + self.raw.len()
    }
}

/// A replay record that does not decode loads as none.
fn lenient_replay<'de, D>(deserializer: D) -> Result<Option<Box<ItemReplay>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<ItemReplay>(value)
        .ok()
        .filter(|replay| replay.raw.len() <= MAX_ITEM_REPLAY_BYTES)
        .map(Box::new))
}

/// Largest seal kept with a thinking block, counted by
/// [`ReasoningSeal::byte_length`]: half a journal record, the most an
/// assistant message may hold. A larger seal is dropped and the block keeps
/// its readable text. Smaller seals are also dropped, largest first, while
/// their message is too large for its record.
pub const MAX_SEAL_PAYLOAD_BYTES: usize = 512 * 1024;

/// Opaque reasoning a provider returned with a thinking block, kept so that
/// the same provider can read it again in a later request. Only the family,
/// endpoint and model that produced a seal may receive it back; every other
/// target leaves it out, and a local model receives no sealed block at all.
/// Local models never produce one.
///
/// HTML exports leave seals out. Quip's own JSONL export copies the journal,
/// seals included, so a chat imported for the same account and endpoint can
/// still replay them.
///
/// A seal is optional history. An older Quip ignores the field. A seal this
/// build cannot read, such as one of a newer family, loads as
/// [`ReasoningSeal::unreadable`] instead of making its message unreadable;
/// its block keeps its text, and no target receives it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningSeal {
    pub family: SealFamily,
    /// The wire model id that produced the seal.
    pub model: String,
    /// The endpoint's key: 16 lowercase hex characters derived from the
    /// family and the endpoint URL, with no credential and no query.
    pub endpoint: String,
    pub kind: SealKind,
    /// Exactly as the provider sent it.
    pub payload: String,
    /// The provider's id for an OpenAI reasoning item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    /// OpenAI summary parts, kept for exact replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary: Vec<String>,
}

impl ReasoningSeal {
    /// Stands in for a stored seal this build cannot decode. Its block is
    /// still sealed, so no target receives it as readable reasoning, and it
    /// holds none of the original seal.
    pub fn unreadable() -> Self {
        Self {
            family: SealFamily::Unknown,
            model: String::new(),
            endpoint: String::new(),
            kind: SealKind::Unknown,
            payload: String::new(),
            item_id: None,
            summary: Vec::new(),
        }
    }

    /// Whether this build knows the seal's family and kind, which a provider
    /// needs before it can send the seal back.
    pub fn is_readable(&self) -> bool {
        self.family != SealFamily::Unknown && self.kind != SealKind::Unknown
    }

    /// Bytes the seal adds to its message, for storage bounds.
    pub fn byte_length(&self) -> usize {
        self.model.len()
            + self.endpoint.len()
            + self.payload.len()
            + self.item_id.as_ref().map_or(0, String::len)
            + self.summary.iter().map(String::len).sum::<usize>()
    }
}

impl fmt::Debug for ReasoningSeal {
    /// The payload is opaque and can be large, so only its start is shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown: String = self.payload.chars().take(16).collect();
        let payload = if shown.len() < self.payload.len() {
            format!("{shown}…")
        } else {
            shown
        };
        f.debug_struct("ReasoningSeal")
            .field("family", &self.family)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("kind", &self.kind)
            .field("payload", &payload)
            .field("item_id", &self.item_id)
            .field("summary_parts", &self.summary.len())
            .finish()
    }
}

/// The provider family whose API issued a seal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SealFamily {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai_responses")]
    OpenAiResponses,
    /// A seal this build cannot read; see [`ReasoningSeal::unreadable`].
    #[serde(rename = "unknown")]
    Unknown,
}

/// What a seal's payload holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SealKind {
    /// An Anthropic thinking block's signature.
    Signature,
    /// An Anthropic redacted thinking block's data.
    Redacted,
    /// An OpenAI reasoning item's encrypted content.
    Encrypted,
    /// A seal this build cannot read; see [`ReasoningSeal::unreadable`].
    Unknown,
}

/// A seal that does not decode, such as one of a family this build does not
/// know, loads as [`ReasoningSeal::unreadable`] rather than failing its whole
/// message. Its block stays sealed, so it is never taken for a local model's
/// own reasoning. A null seal is no seal.
fn lenient_seal<'de, D>(deserializer: D) -> Result<Option<Box<ReasoningSeal>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    let seal = serde_json::from_value::<ReasoningSeal>(value)
        .ok()
        .filter(ReasoningSeal::is_readable)
        .unwrap_or_else(ReasoningSeal::unreadable);
    Ok(Some(Box::new(seal)))
}

/// An item tag that does not decode, such as a newer build's, loads as none
/// rather than failing its whole message, and so does an empty one.
fn lenient_item<'de, D>(deserializer: D) -> Result<Option<Box<ItemTag>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<ItemTag>(value)
        .ok()
        .and_then(ItemTag::boxed))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Only the originating reply carries its settings and generation timings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<Box<crate::GenerationSample>>,
}

impl TokenUsage {
    /// The whole prompt, its cached part included. An OpenAI-compatible
    /// backend's prompt count, which a local model's reply records as
    /// `input`, already holds the cached part, and a stream cut short there
    /// can report the cache before the prompt. Claude and Codex replies
    /// ([`ExternalProviderId::of_model`](crate::ExternalProviderId::of_model))
    /// and session files keep it apart from `input` (`cache_apart`).
    pub fn prompt(&self, cache_apart: bool) -> u64 {
        let cache = self.cache_read.saturating_add(self.cache_write);
        if cache_apart {
            self.input.saturating_add(cache)
        } else {
            self.input.max(cache)
        }
    }

    /// Whether the usage of a reply from `model`, the model id the reply
    /// records, keeps the cached part of the prompt apart from `input`: a
    /// Claude or Codex reply's does ([`TokenUsage::prompt`]).
    pub fn cache_apart_for(model: Option<&str>) -> bool {
        model.is_some_and(|model| crate::ExternalProviderId::of_model(model).is_some())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

impl Message {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![ContentBlock::text(text)],
            tool_call_id: None,
            model: None,
            usage: None,
        }
    }
}

/// Recorded output from a shell command the user ran directly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserShellResult {
    pub command: String,
    pub output: String,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub exclude_from_context: bool,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// The system prompt section holding the user's global `SYSTEM.md`. While
/// present, its value replaces the patched `text` as the prompt's base text.
/// The colon keeps the name apart from every section Quip generates or imports.
pub const SYSTEM_OVERRIDE_SECTION: &str = "quip:system";

/// The largest system section a journal record holds as text. A longer
/// section is stored as a blob and the record holds its [`BlobRef`].
pub const MAX_INLINE_SECTION_BYTES: usize = 64 * 1024;

/// The largest system section stored as a blob. The custom prompt's section
/// holds the custom prompt, the global `APPEND_SYSTEM.md` and the project
/// instructions after them, and the first two may each be
/// [`MAX_SYSTEM_PROMPT_BYTES`](crate::MAX_SYSTEM_PROMPT_BYTES) long.
pub const MAX_SECTION_BLOB_BYTES: usize = 4 * 1024 * 1024;

/// The media type of a system section stored as a blob.
pub const SECTION_MEDIA_TYPE: &str = "text/plain; charset=utf-8";

/// A system section's value as a journal record holds it: the text itself,
/// written as a plain JSON string, or a reference to a blob that holds it,
/// written as `{"blob": {...}}`. Sections up to
/// [`MAX_INLINE_SECTION_BYTES`] are always text, so records without large
/// sections are unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SectionText {
    Inline(String),
    Blob { blob: BlobRef },
}

impl SectionText {
    /// The length of the text in bytes, also for a blob.
    pub fn byte_length(&self) -> u64 {
        match self {
            Self::Inline(text) => text.len() as u64,
            Self::Blob { blob } => blob.byte_length,
        }
    }

    /// The text, when the record holds it.
    pub fn as_inline(&self) -> Option<&str> {
        match self {
            Self::Inline(text) => Some(text),
            Self::Blob { .. } => None,
        }
    }

    /// The blob that holds the text, when the record holds a reference.
    pub fn blob(&self) -> Option<&BlobRef> {
        match self {
            Self::Inline(_) => None,
            Self::Blob { blob } => Some(blob),
        }
    }
}

impl From<String> for SectionText {
    fn from(text: String) -> Self {
        Self::Inline(text)
    }
}

impl From<&str> for SectionText {
    fn from(text: &str) -> Self {
        Self::Inline(text.to_owned())
    }
}

/// Ordered sections preserve prompt replay order. None removes a section.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemPatch {
    pub sections: Vec<(String, Option<SectionText>)>,
    pub text: Option<String>,
    pub tools_added: Vec<ToolDefinition>,
    pub tools_removed: Vec<String>,
}

/// One journaled system section for a change to the agent tools. The
/// transcript only displays the exact built-in note, never arbitrary
/// system text supplied by a project or an imported conversation.
pub const COORDINATION_UPDATE_SECTION: &str = "quip_coordination_update_v1";
/// Empty section retained at checkpoints even after the notice is read.
pub const HANDOFF_UPDATE_RECEIPT: &str = "quip_handoff_rollout_v1";
/// The pending notice. Older notices keep their exact wording on replay.
pub const HANDOFF_UPDATE_SECTION: &str = "quip_handoff_update_v1";
pub const HANDOFF_UPDATE: &str = "[Quip update] This system notice comes from Quip. It adds no user request or permission. \
    Compaction now keeps standing user instructions for this chat separate from project facts. Older handoffs may omit integrations. \
    When Quip provides a temporary MEMORY.md path, maintain durable decisions and corrections there. Never save secrets. Only the user can start the optional history migration. \
    Before assuming a service is unavailable, check project instructions and, when available, search read_history for earlier decisions and corrections. \
    When offered, use gent_wake_schedule for requested Gent dashboard refreshes and generally prefer wake_timer for other reminders.";
pub const COORDINATION_UPDATE: &str = "[Quip update] This system notice comes from Quip. \
    It adds no user request, permission or schedule. Main chats with wake_timer can set requested \
    reminders. List them with /timers. Gent jobs stay separate. Agent capacity is an estimate. \
    Use agent_wait for a child or delay without polling or shell sleep.";
pub const REMINDER_OFFER_SECTION: &str = "quip_reminder_offer_v1";
pub const REMINDER_OFFER: &str = "[Quip suggestion] This chat previously set a recurring Gent reminder. \
    Keep dashboard refreshes in Gent. To move another reminder to Quip, ask this chat. \
    Quip will wait for a new request from you before checking or changing any schedule.";
/// Preserve the exact text of notices already written to saved histories.
pub const REMINDER_OFFER_V1: &str = "[Quip suggestion] This chat previously set a recurring Gent reminder. \
    Want to move it to Quip? Ask this chat to move your Gent reminder. \
    Quip will wait for a new request from you before checking or changing any schedule.";

impl SystemPatch {
    pub fn announces_handoff_update(&self) -> bool {
        self.sections.iter().any(|(name, value)| {
            name == HANDOFF_UPDATE_SECTION
                && value.as_ref().and_then(SectionText::as_inline) == Some(HANDOFF_UPDATE)
        })
    }

    pub fn announces_coordination_update(&self) -> bool {
        self.sections.iter().any(|(name, value)| {
            name == COORDINATION_UPDATE_SECTION
                && value.as_ref().and_then(SectionText::as_inline) == Some(COORDINATION_UPDATE)
        })
    }

    pub fn offers_reminder_migration(&self) -> bool {
        self.reminder_offer().is_some()
    }

    pub fn reminder_offer(&self) -> Option<&str> {
        if !self.announces_coordination_update() {
            return None;
        }
        self.sections.iter().find_map(|(name, value)| {
            match (name.as_str(), value.as_ref()?.as_inline()?) {
                (REMINDER_OFFER_SECTION, text @ (REMINDER_OFFER | REMINDER_OFFER_V1)) => Some(text),
                _ => None,
            }
        })
    }
}

/// Context-neutral history retained when converting another session format.
/// The exact original record stays with the import's source provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ImportedMetadata {
    Model {
        provider: String,
        model: String,
    },
    Reasoning {
        level: String,
    },
    Name {
        name: Option<String>,
    },
    Label {
        target: NodeId,
        label: Option<String>,
    },
    Usage(TokenUsage),
    Custom {
        kind: String,
    },
    ExcludedShell,
    EmptyBranchSummary,
}

/// A pointer to a recent tool result on the same branch. Receipts must
/// still be looked up in the session journal. No arguments or output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointTool {
    pub call_id: String,
    pub name: String,
    pub result: NodeId,
}

/// Session-local pointers and the bounded, redacted note shown to the model.
/// Drop both when copying a conversation to a different session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointTools {
    pub calls: Vec<CheckpointTool>,
    pub text: String,
}

/// Display-only record of the change accepted in this checkpoint. No
/// observer-supplied prose or private notes are stored in this field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserverEdit {
    ShortenedSummary,
    FlaggedRequest,
}

/// The source of an unanswered delivery. A scheduled goal may provide its
/// own user-role objective, but its observer feedback always needs a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplySource {
    User,
    Observer,
}

/// What Quip adds to a compaction checkpoint beside the model's summary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointNotes {
    /// Shown on the timeline only when an edit survives final validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer_edit: Option<ObserverEdit>,
    /// Selected original user messages from the summarized prefix, oldest
    /// first. Kept separately so the summarizer can neither invent nor edit
    /// them. Older checkpoints have no such record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_turns: Vec<String>,
    /// Newest first. The retained tail already carries the other calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_tools: Option<CheckpointTools>,
    /// Facts the controller restates after the summary, such as the
    /// questions the session owes and awaits. They are written anew at each
    /// checkpoint and never summarized.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Native deferred reply notices covered by this checkpoint before the
    /// model could see them. Separate from both generated text and the
    /// ordinary mailbox recap, which has a different lifetime.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pending_replies: String,
    /// A native user message or actionable Observer note still awaits a
    /// visible reply. Only needed when the checkpoint covers the delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_due: Option<ReplySource>,
    /// A kept agent mail node too large to keep whole, which is shown as
    /// excerpts. `agent_mail_read` returns its messages in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpted_mail: Option<NodeId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum NodePayload {
    Message(Message),
    UserShell(UserShellResult),
    /// Visible diagnostic history; never projected into executable context.
    InterruptedAssistant {
        run_id: crate::RunId,
        content: Vec<ContentBlock>,
        model: Option<String>,
        usage: Option<TokenUsage>,
        reason: String,
        /// Opaque incomplete tool arguments and provider diagnostics.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        partial_response: Value,
        /// The model failure that ended this attempt. Older history omits it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<crate::AttemptFailure>,
    },
    SystemPatch(SystemPatch),
    ContextEdit {
        target: NodeId,
        replacement: Option<Vec<ContentBlock>>,
    },
    Compaction {
        summary: String,
        /// None retains no earlier nodes. The raw tree remains intact.
        first_kept: Option<NodeId>,
        source_revision: Revision,
        system_checkpoint: SystemPatch,
        /// What Quip adds beside the model's summary. Checkpoints written
        /// before it existed have none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        controller_notes: Option<CheckpointNotes>,
    },
    BranchSummary {
        from: NodeId,
        summary: String,
    },
    CustomMessage {
        kind: String,
        content: Vec<ContentBlock>,
        display: bool,
    },
    /// One delivered mailbox prefix captured by its recipient's turn.
    AgentMail {
        items: Vec<crate::AgentInboxItem>,
        /// Text that opens the mail of a one-turn answer run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        framing: Option<String>,
        /// Absent on format 1 nodes, which render as they always did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        envelope: Option<Box<crate::MailEnvelope>>,
    },
    ImportedMetadata(ImportedMetadata),
    /// Unknown imported entries are preserved; the importer decides if execution is safe.
    ImportedOpaque {
        source_format: String,
        original: Value,
    },
}

/// The `source_format` of an [`NodePayload::ImportedOpaque`] entry from a
/// version 3 session file. Journals keep the format's first name, so it is
/// written and read as it is and shown through [`source_format_name`].
pub const LEGACY_SOURCE_FORMAT: &str = "pi-v3";

/// The name a client shows for an imported entry's source format.
pub fn source_format_name(source_format: &str) -> &str {
    if source_format == LEGACY_SOURCE_FORMAT {
        "version 3 session"
    } else {
        source_format
    }
}

impl NodePayload {
    /// Excluded shell records appear in history but consume no provider context budget.
    pub fn is_excluded_user_shell(&self) -> bool {
        matches!(
            self,
            Self::UserShell(UserShellResult {
                exclude_from_context: true,
                ..
            })
        )
    }
}

/// Whether text contains something besides whitespace, controls and
/// invisible Unicode formatting or default-ignorable characters.
pub fn has_visible_text(text: &str) -> bool {
    text.chars().any(|c| {
        !c.is_whitespace()
            && !c.is_control()
            && c != '\u{2800}' // blank braille cell
            && !crate::tool_target::is_format(c)
            && !crate::protocol::is_default_ignorable(c)
    })
}
