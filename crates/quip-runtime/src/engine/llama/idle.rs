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
    /// A slot awaiting a grant or the final GPU check cannot send yet.
    parked: usize,
    /// Only one final check at a time can be waiting on the GPU.
    fixed_wait: bool,
    /// A dispatch is waiting for the GPU. Ordinary leases queue behind it.
    waiting: bool,
    /// When the last lease ended or a GPU wait began.
    last_activity: Instant,
    unloading: bool,
    /// A capped worker failed validation. Block admission until the
    /// router confirms its exit, even when idle unloading is disabled.
    retiring: bool,
}

impl ActivityState {
    /// Unsent requests can yield their assignments, never their leases.
    /// The controller must still wait for a normal drain before replacing
    /// the router. In particular this is not permission to unload it.
    fn waiting_slots(&self) -> bool {
        self.fixed_wait && self.fixed > 0 && self.fixed == self.parked
    }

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
    /// Last observed state and the observation period the idle task
    /// actually armed. Updating this must not wake the task itself.
    observed: std::sync::Mutex<(ModelState, Option<(Instant, Instant)>)>,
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
            parked: 0,
            fixed_wait: false,
            waiting: false,
            last_activity: Instant::now(),
            unloading: false,
            retiring: false,
        };
        Arc::new(Self {
            state: watch::channel(state).0,
            observed: std::sync::Mutex::new((ModelState::Unloaded, None)),
            gate: OnceLock::new(),
            reading: Mutex::new(()),
        })
    }

    pub(super) fn observe(&self, model: ModelState) {
        let mut observed = self.observed.lock().expect("worker observation");
        // GPU admission polls continue while the worker is idle. Reading
        // the same model state must preserve the armed unload deadline.
        if observed.0 != model {
            *observed = (model, None);
        }
    }

    pub(super) fn model_load(&self) -> quip_types::ModelLoad {
        use quip_types::ModelLoad;
        let state = *self.state.borrow();
        let (model, deadline) = *self.observed.lock().expect("worker observation");
        if state.unloading || state.retiring {
            return ModelLoad::Unloading;
        }
        match model {
            ModelState::Unloaded | ModelState::Failed { .. } | ModelState::Sleeping => {
                ModelLoad::Unloaded
            }
            ModelState::Loading => ModelLoad::Loading,
            ModelState::Loaded if state.holds_model() && !state.waiting_slots() => {
                ModelLoad::Active
            }
            ModelState::Loaded => match deadline {
                Some((since, due)) if since == state.last_activity => {
                    let remaining_ms =
                        due.saturating_duration_since(Instant::now()).as_millis() as u64;
                    if remaining_ms == 0 {
                        ModelLoad::Checking
                    } else {
                        ModelLoad::Idle { remaining_ms }
                    }
                }
                _ => ModelLoad::Loaded,
            },
        }
    }

    pub fn lease(self: &Arc<Self>) -> ActivityLease {
        self.state.send_modify(|state| state.leases += 1);
        ActivityLease(self.clone())
    }

    pub(super) fn track_gate(&self, gate: &Arc<LlamaGate>) {
        self.gate.get_or_init(|| Arc::downgrade(gate));
    }

    pub(super) fn discovery(&self) -> Option<super::slots::Discovery> {
        self.gate.get()?.upgrade()?.slots.discovery()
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

    pub(super) fn hold_fixed(self: &Arc<Self>) -> Arc<FixedLease> {
        self.state.send_modify(|state| state.fixed += 1);
        Arc::new(FixedLease {
            activity: self.clone(),
            checks: std::sync::Mutex::new(0),
        })
    }

    pub(super) fn wait_for_slot_gpu(&self, continuing: bool) -> SlotGpuWait<'_> {
        self.state.send_modify(|state| {
            state.fixed_wait = true;
            if !continuing {
                state.last_activity = Instant::now();
            }
        });
        SlotGpuWait(self)
    }

    // Keep the watch guard through the ledger fence. Cancellation, a
    // fresh GPU poll and a newly active lease must either win before
    // this decision or observe the closed ledger. Notify after unlocking.
    fn yield_slots(&self, since: Instant) {
        let Some(gate) = self.gate.get().and_then(Weak::upgrade) else {
            return;
        };
        let state = self.state.borrow();
        if state.waiting_slots()
            && !state.retiring
            && !state.unloading
            && state.last_activity == since
            && gate.slots.retire_idle()
        {
            drop(state);
            gate.slots.redirect();
        }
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
        self.release_worker(router, None).await
    }

    /// Both a switch and an idle unload exclude a new dispatch until
    /// this returns. Invalidate the old worker before lifting that fence.
    async fn release_worker(
        &self,
        router: &Router,
        expected: Option<Observation>,
    ) -> Result<Release, LlamaError> {
        let outcome = router.release(expected).await?;
        if outcome == Release::Unloaded {
            if let Some(gate) = self.gate.get().and_then(Weak::upgrade) {
                gate.slots.unloaded();
            }
            self.state.send_modify(|state| {
                // Invalidate a sample taken before a switch. Publish both
                // changes while excluding the idle task's baseline check.
                state.last_activity = Instant::now();
                state.retiring = false;
                self.observe(ModelState::Unloaded);
            });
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
                    activity.release_worker(&gate.loader.router, None).await,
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

pub(super) struct SlotGpuWait<'a>(&'a Activity);

impl Drop for SlotGpuWait<'_> {
    fn drop(&mut self) {
        self.0.state.send_modify(|state| state.fixed_wait = false);
    }
}

