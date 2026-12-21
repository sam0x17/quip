//! A measured 1M profile can require a different backend process. Keep
//! the normal profile for the model picker and restore it after the one
//! assignment. Only the server's existing transition task changes engines.

use super::*;
use crate::engine::linux_managed::LaunchedGpus;
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

struct Request {
    session: SessionId,
    run: Option<RunId>,
    private: bool,
    model: String,
    claim: removal::Claim,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // Keep a default request unpinned across retries and catalog changes.
    requested: Option<u64>,
    reply: oneshot::Sender<Routing>,
}

pub(super) struct Windows {
    /// Serialize route selection, never ordinary inference. A request
    /// awaiting a different profile stays at the head while it drains.
    order: Arc<Semaphore>,
    waiters: Mutex<Waiters>,
    pub(super) switching: AtomicBool,
    pub(super) stale: AtomicBool,
    /// Only the semaphore head can enter normally. An older unsent
    /// assignment can return ahead of it on a GPU ticket. Such a request
    /// has already passed the priority check under the transition lock.
    pending: Mutex<Vec<Request>>,
    retry: Mutex<Option<Instant>>,
    restore_by: Mutex<Option<Instant>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    backoff: Mutex<Option<Instant>>,
    // A live GPU wait needs a fresh choice immediately after draining.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    reselect: AtomicBool,
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            order: Arc::new(Semaphore::new(1)),
            waiters: Mutex::default(),
            switching: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            pending: Mutex::default(),
            retry: Mutex::default(),
            restore_by: Mutex::default(),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            backoff: Mutex::default(),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            reselect: AtomicBool::default(),
        }
    }
}

// Scheduling counts a caller until its routing future returns. Status
// counts it here only until the generation takes over, which may happen
// before the caller polls its reply channel. Never store private run IDs.
#[derive(Default)]
struct Waiters {
    // Shared by requests that entered since the last forced engine stop.
    // Ordinary worker changes preserve the queue.
    revoked: Cancellation,
    callers: u64,
    next: u64,
    pending: BTreeMap<u64, Option<RunId>>,
}

pub(super) struct Waiting<'a> {
    pub(super) revoked: Cancellation,
    waiters: &'a Mutex<Waiters>,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut waiters = self.waiters.lock().expect("window waiters");
        waiters.callers -= 1;
        waiters.pending.remove(&self.id);
    }
}

impl Windows {
    pub(super) fn waiters(&self) -> u64 {
        self.waiters.lock().expect("window waiters").callers
    }

    pub(super) fn waiting<'a>(
        &'a self,
        run: Option<RunId>,
        claim: &mut removal::Claim,
    ) -> Waiting<'a> {
        let mut waiters = self.waiters.lock().expect("window waiters");
        waiters.next += 1;
        let id = waiters.next;
        waiters.callers += 1;
        waiters.pending.insert(id, run);
        claim.window_wait = Some(id);
        Waiting {
            revoked: waiters.revoked.clone(),
            waiters: &self.waiters,
            id,
        }
    }

    pub(super) fn routed(&self, claim: &removal::Claim) {
        if let Some(id) = claim.window_wait {
            self.waiters
                .lock()
                .expect("window waiters")
                .pending
                .remove(&id);
        }
    }

    pub(super) fn queued(&self) -> (u64, Vec<EngineAssignment>) {
        let waiters = self.waiters.lock().expect("window waiters");
        let total = waiters.pending.len() as u64;
        let runs: BTreeSet<_> = waiters.pending.values().flatten().copied().collect();
        drop(waiters);
        let visible = runs
            .into_iter()
            .map(|run| EngineAssignment {
                run,
                admitted: false,
                slot: None,
                reserved_tokens: None,
            })
            .collect();
        (total, visible)
    }

    pub(super) async fn enter(&self) -> (OwnedSemaphorePermit, quip_agent::executor::QueuePlace) {
        // The head is still waiting while it drains a profile or waits
        // for restoration. Keep its ticket until it gets its route.
        let place = quip_agent::executor::queue_place(&self.order);
        if let Ok(turn) = self.order.clone().try_acquire_owned() {
            return (turn, place);
        }
        let acquire = self.order.clone().acquire_owned();
        tokio::pin!(acquire);
        loop {
            name_route_wait(TurnWait::Queued {
                ahead: place.ahead(),
            });
            tokio::select! {
                biased;
                turn = &mut acquire => return (turn.expect("window queue stays open"), place),
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    pub(super) fn request(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
        claim: removal::Claim,
    ) -> oneshot::Receiver<Routing> {
        self.enqueue(
            session,
            run,
            private,
            model,
            claim,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            Some(FULL_CONTEXT_TOKENS),
        )
    }

    pub(super) fn enqueue(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
        claim: removal::Claim,
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))] requested: Option<u64>,
    ) -> oneshot::Receiver<Routing> {
        let (reply, receive) = oneshot::channel();
        let mut pending = self.pending.lock().expect("window queue");
        pending.retain(|request| !request.reply.is_closed());
        pending.push(Request {
            session,
            run,
            private,
            model: model.into(),
            claim,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            requested,
            reply,
        });
        receive
    }

    pub(super) fn interrupt_waiters(&self) {
        let previous = {
            let mut waiters = self.waiters.lock().expect("window waiters");
            std::mem::take(&mut waiters.revoked)
        };
        previous.cancel();
    }

    pub(super) fn cancel_pending(&self) {
        self.pending.lock().expect("window queue").clear();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        self.reselect.store(false, Ordering::Release);
        self.reset_deadlines();
    }

    fn reset_deadlines(&self) {
        *self.retry.lock().expect("window retry") = None;
        *self.restore_by.lock().expect("window restoration") = None;
    }

    fn put_back(&self, request: Option<Request>) {
        if let Some(request) = request.filter(|request| !request.reply.is_closed()) {
            self.pending.lock().expect("window queue").push(request);
        }
    }

    pub(super) fn pending(&self) -> Option<(SessionId, Option<RunId>)> {
        let mut pending = self.pending.lock().expect("window queue");
        pending.retain(|request| !request.reply.is_closed());
        pending.last().map(|request| (request.session, request.run))
    }
}

