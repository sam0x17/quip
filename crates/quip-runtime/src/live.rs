//! Bounded ephemeral previews. The journal remains the source of truth.

use quip_agent::executor::{PreviewInspection, TurnObserver};
use quip_types::*;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, watch};

mod throughput;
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
    session_id: SessionId,
    lease: RunLease,
    speed: throughput::Recent,
    preview: Option<TurnPreview>,
    context: Option<(Arc<str>, u64)>,
    model_wait_started_at_ms: Option<TimestampMs>,
    inspection: Option<PreviewInspection>,
    steering: Option<mpsc::Sender<SteeringRequest>>,
    completed_at: Option<u64>,
    receipt: Option<NoticeReceipt>,
}

/// Told the notices of each preview a client is handed, so that a one-time
/// notice counts as shown only once a client has it (CP §3.4).
pub(crate) type NoticeReceipt = Arc<dyn Fn(&[String]) + Send + Sync>;

/// A run's preview read for a client, with the delivery of its notices.
pub(crate) struct Fetched {
    pub preview: TurnPreview,
    /// `None` when the preview holds no notices or its run has no receipt.
    pub delivery: Option<Delivery>,
}

/// The notices of a preview read for a client. They count as shown only
/// once the answer that holds the preview is written, so a preview read and
/// then withheld, or lost with its connection, leaves them due (CP §3.4).
#[must_use = "the notices stay due until they are delivered"]
pub(crate) struct Delivery {
    notices: Vec<String>,
    receipt: NoticeReceipt,
}

impl Delivery {
    /// Tells the run's receipt that a client has the notices.
    pub fn deliver(self) {
        (self.receipt)(&self.notices);
    }
}

#[derive(Clone, Default)]
pub(crate) struct LivePreviews(Arc<Mutex<State>>);

impl LivePreviews {
    #[cfg(test)]
    pub fn begin(&self, lease: RunLease) -> Arc<dyn TurnObserver> {
        self.begin_with(lease, None)
    }

    #[cfg(test)]
    pub fn begin_with(
        &self,
        lease: RunLease,
        receipt: Option<NoticeReceipt>,
    ) -> Arc<dyn TurnObserver> {
        self.begin_for(SessionId::new(), lease, receipt)
    }

    /// Keep the session with its lease. Persistent sessions share this
    /// registry, but a bound inspector can only read its own generation.
    pub fn begin_for(
        &self,
        session_id: SessionId,
        lease: RunLease,
        receipt: Option<NoticeReceipt>,
    ) -> Arc<dyn TurnObserver> {
        if let Ok(mut state) = self.0.lock() {
            state.slots.insert(
                lease.run_id,
                Slot {
                    session_id,
                    lease,
                    speed: throughput::Recent::new(),
                    preview: None,
                    context: None,
                    model_wait_started_at_ms: None,
                    inspection: None,
                    steering: None,
                    completed_at: None,
                    receipt,
                },
            );
        }
        Arc::new(Observer {
            previews: self.clone(),
            lease,
        })
    }

    pub fn steering(&self, lease: RunLease) -> Option<mpsc::Receiver<SteeringRequest>> {
        let mut state = self.0.lock().ok()?;
        let slot = state.slots.get_mut(&lease.run_id)?;
        if slot.lease != lease || slot.completed_at.is_some() || slot.steering.is_some() {
            return None;
        }
        // Keep a short FIFO so a late keypress for an edited input can
        // never overwrite a valid request from another client.
        let (send, receive) = mpsc::channel(16);
        slot.steering = Some(send);
        Some(receive)
    }

