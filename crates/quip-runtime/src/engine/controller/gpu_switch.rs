//! A saved GPU edit is only state while requests run. Once ready it uses
//! the same transition, preemption and publication path as model changes.

use super::*;
use crate::{
    capacity::host::{DetectedGpus, GpuChoice},
    engine::linux_managed::{GpuChoiceReader, LaunchGpus, LaunchedGpus},
};
use tokio::time::{Interval, MissedTickBehavior};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod growth;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod pressure;

const CHECK: Duration = Duration::from_secs(2);
const HOLD: Duration = Duration::from_secs(600);

#[derive(Default)]
struct State {
    ordinary: Option<LaunchedGpus>,
    // The active worker can be a private full window on the ordinary UUIDs.
    partial_offload: bool,
    reader: Option<Arc<GpuChoiceReader>>,
    // A saved ceiling applies before its inventory read finishes, and
    // survives a failed read, rollback or superseded destination.
    saved: Option<GpuChoice>,
    revision: u64,
    pending: Option<Pending>,
    // The transition owns this snapshot. A later save can change or
    // clear the pending choice while a router is still starting.
    switching: Option<Vec<String>>,
    retry: Option<Instant>,
    error: Option<String>,
    // Only a dispatch that has sent nothing may give up its assignment.
    // These tickets precede the current window queue.
    rerouting: bool,
    tickets: Vec<(u64, Owner, std::sync::Weak<Ticket>)>,
    serial: u64,
    revoked_through: u64,
    // A pressure change may release pre-send assignments. Keep their
    // relative order while requests needing both devices step aside.
    redirect_through: u64,
    parked: std::collections::BTreeSet<u64>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pressure: Option<crate::engine::linux_managed::single::SplitPressure>,
}

struct Pending {
    choice: GpuChoice,
    target: Option<LaunchedGpus>,
    blocked: Option<String>,
    held: Option<Instant>,
}

pub(super) fn exceeds(launch: &LaunchedGpus, saved: &GpuChoice) -> bool {
    launch
        .used
        .iter()
        .any(|id| launch.choice.percent(id) > saved.percent(id))
}

pub(super) fn incompatible(
    launch: &LaunchedGpus,
    saved: &GpuChoice,
    reader: Option<&GpuChoiceReader>,
) -> bool {
    exceeds(launch, saved)
        || (!launch.skipped_budget
            && reader.is_some_and(|reader| {
                reader.reserve_tightened(&launch.used, &launch.choice, saved)
            }))
}

impl State {
    fn tightened(&self) -> bool {
        self.ordinary
            .as_ref()
            .zip(self.saved.as_ref())
            .is_some_and(|(live, saved)| {
                (self.partial_offload && saved.has_limits())
                    || incompatible(live, saved, self.reader.as_deref())
            })
    }

    fn redirecting(&self) -> bool {
        // A busy stop on a capacity increase leaves the current
        // worker usable until retry. A reduction is always binding.
        self.tightened() || (self.rerouting && self.retry.is_none_or(|at| Instant::now() >= at))
    }

    fn refusal(&self) -> Option<String> {
        if !self.tightened() {
            return None;
        }
        let pending = self.pending.as_ref()?;
        if self.saved.as_ref() != Some(&pending.choice) {
            return None;
        }
        let reason = pending.blocked.as_ref()?;
        Some(format!(
            "The running engine exceeds the saved GPU limits. {reason} Check /settings."
        ))
    }

    // A forced stop can leave a ticket alive while its owner is still
    // preparing to re-enter the queue. Only that owner needs to see it.
    fn priority_owner(&self) -> Option<Owner> {
        self.tickets
            .iter()
            .find(|(serial, ..)| *serial > self.revoked_through && !self.parked.contains(serial))
            .map(|(_, owner, _)| *owner)
    }