impl EngineRoutes {
    pub(crate) fn offers_full_window(&self, model: &str) -> bool {
        let capacity = self.capacity();
        capacity.full_window
            && self.gpus.allows_full_window()
            && !self.removals.withdrawn(model)
            && !self.windows.stale.load(Ordering::Acquire)
            && (model.is_empty() || (capacity.serves(model) && capacity.is_configured(model)))
            && self.health_cap(&capacity, model).is_none()
            && self.is_available()
    }

    // A manual ceiling alone does not prove the ordinary worker can
    // serve this window without the trial's offload settings.
    pub(super) fn serves_full_window(&self, model: &str) -> bool {
        let current = self.capacity();
        (model.is_empty() || current.serves(model))
            && !current.requires_full_window_swap(model)
            && self
                .health_cap(&current, model)
                .is_none_or(|cap| cap >= FULL_CONTEXT_TOKENS)
    }

    // The private worker bypasses ordinary publication. Grant its single
    // route under the same stop gate, or let the caller reap the worker.
    fn publish_window(
        &self,
        mut config: ExecutionConfig,
        request: Request,
        plan: &EnginePlan,
    ) -> bool {
        let stopped = self.swap_stopped.lock().expect("swap stop mutex");
        if *stopped {
            return false;
        }
        let capacity = Arc::new(GenerationCapacity::new(&config));
        let inference = config.managed_inference.take().expect("managed inference");
        *self.current.lock().expect("engine routes mutex") = Some(Generation {
            profile: Profile::Draining,
            inference,
            capacity,
            activity: Arc::default(),
        });
        if !self.gpus.enter_full_window(plan) {
            // Keep ownership until restoration. This request never entered the worker.
            let _ = request.reply.send(Routing::Blocked(
                "The GPU limits changed before the 1M window opened.".into(),
            ));
            return true;
        }
        let route = self.route_current(
            request.session,
            request.run,
            request.private,
            &request.model,
            Some(FULL_CONTEXT_TOKENS),
            request.claim,
        );
        let _ = request.reply.send(route.into());
        true
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn small_worker(&self) -> bool {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .is_some_and(|g| matches!(g.profile, Profile::SingleCard | Profile::Copies))
    }

    pub(super) fn temporary_window(&self) -> bool {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .is_some_and(|generation| generation.profile == Profile::Draining)
    }

    /// A non-forced stop must refuse pending work before it interrupts a
    /// swap or tells a probe to leave production inhibited. The later
    /// controller check alone cannot restore a withdrawn route.
    pub(crate) fn stop_would_interrupt(&self) -> bool {
        self.windows.waiters() != 0
            || self.gpus.has_tickets()
            || self
                .current
                .lock()
                .expect("engine routes mutex")
                .as_ref()
                .is_some_and(|generation| generation.inference.stop_would_interrupt())
    }

    pub(super) fn window_check(&self) -> Option<SwapCheck> {
        if !self.temporary_window() {
            let owner = self.windows.pending()?;
            if self.gpus.ahead(owner) {
                // An older unsent request may need another generation
                // before it can reclaim its place. Let the normal swap
                // check run for retirement or an installation it awaits.
                // Keep the receiver queued through that transition.
                if self.retiring_fixed() || self.inventory().waiters > 0 {
                    return None;
                }
                return Some(SwapCheck::Waiting);
            }
        } else if self.gpus.reading_limit() {
            // Restore onto the newly checked devices, never on the
            // previous higher limits just because detection is underway.
            return Some(SwapCheck::Waiting);
        }
        let deferred = self
            .windows
            .retry
            .lock()
            .expect("window retry")
            .is_some_and(|at| Instant::now() < at);
        Some(if deferred || self.local_activity() != (0, 0) {
            SwapCheck::Waiting
        } else {
            SwapCheck::Due
        })
    }
}

impl EnginePlan {
    // Check before disrupting the ordinary engine. Launch checks again
    // against the inventory it will actually use.
    async fn still_valid(&self, paths: &RuntimePaths, ordinary: Option<&LaunchedGpus>) -> bool {
        match self {
            Self::Omlx(plan) => plan.full_window_available(&paths.state),
            Self::Llama(plan) => plan.full_window_available(&paths.state, ordinary).await,
        }
    }

