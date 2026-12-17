//! Idle release for the managed llama.cpp router.
//!
//! llama.cpp's sleep mode frees the weights but keeps the child `llama-server`
//! process resident with its CUDA context and part of its VRAM. A shared GPU
//! needs that memory back, so the preset disables sleep and this controller is
//! the only idle mechanism. Once no Quip inference lease has existed for the
//! configured period and the router reports no processing or deferred work,
//! it asks the router to unload the model. The router stops the child process,
//! and the next request loads the model again.
//!
//! A dispatch that waits for the GPU holds its lease but sends the router
//! nothing between two readings. A fixed slot still serving or draining
//! another request holds the worker through that wait. Otherwise the idle
//! period also runs while that wait sleeps, so a model loaded before another
//! compute job appeared can be released. Each reading holds idle
//! release off and waits for an unload in progress, so the dispatch never
//! proceeds to an exiting worker.
//!
//! Clients can also send requests to the router directly, for example a
//! benchmark with the router's key. Their work holds no Quip lease, so the
//! controller compares what the router reports at each check with what it
//! reported when the idle period began: a change in the worker's prompt or
//! generated token totals, its prompt or generation seconds or its decode
//! calls, or a load Quip did not request, restarts the idle period instead of
//! unloading a model in use. The server prints these totals with six
//! significant digits, so the seconds show a small request after the token
//! totals pass a million.

#[cfg(test)]
mod tests;

use super::{LlamaError, LlamaGate, ModelState, Router, WorkCounters};
use std::{
    sync::{Arc, OnceLock, Weak},
    time::Duration,
};
use tokio::{
    sync::{Mutex, MutexGuard, OwnedRwLockReadGuard, RwLock, watch},
    time::{Instant, sleep, sleep_until, timeout},
};

/// The router waits 10 seconds for a requested unload before killing the child.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const UNLOAD_POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
struct ActivityState {
    leases: usize,
    /// A fixed slot can be streaming or draining while another request
    /// holds the loader and waits for a GPU reading.
    fixed: usize,
    /// A dispatch is waiting for the GPU. Ordinary leases queue behind it.
    waiting: bool,
    /// When the last lease ended, a GPU wait began, or the router last showed
    /// work outside Quip's leases.
    last_activity: Instant,
    unloading: bool,
    /// A capped worker failed validation. Block admission until the
    /// router confirms its exit, even when idle unloading is disabled.
    retiring: bool,
}

impl ActivityState {
    /// Whether a lease may have work at the router.
    fn holds_model(&self) -> bool {
        self.fixed > 0 || self.leases > 0 && (self.retiring || !self.waiting)
    }
}

/// Inference leases issued by the gate. They cover queued, loading and active
/// requests. An unload starts only while no lease exists or a dispatch sleeps
/// in a GPU wait; a lease taken during an unload waits in dispatch until the
/// router has finished it.
pub(super) struct Activity {
    state: watch::Sender<ActivityState>,
    /// One gate per model. The gate owns this activity, so the idle
    /// controller must not keep the gate alive.
    gate: OnceLock<Weak<LlamaGate>>,
    /// Held by each reading of a GPU wait and by the start of an idle unload,
    /// so the two never overlap.
    reading: Mutex<()>,
}

impl Activity {
    pub fn new() -> Arc<Self> {
        let state = ActivityState {
            leases: 0,
            fixed: 0,
            waiting: false,
            last_activity: Instant::now(),
            unloading: false,
            retiring: false,
        };
        Arc::new(Self {
            state: watch::channel(state).0,
            gate: OnceLock::new(),
            reading: Mutex::new(()),
        })
    }

    pub fn lease(self: &Arc<Self>) -> ActivityLease {
        self.state.send_modify(|state| state.leases += 1);
        ActivityLease(self.clone())
    }

    pub(super) fn track_gate(&self, gate: &Arc<LlamaGate>) {
        self.gate.get_or_init(|| Arc::downgrade(gate));
    }