pub(super) struct FixedLease {
    activity: Arc<Activity>,
    checks: std::sync::Mutex<usize>,
}

impl FixedLease {
    pub(super) fn park(self: &Arc<Self>) -> Parked {
        let mut checks = self.checks.lock().expect("slot checks");
        if *checks == 0 {
            self.activity.state.send_modify(|state| state.parked += 1);
        }
        *checks += 1;
        Parked(Arc::downgrade(self))
    }
}

// A cancelled caller can release a slot while a stale provider still
// owns its preparation. Never let that future pin the worker or count
// against another slot.
pub(super) struct Parked(Weak<FixedLease>);

impl Drop for Parked {
    fn drop(&mut self) {
        if let Some(lease) = self.0.upgrade() {
            let mut checks = lease.checks.lock().expect("slot checks");
            *checks -= 1;
            if *checks == 0 {
                lease.activity.state.send_modify(|state| state.parked -= 1);
            }
        }
    }
}

impl Drop for FixedLease {
    fn drop(&mut self) {
        let parked = *self.checks.get_mut().expect("slot checks") > 0;
        self.activity.state.send_modify(|state| {
            state.parked -= usize::from(parked);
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
struct Observation {
    state: ModelState,
    /// A server with only request gauges can still report an idle worker.
    work: Option<WorkCounters>,
}

impl Router {
    /// Keep a busy worker or a failed read distinct from an idle worker
    /// without cumulative counters.
    async fn observe(&self) -> Result<Option<Observation>, LlamaError> {
        let state = self.state().await?;
        let work = if state == ModelState::Loaded {
            self.verify()?;
            let metrics = self.control.metrics(&self.model_id).await?;
            if metrics.processing != 0 || metrics.deferred != 0 {
                return Ok(None);
            }
            metrics.work
        } else {
            None
        };
        Ok(Some(Observation { state, work }))
    }

    /// A switch or retirement only needs the current busy check. An idle
    /// unload also checks for direct work completed while waiting for
    /// the GPU reading to finish.
    async fn release(&self, expected: Option<Observation>) -> Result<Release, LlamaError> {
        let Some(now) = self.observe().await? else {
            return Ok(Release::Busy);
        };
        match now.state {
            ModelState::Unloaded | ModelState::Failed { .. } => return Ok(Release::Unloaded),
            ModelState::Loading => return Ok(Release::Busy),
            ModelState::Loaded | ModelState::Sleeping => {}
        }
        if expected.is_some_and(|before| before != now) {
            return Ok(Release::Busy);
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
        if state.retiring || (state.holds_model() && !state.waiting_slots()) || state.unloading {
            if changes.changed().await.is_err() {
                return;
            }
            continue;
        }
        if baseline
            .as_ref()
            .is_none_or(|(since, _)| *since != state.last_activity)
        {
            baseline = Some((state.last_activity, router.observe().await.ok().flatten()));
            // A slow read can include work completed during the read.
            // Only the time after the sample counts as observed idle.
            last_check = Instant::now();
            // A lease may have started while the router was read.
            continue;
        }
        let due = state.last_activity.max(last_check) + idle;
        if let Some((since, Some(sample))) = baseline {
            let current = changes.borrow();
            if current.last_activity == since && (!current.holds_model() || current.waiting_slots())
            {
                *activity.observed.lock().expect("worker observation") =
                    (sample.state, Some((since, due)));
            }
        }
        tokio::select! {
            () = sleep_until(due) => {}
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        }
        // Missing readings, a new worker or changes in reported work
        // require a fresh observation period.
        let (Some((_, Some(before))), Ok(Some(now))) = (baseline, router.observe().await) else {
            baseline = None;
            continue;
        };
        if before != now {
            baseline = None;
            continue;
        }
        // A GPU wait's reading may be in progress; it ends within seconds
        // unless it loads the model, which then holds it.
        let reading = activity.reading.lock().await;
        let Ok(held) = transition.clone().try_read_owned() else {
            last_check = Instant::now();
            continue;
        };
        // A final check can block after a long slot queue. The split
        // itself may occupy both cards, hiding cold placement options.
        // Redirect the unsent work without recording a layout failure.
        if state.waiting_slots() {
            activity.yield_slots(state.last_activity);
            last_check = Instant::now();
            continue;
        }
        let unloading = activity.begin_unload(idle, held);
        drop(reading);
        // Without an unload a lease holds the model again, and its end or the
        // next GPU wait starts a new check.
        if let Some(_unloading) = unloading {
            // A failed check leaves the model as it is. The next period retries.
            let _ = activity.release_worker(&router, Some(now)).await;
            last_check = Instant::now();
            baseline = None;
        }
    }
}
