//! A saved GPU edit is only state while requests run. Once ready it uses
//! the same transition, preemption and publication path as model changes.

use super::*;
use crate::{
    capacity::host::{DetectedGpus, GpuChoice},
    engine::linux_managed::{LaunchGpus, LaunchedGpus},
};
use tokio::time::{Interval, MissedTickBehavior};

const CHECK: Duration = Duration::from_secs(2);
const HOLD: Duration = Duration::from_secs(600);

#[derive(Default)]
struct State {
    ordinary: Option<LaunchedGpus>,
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
}

struct Pending {
    choice: GpuChoice,
    target: Option<LaunchedGpus>,
    blocked: Option<String>,
    held: Option<Instant>,
}

impl State {
    // A forced stop can leave a ticket alive while its owner is still
    // preparing to re-enter the queue. Only that owner needs to see it.
    fn priority_owner(&self) -> Option<Owner> {
        self.tickets
            .iter()
            .find(|(serial, ..)| *serial > self.revoked_through)
            .map(|(_, owner, _)| *owner)
    }

    fn clear(&mut self) {
        self.pending = None;
        self.retry = None;
        self.error = None;
        self.rerouting = false;
    }

    fn ready(&self) -> Option<&LaunchedGpus> {
        let pending = self.pending.as_ref()?;
        if pending.held.is_some() || pending.blocked.is_some() {
            return None;
        }
        pending.target.as_ref()
    }

    fn needs_read(&mut self, choice: &GpuChoice) -> bool {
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
        let target = gpus.map(LaunchedGpus::selected);
        if let Some(old) = &mut self.ordinary
            && target
                .as_ref()
                .is_some_and(|new| !old.used.is_empty() && new.used == old.used)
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

    pub(super) fn published(&self, process: Option<&ManagedEngine>) {
        let Some(ManagedEngine::Llama(engine)) = process else {
            return;
        };
        let mut state = self.state();
        state.ordinary = engine.launched_on.clone();
        state.revision += 1;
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
            ordinary.profile.clone_from(profile);
            ordinary.limit = Some(limit);
            ordinary.probe_receipt = None;
            state.revision += 1;
            drop(state);
            self.wake();
        }
    }

    pub(super) fn stopped(&self) {
        let mut state = self.state();
        state.ordinary = None;
        state.revoked_through = state.serial;
        state.revision += 1;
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
        self.state().priority_owner().is_some()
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
/// in-progress read across select cancellations. Only changed settings
/// cause a driver query, and a superseded result cannot schedule a swap.
pub(crate) struct GpuWatch {
    plan: Arc<EnginePlan>,
    routes: Arc<EngineRoutes>,
    tick: Interval,
    reading: Option<tokio::task::JoinHandle<LaunchGpus>>,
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
        if !switch.pending() || switch.state().rerouting {
            return;
        }
        if managed
            .process
            .as_ref()
            .and_then(ManagedEngine::gpu_wait)
            .is_some()
        {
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
            if let Ok(gpus) = result
                && plan.saved_choice() == self.choice
            {
                let mut state = switch.state();
                if state.revision == self.revision {
                    state.observed(self.choice.clone(), gpus.reading.as_deref());
                }
            }
            switch.wake();
            return;
        }
        self.tick.tick().await;
        self.choice = plan.saved_choice();
        let mut state = switch.state();
        let previous = state.pending.is_some();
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
        let cleared = previous && state.pending.is_none();
        drop(state);
        if cleared {
            switch.wake();
        }
    }
}

impl Drop for GpuWatch {
    fn drop(&mut self) {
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
        let state = self.gpus.state();
        let destination = state.switching.as_ref()?;
        Some(EngineStatus {
            backend: EngineBackend::LlamaCpp,
            inhibited: false,
            process_id: None,
            activity: None,
            affected_runs: Vec::new(),
            gpu_wait: None,
            probe: None,
            gpus: Vec::new(),
            next_gpus: Some(NextGpus {
                gpus: destination.clone(),
                waiting_for: NextGpus::SWITCHING.into(),
                blocked: None,
            }),
            gpu_switch_error: None,
            assignments: Vec::new(),
        })
    }

    pub(super) fn gpu_check(&self) -> Option<SwapCheck> {
        let (deferred, rerouting) = {
            let state = self.gpus.state();
            state.ready()?;
            (
                state.retry.is_some_and(|at| at > Instant::now()),
                state.rerouting,
            )
        };
        if self.current.lock().expect("engine routes mutex").is_none() {
            return None;
        }
        // An older GPU waiter can hold a parent or a 1M head ticket.
        // In that case take a request boundary after *all* assignments
        // have drained, as for the dedicated window.
        let idle = rerouting
            || self.window_check().is_some()
            || *self.dispatch.owners.borrow() <= self.windows.waiters() as usize;
        Some(if !deferred && idle && self.local_activity() == (0, 0) {
            SwapCheck::Due
        } else {
            SwapCheck::Waiting
        })
    }

