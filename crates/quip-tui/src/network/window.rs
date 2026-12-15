//! The newest page of the attached chat's active branch as the client shows
//! it, and the reads that keep it current (performance design R-P3).
//!
//! The worker reads a branch's newest page in full when a chat is shown,
//! when its active branch changes and after `/latest`. While the client
//! shows that page, a refresh that finds the branch changed asks only for
//! the nodes after the page's newest (`ReadBranchAfter`) and extends the
//! page with them, letting its oldest nodes go as the daemon's page bounds
//! would, so the client gets the page a full read would return without the
//! daemon reading, sending and the worker decoding all of it at every reply.
//! A reply that does not reach back to that node is itself the branch's
//! newest page and replaces the shown one; a node the daemon no longer finds
//! on the branch's path, or a daemon that cannot read the request, makes the
//! worker read the page in full.

use super::Worker;
use crate::TuiError;
use quip_runtime::RuntimeError;
use quip_types::{
    BranchId, ClientAction, ConversationNode, ErrorCode, MAX_PAGE_BYTES, NodeId, ServerResult,
};

/// Nodes in one page, the limit of every read of a branch's history.
pub(super) const PAGE: u32 = 100;

/// The page the client shows, if it shows the newest page of a branch.
#[derive(Default)]
pub(super) struct Window {
    shown: Option<Shown>,
}

/// The newest page of a branch, as the client was sent it.
pub(super) struct Shown {
    branch: BranchId,
    /// Oldest first.
    nodes: Vec<ConversationNode>,
    /// Each node's record size, measured when the page first grows.
    sizes: Option<Vec<usize>>,
}

impl Shown {
    pub(super) fn new(branch: BranchId, nodes: Vec<ConversationNode>) -> Self {
        Self {
            branch,
            nodes,
            sizes: None,
        }
    }

    fn sizes(&mut self) -> &[usize] {
        self.sizes
            .get_or_insert_with(|| self.nodes.iter().map(record_bytes).collect())
    }
}

/// What a read changes in the shown page, kept once the client has the page
/// ([`Window::keep`]).
pub(super) enum Change {
    /// The client shows this page instead.
    Replace(Shown),
    /// The page that ends at `after` loses its `dropped` oldest nodes and
    /// gains `newer`, whose record sizes are `sizes`.
    Extend {
        branch: BranchId,
        after: NodeId,
        dropped: usize,
        newer: Vec<ConversationNode>,
        sizes: Vec<usize>,
    },
}

impl Window {
    /// The client shows another page than the newest, or no chat: the next
    /// read of the newest page is a full one.
    pub(super) fn forget(&mut self) {
        self.shown = None;
    }

    /// The client now shows the page a read returned.
    pub(super) fn keep(&mut self, change: Change) {
        match change {
            Change::Replace(shown) => self.shown = Some(shown),
            Change::Extend {
                branch,
                after,
                dropped,
                newer,
                sizes,
            } => {
                let Some(shown) = self.shown.as_mut().filter(|shown| {
                    shown.branch == branch && shown.nodes.last().map(|node| node.id) == Some(after)
                }) else {
                    // Not the page the read extended: read in full next time.
                    self.shown = None;
                    return;
                };
                shown.nodes.drain(..dropped);
                shown.nodes.extend(newer);
                if let Some(old) = shown.sizes.as_mut() {
                    old.drain(..dropped);
                    old.extend(sizes);
                }
            }
        }
    }

    /// The newest window, for extending a count completed in the background.
    pub(super) fn nodes(&self, branch: BranchId) -> Option<&[ConversationNode]> {
        let shown = self.shown.as_ref().filter(|shown| shown.branch == branch)?;
        Some(&shown.nodes)
    }

    /// The newest node of the page the client shows of `branch`, if it
    /// shows that branch's newest page.
    pub(super) fn newest(&self, branch: BranchId) -> Option<NodeId> {
        self.nodes(branch)?.last().map(|node| node.id)
    }

    /// The page the shown one becomes with `newer`, the nodes after its
    /// newest, oldest first: the newest nodes within the daemon's page
    /// bounds. `newer` came in one page, so it always stays whole.
    fn extended(&mut self, newer: Vec<ConversationNode>) -> (Vec<ConversationNode>, Change) {
        let shown = self.shown.as_mut().expect("a shown page to extend");
        let after = shown.nodes.last().map(|node| node.id);
        let sizes: Vec<usize> = newer.iter().map(record_bytes).collect();
        let mut dropped = 0;
        // Nothing new leaves the page as it was, without measuring it.
        if !newer.is_empty() {
            let old = shown.sizes();
            let count = old.len() + newer.len();
            let mut bytes = old.iter().chain(&sizes).sum::<usize>();
            while dropped < old.len() && (count - dropped > PAGE as usize || bytes > MAX_PAGE_BYTES)
            {
                bytes -= old[dropped];
                dropped += 1;
            }
        }
        let page = shown.nodes[dropped..]
            .iter()
            .chain(&newer)
            .cloned()
            .collect();
        let change = Change::Extend {
            branch: shown.branch,
            after: after.expect("a shown page with a newest node"),
            dropped,
            newer,
            sizes,
        };
        (page, change)
    }
}

impl Worker {
    /// The newest page of `branch`, oldest node first, and what the worker
    /// keeps once the client has it. When the client shows an earlier
    /// newest page of the branch, only the nodes after it are read.
    pub(super) async fn newest_page(
        &mut self,
        branch: BranchId,
    ) -> Result<(Vec<ConversationNode>, Change), TuiError> {
        if let Some(after) = self.window.newest(branch) {
            match self
                .ask(ClientAction::ReadBranchAfter {
                    branch_id: branch,
                    after,
                    limit: PAGE,
                })
                .await
            {
                Ok(ServerResult::Nodes(mut newer)) => {
                    newer.reverse();
                    if newer
                        .first()
                        .is_none_or(|first| first.parent == Some(after))
                    {
                        return Ok(self.window.extended(newer));
                    }
                    // More arrived than a page holds: this is the newest page.
                    return Ok((newer.clone(), Change::Replace(Shown::new(branch, newer))));
                }
                Ok(_) => return Err(TuiError::Message("unexpected history response".into())),
                Err(TuiError::Runtime(RuntimeError::Remote(error)))
                    if matches!(error.code, ErrorCode::Conflict | ErrorCode::InvalidRequest) => {}
                Err(error) => return Err(error),
            }
        }
        let nodes = self.history(branch, None).await?;
        Ok((nodes.clone(), Change::Replace(Shown::new(branch, nodes))))
    }
}

/// The size of `node`'s journal record, as this build writes it.
fn record_bytes(node: &ConversationNode) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Writing to a counter cannot fail; a node that cannot be written
    // counts what was written before the failure.
    let _ = serde_json::to_writer(&mut count, node);
    count.0
}
