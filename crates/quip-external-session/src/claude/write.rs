//! Rendering a Claude Code session file from typed entries.
//!
//! [`render`] is pure: it reads no environment, clock or file, and the same
//! header and entries always give the same bytes. Every varying input (the
//! session id, the start time, the seed that line ids are derived from) is
//! in [`SessionHeader`]. Entries are validated before any byte is returned,
//! and a [`WriteError`] names the entry and block index, never content.
//!
//! The output is one linear chain: an optional `custom-title` line, then one
//! line per entry, each `parentUuid` naming the line before. A session may
//! open with a compact pair (a `compact_boundary` and the summary user line
//! that follows it), the shape Claude Code itself leaves after compacting.
//! Claude Code sends the summary as user content, so the first message after
//! it may be either a user or an assistant entry.
//!
//! Interchange exports use only text blocks. The structured blocks (tool
//! calls and results, signed thinking, images), the attachment lines that
//! may open a session and [`SingleText::Block`] are here so a model
//! transport that resumes a temporary session can use the same writer.
//!
//! A text block that is empty or only whitespace is refused wherever it
//! would be written, inside a tool result too: Claude Code drops such blocks
//! or rewrites the message, so the file and the request built from it would
//! disagree. A tool result's one text written as a string may be empty,
//! which Claude Code sends unchanged. An assistant entry that holds only
//! thinking is refused for the same reason: Claude Code drops the turn and
//! merges the user entries around it.

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use uuid::Uuid;

use crate::civil::format_rfc3339_ms;

/// Everything about a session that is not an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHeader {
    pub session_id: Uuid,
    /// The absolute folder recorded on every chain line.
    pub cwd: String,
    /// `claude --version`, when known.
    pub version: Option<String>,
    pub git_branch: Option<String>,
    pub entrypoint: Entrypoint,
    /// How a user entry or tool result holding one text is written.
    pub single_text: SingleText,
    /// Written as a `custom-title` line.
    pub title: Option<String>,
    /// Milliseconds after the Unix epoch. Chain line `n` (from 1) is stamped
    /// `started_at_ms + n`.
    pub started_at_ms: i64,
    pub ids: LineIds,
}

/// The `entrypoint` recorded on each line. Claude Code's session picker
/// lists `cli` sessions; it hides `sdk-cli` ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entrypoint {
    Cli,
    SdkCli,
}

impl Entrypoint {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::SdkCli => "sdk-cli",
        }
    }
}

/// How a user entry, or a tool result, that holds exactly one text is
/// written. Any other content is a block list either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SingleText {
    /// As a JSON string, the way Claude Code records a typed prompt.
    #[default]
    String,
    /// As a list holding one text block, so every user message and every
    /// tool result is a block list. Claude Code sends content as the file
    /// holds it, so a transport whose requests carry block lists needs this
    /// for a resumed request to match the one that first carried the
    /// message.
    Block,
}

/// Where line uuids and message ids come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineIds {
    /// Hashed from the namespace, the seed and the line's position, so the
    /// same inputs give the same ids.
    Derived { namespace: Uuid, seed: [u8; 32] },
    /// Drawn at random for each render.
    Random,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    User(Vec<UserBlock>),
    Assistant {
        /// Defaults to `msg_quip_<base32>` derived like the line uuid.
        message_id: Option<String>,
        /// Written only when given: a resumed session keeps the model it
        /// records.
        model: Option<String>,
        content: Vec<AssistantBlock>,
        stop_reason: StopReason,
        /// Defaults to zeros.
        usage: Option<Usage>,
    },
    /// A `system`/`compact_boundary` line with `parentUuid: null`. Only the
    /// first entry may be one, and a summary must follow it.
    CompactBoundary {
        pre_tokens: u64,
    },
    /// A user line with `isCompactSummary` and `isVisibleInTranscriptOnly`.
    CompactSummary {
        text: String,
    },
    /// A `type:"attachment"` line. Attachments may only open a session,
    /// before its first message, and so never come with a compact pair.
    Attachment(AttachmentLine),
}