    /// A client can have seen an earlier generation or epoch. Never wake
    /// its replacement. On overflow the saved queue still delivers normally.
    pub fn steer(&self, request: &SteeringRequest) -> bool {
        let Ok(state) = self.0.lock() else {
            return false;
        };
        let Some(slot) = state.slots.get(&request.lease.run_id) else {
            return false;
        };
        slot.lease == request.lease
            && slot.completed_at.is_none()
            && slot.preview.as_ref().is_some_and(|preview| {
                preview.steerable
                    && preview.phase == TurnPhase::Generating
                    && preview.stream_id == request.stream_id
            })
            && slot
                .steering
                .as_ref()
                .is_some_and(|send| send.try_send(request.clone()).is_ok())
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
            slot.inspection = None;
            slot.speed = throughput::Recent::new();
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
    /// The value only counts stores; read the snapshot with [`Self::fetch`].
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

    /// The run's preview for a client, unless `after` says it has it. The
    /// run's receipt hears the notices it holds once the caller delivers
    /// them.
    pub fn fetch(&self, run: RunId, after: Option<&PreviewCursor>) -> Option<Fetched> {
        let state = self.0.lock().ok()?;
        let slot = state.slots.get(&run)?;
        let preview = slot.preview.as_ref()?;
        if after.is_some_and(|cursor| {
            cursor.stream_id == preview.stream_id && cursor.revision >= preview.revision
        }) {
            return None;
        }
        let delivery = slot
            .receipt
            .clone()
            .filter(|_| !preview.notices.is_empty())
            .map(|receipt| Delivery {
                notices: preview.notices.clone(),
                receipt,
            });
        Some(Fetched {
            preview: preview.clone(),
            delivery,
        })
    }

    /// Like a phase poll, this neither acknowledges notices nor advances
    /// any cursor. Only retain the small tail and shared chunks under lock.
    pub fn inspect(
        &self,
        session_id: SessionId,
        lease: RunLease,
        stream_id: &str,
    ) -> Option<TurnPreview> {
        let (preview, inspection) = {
            let state = self.0.lock().ok()?;
            let slot = state.slots.get(&lease.run_id)?;
            if slot.session_id != session_id || slot.lease != lease || slot.completed_at.is_some() {
                return None;
            }
            let preview = slot.preview.as_ref()?;
            if preview.phase != TurnPhase::Generating || preview.stream_id != stream_id {
                return None;
            }
            (preview.clone(), slot.inspection.clone()?)
        };
        inspection.expand(preview)
    }

    /// The phase of the run's newest preview. Nothing is handed over, so its
    /// notices stay due.
    pub fn phase(&self, run: RunId) -> Option<TurnPhase> {
        self.agent_phase(run).map(|(phase, _)| phase)
    }

    /// Sample the phase and the start of its model wait together. A
    /// mailbox poll may miss entire generations between two waits.
    pub fn agent_phase(&self, run: RunId) -> Option<(TurnPhase, Option<TimestampMs>)> {
        let state = self.0.lock().ok()?;
        let slot = state.slots.get(&run)?;
        Some((slot.preview.as_ref()?.phase, slot.model_wait_started_at_ms))
    }

    /// Keep the model, window and phase from the same live revision. The
    /// next request's saved preferences can change while the old one runs.
    pub fn update_agent(&self, child: &mut ActiveAgent) {
        let Some(run) = child.run_id else { return };
        let Ok(state) = self.0.lock() else { return };
        let Some(slot) = state
            .slots
            .get(&run)
            .filter(|slot| slot.session_id == child.agent_id && slot.completed_at.is_none())
        else {
            return;
        };
        let Some(preview) = &slot.preview else { return };
        child.phase = Some(preview.phase);
        child.model_wait_started_at_ms = slot.model_wait_started_at_ms;
        if let Some((model, tokens)) = &slot.context {
            if child.model.as_deref() != Some(model.as_ref()) {
                child.model = Some(model.to_string());
                child.effort = None;
            }
            child.context_tokens = Some(*tokens);
        }
    }

    /// A status poll needs only the phase and queue state. Skip a contended
    /// or finished slot without reading text or acknowledging any notices.
    pub fn activity(&self, run: RunId) -> Option<&'static str> {
        let state = self.0.try_lock().ok()?;
        let slot = state.slots.get(&run)?;
        if slot.completed_at.is_some() {
            return None;
        }
        let preview = slot.preview.as_ref()?;
        Some(match preview.phase {
            TurnPhase::WaitingForModel => match preview.wait {
                Some(TurnWait::Queued { .. }) => "Queued",
                Some(TurnWait::Model) => "Loading model",
                Some(TurnWait::Engine) => "Waiting for engine",
                _ => "Waiting for model",
            },
            TurnPhase::WaitingForSettings => "Waiting for settings",
            TurnPhase::CountingTokens => "Counting tokens",
            TurnPhase::Generating if preview.prefill.is_some() => "Reading input",
            TurnPhase::Generating => "Thinking",
            TurnPhase::Compacting => "Compacting",
            TurnPhase::ExecutingTool => "Running tool",
            TurnPhase::Completed | TurnPhase::Paused | TurnPhase::Blocked => return None,
        })
    }

    /// [`Self::fetch`] without the notices' delivery, for tests that only
    /// read.
    #[cfg(test)]
    pub fn get(&self, run: RunId, after: Option<&PreviewCursor>) -> Option<TurnPreview> {
        self.fetch(run, after).map(|fetched| fetched.preview)
    }
}

struct Observer {
    previews: LivePreviews,
    lease: RunLease,
}

impl TurnObserver for Observer {
    fn observe_decode(
        &self,
        model: &str,
        usage: &TokenUsage,
        finished: Option<std::time::Instant>,
    ) {
        if let Ok(mut state) = self.previews.0.try_lock()
            && let Some(slot) = state.slots.get_mut(&self.lease.run_id)
            && slot.lease == self.lease
            && slot.completed_at.is_none()
        {
            slot.speed.record(model, usage, finished);
        }
    }

