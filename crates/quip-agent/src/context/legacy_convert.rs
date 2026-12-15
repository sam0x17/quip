//! Prepare version 3 session source bytes and native records for a later journal transaction.

#[path = "legacy_convert/content.rs"]
mod content;
#[path = "legacy_convert/graph.rs"]
mod graph;

use super::{LegacyEntryKind, LegacyLeaf, LegacySession, replay, string};
use crate::context::{IssueKind, project_native};
use content::{ContentConverter, ContentError, system_patch, token_usage};
use graph::Graph;
use quip_store::{BlobStore, LegacyImportEntryMapping, MAX_RECORD_BYTES, StoreError};
use quip_types::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt::Write,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const LEGACY_CONVERTER_VERSION: u32 = 2;
const MAX_PAYLOAD_BYTES: usize = MAX_RECORD_BYTES - 4096;
const MAX_SOURCE_ID_BYTES: usize = 1024;

/// Verification work across a branching tree can exceed the size of the input.
/// A source that exceeds either cap can still be retained for inspection.
#[derive(Clone, Copy, Debug)]
pub struct LegacyConversionOptions {
    pub max_validation_nodes: usize,
    pub max_validation_bytes: usize,
}

impl Default for LegacyConversionOptions {
    fn default() -> Self {
        Self {
            max_validation_nodes: 1_000_000,
            max_validation_bytes: 256 * 1024 * 1024,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LegacyConversionError {
    #[error("session entry or source identity exceeds its limit")]
    IdentityLimit,
    #[error("supplied native node IDs are not unique")]
    DuplicateNode,
    #[error("could not serialize a converted journal node")]
    Serialize(#[from] serde_json::Error),
    #[error("could not preserve a session source artifact: {0}")]
    Store(#[from] StoreError),
}

/// A converter may emit a partial native projection for inspection. The
/// transaction must persist `read_only()` for every branch of that import.
pub struct PreparedLegacyImport {
    pub source_identity: String,
    pub format_version: u32,
    pub converter_version: u32,
    /// Original UTF-8 JSONL, including whitespace and trailing newlines.
    pub source: BlobRef,
    pub original_session_id: String,
    pub name: Option<String>,
    pub source_cwd: Option<String>,
    pub parent_session: Option<String>,
    pub created_at: Option<TimestampMs>,
    /// Parent-first insertion order. `source_line` retains serialized order.
    pub entries: Vec<PreparedLegacyEntry>,
    /// The final serialized entry. This may be an interior node or be absent.
    pub reopened_head: Option<NodeId>,
    /// Actual tree leaves, in source order.
    pub heads: Vec<NodeId>,
    /// Problems are counted without embedding originating transcript text.
    pub issue_counts: BTreeMap<IssueKind, usize>,
    pub validation_limit_reached: bool,
}

impl PreparedLegacyImport {
    pub fn read_only(&self) -> bool {
        self.validation_limit_reached || !self.issue_counts.is_empty()
    }
}

pub struct PreparedLegacyEntry {
    pub source_id: String,
    pub source_parent_id: Option<String>,
    pub source_line: usize,
    /// SHA-256 of the original record's line contents, excluding the terminator.
    pub source_sha256: String,
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub created_at: TimestampMs,
    pub payload: NodePayload,
}

impl PreparedLegacyEntry {
    /// Placement is assigned by the import transaction, which owns session and
    /// branch IDs. A shared ancestor needs only one durable native node.
    pub fn into_node(self, session_id: SessionId, branch_id: BranchId) -> ConversationNode {
        ConversationNode {
            step_ms: None,
            id: self.id,
            session_id,
            branch_id,
            parent: self.parent,
            payload: self.payload,
            created_at: self.created_at,
        }
    }
}

/// Prepare conversion before opening the journal transaction. Reused IDs must
/// come from verified provenance. The transaction still checks the expected
/// import revision and that immutable records with those IDs are unchanged.
pub fn prepare_legacy_import(
    session: &LegacySession,
    blobs: &BlobStore,
    existing_ids: &BTreeMap<String, NodeId>,
    options: LegacyConversionOptions,
) -> Result<PreparedLegacyImport, LegacyConversionError> {
    prepare_with_ids(session, blobs, options, |graph, _| {
        graph
            .session
            .entries()
            .iter()
            .map(|entry| {
                existing_ids
                    .get(&entry.id)
                    .copied()
                    .unwrap_or_else(NodeId::new)
            })
            .collect()
    })
}

/// Reuse immutable records from the preceding revision only when their source
/// records, ancestry, and referenced native IDs still match.
pub fn prepare_incremental_legacy_import(
    session: &LegacySession,
    blobs: &BlobStore,
    previous: &[LegacyImportEntryMapping],
    options: LegacyConversionOptions,
) -> Result<PreparedLegacyImport, LegacyConversionError> {
    prepare_with_ids(session, blobs, options, |graph, records| {
        incremental_ids(graph, records, previous)
    })
}

fn prepare_with_ids(
    session: &LegacySession,
    blobs: &BlobStore,
    options: LegacyConversionOptions,
    ids: impl FnOnce(&Graph<'_>, &[(String, usize)]) -> Vec<NodeId>,
) -> Result<PreparedLegacyImport, LegacyConversionError> {
    let graph = Graph::new(session);
    let original_session_id = string(session.header(), "id").expect("parsed session header");
    let identity = &session.provenance().source_identity;
    if identity.is_empty()
        || identity.len() > MAX_SOURCE_ID_BYTES
        || original_session_id.len() > MAX_SOURCE_ID_BYTES
        || session
            .entries()
            .iter()
            .any(|entry| entry.id.len() > MAX_SOURCE_ID_BYTES)
    {
        return Err(LegacyConversionError::IdentityLimit);
    }
    let source_text = session.original_text();
    let source = blobs.put(
        source_text.as_bytes(),
        "application/x-ndjson",
        source_text.len() as u64,
    )?;
    let mut issue_counts = BTreeMap::new();
    for issue in session.import_issues() {
        // A missing cwd must be dealt with during environment binding. It does
        // not make otherwise understood context permanently read-only.
        if issue.source_id.is_some() {
            *issue_counts.entry(issue.kind).or_default() += 1;
        }
    }
    let mut previous_line = 0;
    let mut lines = source_text.lines();
    let source_records: Vec<_> = session
        .entries()
        .iter()
        .map(|entry| {
            let line = lines
                .nth(entry.source_line - previous_line - 1)
                .expect("parsed source line");
            previous_line = entry.source_line;
            let mut digest = String::with_capacity(64);
            for byte in Sha256::digest(line.as_bytes()) {
                write!(&mut digest, "{byte:02x}").expect("writing to a string");
            }
            (digest, line.len())
        })
        .collect();
    let node_ids = ids(&graph, &source_records);
    if node_ids.iter().copied().collect::<BTreeSet<_>>().len() != node_ids.len() {
        return Err(LegacyConversionError::DuplicateNode);
    }
    let converter = EntryConverter {
        graph: &graph,
        ids: &node_ids,
        content: ContentConverter { blobs },
    };
    let mut entries = Vec::with_capacity(node_ids.len());
    let mut path_bytes = vec![0usize; node_ids.len()];
    for &index in &graph.order {
        let entry = &session.entries()[index];
        let opaque = || NodePayload::ImportedOpaque {
            source_format: quip_types::LEGACY_SOURCE_FORMAT.into(),
            // The transaction associates this ID with its exact line in the
            // source artifact. This record stays stable when a revision adds
            // later entries or changes whitespace between records.
            original: json!({"source_id": entry.id, "record_sha256": source_records[index].0}),
        };
        let mut payload = match converter.convert(index) {
            Ok(payload) => payload,
            Err(ContentError::Invalid(_)) => {
                *issue_counts.entry(IssueKind::InvalidContent).or_default() += 1;
                opaque()
            }
            Err(ContentError::Store(error)) => return Err(error.into()),
        };
        let mut size = serde_json::to_vec(&payload)?.len();
        if size > MAX_PAYLOAD_BYTES {
            *issue_counts.entry(IssueKind::InvalidContent).or_default() += 1;
            payload = opaque();
            size = serde_json::to_vec(&payload)?.len();
        }
        let parent_index = graph.parent(index);
        path_bytes[index] = parent_index
            .map_or(0, |parent| path_bytes[parent])
            .saturating_add(size)
            .saturating_add(source_records[index].1);
        let created_at = u64::try_from(entry.timestamp_ms).unwrap_or_else(|_| {
            *issue_counts.entry(IssueKind::InvalidContent).or_default() += 1;
            0
        });
        entries.push(PreparedLegacyEntry {
            source_id: entry.id.clone(),
            source_parent_id: entry.parent_id.clone(),
            source_line: entry.source_line,
            source_sha256: source_records[index].0.clone(),
            id: node_ids[index],
            parent: parent_index.map(|parent| node_ids[parent]),
            created_at,
            payload,
        });
    }
    // The source projection includes the whole source diagnostic list on every path.
    // Skip executable-context verification when the source already needs an
    // inspection-only import, without repeating that list for each leaf.
    let validation_limit_reached = issue_counts.is_empty()
        && validate_branches(&graph, &entries, &path_bytes, options, &mut issue_counts);
    let metadata = session.metadata();
    let source_cwd = string(session.header(), "cwd")
        .filter(|cwd| {
            cwd.len() <= 4096 && !cwd.contains('\0') && std::path::Path::new(cwd).is_absolute()
        })
        .map(str::to_owned);
    let created_at = string(session.header(), "timestamp")
        .and_then(|timestamp| OffsetDateTime::parse(timestamp, &Rfc3339).ok())
        .and_then(|timestamp| {
            u64::try_from(timestamp.unix_timestamp_nanos().div_euclid(1_000_000)).ok()
        });
    Ok(PreparedLegacyImport {
        source_identity: identity.clone(),
        format_version: session.provenance().format_version,
        converter_version: LEGACY_CONVERTER_VERSION,
        source,
        original_session_id: original_session_id.into(),
        name: metadata.session_name,
        source_cwd,
        parent_session: string(session.header(), "parentSession").map(str::to_owned),
        created_at,
        entries,
        heads: graph.leaves.iter().map(|&index| node_ids[index]).collect(),
        reopened_head: node_ids.last().copied(),
        issue_counts,
        validation_limit_reached,
    })
}

fn incremental_ids(
    graph: &Graph<'_>,
    records: &[(String, usize)],
    previous: &[LegacyImportEntryMapping],
) -> Vec<NodeId> {
    let entries = graph.session.entries();
    if previous.is_empty() {
        return entries.iter().map(|_| NodeId::new()).collect();
    }
    let previous: BTreeMap<_, _> = previous
        .iter()
        .map(|entry| (entry.source_id.as_str(), entry))
        .collect();
    let mut reusable = vec![None; entries.len()];
    let mut dependents = vec![Vec::new(); entries.len()];
    for (index, entry) in entries.iter().enumerate() {
        let reference_field = match entry.kind {
            LegacyEntryKind::Label | LegacyEntryKind::ContextEdit => Some("targetId"),
            LegacyEntryKind::BranchSummary => Some("fromId"),
            LegacyEntryKind::Compaction => Some("firstKeptEntryId"),
            _ => None,
        };
        let reference = reference_field.and_then(|field| string(&entry.raw, field));
        let target = reference.and_then(|id| graph.resolve(id).ok());
        if let Some(parent) = graph.parent(index) {
            dependents[parent].push(index);
        }
        if let Some(target) = target {
            dependents[target].push(index);
        }
        let reference_removed =
            target.is_none() && reference.is_some_and(|id| previous.contains_key(id));
        if let Some(prior) = previous.get(entry.id.as_str())
            && prior.source_parent_id == entry.parent_id
            && prior.source_sha256 == records[index].0
            && !reference_removed
        {
            reusable[index] = Some(prior.node_id);
        }
    }
    // Labels and branch summaries can refer to a different branch or a later
    // source line. Invalidate dependents from changed records across the tree.
    let mut pending: VecDeque<_> = reusable
        .iter()
        .enumerate()
        .filter_map(|(index, id)| id.is_none().then_some(index))
        .collect();
    while let Some(changed) = pending.pop_front() {
        for &dependent in &dependents[changed] {
            if reusable[dependent].take().is_some() {
                pending.push_back(dependent);
            }
        }
    }
    reusable
        .into_iter()
        .map(|id| id.unwrap_or_else(NodeId::new))
        .collect()
}

/// Check both the reopening path and the other branch tips. `project_native`
/// recognizes a pending group, but historical calls may never be dispatched.
fn validate_branches(
    graph: &Graph<'_>,
    entries: &[PreparedLegacyEntry],
    path_bytes: &[usize],
    options: LegacyConversionOptions,
    issues: &mut BTreeMap<IssueKind, usize>,
) -> bool {
    let mut remaining_nodes = options.max_validation_nodes;
    let mut remaining_bytes = options.max_validation_bytes;
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let serialized_last = entries
        .len()
        .checked_sub(1)
        .filter(|last| !graph.leaves.contains(last));
    for head in graph.leaves.iter().copied().chain(serialized_last) {
        let Some(nodes) = remaining_nodes.checked_sub(graph.depth(head) + 1) else {
            return true;
        };
        let Some(bytes) = remaining_bytes.checked_sub(path_bytes[head]) else {
            return true;
        };
        remaining_nodes = nodes;
        remaining_bytes = bytes;
        let mut path = Vec::with_capacity(graph.depth(head) + 1);
        let mut current = Some(head);
        while let Some(index) = current {
            let entry = &entries[graph.position(index)];
            path.push(ConversationNode {
                step_ms: None,
                session_id,
                branch_id,
                id: entry.id,
                parent: entry.parent,
                payload: entry.payload.clone(),
                created_at: entry.created_at,
            });
            current = graph.parent(index);
        }
        path.reverse();
        match project_native(&path) {
            Ok(projection) => {
                // The source enumerates numeric section names before its other keys.
                // Compare the collapsed prompt and tool declarations instead of
                // accepting a changed prompt as equivalent.
                let matches_source = graph
                    .session
                    .project(LegacyLeaf::Entry(&graph.session.entries()[head].id))
                    .is_ok_and(|expected| {
                        for issue in expected
                            .issues
                            .into_iter()
                            .filter(|issue| issue.source_id.is_some())
                        {
                            *issues.entry(issue.kind).or_default() += 1;
                        }
                        projection.system.prompt_text().as_ref()
                            == Some(&expected.context.current_system_prompt)
                            && local_tools_match(
                                expected.context.current_tools,
                                &projection.system.tools,
                            )
                    });
                if !matches_source {
                    *issues
                        .entry(IssueKind::UnsupportedImportedNode)
                        .or_default() += 1;
                }
                for issue in projection.issues {
                    *issues.entry(issue.kind).or_default() += 1;
                }
            }
            Err(_) => *issues.entry(IssueKind::InvalidReference).or_default() += 1,
        }
    }
    false
}

/// The source's optional JSON-schema sampling falls back to the ordinary function
/// schema on a provider without strict tool decoding. The original declaration
/// stays in the source blob. Conversion already checked every tool addition,
/// including declarations that were subsequently removed or replaced.
fn local_tools_match(mut source: Vec<Value>, native: &[ToolDefinition]) -> bool {
    for tool in &mut source {
        if let Some(fields) = tool.as_object_mut() {
            fields.remove("constrainedSampling");
        }
    }
    serde_json::to_value(native).is_ok_and(|tools| tools == Value::Array(source))
}

struct EntryConverter<'a> {
    graph: &'a Graph<'a>,
    ids: &'a [NodeId],
    content: ContentConverter<'a>,
}

impl EntryConverter<'_> {
    fn convert(&self, index: usize) -> Result<NodePayload, ContentError> {
        let entry = &self.graph.session.entries()[index];
        let raw = &entry.raw;
        let metadata = |metadata| Ok(NodePayload::ImportedMetadata(metadata));
        match entry.kind {
            LegacyEntryKind::Message => self.message(&raw["message"]),
            LegacyEntryKind::CustomMessage => self.custom(raw),
            LegacyEntryKind::ModelChange => metadata(ImportedMetadata::Model {
                provider: required(raw, "provider")?.into(),
                model: required(raw, "modelId")?.into(),
            }),
            LegacyEntryKind::ThinkingLevelChange => metadata(ImportedMetadata::Reasoning {
                level: required(raw, "thinkingLevel")?.into(),
            }),
            LegacyEntryKind::SessionInfo => metadata(ImportedMetadata::Name {
                name: optional(raw, "name")?.map(str::to_owned),
            }),
            LegacyEntryKind::Custom => metadata(ImportedMetadata::Custom {
                kind: required(raw, "customType")?.into(),
            }),
            LegacyEntryKind::Label => metadata(ImportedMetadata::Label {
                target: self.ids[self.graph.resolve(required(raw, "targetId")?)?],
                label: optional(raw, "label")?
                    .filter(|label| !label.is_empty())
                    .map(str::to_owned),
            }),
            LegacyEntryKind::Usage => metadata(ImportedMetadata::Usage(
                token_usage(&raw["usage"])?
                    .ok_or(ContentError::Invalid("missing session usage"))?,
            )),
            LegacyEntryKind::BranchSummary => {
                let summary =
                    string(raw, "summary").ok_or(ContentError::Invalid("missing summary"))?;
                if summary.is_empty() {
                    metadata(ImportedMetadata::EmptyBranchSummary)
                } else {
                    Ok(NodePayload::BranchSummary {
                        from: self.ids[self.graph.resolve(required(raw, "fromId")?)?],
                        summary: summary.into(),
                    })
                }
            }
            LegacyEntryKind::Compaction => {
                let kept = self.graph.resolve(required(raw, "firstKeptEntryId")?)?;
                if kept != index && !self.graph.is_ancestor(kept, index) {
                    return Err(ContentError::Invalid(
                        "compaction boundary is not an ancestor",
                    ));
                }
                let system_checkpoint = if raw["systemMessage"].is_null() {
                    SystemPatch::default()
                } else {
                    system_patch(&raw["systemMessage"])?
                };
                Ok(NodePayload::Compaction {
                    summary: required(raw, "summary")?.into(),
                    first_kept: (kept != index).then_some(self.ids[kept]),
                    source_revision: self.graph.depth(index) as Revision,
                    system_checkpoint,
                    controller_notes: None,
                })
            }
            LegacyEntryKind::ContextEdit => {
                let target = self.graph.resolve(required(raw, "targetId")?)?;
                if !self.graph.is_ancestor(target, index) {
                    return Err(ContentError::Invalid(
                        "context edit target is not an ancestor",
                    ));
                }
                let entry = &self.graph.session.entries()[target];
                let role = if entry.kind == LegacyEntryKind::CustomMessage {
                    Role::User
                } else {
                    match string(&entry.raw["message"], "role") {
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        Some("toolResult") => Role::Tool,
                        _ => {
                            return Err(ContentError::Invalid(
                                "context edit target is not editable",
                            ));
                        }
                    }
                };
                let replacement = match raw.get("replacement") {
                    Some(Value::Null) => None,
                    Some(value) => {
                        let content = value
                            .get("content")
                            .filter(|content| content.is_string() || content.is_array())
                            .ok_or(ContentError::Invalid("missing context edit content"))?;
                        Some(self.content.blocks(content, role, true)?)
                    }
                    None => return Err(ContentError::Invalid("context edit has no replacement")),
                };
                Ok(NodePayload::ContextEdit {
                    target: self.ids[target],
                    replacement,
                })
            }
            LegacyEntryKind::Unknown(_) => Err(ContentError::Invalid("unsupported session entry")),
        }
    }

    fn message(&self, raw: &Value) -> Result<NodePayload, ContentError> {
        match string(raw, "role") {
            Some("system") => Ok(NodePayload::SystemPatch(system_patch(raw)?)),
            Some("custom") => self.custom(raw),
            Some("bashExecution") if raw["excludeFromContext"].as_bool() == Some(true) => Ok(
                NodePayload::ImportedMetadata(ImportedMetadata::ExcludedShell),
            ),
            Some("bashExecution" | "branchSummary" | "compactionSummary") => {
                let mut messages = replay::to_llm(std::slice::from_ref(raw));
                let message = messages
                    .pop()
                    .ok_or(ContentError::Invalid("unsupported session message"))?;
                Ok(NodePayload::Message(self.content.message(&message)?))
            }
            _ => Ok(NodePayload::Message(self.content.message(raw)?)),
        }
    }

    fn custom(&self, raw: &Value) -> Result<NodePayload, ContentError> {
        Ok(NodePayload::CustomMessage {
            // Session files never hold Quip's import notices; the kind is renamed.
            kind: quip_types::foreign_custom_kind(required(raw, "customType")?.into()),
            content: self.content.blocks(&raw["content"], Role::User, true)?,
            display: raw["display"].as_bool().unwrap_or(false),
        })
    }
}

fn required<'a>(raw: &'a Value, field: &str) -> Result<&'a str, ContentError> {
    optional(raw, field)?
        .filter(|value| !value.is_empty())
        .ok_or(ContentError::Invalid("missing session field"))
}

fn optional<'a>(raw: &'a Value, field: &str) -> Result<Option<&'a str>, ContentError> {
    match raw.get(field) {
        Some(Value::String(value)) => Ok(Some(value)),
        Some(Value::Null) | None => Ok(None),
        Some(_) => Err(ContentError::Invalid("invalid session field")),
    }
}
