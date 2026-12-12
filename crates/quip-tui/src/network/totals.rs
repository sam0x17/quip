//! The footer's token totals: the whole chat's, every branch and the
//! history before the shown window included (performance design R-P8).
//!
//! The daemon's session statistics count each node of a chat once, an
//! import's usage from the file it read. Before the worker shows a chat, and
//! whenever the chat's active branch changes, it reads them between its read
//! of the branch and its read of the newest window, so that both reads
//! bracket the statistics. Afterwards it adds what each node it reads on the
//! active branch adds, by the statistics' rules, instead of having the daemon
//! read the whole chat at every reply. When more nodes arrived than a window
//! holds, or the chat grew while the statistics were read, it reads them
//! again until a read of the branch right after them still ends where the
//! last one did.

use super::{Update, Worker};
use crate::TuiError;
use quip_runtime::RuntimeError;
use quip_types::{
    Branch, BranchId, ClientAction, ConversationNode, ImportedMetadata, NodeId, NodePayload, Role,
    ServerResult, SessionId, TokenUsage, is_shutdown_refusal,
};
use serde_json::Value;
use std::time::Duration;

/// How often the statistics are read when the chat keeps growing while they
/// are read. The last reading then stands, which can miss what one reply
/// adds while it is answered.
const READS: usize = 3;

/// How long one reading may take. The statistics read every node of the
/// chat, which for a large chat whose journal is not in the page cache takes
/// seconds (4.3 s on the performance harness's 10M-token chat on a loaded
/// Mac), beyond the worker's usual limit for a request, whose expiry would
/// close the connection and fail the attach.
const STATS_TIMEOUT: Duration = Duration::from_secs(30);

/// The attached chat's totals, the node they end at, and what the client was
/// last sent.
#[derive(Debug, Default)]
pub(super) struct Totals {
    /// The chat and active branch the statistics were read for. Another chat
    /// or branch reads them again.
    read: Option<(SessionId, BranchId)>,
    /// The last node of that branch the totals count, and the totals. `None`
    /// when the daemon could not count them: they are not asked for again
    /// until the chat or branch changes, and the client counts the nodes it
    /// has read instead.
    counted: Option<(Option<NodeId>, TokenUsage)>,
    sent: Option<(SessionId, Option<TokenUsage>)>,
}

#[cfg(test)]
impl Totals {
    /// Totals for `session`'s `branch` that the daemon could not count, as
    /// the client was told: refreshes of that branch read no statistics.
    pub(super) fn uncounted(session: SessionId, branch: BranchId) -> Self {
        Self {
            read: Some((session, branch)),
            counted: None,
            sent: Some((session, None)),
        }
    }
}

/// The statistics a window read follows ([`Worker::totals_before`]).
pub(super) enum Before {
    /// The totals belong to this chat and branch; the window extends them.
    Extend,
    /// Read while the branch ended at `head`, as read just before them.
    /// `usage` is `None` when the daemon could not count them.
    Read {
        head: Option<NodeId>,
        usage: Option<TokenUsage>,
    },
}

impl Worker {
    /// Before the newest window of `branch` is read, and after `branch`
    /// itself: the chat's statistics when the totals count another chat or
    /// branch, or always when the chat is being shown (`showing`).
    pub(super) async fn totals_before(
        &mut self,
        session_id: SessionId,
        branch: &Branch,
        showing: bool,
    ) -> Result<Before, TuiError> {
        if showing {
            // The client may have forgotten them since they were sent.
            self.totals.sent = None;
        } else if self.totals.read == Some((session_id, branch.id)) {
            return Ok(Before::Extend);
        }
        let usage = self.session_usage(session_id).await?;
        Ok(Before::Read {
            head: branch.head,
            usage,
        })
    }

    /// Brings the totals to the end of `nodes`, the newest window of
    /// `branch` read after [`Worker::totals_before`]. [`Worker::send_totals`]
    /// sends them.
    pub(super) async fn count_totals(
        &mut self,
        session_id: SessionId,
        branch: BranchId,
        before: Before,
        nodes: &[ConversationNode],
    ) -> Result<(), TuiError> {
        let end = nodes.last().map(|node| node.id);
        let counted = match before {
            Before::Read { usage: None, .. } => Ok(None),
            // Nothing was appended between the read of the branch before the
            // statistics and the window's read after them.
            Before::Read {
                head,
                usage: Some(usage),
            } if head == end => Ok(Some((end, usage))),
            Before::Read { .. } => self.settle_totals(session_id, branch, end).await,
            Before::Extend => match self.totals.counted.take() {
                None => Ok(None),
                Some((tail, usage)) => match extend(tail, usage, nodes) {
                    Some(counted) => Ok(Some(counted)),
                    // More arrived than the window holds.
                    None => self.settle_totals(session_id, branch, end).await,
                },
            },
        };
        let counted = match counted {
            Ok(counted) => counted,
            Err(error) => {
                // Read again once the daemon answers.
                self.totals.read = None;
                return Err(error);
            }
        };
        self.totals.read = Some((session_id, branch));
        self.totals.counted = counted;
        Ok(())
    }

