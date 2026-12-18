//! Local session export and import between a client and its daemon.
//!
//! Clients read and write the files. The daemon stages bytes in its private
//! state directory, so neither file paths nor environment values cross this
//! protocol. An import binds an environment the client captured locally.

use crate::{
    EnvironmentId, ExternalExportPrepared, ExternalExportRequest, ForeignImportCommit,
    ForeignImportPreview, ForeignImportReceipt, ForeignInspect, Session, SessionId,
};
use serde::{Deserialize, Serialize};

/// Version of the native JSONL envelope written by `export`.
pub const SESSION_EXPORT_VERSION: u32 = 1;
/// Largest export or import file, including base64-encoded attachments.
pub const MAX_SESSION_EXPORT_BYTES: u64 = 512 * 1024 * 1024;
/// Raw bytes per transfer frame; base64 keeps each frame well below the IPC limit.
pub const SESSION_TRANSFER_CHUNK_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionExportFormat {
    /// A self-contained page for reading the active branch.
    Html,
    /// The versioned native envelope with every branch and attachment.
    Jsonl,
}

impl SessionExportFormat {
    /// Selects JSONL only for a destination ending in `.jsonl` (exact case);
    /// anything else is HTML.
    pub fn for_path(path: &std::path::Path) -> Self {
        if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            Self::Jsonl
        } else {
            Self::Html
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Jsonl => "jsonl",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionImportFormat {
    /// A native Quip export envelope.
    Quip,
    /// A version 3 session file, converted by the reviewed legacy importer.
    /// The wire keeps the format's first name.
    #[serde(rename = "pi_v3")]
    LegacyV3,
    /// A Claude Code session, uploaded as an external bundle.
    ClaudeCode,
    /// A Codex rollout, uploaded as an external bundle.
    Codex,
    /// A validated ACP session replay from Antigravity.
    Antigravity,
}

impl SessionImportFormat {
    /// Whether this format is imported with `InspectForeign` and
    /// `CommitForeign`.
    pub fn is_foreign(self) -> bool {
        matches!(self, Self::ClaudeCode | Self::Codex | Self::Antigravity)
    }

    /// The name clients show for the format, such as in `quip session
    /// import`'s receipt. It is the wire name except for version 3 session
    /// files, whose wire name clients never show.
    pub fn name(self) -> &'static str {
        match self {
            Self::Quip => "quip",
            Self::LegacyV3 => "v3_session",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }
}

/// A verified import file, described before any chat is created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionImportPreview {
    pub format: SessionImportFormat,
    /// SHA-256 of the complete file. Repeating an import is idempotent by this digest.
    pub sha256: String,
    pub name: String,
    /// The working directory recorded in the file, which may not exist here.
    pub cwd: Option<String>,
    pub branches: u64,
    pub nodes: u64,
    /// A chat that already holds this exact file.
    pub existing: Option<SessionId>,
    /// A Claude Code or Codex import, described by `InspectForeign`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign: Option<Box<ForeignImportPreview>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionImportReceipt {
    pub session: Session,
    pub format: SessionImportFormat,
    /// False when the same file had already been imported.
    pub applied: bool,
}

/// One transfer at a time belongs to a connection. Closing the connection
/// discards its staged bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum SessionTransferAction {
    /// Render a persistent chat into a private staging file.
    Export {
        session_id: SessionId,
        format: SessionExportFormat,
    },
    /// Read staged export bytes; `length` is at most [`SESSION_TRANSFER_CHUNK_BYTES`].
    Read {
        offset: u64,
        length: u32,
    },
    /// Start receiving a file of exactly `length` bytes.
    BeginImport {
        length: u64,
    },
    /// Append base64 bytes at the current end of the staged import.
    Write {
        offset: u64,
        base64: String,
    },
    /// Verify the complete file without creating a chat.
    Inspect,
    /// Create the chat. A new import needs an environment this client captured
    /// and an absolute working directory; repeating an import needs neither.
    Commit {
        environment: Option<EnvironmentId>,
        cwd: Option<String>,
    },
    /// Convert a staged Claude Code or Codex bundle without creating a chat.
    InspectForeign(Box<ForeignInspect>),
    /// Create the chat for an inspected Claude Code or Codex bundle.
    CommitForeign(Box<ForeignImportCommit>),
    /// Render a persistent chat as a new Claude Code session or Codex
    /// thread and stage it for `Read`.
    ExportExternal(Box<ExternalExportRequest>),
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum SessionTransferResult {
    Exported { length: u64, sha256: String },
    Data { offset: u64, base64: String },
    Received { length: u64 },
    Inspected(SessionImportPreview),
    Imported(SessionImportReceipt),
    ImportedForeign(Box<ForeignImportReceipt>),
    ExportedExternal(Box<ExternalExportPrepared>),
    Closed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn only_a_jsonl_extension_selects_the_native_envelope() {
        for (path, format) in [
            ("chat.jsonl", SessionExportFormat::Jsonl),
            ("dir/chat.jsonl", SessionExportFormat::Jsonl),
            ("CHAT.JSONL", SessionExportFormat::Html),
            ("chat.html", SessionExportFormat::Html),
            ("chat.json", SessionExportFormat::Html),
            ("chat", SessionExportFormat::Html),
            ("chat.jsonl.txt", SessionExportFormat::Html),
        ] {
            assert_eq!(SessionExportFormat::for_path(Path::new(path)), format);
        }
    }

    /// Clients show each import format by its wire name, except version 3
    /// session files, which keep their first name on the wire only.
    #[test]
    fn clients_name_import_formats_by_the_wire_name_except_version_3() {
        for format in [
            SessionImportFormat::Quip,
            SessionImportFormat::ClaudeCode,
            SessionImportFormat::Codex,
            SessionImportFormat::Antigravity,
        ] {
            assert_eq!(serde_json::to_value(format).unwrap(), format.name());
        }
        let legacy = SessionImportFormat::LegacyV3;
        assert_eq!(legacy.name(), "v3_session");
        assert_ne!(serde_json::to_value(legacy).unwrap(), legacy.name());
        assert_eq!(
            serde_json::from_value::<SessionImportFormat>(serde_json::to_value(legacy).unwrap())
                .unwrap(),
            legacy
        );
    }
}