/// An attachment line. Claude Code joins the rendered text of the
/// attachment lines that open a session into one system message after the
/// first user message, and compares each object with what it would compute
/// itself, adding a notice of the change when they differ.
#[derive(Clone, Debug, PartialEq)]
pub struct AttachmentLine {
    /// The `attachment` object, written as given. It must be a JSON object;
    /// the writer reads nothing in it.
    pub object: Value,
    /// Written as `rendered: [{"content": …}]` with `renderedRole:
    /// "system"`. It must say something: an empty `<system-reminder>`
    /// wrapper moves into the first user message, and a blank one turns that
    /// message into a block list.
    pub rendered: String,
}

const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";

impl AttachmentLine {
    /// An attachment whose rendered content is `text` in Claude Code's
    /// `<system-reminder>` wrapper, the way Claude Code writes its own.
    pub fn reminder(object: Value, text: &str) -> Self {
        Self {
            object,
            rendered: format!("{REMINDER_OPEN}\n{text}\n{REMINDER_CLOSE}"),
        }
    }

    /// Empty, only whitespace, or a `<system-reminder>` wrapper holding
    /// only whitespace.
    fn says_nothing(&self) -> bool {
        let trimmed = self.rendered.trim();
        trimmed
            .strip_prefix(REMINDER_OPEN)
            .and_then(|rest| rest.strip_suffix(REMINDER_CLOSE))
            .unwrap_or(trimmed)
            .trim()
            .is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserBlock {
    Text(String),
    Image {
        media_type: ImageMediaType,
        base64: String,
    },
    /// Results lead their entry, answering the previous entry's calls in
    /// call order.
    ToolResult {
        tool_use_id: String,
        content: Vec<ToolResultContent>,
        is_error: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolResultContent {
    Text(String),
    Image {
        media_type: ImageMediaType,
        base64: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageMediaType {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageMediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime {
            "image/png" => Some(Self::Png),
            "image/jpeg" => Some(Self::Jpeg),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AssistantBlock {
    Text(String),
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
}

impl StopReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::MaxTokens => "max_tokens",
            Self::StopSequence => "stop_sequence",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// A rendered session, ready for [`crate::fs::create_new`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedSession {
    pub bytes: Vec<u8>,
    pub session_id: Uuid,
    /// `<session id>.jsonl`.
    pub file_name: String,
    /// The last chain line's uuid.
    pub leaf_uuid: Uuid,
    /// Lines written, the title line included.
    pub lines: usize,
    /// Each entry's line uuid, one per entry in entry order, attachments
    /// included. With two or more entries, `entry_uuids[len - 2]` names the
    /// line before the last, where `--resume-session-at` cuts a session
    /// whose last entry is also sent as the next request.
    pub entry_uuids: Vec<Uuid>,
}

/// Why entries cannot be written. Indexes count from 0; none of the
/// variants holds transcript content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// No user or assistant entry.
    NoMessages,
    /// The header's folder is empty or not absolute.
    CwdNotAbsolute,
    /// A compact boundary anywhere but the first entry.
    MisplacedBoundary { entry: usize },
    /// A compact boundary not followed by a compact summary.
    BoundaryWithoutSummary { entry: usize },
    /// A compact summary that does not directly follow a compact boundary.
    SummaryWithoutBoundary { entry: usize },
    /// The first message is not a user entry (after a compact pair, either
    /// role may come first).
    FirstMessageNotUser { entry: usize },
    /// Two user or two assistant entries in a row.
    NotAlternating { entry: usize },
    /// An entry with no blocks.
    EmptyEntry { entry: usize },
    /// An assistant entry with no text or tool call, only thinking or
    /// redacted thinking. Claude Code drops such a turn and merges its
    /// neighbours.
    ThinkingOnly { entry: usize },
    /// A text block, or a summary, that is empty or only whitespace. For a
    /// text inside a tool result, `block` is the tool result's index.
    EmptyText { entry: usize, block: usize },
    /// An image with no data.
    EmptyImage { entry: usize, block: usize },
    /// A thinking block with an empty signature, or redacted thinking with
    /// no data. The API can't verify it, and on that error Claude Code
    /// strips every thinking block and sends the request again unseen.
    UnsignedThinking { entry: usize, block: usize },
    /// An id that does not match `^[A-Za-z0-9_-]{1,128}$`.
    BadId { entry: usize, block: usize },
    /// A tool call id used twice in the session.
    DuplicateToolUseId { entry: usize, block: usize },
    /// A tool call with an empty name.
    EmptyToolName { entry: usize, block: usize },
    /// A tool call whose input is not a JSON object.
    ToolInputNotObject { entry: usize, block: usize },
    /// A tool call that the next entry does not answer, at its call order.
    UnansweredToolUse { entry: usize, block: usize },
    /// A result that answers no call of the previous entry, or answers it
    /// out of call order.
    ResultWithoutCall { entry: usize, block: usize },
    /// A result after a text or image block of the same entry.
    ResultNotLeading { entry: usize, block: usize },
    /// An attachment after a message or a compact line.
    MisplacedAttachment { entry: usize },
    /// An attachment whose rendered text says nothing.
    EmptyAttachment { entry: usize },
    /// An attachment whose object is not a JSON object.
    AttachmentNotObject { entry: usize },
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NoMessages => f.write_str("the session has no user or assistant entry"),
            Self::CwdNotAbsolute => f.write_str("the session folder is not an absolute path"),
            Self::MisplacedBoundary { entry } => {
                write!(
                    f,
                    "entry {entry}: a compact boundary can only be the first entry"
                )
            }
            Self::BoundaryWithoutSummary { entry } => {
                write!(
                    f,
                    "entry {entry}: a compact boundary must be followed by a summary"
                )
            }
            Self::SummaryWithoutBoundary { entry } => {
                write!(
                    f,
                    "entry {entry}: a compact summary must follow a compact boundary"
                )
            }
            Self::FirstMessageNotUser { entry } => {
                write!(f, "entry {entry}: the first message must be a user entry")
            }
            Self::NotAlternating { entry } => {
                write!(
                    f,
                    "entry {entry}: user and assistant entries must alternate"
                )
            }
            Self::EmptyEntry { entry } => write!(f, "entry {entry}: no content blocks"),
            Self::ThinkingOnly { entry } => write!(
                f,
                "entry {entry}: an assistant entry needs a text or a tool call, not only thinking"
            ),
            Self::EmptyText { entry, block } => {
                write!(f, "entry {entry}, block {block}: empty text")
            }
            Self::EmptyImage { entry, block } => {
                write!(f, "entry {entry}, block {block}: empty image data")
            }
            Self::UnsignedThinking { entry, block } => write!(
                f,
                "entry {entry}, block {block}: thinking needs its signature, redacted thinking its data"
            ),
            Self::BadId { entry, block } => write!(
                f,
                "entry {entry}, block {block}: an id must be 1 to 128 letters, digits, '_' or '-'"
            ),
            Self::DuplicateToolUseId { entry, block } => {
                write!(
                    f,
                    "entry {entry}, block {block}: a tool call id is used twice"
                )
            }
            Self::EmptyToolName { entry, block } => {
                write!(f, "entry {entry}, block {block}: a tool call has no name")
            }
            Self::ToolInputNotObject { entry, block } => {
                write!(
                    f,
                    "entry {entry}, block {block}: tool input must be a JSON object"
                )
            }
            Self::UnansweredToolUse { entry, block } => write!(
                f,
                "entry {entry}, block {block}: the next entry does not answer this tool call in order"
            ),
            Self::ResultWithoutCall { entry, block } => write!(
                f,
                "entry {entry}, block {block}: a tool result answers no call of the previous entry in order"
            ),
            Self::ResultNotLeading { entry, block } => write!(
                f,
                "entry {entry}, block {block}: tool results must come before other blocks"
            ),
            Self::MisplacedAttachment { entry } => write!(
                f,
                "entry {entry}: attachments can only come before the first message"
            ),
            Self::EmptyAttachment { entry } => {
                write!(f, "entry {entry}: an attachment has no rendered text")
            }
            Self::AttachmentNotObject { entry } => {
                write!(f, "entry {entry}: an attachment must be a JSON object")
            }
        }
    }
}

impl std::error::Error for WriteError {}

/// The session id and line ids of an export, derived from `key` (such as a
/// command id) so that repeating the export renders the same bytes. The
/// session id is a version 4 UUID from `sha256("claude-session" ‖ key)`;
/// line uuids and message ids hash `sha256("claude-line" ‖ key)` with each
/// line's position.
pub fn derived_identity(key: &[u8]) -> (Uuid, LineIds) {
    let session: [u8; 32] = Sha256::new()
        .chain_update(b"claude-session")
        .chain_update(key)
        .finalize()
        .into();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&session[..16]);
    let session_id = uuid::Builder::from_random_bytes(bytes).into_uuid();
    let seed: [u8; 32] = Sha256::new()
        .chain_update(b"claude-line")
        .chain_update(key)
        .finalize()
        .into();
    (
        session_id,
        LineIds::Derived {
            namespace: session_id,
            seed,
        },
    )
}

/// Whether `id` matches `^[A-Za-z0-9_-]{1,128}$`, the pattern for tool call
/// and message ids.
pub fn is_valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Validates the entries and renders the session.
pub fn render(header: &SessionHeader, entries: &[Entry]) -> Result<RenderedSession, WriteError> {
    validate(header, entries)?;
    let ids = Ids::new(header.ids);
    let session_id = header.session_id.to_string();
    let mut bytes = Vec::new();
    let mut lines = 0;
    if let Some(title) = &header.title {
        push_line(
            &mut bytes,
            &TitleLine {
                kind: "custom-title",
                session_id: &session_id,
                custom_title: title,
            },
        );
        lines += 1;
    }
    let mut parent: Option<Uuid> = None;
    let mut entry_uuids = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let ordinal = index as u64;
        let uuid = ids.line(ordinal);
        let uuid_text = uuid.to_string();
        let parent_text = match entry {
            Entry::CompactBoundary { .. } => None,
            _ => parent.map(|parent| parent.to_string()),
        };
        let mut line = ChainLine {
            kind: "user",
            subtype: None,
            content: None,
            is_meta: None,
            level: None,
            compact_metadata: None,
            is_compact_summary: None,
            is_visible_in_transcript_only: None,
            attachment: None,
            rendered: None,
            rendered_role: None,
            uuid: &uuid_text,
            parent_uuid: parent_text.as_deref(),
            session_id: &session_id,
            timestamp: format_rfc3339_ms(header.started_at_ms.saturating_add(index as i64 + 1)),
            cwd: &header.cwd,
            git_branch: header.git_branch.as_deref(),
            version: header.version.as_deref(),
            entrypoint: header.entrypoint.as_str(),
            user_type: "external",
            is_sidechain: false,
            message: None,
        };
        match entry {
            Entry::CompactBoundary { pre_tokens } => {
                line.kind = "system";
                line.subtype = Some("compact_boundary");
                line.content = Some("Conversation compacted");
                line.is_meta = Some(false);
                line.level = Some("info");
                line.compact_metadata = Some(CompactMetadata {
                    trigger: "manual",
                    pre_tokens: *pre_tokens,
                });
            }
            Entry::CompactSummary { text } => {
                line.is_compact_summary = Some(true);
                line.is_visible_in_transcript_only = Some(true);
                line.message = Some(Message::User {
                    role: "user",
                    content: UserContent::Text(text),
                });
            }
            Entry::User(blocks) => {
                line.message = Some(Message::User {
                    role: "user",
                    content: user_content(blocks, header.single_text),
                });
            }
            Entry::Attachment(attachment) => {
                line.kind = "attachment";
                line.attachment = Some(&attachment.object);
                line.rendered = Some([RenderedPart {
                    content: &attachment.rendered,
                }]);
                line.rendered_role = Some("system");
            }
            Entry::Assistant {
                message_id,
                model,
                content,
                stop_reason,
                usage,
            } => {
                line.kind = "assistant";
                line.message = Some(Message::Assistant {
                    id: message_id.clone().unwrap_or_else(|| ids.message(ordinal)),
                    kind: "message",
                    role: "assistant",
                    model: model.as_deref(),
                    content: content.iter().map(assistant_block).collect(),
                    stop_reason: stop_reason.as_str(),
                    usage: usage.unwrap_or_default(),
                });
            }
        }
        push_line(&mut bytes, &line);
        lines += 1;
        parent = Some(uuid);
        entry_uuids.push(uuid);
    }
    Ok(RenderedSession {
        bytes,
        session_id: header.session_id,
        file_name: format!("{session_id}.jsonl"),
        leaf_uuid: parent.unwrap_or(header.session_id),
        lines,
        entry_uuids,
    })
}

fn validate(header: &SessionHeader, entries: &[Entry]) -> Result<(), WriteError> {
    if header.cwd.is_empty() || !header.cwd.starts_with('/') {
        return Err(WriteError::CwdNotAbsolute);
    }
    // Attachments open the session; one anywhere else is refused below.
    let attachments = entries
        .iter()
        .take_while(|entry| matches!(entry, Entry::Attachment(_)))
        .count();
    for (entry, item) in entries[..attachments].iter().enumerate() {
        let Entry::Attachment(attachment) = item else {
            unreachable!()
        };
        if !attachment.object.is_object() {
            return Err(WriteError::AttachmentNotObject { entry });
        }
        if attachment.says_nothing() {
            return Err(WriteError::EmptyAttachment { entry });
        }
    }
    let mut start = attachments;
    let mut compacted = false;
    if let Some(Entry::CompactBoundary { .. }) = entries.first() {
        match entries.get(1) {
            Some(Entry::CompactSummary { text }) => {
                if text.trim().is_empty() {
                    return Err(WriteError::EmptyText { entry: 1, block: 0 });
                }
            }
            _ => return Err(WriteError::BoundaryWithoutSummary { entry: 0 }),
        }
        start = 2;
        compacted = true;
    }
    let mut previous_user = None::<bool>;
    let mut seen_calls: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut open_calls: Option<(usize, Vec<(usize, &str)>)> = None;
    for (entry, item) in entries.iter().enumerate().skip(start) {
        let user = match item {
            Entry::Attachment(_) => return Err(WriteError::MisplacedAttachment { entry }),
            Entry::CompactBoundary { .. } => return Err(WriteError::MisplacedBoundary { entry }),
            Entry::CompactSummary { .. } => {
                return Err(WriteError::SummaryWithoutBoundary { entry });
            }
            Entry::User(_) => true,
            Entry::Assistant { .. } => false,
        };
        match previous_user {
            // The compact summary is user content, so a session that opens
            // with the compact pair may continue with either role.
            None if !user && !compacted => {
                return Err(WriteError::FirstMessageNotUser { entry });
            }
            Some(previous) if previous == user => {
                return Err(WriteError::NotAlternating { entry });
            }
            _ => {}
        }
        previous_user = Some(user);
        match item {
            Entry::User(blocks) => {
                if blocks.is_empty() {
                    return Err(WriteError::EmptyEntry { entry });
                }
                let expected = open_calls
                    .take()
                    .map(|(_, calls)| calls)
                    .unwrap_or_default();
                let mut answered = 0;
                let mut leading = true;
                for (block, content) in blocks.iter().enumerate() {
                    match content {
                        UserBlock::Text(text) => {
                            leading = false;
                            if text.trim().is_empty() {
                                return Err(WriteError::EmptyText { entry, block });
                            }
                        }
                        UserBlock::Image { base64, .. } => {
                            leading = false;
                            if base64.is_empty() {
                                return Err(WriteError::EmptyImage { entry, block });
                            }
                        }
                        UserBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            if !leading {
                                return Err(WriteError::ResultNotLeading { entry, block });
                            }
                            if !is_valid_id(tool_use_id) {
                                return Err(WriteError::BadId { entry, block });
                            }
                            if expected.get(answered).map(|(_, id)| *id) != Some(tool_use_id) {
                                return Err(WriteError::ResultWithoutCall { entry, block });
                            }
                            answered += 1;
                            // One text written as a string is not a block.
                            let as_blocks =
                                content.len() > 1 || header.single_text == SingleText::Block;
                            for part in content {
                                match part {
                                    ToolResultContent::Text(text) => {
                                        if as_blocks && text.trim().is_empty() {
                                            return Err(WriteError::EmptyText { entry, block });
                                        }
                                    }
                                    ToolResultContent::Image { base64, .. } => {
                                        if base64.is_empty() {
                                            return Err(WriteError::EmptyImage { entry, block });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some((block, _)) = expected.get(answered) {
                    return Err(WriteError::UnansweredToolUse {
                        entry: entry - 1,
                        block: *block,
                    });
                }
            }
            Entry::Assistant {
                message_id,
                content,
                ..
            } => {
                if content.is_empty() {
                    return Err(WriteError::EmptyEntry { entry });
                }
                if let Some(id) = message_id
                    && !is_valid_id(id)
                {
                    return Err(WriteError::BadId { entry, block: 0 });
                }
                let mut open = Vec::new();
                for (block, content) in content.iter().enumerate() {
                    match content {
                        AssistantBlock::Text(text) => {
                            if text.trim().is_empty() {
                                return Err(WriteError::EmptyText { entry, block });
                            }
                        }
                        AssistantBlock::Thinking { signature, .. } => {
                            if signature.is_empty() {
                                return Err(WriteError::UnsignedThinking { entry, block });
                            }
                        }
                        AssistantBlock::RedactedThinking { data } => {
                            if data.is_empty() {
                                return Err(WriteError::UnsignedThinking { entry, block });
                            }
                        }
                        AssistantBlock::ToolUse { id, name, input } => {
                            if !is_valid_id(id) {
                                return Err(WriteError::BadId { entry, block });
                            }
                            if !seen_calls.insert(id) {
                                return Err(WriteError::DuplicateToolUseId { entry, block });
                            }
                            if name.is_empty() {
                                return Err(WriteError::EmptyToolName { entry, block });
                            }
                            if !input.is_object() {
                                return Err(WriteError::ToolInputNotObject { entry, block });
                            }
                            open.push((block, id.as_str()));
                        }
                    }
                }
                let answers = content.iter().any(|block| {
                    matches!(
                        block,
                        AssistantBlock::Text(_) | AssistantBlock::ToolUse { .. }
                    )
                });
                if !answers {
                    return Err(WriteError::ThinkingOnly { entry });
                }
                if !open.is_empty() {
                    open_calls = Some((entry, open));
                }
            }
            Entry::CompactBoundary { .. } | Entry::CompactSummary { .. } | Entry::Attachment(_) => {
                unreachable!()
            }
        }
    }
    if let Some((entry, open)) = open_calls {
        return Err(WriteError::UnansweredToolUse {
            entry,
            block: open[0].0,
        });
    }
    if previous_user.is_none() {
        return Err(WriteError::NoMessages);
    }
    Ok(())
}

/// Line uuids and message ids for one render.
struct Ids {
    namespace: Uuid,
    seed: [u8; 32],
}

impl Ids {
    fn new(ids: LineIds) -> Self {
        match ids {
            LineIds::Derived { namespace, seed } => Self { namespace, seed },
            LineIds::Random => {
                let mut seed = [0_u8; 32];
                seed[..16].copy_from_slice(Uuid::new_v4().as_bytes());
                seed[16..].copy_from_slice(Uuid::new_v4().as_bytes());
                Self {
                    namespace: Uuid::nil(),
                    seed,
                }
            }
        }
    }

    fn digest(&self, label: &[u8], ordinal: u64) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"quip-claude-");
        hasher.update(label);
        hasher.update(self.namespace.as_bytes());
        hasher.update(self.seed);
        hasher.update(ordinal.to_be_bytes());
        hasher.finalize().into()
    }

    fn line(&self, ordinal: u64) -> Uuid {
        let digest = self.digest(b"line", ordinal);
        let mut bytes = [0_u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_random_bytes(bytes).into_uuid()
    }

    fn message(&self, ordinal: u64) -> String {
        let digest = self.digest(b"message", ordinal);
        format!("msg_quip_{}", base32(&digest[..10]))
    }
}

/// Lowercase RFC 4648 base32 without padding.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer = 0_u32;
    let mut bits = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn push_line<T: Serialize>(bytes: &mut Vec<u8>, line: &T) {
    // Serializing these structs cannot fail: every key is a string and
    // every value is plain data.
    serde_json::to_writer(&mut *bytes, line).expect("session line serializes");
    bytes.push(b'\n');
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TitleLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    session_id: &'a str,
    custom_title: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChainLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtype: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_meta: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compact_metadata: Option<CompactMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_compact_summary: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_visible_in_transcript_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachment: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rendered: Option<[RenderedPart<'a>; 1]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rendered_role: Option<&'static str>,
    uuid: &'a str,
    parent_uuid: Option<&'a str>,
    session_id: &'a str,
    timestamp: String,
    cwd: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_branch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    entrypoint: &'static str,
    user_type: &'static str,
    is_sidechain: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<Message<'a>>,
}

#[derive(Serialize)]
struct RenderedPart<'a> {
    content: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompactMetadata {
    trigger: &'static str,
    pre_tokens: u64,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Message<'a> {
    User {
        role: &'static str,
        content: UserContent<'a>,
    },
    Assistant {
        id: String,
        #[serde(rename = "type")]
        kind: &'static str,
        role: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<&'a str>,
        content: Vec<BlockJson<'a>>,
        stop_reason: &'static str,
        usage: Usage,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserContent<'a> {
    Text(&'a str),
    Blocks(Vec<BlockJson<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BlockJson<'a> {
    Text {
        text: &'a str,
    },
    Image {
        source: ImageJson<'a>,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: ResultJson<'a>,
        is_error: bool,
    },
    Thinking {
        thinking: &'a str,
        signature: &'a str,
    },
    RedactedThinking {
        data: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: &'a Value,
    },
}

#[derive(Serialize)]
struct ImageJson<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: &'static str,
    data: &'a str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResultJson<'a> {
    Text(&'a str),
    Blocks(Vec<BlockJson<'a>>),
}

fn image(media_type: ImageMediaType, base64: &str) -> BlockJson<'_> {
    BlockJson::Image {
        source: ImageJson {
            kind: "base64",
            media_type: media_type.as_str(),
            data: base64,
        },
    }
}

fn user_content(blocks: &[UserBlock], single_text: SingleText) -> UserContent<'_> {
    if single_text == SingleText::String
        && let [UserBlock::Text(text)] = blocks
    {
        return UserContent::Text(text);
    }
    UserContent::Blocks(
        blocks
            .iter()
            .map(|block| match block {
                UserBlock::Text(text) => BlockJson::Text { text },
                UserBlock::Image { media_type, base64 } => image(*media_type, base64),
                UserBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => BlockJson::ToolResult {
                    tool_use_id,
                    content: match content.as_slice() {
                        [ToolResultContent::Text(text)] if single_text == SingleText::String => {
                            ResultJson::Text(text)
                        }
                        parts => ResultJson::Blocks(
                            parts
                                .iter()
                                .map(|part| match part {
                                    ToolResultContent::Text(text) => BlockJson::Text { text },
                                    ToolResultContent::Image { media_type, base64 } => {
                                        image(*media_type, base64)
                                    }
                                })
                                .collect(),
                        ),
                    },
                    is_error: *is_error,
                },
            })
            .collect(),
    )
}

fn assistant_block(block: &AssistantBlock) -> BlockJson<'_> {
    match block {
        AssistantBlock::Text(text) => BlockJson::Text { text },
        AssistantBlock::Thinking {
            thinking,
            signature,
        } => BlockJson::Thinking {
            thinking,
            signature,
        },
        AssistantBlock::RedactedThinking { data } => BlockJson::RedactedThinking { data },
        AssistantBlock::ToolUse { id, name, input } => BlockJson::ToolUse { id, name, input },
    }
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
