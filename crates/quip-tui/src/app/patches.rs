//! Patches of the window's edits, so each edit's box shows its diff as Pi's
//! does. The worker's patch task fetches them, edits on screen first, and
//! they are kept by tool ID in a cache bounded at 8 MiB: a settled call's
//! patch never changes.

use super::App;
use crate::{
    network::Action,
    transcript::{DiffView, EditDiff, Item},
};
use quip_types::{SessionId, ToolInvocationId, ToolState};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};
use tokio::sync::mpsc;

/// The cache's bound, counting each converted diff's text and lines.
pub(super) const MAX_PATCH_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Patches {
    /// `None`: the daemon has no patch for the call.
    cache: HashMap<ToolInvocationId, Cached>,
    bytes: usize,
    uses: u64,
    /// Patches dropped from the cache are asked for again only while their
    /// edit is on screen, so a window of large diffs cannot fetch forever.
    evicted: HashSet<ToolInvocationId>,
    /// The daemon cannot send patches.
    pub(super) unsupported: bool,
    /// The last list sent to the worker.
    sent: Option<(SessionId, Vec<ToolInvocationId>)>,
}

struct Cached {
    view: Option<Arc<DiffView>>,
    used: u64,
}

impl Patches {
    pub(super) fn insert(&mut self, tool_id: ToolInvocationId, view: Option<Arc<DiffView>>) {
        self.uses += 1;
        self.evicted.remove(&tool_id);
        let bytes = view.as_ref().map_or(0, |view| view.bytes());
        if let Some(old) = self.cache.insert(
            tool_id,
            Cached {
                view,
                used: self.uses,
            },
        ) {
            self.bytes -= old.view.map_or(0, |view| view.bytes());
        }
        self.bytes += bytes;
        while self.bytes > MAX_PATCH_CACHE_BYTES && self.cache.len() > 1 {
            let Some(oldest) = self
                .cache
                .iter()
                .filter(|(id, _)| **id != tool_id)
                .min_by_key(|(_, cached)| cached.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            let cached = self.cache.remove(&oldest).expect("a cached patch");
            self.bytes -= cached.view.map_or(0, |view| view.bytes());
            self.evicted.insert(oldest);
        }
    }

    /// A cached patch, marked as just used.
    fn get(&mut self, tool_id: ToolInvocationId) -> Option<Option<Arc<DiffView>>> {
        self.uses += 1;
        let cached = self.cache.get_mut(&tool_id)?;
        cached.used = self.uses;
        Some(cached.view.clone())
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Forget what was sent, so the next sync sends its list again.
    pub(super) fn resend(&mut self) {
        self.sent = None;
    }
}

impl App {
    /// Rows of the transcript on screen in the last frame.
    fn transcript_on_screen(&self) -> Range<usize> {
        let (shown, transcript) = (&self.view.shown, &self.view.transcript);
        let start = shown.start.max(transcript.start);
        let end = shown.end.min(transcript.end);
        start.saturating_sub(transcript.start)..end.saturating_sub(transcript.start)
    }

    /// Give each edit of the window what its box shows, and ask the worker
    /// for the patches it lacks: edits on screen first, then the rest of
    /// the window, newest first.
    pub(super) fn sync_patches(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            return;
        };
        let on_screen = self.transcript_on_screen();
        let visible: HashSet<&str> = self
            .transcript
            .regions()
            .iter()
            .filter(|region| region.rows.start < on_screen.end && on_screen.start < region.rows.end)
            .filter_map(|region| match &region.item {
                Item::Tool(call_id) => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        let (mut first, mut rest) = (Vec::new(), Vec::new());
        let mut diffs = HashMap::new();
        for call_id in self.transcript.edits() {
            let summary = self.tool_summaries.get(&call_id);
            let diff = match summary {
                Some(summary)
                    if summary.has_patch
                        && summary.state == ToolState::Settled
                        && summary.is_error != Some(true) =>
                {
                    match self.patches.get(summary.tool_id) {
                        Some(Some(view)) => EditDiff::Ready(view),
                        Some(None) => continue,
                        None if self.patches.unsupported => EditDiff::Unavailable,
                        None => {
                            if visible.contains(call_id.as_str()) {
                                first.push(summary.tool_id);
                            } else if !self.patches.evicted.contains(&summary.tool_id) {
                                rest.push(summary.tool_id);
                            }
                            EditDiff::Loading
                        }
                    }
                }
                Some(_) => continue,
                // Without facts the call cannot be fetched. A daemon too
                // old for them is too old for patches.
                None if self.patches.unsupported => EditDiff::Unavailable,
                None => continue,
            };
            diffs.insert(call_id, diff);
        }
        self.transcript.set_diffs(diffs);
        first.extend(rest);
        let wanted = Some((session_id, first));
        if self.patches.sent != wanted {
            let (session_id, tool_ids) = wanted.clone().expect("a wanted list");
            if actions
                .try_send(Action::ToolPatches {
                    session_id,
                    tool_ids,
                })
                .is_ok()
            {
                self.patches.sent = wanted;
            }
        }
    }
}

#[cfg(test)]
#[path = "patches_tests.rs"]
mod tests;
