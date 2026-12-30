//! An approved reviewer may recover a missing rule from before the last
//! checkpoint. Match only the proposed lines, never materialize the full
//! conversation, and never treat a checkpoint's own quotes as evidence.

use super::{
    CompactionError, CompactionPlan, PreparedCheckpoint, assemble_review_checkpoint, estimate_text,
    facts, split_import_notices, validate_review_summary,
};
use crate::executor::Journal;
use quip_types::{
    Branch, ContentBlock, ConversationNode, IMPORT_BOUNDARY_KIND, IMPORT_END_NOTICE,
    MAX_QUERY_ITEMS, NodeId, NodePayload, Role, is_import_start_notice,
};
use std::collections::{HashMap, HashSet};

/// Prepare the reviewer's handoff without another model request.
/// The daemon verifies that `approved.head` is still an ancestor and no edit
/// or competing checkpoint intervened before advancing the context revision.
pub async fn prepare_review_checkpoint(
    plan: CompactionPlan<'_>,
    summary: &str,
    journal: &dyn Journal,
    approved: &Branch,
) -> Result<PreparedCheckpoint, CompactionError> {
    prepare(plan, summary, approved, |before, first| {
        journal.history_page(approved, before, first, MAX_QUERY_ITEMS)
    })
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Evidence {
    Missing,
    Matched,
    Verified,
    Superseded,
}

pub(super) async fn prepare<F>(
    plan: CompactionPlan<'_>,
    summary: &str,
    approved: &Branch,
    mut read: impl FnMut(Option<NodeId>, NodeId) -> F,
) -> Result<PreparedCheckpoint, CompactionError>
where
    F: Future<Output = quip_store::Result<Vec<ConversationNode>>>,
{
    let limit = plan.maximum_summary_tokens;
    let tokens = estimate_text(summary).tokens;
    if tokens > limit {
        return Err(CompactionError::SummaryTooLarge { tokens, limit });
    }
    validate_review_summary(summary)?;
    let summary = facts::trim_summary(summary);
    let Some(previous) = plan.projection.checkpoint_summary.as_deref() else {
        return assemble_review_checkpoint(plan, summary, &[]);
    };
    let active = facts::accepted_rules(split_import_notices(previous).body);
    let mut rules = facts::requested_rules(summary);
    // An already active instruction can share a message with a lost
    // one. It still counts toward matching the whole message.
    let cited = rules
        .iter()
        .map(|(_, line)| *line)
        .filter(|line| *line != "RETIRED" && !line.starts_with("RETIRED "))
        .collect();
    rules.retain(|(key, line)| {
        *line != "RETIRED"
            && !line.starts_with("RETIRED ")
            && !active.iter().any(|(k, v)| k == key || v == line)
    });
    if rules.is_empty() {
        return assemble_review_checkpoint(plan, summary, &[]);
    }

    // The normal merge checks the visible prefix. Exclude the entire
    // projection here, in particular the live tail and any kept messages
    // whose original nodes predate the previous checkpoint.
    let visible: HashSet<_> = plan.projection.message_source_ids().collect();
    let mut evidence = vec![Evidence::Missing; rules.len()];
    let matches = |content: &[ContentBlock]| {
        let [ContentBlock::Text { text, .. }] = content else {
            return Vec::new();
        };
        let direct: HashSet<_> = facts::direct_lines(text, &cited).collect();
        rules
            .iter()
            .enumerate()
            .filter_map(|(i, (_, line))| direct.contains(line).then_some(i))
            .collect()
    };
    let invalid = || CompactionError::InvalidProjection("cannot verify earlier user instructions");
    let mut edits = HashMap::new();
    let mut importing = false;
    let mut before = None;
    let mut next = approved.head;
    while let Some(first) = next {
        let page = read(before, first).await.map_err(|_| invalid())?;
        if page.is_empty() {
            return Err(invalid());
        }
        for node in page {
            if Some(node.id) != next || node.session_id != approved.session_id {
                return Err(invalid());
            }
            next = node.parent;
            before = Some(node.id);
            let edited = edits.remove(&node.id);
            match node.payload {
                NodePayload::ContextEdit {
                    target,
                    replacement,
                } => {
                    // Newest edit wins. Store only matching indices, including
                    // an empty set for deletion or a non-text replacement.
                    edits
                        .entry(target)
                        .or_insert_with(|| replacement.as_deref().map_or_else(Vec::new, matches));
                }
                NodePayload::CustomMessage { kind, content, .. }
                    if kind == IMPORT_BOUNDARY_KIND =>
                {
                    let [ContentBlock::Text { text, .. }] = &*content else {
                        return Err(invalid());
                    };
                    if edited.is_some() {
                        return Err(invalid());
                    }
                    if !importing && text == IMPORT_END_NOTICE {
                        importing = true;
                    } else if importing && is_import_start_notice(text) {
                        importing = false;
                    } else {
                        return Err(invalid());
                    }
                }
                NodePayload::Message(message)
                    if message.role == Role::User && !importing && !visible.contains(&node.id) =>
                {
                    for i in edited.unwrap_or_else(|| matches(&message.content)) {
                        if evidence[i] == Evidence::Missing {
                            evidence[i] = Evidence::Matched;
                        }
                    }
                }
                NodePayload::Compaction { summary, .. } if !importing => {
                    let old = facts::accepted_rules(split_import_notices(&summary).body);
                    for ((key, line), state) in rules.iter().zip(&mut evidence) {
                        // An accepted entry subsequently replaced or dropped
                        // cannot be recovered under its old key or a new one.
                        // Permit a fresh user instruction after its removal.
                        if *state != Evidence::Verified
                            && old.iter().any(|(k, v)| k == key || v == line)
                        {
                            *state = Evidence::Superseded;
                        } else if *state == Evidence::Matched {
                            *state = Evidence::Verified;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if importing || !edits.is_empty() || approved.head.is_none() {
        return Err(invalid());
    }
    let recovered = rules
        .into_iter()
        .zip(evidence)
        .filter_map(|(entry, state)| {
            matches!(state, Evidence::Matched | Evidence::Verified).then_some(entry)
        })
        .collect::<Vec<_>>();
    assemble_review_checkpoint(plan, summary, &recovered)
}