    /// Remember a fixed worker before report collection can be cancelled.
    /// A failed load can still leave a process outside the router group.
    pub(super) fn observed(&self, worker: super::placement::Worker) {
        if let Some(gate) = self.gate.get().and_then(Weak::upgrade) {
            gate.slots.remember_worker(worker);
        }
    }

    pub(super) fn retiring(&self) -> bool {
        self.state.borrow().retiring
    }

    /// Fence new checks immediately. Release asynchronously so neither
    /// the rejecting caller's lease nor a sibling's stream can deadlock
    /// the unload. No task retains a gate while waiting for a lease.
    pub(super) fn retire(&self) {
        if !self.state.send_if_modified(|state| {
            let first = !state.retiring;
            state.retiring = true;
            first
        }) {
            return;
        }
        if let Some(gate) = self.gate.get().and_then(Weak::upgrade) {
            gate.slots.drain();
            tokio::spawn(retire_worker(Arc::downgrade(&gate), self.state.subscribe()));
        }
    }

    pub(super) fn hold_fixed(self: &Arc<Self>) -> FixedLease {
        self.state.send_modify(|state| state.fixed += 1);
        FixedLease(self.clone())
    }

    /// Wait for an idle unload in progress, so a new request cannot reach the
    /// exiting child process.
    pub async fn settled(&self) {
        let mut state = self.state.subscribe();
        // The sender lives as long as `self`, so the channel cannot close here.
        let _ = state.wait_for(|state| !state.unloading).await;
    }

    /// Serialize a switch with idle unloads and GPU readings. Residency
    /// already excludes active dispatches. A waiting dispatch may hold a
    /// lease, so waiting for all leases here would deadlock the switch.
    pub(super) async fn release(&self, router: &Router) -> Result<Release, LlamaError> {
        let _reading = self.reading.lock().await;
        self.settled().await;
        self.release_worker(router).await
    }

    /// Both a switch and an idle unload exclude a new dispatch until
    /// this returns. Invalidate the old worker before lifting that fence.
    async fn release_worker(&self, router: &Router) -> Result<Release, LlamaError> {
        let outcome = router.release().await?;
        if outcome == Release::Unloaded {
            if let Some(gate) = self.gate.get().and_then(Weak::upgrade) {
                gate.slots.unloaded();
            }
            self.state
                .send_if_modified(|state| std::mem::take(&mut state.retiring));
        }
        Ok(outcome)
    }

    /// Mark the dispatch holding the loader as waiting for the GPU. The idle
    /// period starts now and runs while the wait sleeps.
    pub fn wait_for_gpu(&self) -> GpuWait<'_> {
        self.state.send_modify(|state| {
            state.waiting = true;
            state.last_activity = Instant::now();
        });
        GpuWait(self)
    }

    #[cfg(test)]
    pub fn leases(&self) -> usize {
        self.state.borrow().leases
    }

    /// Router work outside Quip's leases restarts the idle period.
    fn touch(&self) {
        self.state
            .send_modify(|state| state.last_activity = Instant::now());
    }

    fn begin_unload(
        self: &Arc<Self>,
        idle: Duration,
        transition: OwnedRwLockReadGuard<()>,
    ) -> Option<UnloadGuard> {
        let now = Instant::now();
        self.state
            .send_if_modified(|state| {
                let ready = !state.holds_model()
                    && !state.unloading
                    && now.saturating_duration_since(state.last_activity) >= idle;
                state.unloading |= ready;
                ready
            })
            .then(|| UnloadGuard {
                activity: self.clone(),
                transition: Some(transition),
            })
    }
}

