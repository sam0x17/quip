//! Lossless intermediate representation of version 3 session files and compatibility projection.
//!
//! Parsing rejects malformed graphs instead of adopting the upstream silent truncation or
//! fallback behavior. Unknown semantic entries remain available in `entries` and
//! make the import read-only. No filesystem access, ID rewriting, environment
//! binding, attachment decoding, or database transaction happens here.

#[path = "legacy_convert.rs"]
mod convert;
#[path = "legacy_projection.rs"]
mod projection;
#[path = "legacy_replay.rs"]
mod replay;

pub use convert::{
    LEGACY_CONVERTER_VERSION, LegacyConversionError, LegacyConversionOptions, PreparedLegacyEntry,
    PreparedLegacyImport, prepare_incremental_legacy_import, prepare_legacy_import,
};
pub use projection::{LegacyContext, LegacyModel, LegacyProjection, LegacySourceContribution};

use super::{IssueKind, ProjectionError, ProjectionIssue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LegacyEntryKind {
    Message,
    ModelChange,
    ThinkingLevelChange,
    Compaction,
    ContextEdit,
    BranchSummary,
    CustomMessage,
    Custom,
    SessionInfo,
    Label,
    Usage,
    Unknown(String),
}

impl LegacyEntryKind {
    fn parse(name: &str) -> Self {
        match name {
            "message" => Self::Message,
            "model_change" => Self::ModelChange,
            "thinking_level_change" => Self::ThinkingLevelChange,
            "compaction" => Self::Compaction,
            "context_edit" => Self::ContextEdit,
            "branch_summary" => Self::BranchSummary,
            "custom_message" => Self::CustomMessage,
            "custom" => Self::Custom,
            "session_info" => Self::SessionInfo,
            "label" => Self::Label,
            "usage" => Self::Usage,
            other => Self::Unknown(other.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LegacyEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub kind: LegacyEntryKind,
    pub source_line: usize,
    pub timestamp_ms: i64,
    /// Never normalized or edited by projection.
    pub raw: Value,
}

#[derive(Clone, Copy, Debug)]
pub struct LegacyImportLimits {
    pub max_source_bytes: usize,
    pub max_entry_bytes: usize,
    pub max_entries: usize,
}

impl Default for LegacyImportLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 64 * 1024 * 1024,
            max_entry_bytes: 8 * 1024 * 1024,
            max_entries: 250_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyLeaf<'a> {
    Last,
    Empty,
    Entry(&'a str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyProvenance {
    pub source_identity: String,
    pub format_version: u32,
    pub source_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyLabel {
    pub target_id: String,
    pub label: String,
    pub timestamp: String,
}

/// Metadata is flat to avoid allocating a recursively nested tree for long chats.
/// Parent relationships and serialized order remain available in `entries()`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LegacyMetadata {
    pub header: Value,
    pub reopened_leaf_id: Option<String>,
    pub session_name: Option<String>,
    pub labels: Vec<LegacyLabel>,
}

#[derive(Clone, Debug)]
pub struct LegacySession {
    provenance: LegacyProvenance,
    source_text: String,
    header: Value,
    entries: Vec<LegacyEntry>,
    by_id: BTreeMap<String, usize>,
    issues: Vec<ProjectionIssue>,
}

impl LegacySession {
    pub fn parse(source_identity: impl Into<String>, input: &str) -> Result<Self, ProjectionError> {
        Self::parse_with_limits(source_identity, input, LegacyImportLimits::default())
    }

    pub fn parse_with_limits(
        source_identity: impl Into<String>,
        input: &str,
        limits: LegacyImportLimits,
    ) -> Result<Self, ProjectionError> {
        if input.len() > limits.max_source_bytes {
            return Err(ProjectionError::LimitExceeded("session source byte limit"));
        }
        let mut header = None;
        let mut entries = Vec::new();
        let mut by_id = BTreeMap::new();
        let mut issues = Vec::new();
        for (index, line) in input.lines().enumerate() {
            let source_line = index + 1;
            if line.trim().is_empty() {
                continue;
            }
            if line.len() > limits.max_entry_bytes {
                return Err(ProjectionError::LimitExceeded("session entry byte limit"));
            }
            let raw: Value = serde_json::from_str(line).map_err(|_| {
                invalid(source_line, "invalid JSON; no lines were silently skipped")
            })?;
            let name = string(&raw, "type")
                .ok_or_else(|| invalid(source_line, "entry needs a string type"))?;
            if header.is_none() {
                if name != "session" || raw["version"].as_u64() != Some(3) {
                    return Err(invalid(
                        source_line,
                        "the first record must be a version 3 session header",
                    ));
                }
                if string(&raw, "id").is_none_or(str::is_empty) {
                    return Err(invalid(source_line, "session header needs an ID"));
                }
                header = Some(raw);
                continue;
            }
            if name == "session" {
                return Err(invalid(source_line, "multiple session headers"));
            }
            if entries.len() >= limits.max_entries {
                return Err(ProjectionError::LimitExceeded("session entry count limit"));
            }
            let id = string(&raw, "id")
                .filter(|id| !id.is_empty())
                .ok_or_else(|| invalid(source_line, "entry needs a nonempty ID"))?
                .to_owned();
            if by_id.contains_key(&id) {
                return Err(invalid(source_line, "duplicate entry ID"));
            }
            let parent_id = match raw.get("parentId") {
                Some(Value::Null) => None,
                Some(Value::String(parent)) if !parent.is_empty() => Some(parent.clone()),
                _ => {
                    return Err(invalid(
                        source_line,
                        "parentId must be a nonempty ID or null",
                    ));
                }
            };
            let timestamp = string(&raw, "timestamp")
                .ok_or_else(|| invalid(source_line, "entry needs an RFC3339 timestamp"))?;
            let timestamp_ms = OffsetDateTime::parse(timestamp, &Rfc3339)
                .map_err(|_| invalid(source_line, "invalid RFC3339 timestamp"))?
                .unix_timestamp_nanos()
                / 1_000_000;
            let timestamp_ms = i64::try_from(timestamp_ms)
                .map_err(|_| invalid(source_line, "timestamp exceeds supported range"))?;
            let kind = LegacyEntryKind::parse(name);
            if let LegacyEntryKind::Unknown(name) = &kind {
                issues.push(ProjectionIssue::new(
                    IssueKind::UnknownEntry,
                    Some(id.clone()),
                    format!("unsupported session entry type {name}; raw entry retained"),
                ));
            }
            by_id.insert(id.clone(), entries.len());
            entries.push(LegacyEntry {
                id,
                parent_id,
                kind,
                source_line,
                timestamp_ms,
                raw,
            });
        }
        let header = header.ok_or_else(|| invalid(1, "missing version 3 session header"))?;
        validate_graph(&entries, &by_id)?;
        if string(&header, "cwd").is_none_or(|cwd| !std::path::Path::new(cwd).is_absolute()) {
            issues.push(ProjectionIssue::new(
                IssueKind::InvalidContent,
                None,
                "import needs an explicit absolute working directory",
            ));
        }
        issues.extend(projection::validate_import(&entries));
        Ok(Self {
            provenance: LegacyProvenance {
                source_identity: source_identity.into(),
                format_version: 3,
                source_bytes: input.len(),
            },
            source_text: input.into(),
            header,
            entries,
            by_id,
            issues,
        })
    }

    pub fn provenance(&self) -> &LegacyProvenance {
        &self.provenance
    }
    pub fn with_source_identity(mut self, identity: String) -> Self {
        self.provenance.source_identity = identity;
        self
    }
    pub fn original_text(&self) -> &str {
        &self.source_text
    }
    pub fn header(&self) -> &Value {
        &self.header
    }
    pub fn entries(&self) -> &[LegacyEntry] {
        &self.entries
    }
    pub fn import_issues(&self) -> &[ProjectionIssue] {
        &self.issues
    }

    pub fn metadata(&self) -> LegacyMetadata {
        let session_name = self
            .entries
            .iter()
            .rev()
            .find(|entry| entry.kind == LegacyEntryKind::SessionInfo)
            .and_then(|entry| string(&entry.raw, "name"))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let mut labels = BTreeMap::new();
        for entry in &self.entries {
            if entry.kind != LegacyEntryKind::Label {
                continue;
            }
            if let Some(target) = string(&entry.raw, "targetId") {
                if let Some(label) = string(&entry.raw, "label").filter(|value| !value.is_empty()) {
                    labels.insert(
                        target.to_owned(),
                        LegacyLabel {
                            target_id: target.into(),
                            label: label.into(),
                            timestamp: string(&entry.raw, "timestamp").unwrap_or_default().into(),
                        },
                    );
                } else {
                    labels.remove(target);
                }
            }
        }
        LegacyMetadata {
            header: self.header.clone(),
            reopened_leaf_id: self.entries.last().map(|entry| entry.id.clone()),
            session_name,
            labels: labels.into_values().collect(),
        }
    }

    pub fn project(&self, leaf: LegacyLeaf<'_>) -> Result<LegacyProjection, ProjectionError> {
        projection::project(self, leaf)
    }

    fn path(&self, leaf: LegacyLeaf<'_>) -> Result<Vec<&LegacyEntry>, ProjectionError> {
        let mut current = match leaf {
            LegacyLeaf::Empty => None,
            LegacyLeaf::Last => self.entries.len().checked_sub(1),
            LegacyLeaf::Entry(id) => Some(*self.by_id.get(id).ok_or_else(|| {
                ProjectionError::InvalidPath("requested session leaf does not exist".into())
            })?),
        };
        let mut path = Vec::new();
        while let Some(index) = current {
            let entry = &self.entries[index];
            path.push(entry);
            current = entry.parent_id.as_ref().map(|id| self.by_id[id]);
        }
        path.reverse();
        Ok(path)
    }
}

fn validate_graph(
    entries: &[LegacyEntry],
    by_id: &BTreeMap<String, usize>,
) -> Result<(), ProjectionError> {
    let mut states = vec![0u8; entries.len()];
    for start in 0..entries.len() {
        let mut chain = Vec::new();
        let mut current = Some(start);
        while let Some(index) = current {
            if states[index] == 2 {
                break;
            }
            if states[index] == 1 {
                return Err(invalid(
                    entries[index].source_line,
                    "cycle in parent relationships",
                ));
            }
            states[index] = 1;
            chain.push(index);
            current = match entries[index].parent_id.as_ref() {
                Some(id) => Some(*by_id.get(id).ok_or_else(|| {
                    invalid(entries[index].source_line, "parent entry is missing")
                })?),
                None => None,
            };
        }
        for index in chain {
            states[index] = 2;
        }
    }
    Ok(())
}

fn invalid(line: usize, message: impl Into<String>) -> ProjectionError {
    ProjectionError::InvalidImport {
        line,
        message: message.into(),
    }
}

fn string<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}
