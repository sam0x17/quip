//! Pure, deterministic context projection. Projection never changes journal nodes.
//!
//! Native callers provide a branch path or a previously selected checkpoint/tail.
//! The legacy session importer preserves its original representation until a separate import
//! transaction can assign native IDs and materialize inline attachments as blobs.
//! Source attribution for its compatibility rules is retained in `UPSTREAM-NOTICE.md` beside this module.

pub mod counters;
mod estimate;
mod groups;
pub mod legacy;
mod mail;
mod native;
pub mod notices;
pub(crate) mod stored;
mod system;

pub use estimate::{ContextEstimator, ExternalChatState, ExternalEstimator, LocalEstimator};
pub use groups::MessageGroup;
pub use mail::{owed_reply_notice, whole_mail};
pub use native::{
    MailBody, NativeProjection, NodeContribution, ProjectionBuilder, ReplyNotices, UnreadMail,
    project_native,
};
pub(crate) use native::{Unanswered, is_quip_custom_kind};
pub use notices::ImportNotice;
pub use system::{
    CUSTOM_PROMPT_SECTION, DEFAULT_SYSTEM_PROMPT, SYSTEM_OVERRIDE_SECTION, SectionCache,
    SectionUnavailable, SystemState, store_large_sections,
};

use quip_types::{Message, Role, UserShellResult};
use serde::{Deserialize, Serialize};
use std::fmt::Display;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProjectionError {
    #[error("invalid branch path: {0}")]
    InvalidPath(String),
    #[error("invalid session import at line {line}: {message}")]
    InvalidImport { line: usize, message: String },
    #[error("context input exceeds {0}")]
    LimitExceeded(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionIssue {
    pub kind: IssueKind,
    pub source_id: Option<String>,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    UnknownEntry,
    UnknownMessageRole,
    UnknownContentBlock,
    InvalidContent,
    InvalidReference,
    IncompleteToolGroup,
    UnmatchedToolResult,
    DuplicateToolCall,
    UnsupportedImportedNode,
}

impl ProjectionIssue {
    fn new(kind: IssueKind, source_id: Option<String>, detail: impl Into<String>) -> Self {
        Self {
            kind,
            source_id,
            detail: detail.into(),
        }
    }
}

const COMPACTION_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
const COMPACTION_SUFFIX: &str = "\n</summary>";
const BRANCH_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
const BRANCH_SUFFIX: &str = "</summary>";

pub(crate) fn compaction_message(summary: &str) -> Message {
    checkpoint_message(summary, &[], "", "")
}

/// A checkpoint's summary, then the notes Quip restates after it.
pub(crate) fn checkpoint_message(
    summary: &str,
    user_turns: &[String],
    notes: &str,
    pending_replies: &str,
) -> Message {
    let mut text = format!("{COMPACTION_PREFIX}{summary}{COMPACTION_SUFFIX}");
    if !user_turns.is_empty() {
        crate::compaction::history::append(&mut text, user_turns);
    }
    if !notes.trim().is_empty() {
        text.push_str("\n\n");
        text.push_str(notes.trim());
    }
    let mut message = Message::text(Role::User, text);
    if !pending_replies.is_empty() {
        // Keep a separate block so even a streamed checkpoint can omit
        // these instructions from the summarizer without parsing text.
        message.content.push(quip_types::ContentBlock::text(format!(
            "\n\n{pending_replies}"
        )));
    }
    message
}

pub(crate) fn user_shell_message(result: &UserShellResult) -> Option<Message> {
    (!result.exclude_from_context).then(|| {
        Message::text(
            Role::User,
            shell_text(
                &result.command,
                &result.output,
                result.cancelled,
                result.exit_code.filter(|code| *code != 0),
                result.truncated.then_some("Output truncated"),
            ),
        )
    })
}

fn shell_text(
    command: &str,
    output: &str,
    cancelled: bool,
    failed_exit_code: Option<impl Display>,
    truncation_note: Option<&str>,
) -> String {
    let mut text = format!("Ran `{command}`\n");
    if output.is_empty() {
        text.push_str("(no output)");
    } else {
        text.push_str("```\n");
        text.push_str(output);
        text.push_str("\n```");
    }
    if cancelled {
        text.push_str("\n\n(command cancelled)");
    } else if let Some(code) = failed_exit_code {
        text.push_str(&format!("\n\nCommand exited with code {code}"));
    }
    if let Some(note) = truncation_note {
        text.push_str(&format!("\n\n[{note}]"));
    }
    text
}