    async fn launch_full(
        &self,
        paths: &RuntimePaths,
        ordinary: Option<&LaunchedGpus>,
    ) -> Result<(ExecutionConfig, ManagedEngine)> {
        match self {
            Self::Omlx(plan) => {
                let (config, process) = plan.start_profile(paths, None, true).await?;
                Ok((config, ManagedEngine::Omlx(Box::new(process))))
            }
            Self::Llama(plan) => {
                let (config, process) = plan.start_on(paths, true, ordinary).await?;
                Ok((config, ManagedEngine::Llama(Box::new(process))))
            }
        }
    }
}

impl Managed {
    /// The transition lock is held. No route can slip in after the idle
    /// check. A cancellation before stop saves the reload, one during
    /// startup releases the unclaimed route and schedules restoration.
    pub(super) async fn switch_window(&mut self, paths: &RuntimePaths) -> Result<SwapEnd> {
        let routes = self.routes.clone();
        if routes.window_check() != Some(SwapCheck::Due) || routes.swap_stop_requested() {
            return Ok(SwapEnd::Unchanged);
        }
        let restore = routes.temporary_window();
        let ordinary = routes.gpus.ordinary();
        let Some(process) = self.process.as_mut() else {
            if restore {
                // The temporary worker exited on its own. Its route
                // has now been released, and waiters still need a wake.
                routes.current.lock().expect("engine routes mutex").take();
                routes.windows.reset_deadlines();
                return self.restore_window(paths, true).await;
            }
            routes.windows.cancel_pending();
            return Ok(SwapEnd::Unchanged);
        };
        // Claim only the selected request before awaiting the stop check.
        // A watcher can prune a cancelled sender during that wait. Popping
        // afterwards could start or fail a different chat on its behalf.
        // Restoration never claims the next ordinary request.
        let pending = if restore {
            None
        } else {
            let mut queue = routes.windows.pending.lock().expect("window queue");
            let Some(request) = queue.last() else {
                return Ok(SwapEnd::Unchanged);
            };
            if request.reply.is_closed() || routes.gpus.ahead((request.session, request.run)) {
                return Ok(SwapEnd::Unchanged);
            }
            queue.pop()
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if pending
            .as_ref()
            .is_some_and(|r| r.requested != Some(FULL_CONTEXT_TOKENS))
        {
            return self.try_small(paths, pending.expect("small request")).await;
        }
        // The ordinary generation may still be draining an abandoned
        // stream after its last healthy assignment finished. Release the
        // head of the FIFO without interrupting that generation or marking
        // the measured profile stale.
        if !restore && routes.has_orphaned_rows() {
            if let Some(request) = pending {
                let _ = request.reply.send(Routing::Blocked(format!(
                    "Cannot open the 1M window. {ORPHANED_DRAIN}"
                )));
            }
            return Ok(SwapEnd::Unchanged);
        }
        // Once its sole assignment is gone, a cancelled load or a hung
        // status read on a private worker must not strand the queue.
        // The ordinary engine still requires a successful drain.
        let permit = if restore {
            let deadline = *routes
                .windows
                .restore_by
                .lock()
                .expect("window restoration")
                .get_or_insert_with(|| Instant::now() + SWITCH_MAX_WAIT);
            match tokio::time::timeout_at(deadline, process.prepare_stop()).await {
                Ok(Ok(permit)) => Some(permit),
                _ if Instant::now() < deadline => {
                    *routes.windows.retry.lock().expect("window retry") =
                        Some((Instant::now() + SWAP_RETRY).min(deadline));
                    return Ok(SwapEnd::Deferred);
                }
                _ => None,
            }
        } else {
            match process.prepare_stop().await {
                Ok(permit) => Some(permit),
                Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy => {
                    routes.windows.put_back(pending);
                    *routes.windows.retry.lock().expect("window retry") =
                        Some(Instant::now() + SWAP_RETRY);
                    return Ok(SwapEnd::Deferred);
                }
                Err(error) => {
                    *routes.windows.retry.lock().expect("window retry") =
                        Some(Instant::now() + SWAP_RETRY);
                    return Err(error);
                }
            }
        };
        if routes.swap_stop_requested() || (!restore && !routes.gpus.window_allowed(&self.plan)) {
            routes.windows.put_back(pending);
            return Ok(SwapEnd::Unchanged);
        }
        let request = match pending {
            Some(waiting) if waiting.reply.is_closed() => return Ok(SwapEnd::Unchanged),
            Some(waiting) => {
                // A GPU switch can make the ordinary profile sufficient.
                if routes.serves_full_window(&waiting.model) {
                    let route = routes.route_current(
                        waiting.session,
                        waiting.run,
                        waiting.private,
                        &waiting.model,
                        Some(FULL_CONTEXT_TOKENS),
                        waiting.claim,
                    );
                    let _ = waiting.reply.send(route.into());
                    return Ok(SwapEnd::Unchanged);
                }
                let valid = self.plan.still_valid(paths, ordinary.as_ref()).await;
                if !routes.gpus.window_allowed(&self.plan) {
                    routes.windows.put_back(Some(waiting));
                    return Ok(SwapEnd::Unchanged);
                }
                if !valid {
                    routes.windows.stale.store(true, Ordering::Release);
                }
                if !routes.offers_full_window(&waiting.model) {
                    let _ = waiting.reply.send(Routing::Blocked(
                        "The 1M window is no longer available. Check engine health and run quip probe --full-context.".into()
                    ));
                    return Ok(SwapEnd::Unchanged);
                }
                if waiting.reply.is_closed() || routes.swap_stop_requested() {
                    return Ok(SwapEnd::Unchanged);
                }
                Some(waiting)
            }
            None if restore => None,
            None => return Ok(SwapEnd::Unchanged),
        };
        // There are no assignments. Earlier runs in retry backoff must
        // survive this planned reload.
        routes.current.lock().expect("engine routes mutex").take();
        routes.windows.reset_deadlines();
        let stopped = match permit {
            Some(permit) => process.stop_prepared(permit).await.is_ok(),
            None => false,
        };
        if !stopped && let Err(error) = process.force_stop().await {
            routes.revoke();
            return Err(error);
        }
        self.process = None;
        if routes.swap_stop_requested() {
            routes.revoke();
            self.relaunch_pending = Some(Relaunch::Saved);
            return Ok(SwapEnd::Stopped);
        }
        if let Some(request) = request.filter(|request| !request.reply.is_closed()) {
            if !routes.gpus.window_allowed(&self.plan) {
                let _ = request.reply.send(Routing::Blocked(
                    "The GPU limits changed before the 1M window opened.".into(),
                ));
                return self.restore_window(paths, restore).await;
            }
            match self.plan.launch_full(paths, ordinary.as_ref()).await {
                Ok((config, process)) => {
                    self.process = Some(process);
                    if routes.publish_window(config, request, &self.plan) {
                        return Ok(SwapEnd::WindowChanged);
                    }
                    routes.revoke();
                    self.relaunch_pending = Some(Relaunch::Saved);
                    self.process
                        .as_mut()
                        .expect("new window worker")
                        .force_stop()
                        .await?;
                    self.process = None;
                    return Ok(SwapEnd::Stopped);
                }
                Err(error) => {
                    let _ = request.reply.send(Routing::Blocked(format!(
                        "Could not launch the 1M profile. {error}"
                    )));
                }
            }
        }
        self.restore_window(paths, restore).await
    }

    async fn restore_window(&mut self, paths: &RuntimePaths, restore: bool) -> Result<SwapEnd> {
        let routes = self.routes.clone();
        if routes.swap_stop_requested() {
            routes.revoke();
            self.relaunch_pending = Some(Relaunch::Saved);
            return Ok(SwapEnd::Stopped);
        }
        match self.restore_gpus(paths).await {
            Err(error) => {
                // A double GPU failure already revoked the routes and
                // recorded why the engine stopped.
                if !routes.gpus.failed_stopped() {
                    routes.revoke();
                }
                self.show_next_capacity(paths).await;
                return Err(error);
            }
            Ok(end @ (SwapEnd::Stopped | SwapEnd::Reverted)) => return Ok(end),
            Ok(_) => {}
        }
        // Measure the cooldown from publication, even after a slow
        // startup. A waiting single-card load instead needs an immediate
        // chance to pick a free card, while keeping its original ticket.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if !routes.windows.reselect.swap(false, Ordering::AcqRel) {
            routes.placement_backoff();
        }
        Ok(if restore {
            SwapEnd::WindowChanged
        } else {
            SwapEnd::Reverted
        })
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod single;

#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(test)]
mod orphans;
