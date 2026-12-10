//! What a prepared import tells the import ledger and the preview: one
//! ledger entry per node, and finding counts by kind.

use super::import::{EntryRole, PreparedForeign, PreparedForeignEntry};
use quip_external_session::{claude::read as claude, codex::read as codex};
use quip_store::{ForeignEntryRole, PreparedForeignNode};
use quip_types::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Facts about a read transcript, before conversion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceFacts {
    /// Genuine prompts in the source, including those summarized by its own
    /// compaction and those before the materialization window.
    pub turns: u64,
    /// The first prompt converted to nodes (1-based).
    pub materialized_from_turn: u64,
    /// Harness entries spliced out by the reader.
    pub spliced_harness: u64,
    /// Things the reader left out on purpose.
    pub info: u32,
    /// Things the reader could not keep.
    pub lossy: u32,
}

/// Facts about a read Claude Code transcript.
pub fn claude_facts(transcript: &claude::Transcript) -> SourceFacts {
    let stats = &transcript.stats;
    let prompts = transcript
        .entries
        .iter()
        .filter(|entry| matches!(entry.body, claude::Body::User { prompt: true, .. }))
        .count() as u64;
    let before = (transcript.compacted.len() + transcript.unmaterialized.len()) as u64;
    SourceFacts {
        turns: prompts + before,
        materialized_from_turn: before + 1,
        spliced_harness: u64::from(stats.harness_spliced),
        info: [
            stats.metadata_lines,
            stats.unknown_types,
            stats.other_branches,
            stats.sidechain_entries,
            stats.agent_calls,
            stats.duplicate_uuids,
            u32::from(stats.partial_last_line),
        ]
        .into_iter()
        .fold(0, u32::saturating_add),
        lossy: [
            stats.invalid_lines,
            stats.oversized_lines,
            stats.broken_links,
            stats.unlinked_lines,
        ]
        .into_iter()
        .fold(0, u32::saturating_add),
    }
}

/// Facts about a read Codex rollout.
pub fn codex_facts(rollout: &codex::Rollout) -> SourceFacts {
    let stats = &rollout.stats;
    let prompts = rollout
        .items
        .iter()
        .filter(|item| matches!(item.kind, codex::ItemKind::Prompt { .. }))
        .count() as u64;
    let before = (rollout.compacted.len() + rollout.unmaterialized.len()) as u64;
    SourceFacts {
        turns: prompts + before,
        materialized_from_turn: before + 1,
        spliced_harness: u64::from(stats.harness_items),
        info: [
            stats.metadata_lines,
            stats.unknown_types,
            stats.rolled_back_items,
            stats.encrypted_items,
            stats.empty_reasoning,
            u32::from(stats.partial_last_line),
        ]
        .into_iter()
        .fold(0, u32::saturating_add),
        lossy: [
            stats.invalid_lines,
            stats.oversized_lines,
            stats.encrypted_compactions,
        ]
        .into_iter()
        .fold(0, u32::saturating_add),
    }
}

/// Finding counts for the preview and the ledger. `missing_sidecars`
/// counts results whose saved full output did not come with the upload.
pub fn finding_counts(
    facts: &SourceFacts,
    prepared: &PreparedForeign,
    missing_sidecars: u32,
) -> FindingCounts {
    let found = &prepared.findings;
    let info = [
        facts.info,
        found.harness_blocks,
        found.notes,
        found.empty_thinking,
        found.redacted_thinking,
        found.duplicate_call_ids,
        found.rewritten_call_ids,
        found.bounded_outputs,
    ]
    .into_iter()
    .fold(0, u32::saturating_add);
    let lossy = [
        facts.lossy,
        found.synthetic_results,
        found.orphan_results,
        found.lossy_arguments,
        found.bounded_arguments,
        found.unsupported_blocks,
        found.rejected_images,
        missing_sidecars,
    ]
    .into_iter()
    .fold(0, u32::saturating_add);
    let structural = prepared.issue_counts.values().fold(0_u32, |total, count| {
        total.saturating_add(u32::try_from(*count).unwrap_or(u32::MAX))
    });
    FindingCounts {
        info,
        lossy,
        structural,
    }
}