/// A violation may occur during a final slot check with another answer
/// in flight. Wait for all leases, then use the idle controller's atomic
/// fence and the router's own busy check. A normal release can win first.
async fn retire_worker(gate: Weak<LlamaGate>, mut changes: watch::Receiver<ActivityState>) {
    loop {
        let state = *changes.borrow_and_update();
        if !state.retiring {
            return;
        }
        if state.holds_model() || state.unloading {
            if changes.changed().await.is_err() {
                return;
            }
            continue;
        }
        {
            let Some(gate) = gate.upgrade() else { return };
            let activity = &gate.activity;
            let reading = activity.reading.lock().await;
            // A cancelled stream with an uncertain send requires retiring
            // the entire router. Its controller owns that transition.
            if !activity.retiring() || gate.slots.closed() {
                return;
            }
            if let Ok(held) = gate.transition.clone().try_read_owned()
                && let Some(_unloading) = activity.begin_unload(Duration::ZERO, held)
            {
                drop(reading);
                if matches!(
                    activity.release_worker(&gate.loader.router).await,
                    Ok(Release::Unloaded)
                ) {
                    return;
                }
            }
        }
        // A prepared stop or an external request can still own the worker.
        sleep(Duration::from_secs(1)).await;
    }
}

pub(super) struct FixedLease(Arc<Activity>);

impl Drop for FixedLease {
    fn drop(&mut self) {
        self.0.state.send_modify(|state| {
            state.fixed -= 1;
            state.last_activity = Instant::now();
        });
    }
}

pub(super) struct ActivityLease(Arc<Activity>);

impl Drop for ActivityLease {
    fn drop(&mut self) {
        self.0.state.send_modify(|state| {
            state.leases -= 1;
            state.last_activity = Instant::now();
        });
    }
}

/// A dispatch waiting for the GPU. Dropping it, when the wait ends or the
/// dispatch is cancelled, makes its lease hold the model again.
pub(super) struct GpuWait<'a>(&'a Activity);

impl<'a> GpuWait<'a> {
    /// Hold idle release off for one reading of the router and the GPU, and
    /// wait for an unload in progress to end first. The wait must end, or the
    /// guard be dropped, before the dispatch sleeps again.
    pub async fn reading(&self) -> MutexGuard<'a, ()> {
        let reading = self.0.reading.lock().await;
        self.0.settled().await;
        reading
    }
}

impl Drop for GpuWait<'_> {
    fn drop(&mut self) {
        self.0.state.send_modify(|state| {
            state.waiting = false;
            state.last_activity = Instant::now();
        });
    }
}

/// Dropping the guard, including when the controller task is aborted,
/// releases requests waiting in dispatch.
struct UnloadGuard {
    activity: Arc<Activity>,
    transition: Option<OwnedRwLockReadGuard<()>>,
}

impl Drop for UnloadGuard {
    fn drop(&mut self) {
        // A stop waiting for the unload must find the transition free.
        self.transition.take();
        self.activity
            .state
            .send_modify(|state| state.unloading = false);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Release {
    /// The router reported the model unloaded, so its child process exited.
    Unloaded,
    /// Router activity outside Quip's leases kept the model loaded.
    Busy,
}

/// What the router reported at one check, for telling its own activity apart
/// from Quip's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Observation {
    /// A worker was loaded, loading or sleeping.
    running: bool,
    /// The loaded worker's work totals, when `/metrics` reported them.
    work: Option<WorkCounters>,
}

impl Observation {
    /// Whether the router did work between two checks with no Quip lease in
    /// between: a worker appeared, which only a load Quip did not request can
    /// start, or the worker's work totals changed. Unknown readings, such as
    /// an unreadable `/metrics`, show nothing.
    pub fn shows_activity_since(&self, before: &Self) -> bool {
        (!before.running && self.running)
            || matches!((before.work, self.work), (Some(before), Some(after)) if before != after)
    }
}

impl Router {
    /// The model's state and the loaded worker's token totals, or `None`
    /// when the router cannot be read.
    pub async fn observe(&self) -> Option<Observation> {
        let state = self.state().await.ok()?;
        let work = if state == ModelState::Loaded && self.verify().is_ok() {
            self.control
                .metrics(&self.model_id)
                .await
                .ok()
                .and_then(|metrics| metrics.work)
        } else {
            None
        };
        Some(Observation {
            running: matches!(
                state,
                ModelState::Loaded | ModelState::Loading | ModelState::Sleeping
            ),
            work,
        })
    }

