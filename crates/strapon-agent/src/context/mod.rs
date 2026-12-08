//! Pure, deterministic context projection. Projection never changes journal nodes.
//!
//! Native callers provide a branch path or a previously selected checkpoint/tail.
//! The Pi importer preserves its original representation until a separate import
//! transaction can assign native IDs and materialize inline attachments as blobs.
//! Pi compatibility source attribution is retained in `PI-NOTICE.md`.

mod groups;
mod native;
pub mod pi;
mod system;

pub use groups::MessageGroup;
pub use native::{NativeProjection, NodeContribution, ProjectionBuilder, project_native};
pub use system::SystemState;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProjectionError {
    #[error("invalid branch path: {0}")]
    InvalidPath(String),
    #[error("invalid Pi import at line {line}: {message}")]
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

pub(crate) fn compaction_message(summary: &str) -> strapon_types::Message {
    strapon_types::Message::text(
        strapon_types::Role::User,
        format!("{COMPACTION_PREFIX}{summary}{COMPACTION_SUFFIX}"),
    )
}
