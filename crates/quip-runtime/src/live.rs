//! Bounded ephemeral previews. The journal remains the source of truth.

use quip_agent::executor::TurnObserver;
use quip_types::*;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

mod wait;

pub(crate) use wait::{WaitEvents, wait_events};

const RETAIN_COMPLETED: usize = 64;

#[derive(Default)]
struct State {
    slots: HashMap<RunId, Slot>,
    sequence: u64,
    /// Made by a run's first watcher and dropped once no receiver remains.
    /// Kept apart from the slots, so a watcher can wait for a run that has
    /// not begun and keeps waking when a resumed epoch replaces its slot.
    watches: HashMap<RunId, watch::Sender<u64>>,
}

struct Slot {
    lease: RunLease,
    preview: Option<TurnPreview>,
    completed_at: Option<u64>,
}

#[derive(Clone, Default)]
pub(crate) struct LivePreviews(Arc<Mutex<State>>);

impl LivePreviews {
    pub fn begin(&self, lease: RunLease) -> Arc<dyn TurnObserver> {
        if let Ok(mut state) = self.0.lock() {
            state.slots.insert(
                lease.run_id,
                Slot {
                    lease,
                    preview: None,
                    completed_at: None,
                },
            );
        }
        Arc::new(Observer {
            previews: self.clone(),
            lease,
        })
    }

    pub fn finish(&self, lease: RunLease) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        state.sequence = state.sequence.saturating_add(1);
        let sequence = state.sequence;
        if let Some(slot) = state
            .slots
            .get_mut(&lease.run_id)
            .filter(|slot| slot.lease == lease)
        {
            slot.completed_at = Some(sequence);
        }
        state.watches.retain(|_, watch| watch.receiver_count() != 0);
        let mut completed: Vec<_> = state
            .slots
            .iter()
            .filter_map(|(id, slot)| slot.completed_at.map(|order| (order, *id)))
            .collect();
        completed.sort_unstable();
        let remove = completed.len().saturating_sub(RETAIN_COMPLETED);
        for (_, id) in completed.into_iter().take(remove) {
            state.slots.remove(&id);
        }
    }

    /// A receiver that changes each time a newer snapshot of the run is
    /// stored, from any epoch, including one that begins after this call.
    /// The value only counts stores; read the snapshot with [`Self::get`].
    /// A snapshot the observer drops on lock contention wakes nobody, and the
    /// next one stored does. If the previews' lock is poisoned, the receiver
    /// is already closed.
    pub fn watch(&self, run: RunId) -> watch::Receiver<u64> {
        let Ok(mut state) = self.0.lock() else {
            return watch::channel(0).1;
        };
        state.watches.retain(|_, watch| watch.receiver_count() != 0);
        state
            .watches
            .entry(run)
            .or_insert_with(|| watch::channel(0).0)
            .subscribe()
    }

    pub fn get(&self, run: RunId, after: Option<&PreviewCursor>) -> Option<TurnPreview> {
        let state = self.0.lock().ok()?;
        let preview = state.slots.get(&run)?.preview.as_ref()?;
        if after.is_some_and(|cursor| {
            cursor.stream_id == preview.stream_id && cursor.revision >= preview.revision
        }) {
            return None;
        }
        Some(preview.clone())
    }
}

struct Observer {
    previews: LivePreviews,
    lease: RunLease,
}

impl TurnObserver for Observer {
    fn observe(&self, preview: &TurnPreview) {
        // A preview consumer must never delay inference. Dropped snapshots are
        // harmless because the next update contains complete bounded tails.
        if preview.lease != self.lease || !bounded(preview) {
            return;
        }
        let Ok(mut state) = self.previews.0.try_lock() else {
            return;
        };
        let State { slots, watches, .. } = &mut *state;
        let Some(slot) = slots
            .get_mut(&self.lease.run_id)
            .filter(|slot| slot.lease == self.lease && slot.completed_at.is_none())
        else {
            return;
        };
        if slot
            .preview
            .as_ref()
            .is_some_and(|old| old.revision >= preview.revision)
        {
            return;
        }
        slot.preview = Some(preview.clone());
        // Only `borrow` contends for a watch's own short lock, so this never
        // waits on a watcher.
        if let Some(watch) = watches.get(&self.lease.run_id) {
            watch.send_modify(|stored| *stored = stored.wrapping_add(1));
        }
    }
}