    fn observe(&self, preview: &TurnPreview) {
        self.observe_request(preview, None, None);
    }

    fn observe_truncated(&self, preview: &TurnPreview, inspection: PreviewInspection) {
        self.observe_request(preview, Some(inspection), None);
    }

    fn observe_request(
        &self,
        preview: &TurnPreview,
        inspection: Option<PreviewInspection>,
        context: Option<(Arc<str>, u64)>,
    ) {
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
        if preview.phase == TurnPhase::WaitingForModel {
            slot.model_wait_started_at_ms
                .get_or_insert_with(crate::now_ms);
        } else {
            slot.model_wait_started_at_ms = None;
        }
        slot.context = context;
        slot.preview = Some(preview.clone());
        slot.inspection = inspection;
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
        && preview.notices.len() <= 8
        && preview
            .notices
            .iter()
            .all(|notice| notice.len() <= 8 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(lease: RunLease, revision: u64) -> TurnPreview {
        TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease,
            stream_id: "one".into(),
            revision,
            phase: TurnPhase::Generating,
            text: format!("complete snapshot {revision}"),
            thinking: String::new(),
            tools: vec![],
            usage: TokenUsage::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        }
    }

    #[test]
    fn agent_context_follows_the_active_child_and_request_only() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let id = SessionId::new();
        let observer = previews.begin_for(id, lease, None);
        let read = |agent_id| {
            let mut child = ActiveAgent {
                agent_id,
                assignment_event: None,
                name: "Scout".into(),
                model: Some("saved".into()),
                effort: Some("low".into()),
                context_tokens: Some(8192),
                run_id: Some(lease.run_id),
                started_at_ms: 0,
                model_wait_started_at_ms: None,
                phase: None,
                state: AgentState::Running,
            };
            previews.update_agent(&mut child);
            child
        };
        observer.observe_request(&preview(lease, 1), None, Some(("saved".into(), 32_768)));
        assert_eq!(read(id).context_tokens, Some(32_768));
        assert_eq!(read(id).effort.as_deref(), Some("low"));
        assert_eq!(read(SessionId::new()).context_tokens, Some(8192));
        observer.observe_request(&preview(lease, 2), None, Some(("routed".into(), 16_384)));
        observer.observe_request(&preview(lease, 1), None, Some(("old".into(), 1024)));
        let changed = read(id);
        assert_eq!(changed.context_tokens, Some(16_384));
        assert_eq!(changed.model.as_deref(), Some("routed"));
        assert_eq!(changed.effort, None);
        observer.observe(&preview(lease, 3));
        assert_eq!(read(id).context_tokens, Some(8192));
        let resumed = RunLease { epoch: 2, ..lease };
        let new = previews.begin_for(id, resumed, None);
        observer.observe_request(&preview(lease, 4), None, Some(("old".into(), 1024)));
        assert_eq!(read(id).context_tokens, Some(8192));
        new.observe_request(&preview(resumed, 1), None, Some(("saved".into(), 65_536)));
        assert_eq!(read(id).context_tokens, Some(65_536));
        previews.finish(resumed);
        assert_eq!(read(id).context_tokens, Some(8192));
    }