/// The sidecar ids Claude results mention that did not arrive with the
/// upload, so their full output is not attached.
pub fn missing_sidecars(transcript: &claude::Transcript, attached: &BTreeSet<String>) -> u32 {
    let mut missing = BTreeSet::new();
    for entry in &transcript.entries {
        let claude::Body::User { blocks, .. } = &entry.body else {
            continue;
        };
        for block in blocks {
            if let claude::UserBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } = block
            {
                let text: Vec<&str> = content
                    .iter()
                    .filter_map(|part| match part {
                        claude::ResultBlock::Text(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                // Only a result whose text names a saved file had one.
                let named =
                    quip_external_session::claude::sidecars::result_ids(None, &text.join("\n"));
                if !named.is_empty()
                    && !attached.contains(tool_use_id)
                    && !named.iter().any(|id| attached.contains(id))
                {
                    missing.insert(tool_use_id.clone());
                }
            }
        }
    }
    u32::try_from(missing.len()).unwrap_or(u32::MAX)
}

/// Whether a ledger key has a form Quip writes itself: a notice, the
/// source's summary, a synthetic result, or `fit`, the key of a fit
/// checkpoint.
fn reserved_key(key: &str) -> bool {
    matches!(key, "fit" | "prior") || key.starts_with("notice:") || key.starts_with("syn:")
}

/// One ledger entry per prepared node. Keys are unique: a repeated source
/// key gets `#2`, `#3`, … and nodes Quip wrote get `notice:start`,
/// `notice:end`, `prior` or `syn:<call id>`. A source key that has one of
/// Quip's own forms, such as a crafted uuid `fit`, starts at `#2`.
pub fn ledger_nodes(entries: Vec<PreparedForeignEntry>) -> Vec<PreparedForeignNode> {
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut parent_key: Option<String> = None;
    let mut notices = 0;
    let mut nodes = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let (base, role) = match entry.role {
            EntryRole::Notice => {
                notices += 1;
                let key = if notices == 1 {
                    "notice:start"
                } else {
                    "notice:end"
                };
                (key.to_owned(), ForeignEntryRole::Notice)
            }
            EntryRole::Synthetic => match &entry.payload {
                NodePayload::Compaction { .. } => {
                    ("prior".to_owned(), ForeignEntryRole::Checkpoint)
                }
                NodePayload::Message(Message {
                    tool_call_id: Some(call),
                    ..
                }) => (format!("syn:{call}"), ForeignEntryRole::Synthetic),
                _ => (format!("syn:{index}"), ForeignEntryRole::Synthetic),
            },
            EntryRole::Source => {
                let role = match &entry.payload {
                    NodePayload::ImportedMetadata(_) => ForeignEntryRole::Metadata,
                    NodePayload::Message(Message {
                        role: Role::Tool, ..
                    }) => ForeignEntryRole::ToolResult,
                    _ if entry.source_lines.len() > 1 => ForeignEntryRole::Merged,
                    _ => ForeignEntryRole::Message,
                };
                let key = entry.source_key.clone().unwrap_or_else(|| {
                    entry.source_lines.first().map_or_else(
                        || format!("entry:{index}"),
                        |line| format!("line:{}", line.number),
                    )
                });
                (key, role)
            }
        };
        let mut suffix = 1;
        if entry.role == EntryRole::Source && reserved_key(&base) {
            suffix = 2;
        }
        let mut key = if suffix > 1 {
            format!("{base}#{suffix}")
        } else {
            base.clone()
        };
        while used.contains(&key) {
            suffix += 1;
            key = format!("{base}#{suffix}");
        }
        used.insert(key.clone());
        let source_sha256 = match entry.source_lines.as_slice() {
            [line] => line.sha256.clone(),
            [] => hex(&Sha256::digest(
                serde_json::to_vec(&entry.payload).unwrap_or_default(),
            )),
            lines => {
                let mut hash = Sha256::new();
                for line in lines {
                    hash.update(line.sha256.as_bytes());
                }
                hex(&hash.finalize())
            }
        };
        let ordinal = entry
            .source_lines
            .first()
            .map_or(0, |line| u64::from(line.number));
        let source_parent_key = parent_key.clone();
        if entry.role == EntryRole::Source {
            parent_key = Some(key.clone());
        }
        nodes.push(PreparedForeignNode {
            source_key: key,
            source_parent_key,
            source_ordinal: ordinal,
            source_sha256,
            role,
            provenance: entry.provenance,
            id: entry.id,
            parent: entry.parent,
            created_at: entry.created_at,
            payload: entry.payload,
        });
    }
    nodes
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}