    fn resume_split(&mut self) {
        self.parked.clear();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.pressure = None;
        }
    }

    fn clear(&mut self) {
        self.pending = None;
        self.retry = None;
        self.error = None;
        self.rerouting = false;
    }

    fn ready(&self) -> Option<&LaunchedGpus> {
        let pending = self.pending.as_ref()?;
        if pending.held.is_some()
            || pending.blocked.is_some()
            || self
                .saved
                .as_ref()
                .is_some_and(|saved| saved != &pending.choice)
        {
            return None;
        }
        pending.target.as_ref()
    }

    fn needs_read(&mut self, choice: &GpuChoice) -> bool {
        if self.saved.as_ref() != Some(choice) {
            // A different selection invalidates the pressure forecast.
            // A routine poll of the same choice must preserve parked work.
            self.resume_split();
            self.revision += 1;
        }
        self.saved = Some(choice.clone());
        if self
            .ordinary
            .as_ref()
            .is_some_and(|old| old.choice == *choice)
        {
            self.clear();
            return false;
        }
        if let Some(pending) = &self.pending
            && pending.choice == *choice
            && pending.held.is_none_or(|until| until > Instant::now())
        {
            return false;
        }
        self.clear();
        true
    }

    fn observed(&mut self, choice: GpuChoice, gpus: Option<&DetectedGpus>) {
        self.saved = Some(choice.clone());
        let target = gpus.map(LaunchedGpus::selected);
        if let Some(old) = &mut self.ordinary
            && target.as_ref().is_some_and(|new| {
                !old.used.is_empty()
                    && new.used == old.used
                    // The same placement can gain or lose its 1M offer.
                    && old.choice.has_limits() == choice.has_limits()
                    && old.skipped_budget == new.skipped_budget
                    && old
                        .used
                        .iter()
                        .all(|id| old.choice.percent(id) == choice.percent(id))
            })
        {
            old.choice = choice;
            self.clear();
            return;
        }
        let blocked = match &target {
            None => Some(
                "The NVIDIA driver could not list the GPUs. Check the driver or choose other GPUs."
                    .into(),
            ),
            Some(new) if new.used.is_empty() => Some(
                gpus.and_then(|read| read.selection.unusable_choice(&choice))
                    .unwrap_or_else(|| "None of the selected GPUs can run the model.".into()),
            ),
            _ => None,
        };
        // Opening more room must not require every chat to finish its
        // turn. As for tightening, only requests already sent may drain.
        if blocked.is_none()
            && self
                .ordinary
                .as_ref()
                .zip(target.as_ref())
                .is_some_and(|(old, new)| {
                    (old.choice.has_limits() && !choice.has_limits())
                        || old.skipped_budget != new.skipped_budget
                        || new.used.iter().any(|id| {
                            !old.used.iter().any(|prior| prior.eq_ignore_ascii_case(id))
                                || old.choice.percent(id) < new.choice.percent(id)
                        })
                })
        {
            self.rerouting = true;
        }
        let held = blocked.as_ref().map(|_| Instant::now() + HOLD);
        self.pending = Some(Pending {
            choice,
            target,
            blocked,
            held,
        });
    }

    fn next(&self, running: bool) -> Option<NextGpus> {
        if let Some(pending) = &self.pending {
            if !running
                && pending
                    .target
                    .as_ref()
                    .is_some_and(|target| !target.multiple)
                && pending.blocked.is_none()
            {
                return None;
            }
            return Some(NextGpus {
                gpus: pending
                    .target
                    .as_ref()
                    .map(|t| t.labels.clone())
                    .unwrap_or_default(),
                blocked: pending.blocked.clone(),
                waiting_for: if running {
                    "nothing to use the engine"
                } else {
                    "the engine to start"
                }
                .into(),
            });
        }
        None
    }
}

type Owner = (SessionId, Option<RunId>);

pub(super) struct GpuSwitch {
    state: Mutex<State>,
    events: watch::Sender<u64>,
}

impl Default for GpuSwitch {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            events: watch::channel(0).0,
        }
    }
}