    /// Sends the totals of `session_id` to the client when they changed
    /// since it was last sent them. The client keeps one chat's totals, so
    /// an attach sends another chat's right before the chat itself, after
    /// the steps that can fail, while the chat it still shows keeps its own.
    pub(super) async fn send_totals(&mut self, session_id: SessionId) {
        if self.totals.read.is_none_or(|(chat, _)| chat != session_id) {
            return;
        }
        let usage = self.totals.counted.as_ref().map(|(_, usage)| usage.clone());
        let sent = Some((session_id, usage.clone()));
        if self.totals.sent != sent {
            self.totals.sent = sent;
            self.emit(Update::Totals { session_id, usage }).await;
        }
    }

    /// Reads the statistics until a read of `branch` right after them still
    /// ends at `end`, where the last read of it ended, so that nothing was
    /// appended while they were counted. Returns the totals and the node
    /// they end at.
    async fn settle_totals(
        &mut self,
        session_id: SessionId,
        branch: BranchId,
        mut end: Option<NodeId>,
    ) -> Result<Option<(Option<NodeId>, TokenUsage)>, TuiError> {
        let mut last = None;
        for _ in 0..READS {
            let Some(usage) = self.session_usage(session_id).await? else {
                return Ok(None);
            };
            let head = self.branch(branch).await?.head;
            if head == end {
                return Ok(Some((end, usage)));
            }
            end = head;
            last = Some((head, usage));
        }
        Ok(last)
    }

    /// The chat's token totals from its session statistics, or `None` when
    /// the daemon could not count them. A connection that failed, or a
    /// daemon that stops, fails as the worker's other reads do.
    async fn session_usage(
        &mut self,
        session_id: SessionId,
    ) -> Result<Option<TokenUsage>, TuiError> {
        let stats = ClientAction::GetSessionStats { session_id };
        match self.ask_within(stats, STATS_TIMEOUT).await {
            Ok(ServerResult::SessionStats(stats)) => Ok(Some(stats.usage)),
            Ok(_) => Ok(None),
            Err(TuiError::Runtime(RuntimeError::Remote(error))) if !is_shutdown_refusal(&error) => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

/// `usage`, the totals up to `tail`, plus what the nodes of `nodes` after
/// `tail` add, or `None` when `nodes` does not reach back to `tail`.
fn extend(
    tail: Option<NodeId>,
    mut usage: TokenUsage,
    nodes: &[ConversationNode],
) -> Option<(Option<NodeId>, TokenUsage)> {
    let start = match tail {
        Some(tail) => nodes.iter().position(|node| node.id == tail)? + 1,
        // An empty branch: the window must begin at its first node.
        None if nodes.first().is_none_or(|node| node.parent.is_none()) => 0,
        None => return None,
    };
    for node in &nodes[start..] {
        if let Some(more) = counted(node) {
            add(&mut usage, &more);
        }
    }
    Some((nodes.last().map(|node| node.id).or(tail), usage))
}

/// What `node` adds to the chat's token totals, as the daemon's session
/// statistics count it: the usage of an assistant reply, of an interrupted
/// one unless it only records an uncertain tool call, of a tool result, and
/// a usage entry an import kept. Input counts the whole prompt
/// ([`TokenUsage::prompt`]): a local model's usage holds the cached part
/// inside its input, and a Claude or Codex reply's and an imported entry's
/// beside it.
pub(crate) fn counted(node: &ConversationNode) -> Option<TokenUsage> {
    let (usage, cache_apart) = match &node.payload {
        NodePayload::Message(message) if matches!(message.role, Role::Assistant | Role::Tool) => (
            message.usage.as_ref()?,
            TokenUsage::cache_apart_for(message.model.as_deref()),
        ),
        NodePayload::InterruptedAssistant {
            usage,
            model,
            partial_response,
            ..
        } if partial_response.get("kind").and_then(Value::as_str) != Some("tool_uncertainty") => (
            usage.as_ref()?,
            TokenUsage::cache_apart_for(model.as_deref()),
        ),
        NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage)) => (usage, true),
        _ => return None,
    };
    Some(TokenUsage {
        input: usage.prompt(cache_apart),
        ..usage.clone()
    })
}

/// Adds `more` to `totals`, saturating as the statistics do.
pub(crate) fn add(totals: &mut TokenUsage, more: &TokenUsage) {
    totals.input = totals.input.saturating_add(more.input);
    totals.output = totals.output.saturating_add(more.output);
    totals.cache_read = totals.cache_read.saturating_add(more.cache_read);
    totals.cache_write = totals.cache_write.saturating_add(more.cache_write);
}
