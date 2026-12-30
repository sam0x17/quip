//! Patches of the window's edits, so each edit's box shows its diff as the upstream
//! does. The worker's patch task fetches them, edits on screen first, and
//! they are kept by tool ID in a cache bounded at 8 MiB: a settled call's
//! patch never changes. The cache drops the least recently used patch
//! first: those of edits that left the window, then the window's oldest.
//! It never drops one on screen. Once it has dropped one of the window's,
//! it stops asking for the rest of the window, so a window of large diffs
//! is fetched at most once.
//!
//! In regular mode, a change that shows edits' boxes above the screen
//! takes a full reprint, and so would each patch that arrives after it. So
//! Ctrl+O, a saved appearance and Alt+O's toggle first fetch the patches the
//! new boxes show, for at most two seconds, and then change the transcript
//! once (design 3.13). Patches that miss that deadline are held until all of
//! them that are still coming are in, for at most one more reprint.

use super::App;
use crate::{
    network::Action,
    transcript::{DiffView, EditDiff, Item},
};
use quip_types::{Appearance, SessionId, ToolInvocationId, ToolState};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;

/// The cache's bound, counting each converted diff's text and lines.
pub(super) const MAX_PATCH_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// How long a change waits for the patches its boxes show.
pub(super) const PREFETCH_DEADLINE: Duration = Duration::from_secs(2);

/// A change to what the transcript shows.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Change {
    /// Ctrl+O to this state.
    Tools(bool),
    /// An appearance the settings saved.
    Appearance(Appearance),
    /// One more level of this item, as a click on it shows: Alt+O's toggle.
    Item(Item),
}

/// A change waiting for the patches of the edits it shows.
pub(super) struct Prefetch {
    pub(super) change: Change,
    /// Patches asked for, newest edit first.
    wanted: Vec<ToolInvocationId>,
    /// When the change is made whatever has arrived, as the app's clock
    /// reads it.
    deadline: Duration,
}

#[derive(Default)]
pub(super) struct Patches {
    /// `None`: the daemon has no patch for the call.
    cache: HashMap<ToolInvocationId, Cached>,
    bytes: usize,
    uses: u64,
    /// Patches dropped from the cache are asked for again only while their
    /// edit is on screen, so a window of large diffs cannot fetch forever.
    evicted: HashSet<ToolInvocationId>,
    /// Edits on screen at the last sync, whose patches are never dropped.
    on_screen: HashSet<ToolInvocationId>,
    /// Patches the daemon could not send, until the worker reconnects.
    failures: HashSet<ToolInvocationId>,
    /// The daemon cannot send patches.
    pub(super) unsupported: bool,
    /// The serial of the last patch taken in.
    seen: u64,
    /// The last list sent to the worker, with the serial it was sent at.
    sent: Option<(SessionId, Vec<ToolInvocationId>, u64)>,
    /// Patches a change went without at its deadline, which are shown
    /// together once all of them that are still asked for are in.
    late: HashSet<ToolInvocationId>,
}

struct Cached {
    view: Option<Arc<DiffView>>,
    bytes: usize,
    used: u64,
}

