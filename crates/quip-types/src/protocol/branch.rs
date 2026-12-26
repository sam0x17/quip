//! Compact history for the terminal. The journal and session exports
//! retain every identifier on every node.

use super::*;

/// Newest first, like ordinary history. Each entry's parent is the next
/// entry's ID. The oldest entry carries the shared IDs and its own parent.
/// Keep the array at the same JSON depth as Nodes so deeply nested imports
/// stay within the decoder's recursion limit.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BranchPage(Vec<Entry>);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Origin {
    session_id: SessionId,
    branch_id: BranchId,
    parent: Option<NodeId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    id: NodeId,
    payload: NodePayload,
    created_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
}

impl BranchPage {
    /// Keep ordinary replies for short pages and pages crossing a fork.
    pub fn reply(nodes: Vec<ConversationNode>) -> ServerResult {
        if nodes.len() < 2
            || nodes.windows(2).any(|pair| {
                pair[0].session_id != pair[1].session_id
                    || pair[0].branch_id != pair[1].branch_id
                    || pair[0].parent != Some(pair[1].id)
            })
        {
            return ServerResult::Nodes(nodes);
        }
        let oldest = nodes.len() - 1;
        let entries = nodes
            .into_iter()
            .enumerate()
            .map(|(index, node)| {
                let ConversationNode {
                    id,
                    payload,
                    created_at,
                    step_ms,
                    session_id,
                    branch_id,
                    parent,
                } = node;
                Entry {
                    id,
                    payload,
                    created_at,
                    step_ms,
                    origin: (index == oldest).then_some(Origin {
                        session_id,
                        branch_id,
                        parent,
                    }),
                }
            })
            .collect();
        ServerResult::BranchPage(Self(entries))
    }

    /// Expand directly into the terminal's oldest-first order. Reject a
    /// missing or duplicate origin instead of fabricating a parent link.
    pub fn into_chronological(mut self) -> Option<Vec<ConversationNode>> {
        let Origin {
            session_id,
            branch_id,
            mut parent,
        } = self.0.last_mut()?.origin.take()?;
        let mut nodes = Vec::with_capacity(self.0.len());
        for entry in self.0.into_iter().rev() {
            if entry.origin.is_some() {
                return None;
            }
            nodes.push(ConversationNode {
                session_id,
                branch_id,
                parent,
                id: entry.id,
                payload: entry.payload,
                created_at: entry.created_at,
                step_ms: entry.step_ms,
            });
            parent = Some(entry.id);
        }
        Some(nodes)
    }
}