impl GpuSwitch {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("GPU switch")
    }

    fn wake(&self) {
        self.events.send_modify(|n| *n += 1);
    }

    pub(super) fn tightened(&self) -> bool {
        self.state().tightened()
    }

    // The generation may still have a valid full-window receipt while an
    // unpolled edit or failed switch forbids using it.
    pub(super) fn allows_full_window(&self) -> bool {
        let state = self.state();
        !(state.tightened()
            || state
                .ordinary
                .as_ref()
                .is_some_and(|gpu| gpu.choice.has_limits())
            || state.saved.as_ref().is_some_and(GpuChoice::has_limits)
            || state
                .reader
                .as_ref()
                .is_some_and(|reader| reader.read().has_limits()))
    }

    // Keep the send fence in force after publication too. The ordinary
    // publisher resets this flag when the temporary worker is replaced.
    pub(super) fn enter_full_window(&self, plan: &EnginePlan) -> bool {
        if matches!(plan, EnginePlan::Llama(_)) {
            self.state().partial_offload = true;
        }
        self.window_allowed(plan)
    }

    // A dedicated window uses exactly the ordinary GPU set. A change
    // can arrive while an asynchronous validation or launch is running.
    pub(super) fn window_allowed(&self, plan: &EnginePlan) -> bool {
        let EnginePlan::Llama(plan) = plan else {
            return true;
        };
        let mut state = self.state();
        let saved = plan.saved_choice();
        if state.saved.as_ref() != Some(&saved) {
            state.needs_read(&saved);
            drop(state);
            self.wake();
            return !self.tightened();
        }
        !state.tightened()
    }

    pub(super) fn reading_limit(&self) -> bool {
        let state = self.state();
        state.tightened() && state.ready().is_none() && state.refusal().is_none()
    }

    /// A failed change cannot hold the queue until the retry deadline.
    /// This also covers a waiting window or newly installed model.
    pub(super) async fn refused(&self) -> String {
        let mut events = self.events.subscribe();
        loop {
            if let Some(reason) = self.state().refusal() {
                return reason;
            }
            events.changed().await.expect("switch owns the sender");
        }
    }

    pub(super) fn published(&self, process: Option<&mut ManagedEngine>, plan: &EnginePlan) {
        let Some(ManagedEngine::Llama(engine)) = process else {
            return;
        };
        let EnginePlan::Llama(plan) = plan else {
            return;
        };
        let mut state = self.state();
        state.partial_offload = plan.capacity_settings().allow_partial_offload;
        state.reader = Some(plan.gpu_choice.clone());
        state.saved = Some(plan.saved_choice());
        // Start a new recovery interval after recording the launch and
        // reading the saved choice, just before publishing the routes.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(devices) = &mut engine.launched_on {
            devices.published(Instant::now());
        }
        state.ordinary = engine.launched_on.clone();
        state.revision += 1;
        state.resume_split();
        // Restoring the current GPUs does not consume a different saved
        // edit, including an edit that arrived during the inventory drain.
        if !matches!((&state.ordinary, &state.pending),
            (Some(launched), Some(pending)) if launched.choice != pending.choice)
        {
            state.clear();
        }
        drop(state);
        self.wake();
    }

    /// Removing the original primary changes the model a rollback
    /// must restore. Keep the user's current and pending GPU choices.
    pub(super) fn replace_primary(&self, profile: &Option<String>, limit: u64) {
        let mut state = self.state();
        if let Some(ordinary) = &mut state.ordinary {
            ordinary.replace_primary(profile, limit);
            state.revision += 1;
            state.resume_split();
            drop(state);
            self.wake();
        }
    }

    pub(super) fn stopped(&self) {
        let mut state = self.state();
        state.ordinary = None;
        state.partial_offload = false;
        state.reader = None;
        state.saved = None;
        state.revoked_through = state.serial;
        state.revision += 1;
        state.resume_split();
        state.clear();
        drop(state);
        self.wake();
    }

    fn failed(&self, target: LaunchedGpus, error: String) {
        let mut state = self.state();
        state.clear();
        let (blocked, held) = if state.ordinary.is_some() {
            (
                "The previous attempt failed. Quip will retry in ten minutes or after a new choice.",
                Some(Instant::now() + HOLD),
            )
        } else {
            (
                "The engine is stopped. Check the GPU choice and run quip engine start.",
                None,
            )
        };
        state.pending = Some(Pending {
            choice: target.choice.clone(),
            target: Some(target),
            blocked: Some(blocked.into()),
            held,
        });
        state.error = Some(error);
        drop(state);
        self.wake();
    }

    pub(super) fn failed_stopped(&self) -> bool {
        let state = self.state();
        state.ordinary.is_none() && state.error.is_some()
    }

    pub(super) fn has_tickets(&self) -> bool {
        let state = self.state();
        state
            .tickets
            .iter()
            .any(|(serial, ..)| *serial > state.revoked_through)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn retry_pair(&self) -> Option<Instant> {
        self.state().ordinary.as_ref()?.retry_at()
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn device_retry(&self) -> Option<Instant> {
        let state = self.state();
        state.ready()?;
        state.retry
    }

    pub(super) fn ordinary(&self) -> Option<LaunchedGpus> {
        self.state().ordinary.clone()
    }

    pub(super) fn release_waiters(&self) {
        let mut state = self.state();
        if state.ready().is_some() && !state.rerouting {
            state.rerouting = true;
            drop(state);
            self.wake();
        }
    }

    pub(super) fn snapshot_destination(&self) {
        let mut state = self.state();
        state.switching = state.ready().map(|target| target.labels.clone());
    }

    pub(super) fn ended_swap(&self) {
        self.state().switching = None;
    }

    pub(super) fn pending(&self) -> bool {
        self.state().ready().is_some()
    }

    pub(super) fn status(&self, status: &mut EngineStatus, process: Option<&ManagedEngine>) {
        let state = self.state();
        if status.process_id.is_some()
            && let Some(ManagedEngine::Llama(engine)) = process
            && let Some(live) = &engine.launched_on
            && live.multiple
        {
            status.gpus.clone_from(&live.labels);
        }
        status.next_gpus = state.next(status.process_id.is_some());
        status.gpu_switch_error.clone_from(&state.error);
    }
}

/// The server polls this alongside the model inventory watch. Keep the
/// in-progress read across select cancellations. Check a constrained
/// worker for recovered capacity independently of settings changes.
pub(crate) struct GpuWatch {
    plan: Arc<EnginePlan>,
    routes: Arc<EngineRoutes>,
    tick: Interval,
    reading: Option<tokio::task::JoinHandle<LaunchGpus>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pressure: Option<tokio::task::JoinHandle<pressure::Observation>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    growth: Option<tokio::task::JoinHandle<(Arc<GenerationActivity>, bool)>>,
    choice: GpuChoice,
    revision: u64,
}

impl EngineController {
    pub(crate) fn gpu_watch(&self) -> Option<GpuWatch> {
        let managed = self.managed.as_ref()?;
        if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
            || !matches!(managed.plan.as_ref(), EnginePlan::Llama(_))
        {
            return None;
        }
        let mut tick = tokio::time::interval(CHECK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Some(GpuWatch {
            plan: managed.plan.clone(),
            routes: managed.routes.clone(),
            tick,
            reading: None,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            pressure: None,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            growth: None,
            choice: GpuChoice::All,
            revision: 0,
        })
    }

    /// Called on the drain poll and when a choice arrives. Only interrupt
    /// admission once the loader has actually reported a GPU wait.
    pub(crate) fn observe_gpu_wait(&self) {
        let Some(managed) = self.managed.as_ref() else {
            return;
        };
        let switch = &managed.routes.gpus;
        let waiting = managed
            .process
            .as_ref()
            .and_then(ManagedEngine::gpu_wait)
            .is_some();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        managed.routes.observe_pressure(waiting);
        if waiting && switch.pending() && !switch.state().rerouting {
            switch.release_waiters();
        }
    }
}

impl GpuWatch {
    pub(crate) async fn changed(&mut self) {
        let EnginePlan::Llama(plan) = self.plan.as_ref() else {
            unreachable!()
        };
        let switch = &self.routes.gpus;
        if let Some(task) = &mut self.reading {
            let result = task.await;
            self.reading = None;
            let mut state = switch.state();
            let saved = plan.saved_choice();
            if state.revision == self.revision && saved == self.choice {
                // An interrupted inventory job is a failed read too.
                let gpus = result.ok().and_then(|gpus| gpus.reading);
                state.observed(saved, gpus.as_deref());
            } else {
                state.needs_read(&saved);
            }
            drop(state);
            switch.wake();
            return;
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(task) = &mut self.pressure {
            let result = task.await;
            self.pressure = None;
            if let Ok(checked) = result {
                self.routes.apply_pressure(checked);
            }
            return;
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(task) = &mut self.growth {
            let result = task.await;
            self.growth = None;
            self.finish_growth(result.ok());
            return;
        }
        self.tick.tick().await;
        let mut state = switch.state();
        self.choice = plan.saved_choice();
        let previous = state.pending.is_some() || state.tightened();
        if state.needs_read(&self.choice) {
            if state.ordinary.is_none() {
                let cached = plan.cached_choice(&self.choice);
                state.observed(self.choice.clone(), cached.as_ref());
                drop(state);
                switch.wake();
                return;
            }
            self.revision = state.revision;
            let plan = self.plan.clone();
            let choice = self.choice.clone();
            self.reading = Some(tokio::spawn(async move {
                let EnginePlan::Llama(plan) = plan.as_ref() else {
                    unreachable!()
                };
                plan.read_choice(choice).await
            }));
        }
        let notify = state.pending.is_none() && (previous || state.tightened());
        drop(state);
        if notify {
            switch.wake();
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.reading.is_none() {
            self.pressure = self.routes.check_pressure(self.plan.clone());
            if self.pressure.is_none() {
                self.check_growth();
            }
        }
    }
}

impl Drop for GpuWatch {
    fn drop(&mut self) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(task) = &self.growth {
            task.abort();
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(task) = &self.pressure {
            task.abort();
        }
        if let Some(task) = &self.reading {
            task.abort();
        }
    }
}

impl EngineRoutes {
    /// During a switch the controller owns both shutdown and startup.
    /// Report its destination without advertising the departing router
    /// or a process that has not yet been published.
    pub(crate) fn switching_gpu_status(&self) -> Option<EngineStatus> {
        if !self.swapping.load(Ordering::Acquire) {
            return None;
        }
        let destination = self.gpus.state().switching.clone()?;
        Some(self.transition_status(Some(NextGpus {
            gpus: destination,
            waiting_for: NextGpus::SWITCHING.into(),
            blocked: None,
        })))
    }

    /// Inventory and context changes can restart a worker on the same cards.
    /// Only the monitor can use this queue-only view without a destination.
    pub(crate) fn switching_monitor_status(&self) -> Option<EngineStatus> {
        self.switching_gpu_status().or_else(|| {
            (self.swapping.load(Ordering::Acquire)
                || self.windows.switching.load(Ordering::Acquire))
            .then(|| self.transition_status(None))
        })
    }

    fn transition_status(&self, next_gpus: Option<NextGpus>) -> EngineStatus {
        EngineStatus {
            backend: self.backend,
            inhibited: false,
            process_id: None,
            activity: None,
            affected_runs: Vec::new(),
            gpu_wait: None,
            probe: None,
            gpus: Vec::new(),
            next_gpus,
            gpu_switch_error: None,
            gpu_budgets: Vec::new(),
            assignments: self.windows.queued().1,
            pool: None,
        }
    }

    pub(super) fn gpu_check(&self) -> Option<SwapCheck> {
        let (deferred, rerouting) = {
            let state = self.gpus.state();
            state.ready()?;
            (
                state.retry.is_some_and(|at| at > Instant::now()),
                state.redirecting(),
            )
        };
        if self.current.lock().expect("engine routes mutex").is_none() {
            return None;
        }
        // An older GPU waiter can hold a parent or a 1M head ticket.
        // In that case take a request boundary after *all* assignments
        // have drained, as for the dedicated window.
        let idle = rerouting
            || self.retiring_fixed()
            || self.window_check().is_some()
            || *self.dispatch.owners.borrow() <= self.windows.waiters() as usize;
        // While recovering, all new assignments wait outside this
        // generation. A parent can stay alive across the switch.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let idle = idle || self.solo_boundary().is_some_and(|at| Instant::now() >= at);
        Some(if !deferred && idle && self.local_activity() == (0, 0) {
            SwapCheck::Due
        } else {
            SwapCheck::Waiting
        })
    }

    pub(super) fn incompatible_restore(&self, target: LaunchedGpus, reason: &str) -> RuntimeError {
        self.revoke();
        let message = format!(
            "{reason} The previous router exceeds the saved GPU limits. Check /settings and run quip engine start."
        );
        self.gpus.failed(target, message.clone());
        state_error(message)
    }

    pub(in crate::engine) fn suppress_auto_probe(&self) -> bool {
        let state = self.gpus.state();
        state.pending.is_some() || state.tightened()
    }
}

impl Managed {
    /// The transition lock excludes new assignments. Leave the queued
    /// window request, model claims and retry deadlines attached.
    pub(super) async fn switch_gpus(&mut self, paths: &RuntimePaths) -> Result<SwapEnd> {
        let routes = self.routes.clone();
        let EnginePlan::Llama(plan) = self.plan.as_ref() else {
            return Ok(SwapEnd::Unchanged);
        };
        if routes.gpu_check() != Some(SwapCheck::Due) || routes.swap_stop_requested() {
            return Ok(SwapEnd::Unchanged);
        }
        let target = routes.gpus.state().ready().cloned();
        let Some(target) = target else {
            return Ok(SwapEnd::Unchanged);
        };
        if plan.incompatible_limits(&target.choice) {
            // A valid editor cannot save this combination. A manual
            // edit must leave both the router and the send fence intact.
            routes.gpus.failed(target,
                "Partial offload cannot use GPU limits. Remove the limits or disable partial offload and restart the engine.".into());
            return Ok(SwapEnd::Unchanged);
        }
        let Some(process) = self.process.as_mut() else {
            return Ok(SwapEnd::Unchanged);
        };
        routes.gpus.state().switching = Some(target.labels.clone());
        let permit = match process.prepare_stop().await {
            Ok(permit) => permit,
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy => {
                routes.gpus.state().retry = Some(Instant::now() + SWAP_RETRY);
                routes.gpus.wake();
                return Ok(SwapEnd::Deferred);
            }
            Err(error) => {
                routes
                    .gpus
                    .failed(target, format!("Could not prepare a GPU switch. {error}"));
                return Err(error);
            }
        };
        let saved = plan.saved_choice();
        if saved != target.choice {
            // Avoid immediately rescheduling a stale swap until the next
            // tick, without losing a newer selection already observed.
            let mut state = routes.gpus.state();
            if state
                .ready()
                .is_some_and(|next| next.choice == target.choice)
            {
                state.clear();
            }
            state.saved = Some(saved);
            drop(state);
            routes.gpus.wake();
            return Ok(SwapEnd::Unchanged);
        }
        if routes.swap_stop_requested() || routes.gpu_check() != Some(SwapCheck::Due) {
            return Ok(SwapEnd::Unchanged);
        }
        routes.current.lock().expect("engine routes mutex").take();
        if process.stop_prepared(permit).await.is_err()
            && let Err(error) = process.force_stop().await
        {
            routes.revoke();
            return Err(error);
        }
        self.finish_retirement().await?;
        self.launch_selected(paths, Some(target)).await
    }

    /// Restore the ordinary placement after a temporary profile. A
    /// tightened limit applies even before the watcher's next poll.
    pub(super) async fn restore_gpus(&mut self, paths: &RuntimePaths) -> Result<SwapEnd> {
        let switch = &self.routes.gpus;
        // The previous router has already stopped. A settings save can
        // precede the watcher by a full poll, or race its inventory read.
        // Resolve binding reductions here instead of attempting to launch
        // the old, now forbidden, device set. Never hold state across I/O.
        if let EnginePlan::Llama(plan) = self.plan.as_ref() {
            while !self.routes.swap_stop_requested()
                && !switch.window_allowed(&self.plan)
                && switch.reading_limit()
            {
                let choice = plan.saved_choice();
                let observed = plan.read_choice(choice.clone()).await;
                let mut state = switch.state();
                if plan.saved_choice() == choice && state.ready().is_none() {
                    state.observed(choice, observed.reading.as_deref());
                    drop(state);
                    switch.wake();
                }
            }
        }
        let target = switch.state().ready().cloned();
        self.launch_selected(paths, target).await
    }

    // A final inventory check can fail after the router starts. Treat
    // that as a failed selection only once the process has been reaped.
    async fn launch_gpu_generation(
        &mut self,
        paths: &RuntimePaths,
        served: &[String],
        devices: Option<&LaunchedGpus>,
    ) -> Result<bool> {
        let result = Box::pin(self.relaunch_serving(paths, Some(served), devices)).await;
        if result.is_err() && self.process.is_none() && self.routes.swap_stop_requested() {
            self.routes.revoke();
            self.relaunch_pending = Some(Relaunch::Saved);
            return Ok(false);
        }
        result.map(|()| true)
    }

    async fn launch_selected(
        &mut self,
        paths: &RuntimePaths,
        target: Option<LaunchedGpus>,
    ) -> Result<SwapEnd> {
        let routes = self.routes.clone();
        if routes.swap_stop_requested() {
            routes.revoke();
            self.relaunch_pending = Some(Relaunch::Saved);
            return Ok(SwapEnd::Stopped);
        }
        let previous = routes.gpus.state().ordinary.clone();
        let plan = self.plan.clone();
        let (EnginePlan::Llama(plan), Some(previous)) = (plan.as_ref(), previous) else {
            let served = routes.served_ids();
            return Ok(if self.launch_gpu_generation(paths, &served, None).await? {
                SwapEnd::WindowChanged
            } else {
                SwapEnd::Stopped
            });
        };
        let switching = target.is_some();
        let saved = plan.saved_choice();
        let target = target.filter(|new| new.choice == saved);
        let requested = target.as_ref().unwrap_or(&previous);
        if incompatible(requested, &saved, Some(&plan.gpu_choice)) {
            return Err(routes
                .incompatible_restore(previous, "The GPU settings changed during the switch."));
        }
        {
            let mut state = routes.gpus.state();
            if switching || state.switching.is_some() {
                state.switching = Some(requested.labels.clone());
            }
        }
        let served = routes.served_ids();
        let error = match self
            .launch_gpu_generation(paths, &served, Some(requested))
            .await
        {
            Ok(false) => return Ok(SwapEnd::Stopped),
            Ok(true) => {
                if target.is_none() {
                    return Ok(SwapEnd::WindowChanged);
                }
                eprintln!(
                    "quip: switched the engine to {} after capacity.gpus changed.",
                    requested.labels.join(" and ")
                );
                return Ok(SwapEnd::GpusChanged);
            }
            Err(error) if self.process.is_some() || self.retired.is_some() => {
                routes.revoke();
                return Err(error);
            }
            Err(error) => error,
        };
        let Some(target) = target else {
            // A later save can supersede a switch while the old router
            // stops. Only the previous devices were tried. That launch
            // failed, so no route remains to resume the waiting requests.
            routes.revoke();
            let message = format!(
                "Could not restore the previous GPUs. {error}. Check the GPUs and run quip engine start."
            );
            let choice = plan.saved_choice();
            let cached = plan.cached_choice(&choice);
            let mut state = routes.gpus.state();
            state.observed(choice, cached.as_ref());
            state.error = Some(message.clone());
            drop(state);
            routes.gpus.wake();
            return Err(state_error(message));
        };
        if incompatible(&previous, &plan.saved_choice(), Some(&plan.gpu_choice)) {
            return Err(
                routes.incompatible_restore(target, &format!("Could not switch GPUs. {error}"))
            );
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let previous = previous.after_failed_launch();
        routes.gpus.state().switching = Some(previous.labels.clone());
        match self
            .launch_gpu_generation(paths, &served, Some(&previous))
            .await
        {
            Ok(false) => Ok(SwapEnd::Stopped),
            Ok(true) => {
                let message = format!(
                    "Could not switch GPUs. {error}. The engine runs on {} again.",
                    previous.labels.join(" and ")
                );
                eprintln!("quip: {message}");
                routes.gpus.failed(target, message);
                Ok(SwapEnd::Reverted)
            }
            Err(rollback) => {
                routes.revoke();
                let message = format!(
                    "Could not switch GPUs. {error}. The previous GPUs also failed to start. {rollback}. Check the GPUs and run quip engine start."
                );
                routes.gpus.failed(target, message.clone());
                Err(state_error(message))
            }
        }
    }
}

/// A ticket carries only an owner's place. It holds neither a route nor
/// an admission lease and goes away automatically on cancellation.
pub(super) struct Ticket {
    switch: Arc<GpuSwitch>,
    serial: u64,
}

impl Ticket {
    pub(super) fn revoked(&self) -> bool {
        self.serial <= self.switch.state().revoked_through
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = self.switch.state();
        // A new reference may already have replaced this expired weak
        // ticket. Never unpark its successor with the same serial.
        if let Some(index) = state
            .tickets
            .iter()
            .position(|(_, _, ticket)| std::ptr::eq(ticket.as_ptr(), self))
        {
            state.tickets.remove(index);
            state.parked.remove(&self.serial);
        }
        drop(state);
        self.switch.wake();
    }
}

pub(super) struct DispatchOrder {
    switch: Arc<GpuSwitch>,
    serial: u64,
    owner: Owner,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) recheck_at: Mutex<Option<Instant>>,
}

impl DispatchOrder {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn admitted(&self) {
        // Keep the GPU settings and retirement checks on every exchange.
        *self.recheck_at.lock().expect("growth deadline") = None;
    }

    fn recovery(&self) -> Option<Instant> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            *self.recheck_at.lock().expect("growth deadline")
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            None
        }
    }

    pub(super) fn redirect(&self) -> Option<Box<dyn Send>> {
        self.redirect_for(self.recovery().is_some_and(|at| Instant::now() >= at))
    }

    fn redirect_for(&self, recheck_due: bool) -> Option<Box<dyn Send>> {
        let mut state = self.switch.state();
        // A save can precede the watcher's next tick, or race a long
        // inventory read. Serialize this cheap settings read with the
        // watcher so an older observation cannot undo a newer limit.
        if let Some(reader) = &state.reader {
            let saved = reader.read();
            if state.saved.as_ref() != Some(&saved) {
                state.needs_read(&saved);
                self.switch.wake();
            }
        }
        if !recheck_due && self.serial > state.redirect_through && !state.redirecting() {
            return None;
        }
        Some(Box::new(self.ticket(&mut state)))
    }

    pub(super) fn preserve(&self) -> Arc<Ticket> {
        self.ticket(&mut self.switch.state())
    }

    fn ticket(&self, state: &mut State) -> Arc<Ticket> {
        // A retiring worker and a concurrent settings change can return
        // the same assignment. Keep a single priority until its last
        // owner releases it, even if another ticket is being dropped.
        let index = state.tickets.partition_point(|(id, ..)| *id < self.serial);
        if let Some((serial, _, prior)) = state.tickets.get(index)
            && *serial == self.serial
        {
            if let Some(existing) = prior.upgrade() {
                return existing;
            }
            state.tickets.remove(index);
        }
        let ticket = Arc::new(Ticket {
            switch: self.switch.clone(),
            serial: self.serial,
        });
        state
            .tickets
            .insert(index, (self.serial, self.owner, Arc::downgrade(&ticket)));
        ticket
    }

    pub(super) async fn reroute(&self) -> Box<dyn Send> {
        let mut events = self.switch.events.subscribe();
        // Only pre-dispatch waits poll this future. A due pair check
        // preserves queue order exactly like a pending device switch.
        loop {
            let recovery = self.recovery();
            if let Some(ticket) = self.redirect_for(recovery.is_some_and(|at| Instant::now() >= at))
            {
                return ticket;
            }
            let retry = {
                let state = self.switch.state();
                state.retry.filter(|_| state.rerouting)
            };
            let retry = retry.into_iter().chain(recovery).min();
            if let Some(at) = retry {
                tokio::select! {
                    result=events.changed()=> result.expect("switch owns the sender"),
                    ()=tokio::time::sleep_until(at)=>{},
                }
                continue;
            }
            events.changed().await.expect("switch owns the sender");
        }
    }
}

impl GpuSwitch {
    pub(super) fn order(self: &Arc<Self>, owner: Owner) -> Option<DispatchOrder> {
        let mut state = self.state();
        state.ordinary.as_ref()?;
        state.serial += 1;
        Some(DispatchOrder {
            switch: self.clone(),
            serial: state.serial,
            owner,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            recheck_at: Mutex::default(),
        })
    }

    pub(super) fn ahead(&self, owner: Owner) -> bool {
        let state = self.state();
        state.redirecting()
            || state.priority_owner().is_some_and(|next| next != owner)
            || state
                .tickets
                .iter()
                .any(|(serial, next, _)| *next == owner && state.parked.contains(serial))
    }

    /// Only a previously assigned request can bypass the window queue.
    /// Its place is fixed even while the switch is still in progress.
    pub(super) fn ticket(&self, owner: Owner) -> Option<Arc<Ticket>> {
        self.state()
            .tickets
            .iter()
            .find(|(_, next, _)| *next == owner)
            .and_then(|(_, _, ticket)| ticket.upgrade())
    }

    /// Keep the window permit or the dispatch ticket while waiting.
    /// The caller rechecks both priority and revocation under the lock.
    pub(super) async fn wait(&self, owner: Owner, ticket: Option<&Ticket>) {
        let mut events = self.events.subscribe();
        while self.ahead(owner) && !ticket.is_some_and(Ticket::revoked) {
            name_route_wait(TurnWait::Model);
            events.changed().await.expect("switch owns the sender");
        }
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl EngineRoutes {
    pub(in crate::engine) fn enable_dispatch_order(&self) {
        self.gpus.state().ordinary = Some(budget_tests::launch());
    }
    pub(in crate::engine) fn tighten_dispatch_order(&self) {
        use crate::capacity::host::gpu::tests::SECOND;
        assert!(self.gpus.state().needs_read(&GpuChoice::listed([SECOND])));
        self.gpus.wake();
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl GpuSwitch {
    pub(super) fn constrain_for_test(&self) {
        self.state().ordinary.as_mut().unwrap().constrain_for_test();
    }

    pub(super) fn expire_for_test(&self, pending: bool) {
        let mut state = self.state();
        let current = state.ordinary.as_mut().unwrap();
        current.expire_for_test();
        if pending {
            // A freshly detected selection has no previous worker's
            // cooldown, profile or pinned rollback receipt.
            let choice = current.choice.clone();
            current.used.pop();
            state.observed(choice.clone(), Some(&tests::inventory(&choice)));
            assert!(state.ready().is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::host::{
        EligibilityOptions, GpuSetFacts, HostFacts,
        gpu::tests::{FIRST, FakeGpus, SECOND, device},
    };

    pub(super) fn inventory(choice: &GpuChoice) -> DetectedGpus {
        let inventory = FakeGpus {
            devices: [FIRST, SECOND]
                .map(|id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07"))
                .to_vec(),
            details: Some(Vec::new()),
            ..FakeGpus::default()
        };
        let root = tempfile::tempdir().unwrap();
        GpuSetFacts::detect(
            root.path(),
            &HostFacts::detect(),
            &inventory,
            EligibilityOptions::default(),
            choice,
        )
        .unwrap()
    }

    #[test]
    fn equivalent_choices_need_no_relaunch_and_blocked_edits_have_a_retry_deadline() {
        let mut state = State {
            ordinary: Some(LaunchedGpus::selected(&inventory(&GpuChoice::All))),
            ..State::default()
        };
        let same = GpuChoice::listed([SECOND, FIRST]);
        assert!(!state.needs_read(&GpuChoice::All));
        assert!(state.needs_read(&same));
        state.observed(same.clone(), Some(&inventory(&same)));
        assert!(!state.needs_read(&same));
        assert!(state.pending.is_none());
        let missing = GpuChoice::listed(["GPU-00000003-0000-0000-0000-000000000000"]);
        state.observed(missing.clone(), Some(&inventory(&missing)));
        assert!(state.next(true).unwrap().blocked.is_some());
        assert!(state.ready().is_none());
        assert!(!state.needs_read(&missing));
        state.pending.as_mut().unwrap().held = Some(Instant::now());
        assert!(state.needs_read(&missing));
        state.observed(missing.clone(), None);
        assert!(
            state
                .next(true)
                .unwrap()
                .blocked
                .unwrap()
                .contains("NVIDIA")
        );
        assert!(!state.needs_read(&same));
        assert!(state.next(true).is_none());
    }

    #[test]
    fn a_new_primary_keeps_the_pending_gpu_edit_and_updates_rollback() {
        let switch = GpuSwitch::default();
        let mut original = LaunchedGpus::selected(&inventory(&GpuChoice::All));
        original.probe_receipt = Some("previous receipt".into());
        original.limit = Some(32_768);
        original.profile = Some("previous profile".into());
        let used = original.used.clone();
        switch.state().ordinary = Some(original);
        let target = GpuChoice::listed([FIRST]);
        switch
            .state()
            .observed(target.clone(), Some(&inventory(&target)));
        switch.replace_primary(&Some("current profile".into()), 131_072);
        let restored = switch.ordinary().unwrap();
        assert_eq!(restored.used, used);
        assert_eq!(restored.limit, Some(131_072));
        assert_eq!(restored.profile.as_deref(), Some("current profile"));
        assert!(restored.probe_receipt.is_none());
        assert_eq!(switch.state().ready().unwrap().choice, target);
    }

    #[tokio::test]
    async fn a_revert_and_a_cancel_release_waiters_in_assignment_order() {
        let switch = Arc::new(GpuSwitch::default());
        let first = (SessionId::new(), Some(RunId::new()));
        let second = (SessionId::new(), None);
        let target = GpuChoice::listed([FIRST]);
        switch.state().ordinary = Some(LaunchedGpus::selected(&inventory(&GpuChoice::All)));
        switch
            .state()
            .observed(target.clone(), Some(&inventory(&target)));
        let old = switch.order(first).unwrap();
        let new = switch.order(second).unwrap();
        switch.release_waiters();
        let later = new.reroute().await;
        let earlier = old.reroute().await;
        assert!(switch.ahead(first));
        assert!(!switch.state().needs_read(&GpuChoice::All));
        switch.wake();
        assert!(!switch.ahead(first));
        assert!(switch.ahead(second));
        drop(earlier);
        assert!(!switch.ahead(second));
        drop(later);
        assert!(switch.state().tickets.is_empty());
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::capacity::host::{
        LLAMA_GPU,
        gpu::tests::{FIRST, SECOND, device},
    };

    pub(super) fn launch() -> LaunchedGpus {
        let devices = [FIRST, SECOND]
            .map(|id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07"))
            .to_vec();
        LaunchedGpus::selected(&DetectedGpus {
            selection: LLAMA_GPU.select_all(&devices, None, Default::default(), &GpuChoice::All),
            devices,
            details: None,
            choice: GpuChoice::All,
        })
    }

    #[tokio::test]
    async fn tightening_survives_inventory_failure_and_releases_waiters_on_revert() {
        let switch = Arc::new(GpuSwitch::default());
        let live = launch();
        assert_eq!(live.used.len(), 2);
        switch.state().ordinary = Some(live);
        let owner = (SessionId::new(), None);
        let edit = GpuChoice::budgets([(FIRST.into(), 60), (SECOND.into(), 100)].into());
        let order = switch.order(owner).unwrap();
        assert!(switch.state().needs_read(&edit));
        assert!(switch.ahead(owner));
        assert!(switch.reading_limit());
        let ticket = tokio::time::timeout(Duration::from_secs(1), order.reroute())
            .await
            .unwrap();
        switch.state().observed(edit, None);
        switch.wake();
        assert!(!switch.reading_limit());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), switch.refused())
                .await
                .unwrap()
                .contains("NVIDIA")
        );
        drop(ticket);
        assert!(!switch.has_tickets());
        assert!(!switch.state().needs_read(&GpuChoice::All));
        switch.wake();
        assert!(!switch.ahead(owner));
    }

    #[test]
    fn a_missing_peer_and_a_skipped_budget_do_not_share_a_reserve_policy() {
        use crate::capacity::host::gpu::tests::THIRD;
        let missing = GpuChoice::budgets([(FIRST.into(), 100), (THIRD.into(), 1)].into());
        let skipped = GpuChoice::budgets([(FIRST.into(), 100), (SECOND.into(), 1)].into());
        for (old, new) in [(&missing, &skipped), (&skipped, &missing)] {
            let mut state = State {
                ordinary: Some(LaunchedGpus::selected(&tests::inventory(old))),
                ..State::default()
            };
            state.observed(new.clone(), Some(&tests::inventory(new)));
            let next = state.ready().unwrap();
            assert_eq!(next.used, [FIRST]);
            assert_eq!(next.skipped_budget, new == &skipped);
            assert!(state.redirecting());
        }
    }

    #[test]
    fn exclusions_and_percent_edits_are_compared_only_on_active_devices() {
        let mut live = launch();
        live.used = vec![FIRST.into()];
        assert!(!exceeds(&live, &GpuChoice::listed([FIRST])));
        assert!(exceeds(&live, &GpuChoice::listed([SECOND])));
        live.choice = GpuChoice::budgets([(FIRST.into(), 60)].into());
        assert!(!exceeds(&live, &GpuChoice::All));
        assert!(!exceeds(
            &live,
            &GpuChoice::budgets([(FIRST.into(), 60)].into())
        ));
        assert!(exceeds(
            &live,
            &GpuChoice::budgets([(FIRST.into(), 59)].into())
        ));
    }
}

#[cfg(test)]
mod dispatch_tests;
