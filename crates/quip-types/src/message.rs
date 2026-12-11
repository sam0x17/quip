use crate::{NodeId, Revision};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    },
    /// The preview is for display only; context uses the complete verified body.
    TextBlob {
        source: BlobRef,
        preview: String,
        kind: TextBlobKind,
    },
    Thinking {
        text: String,
    },
    Image {
        source: BlobRef,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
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
        Self::Text { text: value.into() }
    }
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

/// Ordered sections preserve prompt replay order. None removes a section.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemPatch {
    pub sections: Vec<(String, Option<String>)>,
    pub text: Option<String>,
    pub tools_added: Vec<ToolDefinition>,
    pub tools_removed: Vec<String>,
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

/// What Quip adds to a compaction checkpoint beside the model's summary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointNotes {
    /// Facts the controller restates after the summary, such as the
    /// questions the session owes and awaits. They are written anew at each
    /// checkpoint and never summarized.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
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