impl Patches {
    /// Take in the patch task's answer number `serial` for `tool_id`.
    pub(super) fn insert(
        &mut self,
        tool_id: ToolInvocationId,
        view: Option<Arc<DiffView>>,
        serial: u64,
    ) {
        self.uses += 1;
        self.seen = self.seen.max(serial);
        self.evicted.remove(&tool_id);
        self.failures.remove(&tool_id);
        let bytes = view.as_ref().map_or(0, |view| view.bytes());
        if let Some(old) = self.cache.insert(
            tool_id,
            Cached {
                view,
                bytes,
                used: self.uses,
            },
        ) {
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        while self.bytes > MAX_PATCH_CACHE_BYTES && self.cache.len() > 1 {
            // Patches on screen stay, even over the bound.
            let Some(oldest) = self
                .cache
                .iter()
                .filter(|(id, _)| **id != tool_id && !self.on_screen.contains(*id))
                .min_by_key(|(_, cached)| cached.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            let cached = self.cache.remove(&oldest).expect("a cached patch");
            self.bytes -= cached.bytes;
            self.evicted.insert(oldest);
        }
    }

    /// A cached patch.
    fn get(&self, tool_id: ToolInvocationId) -> Option<Option<Arc<DiffView>>> {
        Some(self.cache.get(&tool_id)?.view.clone())
    }

    /// Mark the cached patches of `tool_ids` as used, in that order.
    fn touch(&mut self, tool_ids: impl Iterator<Item = ToolInvocationId>) {
        for tool_id in tool_ids {
            if let Some(cached) = self.cache.get_mut(&tool_id) {
                self.uses += 1;
                cached.used = self.uses;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Forget what was sent, so the next sync sends its list again.
    pub(super) fn resend(&mut self) {
        self.sent = None;
    }

    /// The daemon could not send the patch of `tool_id`.
    pub(super) fn failed(&mut self, tool_id: ToolInvocationId) {
        self.failures.insert(tool_id);
    }

    /// Ask again for the patches that failed.
    pub(super) fn retry(&mut self) {
        self.failures.clear();
    }

    /// Whether the patch of `tool_id` needs no more waiting: it arrived,
    /// failed or was dropped, or the daemon sends none.
    fn settled(&self, tool_id: ToolInvocationId) -> bool {
        self.unsupported
            || self.cache.contains_key(&tool_id)
            || self.failures.contains(&tool_id)
            || self.evicted.contains(&tool_id)
    }
}

impl App {
    /// Make `change`. In regular mode it first waits, for at most
    /// [`PREFETCH_DEADLINE`], for the patches of the edits it shows in
    /// the full box that the cache lacks, so the transcript changes once.
    pub(super) fn change_display(&mut self, change: Change) {
        // A change still waiting is made first, so this one starts from it.
        if let Some(waiting) = self.prefetch.take() {
            self.apply_change(waiting.change);
        }
        let wanted: Vec<ToolInvocationId> = if self.fullscreen {
            Vec::new()
        } else {
            let edits = match &change {
                Change::Tools(tools) => {
                    let collapse = self.transcript.collapse();
                    self.transcript.edits_with(*tools, collapse)
                }
                Change::Appearance(appearance) => self
                    .transcript
                    .edits_with(appearance.expand_tool_output, appearance.collapse),
                Change::Item(item) => {
                    self.refresh_transcript();
                    self.transcript.edits_toggling(item)
                }
            };
            edits
                .iter()
                .filter_map(|call_id| self.tool_summaries.get(call_id))
                .filter(|summary| fetchable(summary))
                .map(|summary| summary.tool_id)
                .filter(|tool_id| !self.patches.settled(*tool_id))
                .collect()
        };
        if wanted.is_empty() {
            self.apply_change(change);
            return;
        }
        self.prefetch = Some(Prefetch {
            change,
            wanted,
            deadline: self.clock.since(self.started) + PREFETCH_DEADLINE,
        });
    }

    fn apply_change(&mut self, change: Change) {
        match change {
            Change::Tools(tools) => {
                // Expanded before a chat has messages, the fullscreen view
                // shows the header and the listing from their first row,
                // not the end of the listing.
                if tools && !self.startup_expanded && self.fullscreen && self.transcript.is_empty()
                {
                    self.scroll.hold_start();
                }
                self.job_toggles.clear();
                self.tools = tools;
                self.startup_expanded = tools;
                self.transcript.set_visibility(self.thinking, self.tools);
                let state = if self.tools { "expanded" } else { "collapsed" };
                self.transcript
                    .add_notice(format!("Tool output: {state}"), true);
            }
            Change::Appearance(appearance) => self.apply_appearance(appearance),
            Change::Item(item) => {
                self.refresh_transcript();
                self.transcript.toggle(&item);
            }
        }
        // The next frame shows the diffs that are in, not boxes without them.
        self.update_diffs();
    }

    /// Make the waiting change once its patches are in or its deadline has
    /// passed. Patches still missing then are held until all of them that
    /// are still asked for are in. Returns whether the change was made.
    pub(super) fn poll_prefetch(&mut self) -> bool {
        let Some(prefetch) = &self.prefetch else {
            return false;
        };
        let late: HashSet<ToolInvocationId> = prefetch
            .wanted
            .iter()
            .copied()
            .filter(|tool_id| !self.patches.settled(*tool_id))
            .collect();
        if !late.is_empty() && self.clock.since(self.started) < prefetch.deadline {
            return false;
        }
        let change = prefetch.change.clone();
        self.prefetch = None;
        self.patches.late = late;
        self.apply_change(change);
        true
    }

    /// Rows of the transcript on screen in the last frame.
    fn transcript_on_screen(&self) -> Range<usize> {
        let (shown, transcript) = (&self.view.shown, &self.view.transcript);
        let start = shown.start.max(transcript.start);
        let end = shown.end.min(transcript.end);
        start.saturating_sub(transcript.start)..end.saturating_sub(transcript.start)
    }

    /// Give each edit of the window what its box shows, and ask the worker
    /// for the patches it lacks: edits on screen first, then, while the
    /// window's patches fit in the cache, the rest of the window, newest
    /// first.
    pub(super) fn sync_patches(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(mut wanted) = self.update_diffs() else {
            return;
        };
        if self.anonymous.active() {
            // The private worker reads patches serially on the same socket
            // as the user's messages. Its next update requests the next one.
            wanted.1.truncate(1);
        }
        let wanted = Some(wanted);
        if self.patches.sent != wanted {
            let (session_id, tool_ids, seen) = wanted.clone().expect("a wanted list");
            if actions
                .try_send(Action::ToolPatches {
                    session_id,
                    tool_ids,
                    seen,
                })
                .is_ok()
            {
                self.patches.sent = wanted;
            }
        }
    }

    /// Give each edit of the window what its box shows, and return the
    /// patches to ask for, with the serial of the last patch taken in.
    fn update_diffs(&mut self) -> Option<(SessionId, Vec<ToolInvocationId>, u64)> {
        let session_id = self.session.as_ref()?.id;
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
        // The window's fetchable edits, newest first, and those on screen.
        let mut window = Vec::new();
        let mut on_screen = HashSet::new();
        // Edits whose patch is in, which wait while it is late.
        let mut ready = Vec::new();
        for call_id in self.transcript.edits() {
            let summary = self.tool_summaries.get(&call_id);
            let diff = match summary {
                Some(summary) if fetchable(summary) => {
                    let shown = visible.contains(call_id.as_str());
                    window.push(summary.tool_id);
                    if shown {
                        on_screen.insert(summary.tool_id);
                    }
                    match self.patches.get(summary.tool_id) {
                        Some(Some(view)) => {
                            ready.push((call_id.clone(), summary.tool_id));
                            EditDiff::Ready(view)
                        }
                        Some(None) => continue,
                        None if self.patches.unsupported => EditDiff::Unavailable,
                        None if self.patches.failures.contains(&summary.tool_id) => {
                            EditDiff::Failed
                        }
                        None => {
                            if shown {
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
        // Once a patch of the window was dropped, the window's patches do
        // not fit, and each patch fetched off screen would only drop another.
        let fits = !window.iter().any(|id| self.patches.evicted.contains(id));
        // Oldest first, so the newest edits are the most recently used.
        self.patches.touch(window.into_iter().rev());
        self.patches.on_screen = on_screen;
        if fits {
            first.extend(rest);
        }
        // A waiting change's patches come before all others.
        if let Some(prefetch) = &self.prefetch {
            let waiting: Vec<ToolInvocationId> = prefetch
                .wanted
                .iter()
                .copied()
                .filter(|tool_id| !self.patches.settled(*tool_id))
                .collect();
            first.retain(|tool_id| !waiting.contains(tool_id));
            first.splice(0..0, waiting);
        }
        // Late patches show together once all of them that are still asked
        // for are in. One not asked for will not come: its edit left the
        // window or the chat, or is off screen while the window's patches do
        // not fit.
        let asked: HashSet<ToolInvocationId> = first.iter().copied().collect();
        let late: HashSet<ToolInvocationId> = self
            .patches
            .late
            .iter()
            .copied()
            .filter(|tool_id| asked.contains(tool_id) || self.patches.settled(*tool_id))
            .collect();
        self.patches.late = if late.iter().all(|tool_id| self.patches.settled(*tool_id)) {
            HashSet::new()
        } else {
            late
        };
        for (call_id, tool_id) in ready {
            if self.patches.late.contains(&tool_id) {
                diffs.insert(call_id, EditDiff::Loading);
            }
        }
        self.transcript.set_diffs(diffs);
        Some((session_id, first, self.patches.seen))
    }
}

/// Whether the call's facts say its patch can be fetched: a settled,
/// successful edit that recorded one.
fn fetchable(summary: &quip_types::ToolSummary) -> bool {
    summary.has_patch
        && summary.state == ToolState::Settled
        && !summary.uncertain
        && summary.is_error != Some(true)
}

#[cfg(test)]
#[path = "patches_tests.rs"]
mod tests;