    pub(in crate::engine) fn suppress_auto_probe(&self) -> bool {
        self.gpus.state().pending.is_some()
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
        let Some(process) = self.process.as_mut() else {
            return Ok(SwapEnd::Unchanged);
        };
        routes.gpus.state().switching = Some(target.labels.clone());
        let permit = match process.prepare_stop().await {
            Ok(permit) => permit,
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy => {
                routes.gpus.state().retry = Some(Instant::now() + SWAP_RETRY);
                return Ok(SwapEnd::Deferred);
            }
            Err(error) => {
                routes
                    .gpus
                    .failed(target, format!("Could not prepare a GPU switch. {error}"));
                return Err(error);
            }
        };
        if plan.saved_choice() != target.choice {
            // Avoid immediately rescheduling a stale swap until the next
            // tick, without losing a newer selection already observed.
            let mut state = routes.gpus.state();
            if state
                .ready()
                .is_some_and(|next| next.choice == target.choice)
            {
                state.clear();
            }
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
        self.process = None;
        self.launch_selected(paths, Some(target)).await
    }

    /// A temporary 1M profile is restored on the original devices when
    /// a saved edit is blocked or its inventory is still being read.
    pub(super) async fn restore_gpus(&mut self, paths: &RuntimePaths) -> Result<SwapEnd> {
        let target = self.routes.gpus.state().ready().cloned();
        self.launch_selected(paths, target).await
    }

    // A stop can arrive while either router starts. Keep any new process
    // private until this check and retain ownership if stopping it fails.
    async fn preempt_gpu_launch(&mut self) -> Result<bool> {
        if !self.routes.swap_stop_requested() {
            return Ok(false);
        }
        self.routes.revoke();
        self.relaunch_pending = Some(Relaunch::Saved);
        if let Some(process) = &mut self.process {
            process.force_stop().await?;
            self.process = None;
        }
        Ok(true)
    }

    async fn launch_selected(
        &mut self,
        paths: &RuntimePaths,
        target: Option<LaunchedGpus>,
    ) -> Result<SwapEnd> {
        let routes = self.routes.clone();
        let previous = routes.gpus.state().ordinary.clone();
        let plan = self.plan.clone();
        let (EnginePlan::Llama(plan), Some(previous)) = (plan.as_ref(), previous) else {
            let served = routes.served_ids();
            self.relaunch_serving(paths, Some(&served), None).await?;
            return Ok(SwapEnd::WindowChanged);
        };
        if self.preempt_gpu_launch().await? {
            return Ok(SwapEnd::Stopped);
        }
        let switching = target.is_some();
        let target = target.filter(|new| new.choice == plan.saved_choice());
        let requested = target.as_ref().unwrap_or(&previous);
        {
            let mut state = routes.gpus.state();
            if switching || state.switching.is_some() {
                state.switching = Some(requested.labels.clone());
            }
        }
        let served = routes.served_ids();
        let result = plan
            .start_selected(paths, false, Some(requested), Some(&served))
            .await;
        let error = match result {
            Ok((config, engine)) => {
                self.process = Some(ManagedEngine::Llama(Box::new(engine)));
                if self.preempt_gpu_launch().await? {
                    return Ok(SwapEnd::Stopped);
                }
                self.publish_generation(paths, config, true);
                if target.is_none() {
                    return Ok(SwapEnd::WindowChanged);
                }
                eprintln!(
                    "quip: switched the engine to {} after capacity.gpus changed.",
                    requested.labels.join(" and ")
                );
                return Ok(SwapEnd::GpusChanged);
            }
            Err(error) => error,
        };
        if self.preempt_gpu_launch().await? {
            return Ok(SwapEnd::Stopped);
        }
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
        routes.gpus.state().switching = Some(previous.labels.clone());
        match plan
            .start_selected(paths, false, Some(&previous), Some(&served))
            .await
        {
            Ok((config, engine)) => {
                self.process = Some(ManagedEngine::Llama(Box::new(engine)));
                if self.preempt_gpu_launch().await? {
                    return Ok(SwapEnd::Stopped);
                }
                self.publish_generation(paths, config, true);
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
        self.switch
            .state()
            .tickets
            .retain(|(id, ..)| *id != self.serial);
        self.switch.wake();
    }
}

pub(super) struct DispatchOrder {
    switch: Arc<GpuSwitch>,
    serial: u64,
    owner: Owner,
}

impl DispatchOrder {
    pub(super) async fn reroute(&self) -> Box<dyn Send> {
        let mut events = self.switch.events.subscribe();
        loop {
            {
                let mut state = self.switch.state();
                if state.rerouting {
                    // The slot normally serializes these calls. A held
                    // dispatch may re-enter admission out of order.
                    let index = state.tickets.partition_point(|(id, ..)| *id < self.serial);
                    let ticket = Arc::new(Ticket {
                        switch: self.switch.clone(),
                        serial: self.serial,
                    });
                    state
                        .tickets
                        .insert(index, (self.serial, self.owner, Arc::downgrade(&ticket)));
                    return Box::new(ticket);
                }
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
        })
    }

    pub(super) fn ahead(&self, owner: Owner) -> bool {
        let state = self.state();
        state.rerouting || state.priority_owner().is_some_and(|next| next != owner)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::host::{
        EligibilityOptions, GpuSetFacts, HostFacts,
        gpu::tests::{FIRST, FakeGpus, SECOND, device},
    };

    fn inventory(choice: &GpuChoice) -> DetectedGpus {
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
