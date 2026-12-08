use super::{IssueKind, ProjectionIssue};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// An indivisible range of conversation messages. Compaction must not split a
/// tool-call message from any of its results. Incomplete groups require recovery
/// before sending the transcript to a provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageGroup {
    pub start: usize,
    pub end_exclusive: usize,
    pub tool_call_ids: Vec<String>,
    pub complete: bool,
}

#[derive(Default)]
pub(super) struct MessageShape {
    pub calls: Vec<String>,
    pub result: Option<String>,
    pub is_tool: bool,
}

pub(super) fn group_messages(
    shapes: impl IntoIterator<Item = MessageShape>,
) -> (Vec<MessageGroup>, Vec<ProjectionIssue>) {
    let mut groups: Vec<MessageGroup> = Vec::new();
    let mut issues = Vec::new();
    let mut pending = BTreeSet::new();
    let mut active_valid = true;
    for (index, shape) in shapes.into_iter().enumerate() {
        if !shape.is_tool && !pending.is_empty() {
            issues.push(ProjectionIssue::new(
                IssueKind::IncompleteToolGroup,
                None,
                "tool results are missing before the next conversation message",
            ));
            pending.clear();
        }
        if shape.is_tool {
            if let Some(id) = &shape.result
                && pending.remove(id)
            {
                let group = groups
                    .last_mut()
                    .expect("pending calls have a message group");
                group.end_exclusive = index + 1;
                group.complete = pending.is_empty() && active_valid;
                continue;
            }
            issues.push(ProjectionIssue::new(
                IssueKind::UnmatchedToolResult,
                None,
                "tool result has no matching pending call",
            ));
            // An unrelated result breaks adjacency. Do not attach a later valid
            // result to this orphan's group, or silently cross the broken range.
            pending.clear();
            groups.push(MessageGroup {
                start: index,
                end_exclusive: index + 1,
                tool_call_ids: Vec::new(),
                complete: false,
            });
            continue;
        }
        active_valid = true;
        for id in &shape.calls {
            if id.is_empty() || !pending.insert(id.clone()) {
                active_valid = false;
                issues.push(ProjectionIssue::new(
                    IssueKind::DuplicateToolCall,
                    None,
                    "tool call IDs must be nonempty and unique within their group",
                ));
            }
        }
        groups.push(MessageGroup {
            start: index,
            end_exclusive: index + 1,
            complete: shape.calls.is_empty(),
            tool_call_ids: shape.calls,
        });
    }
    if !pending.is_empty() {
        issues.push(ProjectionIssue::new(
            IssueKind::IncompleteToolGroup,
            None,
            "transcript ends before all tool results arrive",
        ));
    }
    (groups, issues)
}
