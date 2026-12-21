//! On-demand saved message inspection. A new target or history page drops
//! the old reply channel, so even a late read cannot affect the new page.

use super::{Action, App};
use crate::transcript::Item;
use quip_types::NodeId;
use std::ops::Range;
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
pub(super) struct Inspection {
    node: Option<NodeId>,
    reply: Option<oneshot::Receiver<Option<String>>>,
    followed: bool,
    reveal: Option<NodeId>,
}

impl Inspection {
    pub(super) fn loading(&self) -> bool {
        self.reply.is_some()
    }

    pub(super) fn open(&self) -> bool {
        self.node.is_some()
    }

    pub(super) async fn read(&mut self) -> Option<String> {
        self.reply.as_mut()?.await.ok().flatten()
    }
}

impl App {
    pub(super) fn reset_saved(&mut self) {
        self.saved = Inspection::default();
        self.transcript.clear_saved();
    }

    pub(super) fn retain_saved(&mut self) {
        if let Some(node) = self.saved.node
            && !self.transcript.contains_node(node)
        {
            self.reset_saved();
        }
    }

    pub(super) fn close_saved(&mut self) {
        let followed = self.saved.followed;
        let node = self.saved.node;
        let held = self.preserve_saved_drag();
        self.reset_saved();
        if held {
            return;
        }
        if followed {
            self.scroll.scroll_to_end();
        } else if self.fullscreen {
            self.saved.reveal = node;
        }
    }

    pub(super) fn sync_saved(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(node) = self.transcript.saved_toggle() else {
            return;
        };
        self.focus = None;
        if self.saved.node == Some(node) {
            self.close_saved();
            return;
        }
        let Some(session) = &self.session else { return };
        if self.switching || !self.focus_allowed() || !self.transcript.begin_saved(node) {
            return;
        }
        let (reply, receiver) = oneshot::channel();
        self.saved = Inspection {
            node: Some(node),
            reply: Some(receiver),
            followed: self.scroll.following(),
            reveal: None,
        };
        if actions
            .try_send(Action::InspectSaved {
                session_id: session.id,
                node_id: node,
                reply,
            })
            .is_err()
        {
            self.received_saved(None);
        }
    }

    pub(super) fn received_saved(&mut self, text: Option<String>) {
        if self.saved.reply.take().is_none() {
            return;
        }
        if text.is_none() {
            self.saved.node = None;
        } else if self.fullscreen && !self.preserve_saved_drag() {
            self.saved.reveal = self.saved.node;
        }
        self.transcript.finish_saved(text);
    }

    /// The clickable button is the last row of the preview. Its region
    /// includes the entire text it replaces, before live rows are inserted.
    fn saved_rows(&self, node: NodeId) -> Option<Range<usize>> {
        let item = Item::Saved {
            node,
            bottom: false,
        };
        let hit = self
            .transcript
            .drawn()
            .find(|hit| hit.region.item == item)?;
        let end = self.view.transcript.start + hit.rows.end;
        Some(end - hit.region.rows.len()..end)
    }

    fn preserve_saved_drag(&mut self) -> bool {
        let Some(rows) = self.saved.node.and_then(|node| self.saved_rows(node)) else {
            return false;
        };
        self.preserve_drag_before(rows.start)
    }

    pub(super) fn reveal_saved(&mut self, height: usize) {
        if self.saved.reveal.is_none() || height == 0 || !self.focus_allowed() {
            return;
        }
        if let Some(node) = self.saved.reveal.take()
            && let Some(rows) = self.saved_rows(node)
        {
            self.scroll.scroll_to(rows.end - 1, true);
        }
    }
}

#[cfg(test)]
mod tests;