    /// Unload the model when the router confirms it has no work, then wait
    /// until the router reports that the child process has exited.
    pub async fn release(&self) -> Result<Release, LlamaError> {
        match self.state().await? {
            ModelState::Unloaded | ModelState::Failed { .. } => return Ok(Release::Unloaded),
            ModelState::Loading => return Ok(Release::Busy),
            ModelState::Loaded => {
                self.verify()?;
                if self.control.requests(&self.model_id).await? != (0, 0) {
                    return Ok(Release::Busy);
                }
            }
            // A sleeping child holds no requests; any request wakes it first.
            ModelState::Sleeping => {}
        }
        self.verify()?;
        self.control.unload(&self.model_id).await?;
        timeout(UNLOAD_TIMEOUT, async {
            loop {
                match self.state().await {
                    Ok(ModelState::Unloaded | ModelState::Failed { .. }) => {
                        return Ok(Release::Unloaded);
                    }
                    // Only a request from outside Quip's gate can start a load here.
                    Ok(ModelState::Loading) => return Ok(Release::Busy),
                    Ok(ModelState::Loaded | ModelState::Sleeping)
                    | Err(LlamaError::Starting | LlamaError::Unreachable) => {}
                    Err(error) => return Err(error),
                }
                sleep(UNLOAD_POLL).await;
            }
        })
        .await
        .map_err(|_| LlamaError::ShutdownTimeout)?
    }
}

/// Run until aborted. Each check happens one idle period after the later of
/// the last activity and the end of the previous check. A release holds a
/// shared transition guard, so it never overlaps a prepared engine stop.
pub(super) async fn run(
    activity: Arc<Activity>,
    transition: Arc<RwLock<()>>,
    router: Router,
    idle: Duration,
) {
    let mut changes = activity.state.subscribe();
    let mut last_check = Instant::now();
    // The router's state when the current idle period began, and when that
    // was. Quip's own loads and requests happen under leases, which end
    // before this is read, so a later change is work outside Quip.
    let mut baseline: Option<(Instant, Option<Observation>)> = None;
    loop {
        let state = *changes.borrow_and_update();
        if state.retiring || state.holds_model() || state.unloading {
            if changes.changed().await.is_err() {
                return;
            }
            continue;
        }
        if baseline
            .as_ref()
            .is_none_or(|(since, _)| *since != state.last_activity)
        {
            baseline = Some((state.last_activity, router.observe().await));
            // A lease may have started while the router was read.
            continue;
        }
        let due = state.last_activity.max(last_check) + idle;
        tokio::select! {
            () = sleep_until(due) => {}
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        }
        let checked = Instant::now();
        if let (Some((_, Some(before))), Some(now)) = (&baseline, router.observe().await)
            && now.shows_activity_since(before)
        {
            // The baseline follows the new idle period.
            activity.touch();
            last_check = checked;
            continue;
        }
        // A GPU wait's reading may be in progress; it ends within seconds
        // unless it loads the model, which then holds it.
        let reading = activity.reading.lock().await;
        let Ok(held) = transition.clone().try_read_owned() else {
            last_check = checked;
            continue;
        };
        let unloading = activity.begin_unload(idle, held);
        drop(reading);
        // Without an unload a lease holds the model again, and its end or the
        // next GPU wait starts a new check.
        if let Some(_unloading) = unloading {
            // A failed check leaves the model as it is. The next period retries.
            let _ = activity.release_worker(&router).await;
            last_check = Instant::now();
            baseline = None;
        }
    }
}