    #[test]
    fn agent_model_wait_survives_queue_updates_and_resets_between_requests() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let observer = previews.begin(lease);
        let queued = |revision, ahead| TurnPreview {
            phase: TurnPhase::WaitingForModel,
            wait: Some(TurnWait::queued(ahead)),
            ..preview(lease, revision)
        };
        let phase = || previews.agent_phase(lease.run_id);
        observer.observe(&queued(1, 3));
        assert!(matches!(
            phase(),
            Some((TurnPhase::WaitingForModel, Some(_)))
        ));
        // Use a sentinel instead of sleeping to make the time change observable.
        previews
            .0
            .lock()
            .unwrap()
            .slots
            .get_mut(&lease.run_id)
            .unwrap()
            .model_wait_started_at_ms = Some(1);
        observer.observe(&queued(2, 1));
        observer.observe(&preview(lease, 1));
        assert_eq!(phase(), Some((TurnPhase::WaitingForModel, Some(1))));
        observer.observe(&preview(lease, 3));
        assert_eq!(phase(), Some((TurnPhase::Generating, None)));
        observer.observe(&queued(4, 0));
        assert!(matches!(phase(), Some((TurnPhase::WaitingForModel, Some(t))) if t > 1));
        let _replacement = previews.begin(RunLease { epoch: 2, ..lease });
        observer.observe(&queued(5, 0));
        assert_eq!(phase(), None);
    }

    #[test]
    fn activity_tracks_the_queue_without_delivering_notices_or_reusing_finished_slots() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let receipt: NoticeReceipt = Arc::new(|_| panic!("a status poll delivered notices"));
        let observer = previews.begin_with(lease, Some(receipt));
        observer.observe(&TurnPreview {
            phase: TurnPhase::WaitingForModel,
            wait: Some(TurnWait::queued(1)),
            notices: vec!["private notice".into()],
            ..preview(lease, 1)
        });
        assert_eq!(previews.activity(lease.run_id), Some("Queued"));
        observer.observe(&preview(lease, 2));
        assert_eq!(previews.activity(lease.run_id), Some("Thinking"));
        previews.finish(lease);
        assert_eq!(previews.activity(lease.run_id), None);
    }

    /// A preview's notices reach its run's receipt each time a client is
    /// handed it, and only then: a fetch delivers nothing until its
    /// delivery is made, and a phase read hands nothing over.
    #[test]
    fn a_client_handed_a_preview_with_notices_tells_the_receipt() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let heard = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let receipt: NoticeReceipt = {
            let heard = Arc::clone(&heard);
            Arc::new(move |notices: &[String]| heard.lock().unwrap().push(notices.to_vec()))
        };
        let observer = previews.begin_with(lease, Some(receipt));
        // Published but not fetched: nobody has it.
        observer.observe(&preview(lease, 1));
        let with_notice = TurnPreview {
            notices: vec!["Quip is using the Codex pipe.".into()],
            ..preview(lease, 2)
        };
        observer.observe(&with_notice);
        assert!(heard.lock().unwrap().is_empty());
        assert_eq!(previews.phase(lease.run_id), Some(TurnPhase::Generating));
        assert!(previews.get(lease.run_id, None).is_some());
        assert!(heard.lock().unwrap().is_empty());
        let Fetched {
            preview: fetched,
            delivery,
        } = previews.fetch(lease.run_id, None).unwrap();
        assert!(heard.lock().unwrap().is_empty());
        delivery.unwrap().deliver();
        assert_eq!(
            *heard.lock().unwrap(),
            std::slice::from_ref(&fetched.notices)
        );
        // A client that has this revision is handed nothing, so nothing is
        // heard.
        let cursor = PreviewCursor {
            stream_id: fetched.stream_id.clone(),
            revision: fetched.revision,
        };
        assert!(previews.fetch(lease.run_id, Some(&cursor)).is_none());
        assert_eq!(heard.lock().unwrap().len(), 1);
        // A preview without notices tells the receipt nothing.
        let other = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let receipt: NoticeReceipt = {
            let heard = Arc::clone(&heard);
            Arc::new(move |notices: &[String]| heard.lock().unwrap().push(notices.to_vec()))
        };
        previews
            .begin_with(other, Some(receipt))
            .observe(&preview(other, 1));
        assert!(
            previews
                .fetch(other.run_id, None)
                .unwrap()
                .delivery
                .is_none()
        );
        assert_eq!(heard.lock().unwrap().len(), 1);
        assert_eq!(previews.phase(RunId::new()), None);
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
    fn steering_only_wakes_the_live_generation_the_client_saw() {
        let previews = LivePreviews::default();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let observer = previews.begin(lease);
        let mut signal = previews.steering(lease).unwrap();
        let request = SteeringRequest {
            lease,
            stream_id: "one".into(),
            input_id: NodeId::new(),
        };
        assert!(!previews.steer(&request));
        observer.observe(&preview(lease, 1));
        assert!(!previews.steer(&SteeringRequest {
            stream_id: "other".into(),
            ..request.clone()
        }));
        assert!(signal.try_recv().is_err());
        assert!(previews.steer(&request));
        let stale = SteeringRequest {
            input_id: NodeId::new(),
            ..request.clone()
        };
        assert!(previews.steer(&stale));
        assert_eq!(signal.try_recv().unwrap(), request);
        assert_eq!(signal.try_recv().unwrap(), stale);
        observer.observe(&TurnPreview {
            phase: TurnPhase::WaitingForModel,
            ..preview(lease, 2)
        });
        assert!(!previews.steer(&request));
        observer.observe(&TurnPreview {
            steerable: false,
            ..preview(lease, 3)
        });
        assert!(!previews.steer(&request));
        observer.observe(&preview(lease, 4));
        previews.finish(lease);
        assert!(!previews.steer(&request));
        assert!(signal.try_recv().is_err());
        let resumed = RunLease { epoch: 2, ..lease };
        let observer = previews.begin(resumed);
        let mut signal = previews.steering(resumed).unwrap();
        observer.observe(&preview(resumed, 1));
        assert!(!previews.steer(&request));
        assert!(signal.try_recv().is_err());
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