fn bounded(preview: &TurnPreview) -> bool {
    preview.stream_id.len() <= 128
        && preview.text.len() <= 16 * 1024
        && preview.thinking.len() <= 16 * 1024
        && preview.tools.len() <= 8
        && preview.tools.iter().all(|tool| {
            tool.call_id.len() <= 1024 && tool.name.len() <= 256 && tool.arguments.len() <= 2048
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(lease: RunLease, revision: u64) -> TurnPreview {
        TurnPreview {
            lease,
            stream_id: "one".into(),
            revision,
            phase: TurnPhase::Generating,
            text: format!("complete snapshot {revision}"),
            thinking: String::new(),
            tools: vec![],
            usage: TokenUsage::default(),
            truncated: false,
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            wait: None,
        }
    }

    #[test]
    fn contention_drops_only_a_snapshot_and_next_snapshot_resynchronizes() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let observer = previews.begin(lease);
        let lock = previews.0.lock().unwrap();
        observer.observe(&preview(lease, 1));
        drop(lock);
        assert!(previews.get(lease.run_id, None).is_none());
        observer.observe(&preview(lease, 2));
        let latest = previews.get(lease.run_id, None).unwrap();
        assert_eq!(latest.text, "complete snapshot 2");
        assert!(
            previews
                .get(
                    lease.run_id,
                    Some(&PreviewCursor {
                        stream_id: latest.stream_id,
                        revision: latest.revision
                    })
                )
                .is_none()
        );
    }

    #[test]
    fn stale_epochs_revisions_and_oversized_snapshots_are_ignored() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let old = previews.begin(lease);
        old.observe(&preview(lease, 10));
        let resumed = RunLease { epoch: 2, ..lease };
        let current = previews.begin(resumed);
        old.observe(&preview(lease, 11));
        assert!(previews.get(lease.run_id, None).is_none());
        current.observe(&preview(resumed, 2));
        current.observe(&preview(resumed, 1));
        let mut oversized = preview(resumed, 3);
        oversized.text = "x".repeat(16 * 1024 + 1);
        current.observe(&oversized);
        previews.finish(lease);
        current.observe(&preview(resumed, 4));
        assert_eq!(previews.get(lease.run_id, None).unwrap().revision, 4);
    }

    #[tokio::test]
    async fn a_watcher_wakes_for_each_stored_snapshot_of_its_run_from_any_epoch() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        // Watching may start before the run begins.
        let mut watch = previews.watch(lease.run_id);
        let other = previews.watch(RunId::new());
        let first = previews.begin(lease);
        let waiting = tokio::spawn({
            let mut watch = watch.clone();
            async move { watch.changed().await }
        });
        first.observe(&preview(lease, 1));
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(watch.has_changed().unwrap());
        watch.borrow_and_update();

        // Nothing stored, nobody woken: a stale revision, an oversized
        // snapshot, or one dropped while the previews were locked.
        first.observe(&preview(lease, 1));
        let mut oversized = preview(lease, 2);
        oversized.thinking = "x".repeat(16 * 1024 + 1);
        first.observe(&oversized);
        let lock = previews.0.lock().unwrap();
        first.observe(&preview(lease, 2));
        drop(lock);
        assert!(!watch.has_changed().unwrap());
        first.observe(&preview(lease, 3));
        assert!(watch.has_changed().unwrap());
        watch.borrow_and_update();

        // A resumed epoch's new slot keeps waking the same watcher; the old
        // epoch's observer no longer stores anything.
        let resumed = RunLease { epoch: 2, ..lease };
        let current = previews.begin(resumed);
        first.observe(&preview(lease, 9));
        assert!(!watch.has_changed().unwrap());
        current.observe(&preview(resumed, 1));
        assert!(watch.has_changed().unwrap());
        watch.borrow_and_update();
        previews.finish(resumed);
        current.observe(&preview(resumed, 2));
        assert!(!watch.has_changed().unwrap());
        assert!(!other.has_changed().unwrap());
    }

    #[test]
    fn a_runs_watch_lasts_while_any_receiver_does() {
        let previews = LivePreviews::default();
        let watched = |previews: &LivePreviews| previews.0.lock().unwrap().watches.len();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let observer = previews.begin(lease);
        let first = previews.watch(lease.run_id);
        let mut second = previews.watch(lease.run_id);
        assert_eq!(watched(&previews), 1);
        drop(first);
        observer.observe(&preview(lease, 1));
        assert!(second.has_changed().unwrap());
        second.borrow_and_update();
        drop(second);
        // The next watch of any run, or a finished run, drops the dead one.
        let other = previews.watch(RunId::new());
        assert_eq!(watched(&previews), 1);
        drop(other);
        previews.finish(lease);
        assert_eq!(watched(&previews), 0);
        let mut again = previews.watch(lease.run_id);
        assert_eq!(*again.borrow_and_update(), 0);
    }

    #[test]
    fn terminal_retention_is_bounded_without_evicting_active_runs() {
        let previews = LivePreviews::default();
        let active = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        previews.begin(active).observe(&preview(active, 1));
        for _ in 0..RETAIN_COMPLETED + 3 {
            let lease = RunLease {
                run_id: RunId::new(),
                epoch: 1,
            };
            let observer = previews.begin(lease);
            observer.observe(&preview(lease, 1));
            previews.finish(lease);
            observer.observe(&preview(lease, 2));
            assert_eq!(previews.get(lease.run_id, None).unwrap().revision, 1);
        }
        assert_eq!(previews.0.lock().unwrap().slots.len(), RETAIN_COMPLETED + 1);
        assert!(previews.get(active.run_id, None).is_some());
    }
}
