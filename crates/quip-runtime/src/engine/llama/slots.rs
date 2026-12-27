//! Verify a staged sequence pool against the owned, already-loaded worker.
//! No discovery, load, worker replacement or fallback on this path.

mod admission;
#[cfg(test)]
pub(in crate::engine) mod group;

use super::{CONTROL_TIMEOUT, LlamaEngine, LlamaError, LlamaGate, ModelState, placement::Worker};
use crate::engine::pool::{Layout, Ledger, Plan, Position, Refusal, Request, Reservation};
use quip_agent::executor::{InferenceGate, name_route_wait};
use quip_tools::native::Cancellation;
use quip_types::TurnWait;
use serde::{Deserialize, de::IgnoredAny};
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use tokio::{sync::Notify, time::timeout};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    pub worker: Worker,
    pub count: usize,
    pub window: u64,
    pub shared_pool: Option<u64>,
    pub devices: usize,
}

impl Identity {
    /// A unified worker reports its entire KV pool, including slack, for
    /// each sequence. Admission enforces the smaller per-chat ceiling.
    fn backend_window(self) -> u64 {
        self.shared_pool.unwrap_or(self.window)
    }
}

struct Binding {
    identity: Identity,
    ledger: Ledger,
}

impl Binding {
    // Only called after the owner observed this router's entire group
    // exit. No charge on a sibling or a later generation is affected.
    fn settle_drains(&self) {
        for drain in self.ledger.drains() {
            self.ledger.confirm_idle(drain);
        }
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
type SurveyReview = Box<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync,
>;

/// A clean idle unload may be followed by another worker in this router.
/// An uncertain dispatch needs replacement of the entire router, since an
/// outstanding HTTP request could otherwise reach a later worker.
#[derive(Default)]
pub(super) struct Bindings {
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    survey: OnceLock<SurveyReview>,
    current: Mutex<Option<Arc<Binding>>>,
    // Idle unload discards the ledger. Keep the worker exit checks
    // independent of both the ledger and the router's process group.
    workers: Arc<Mutex<Vec<Worker>>>,
    refresh: tokio::sync::Mutex<()>,
    closed: AtomicBool,
    closing: Cancellation,
    // Distinct from closing, which also fires before the process exits.
    pub(super) exited: Cancellation,
    retiring: AtomicBool,
    // Opt in only if the controller has an ordinary replacement plan.
    failed: OnceLock<Arc<AtomicBool>>,
    wake: OnceLock<(Weak<Notify>, Cancellation)>,
}

/// The blocking scan owns its registration even if the load future
/// goes away. It does not own the gate, the router or a worker lease.
pub(super) struct Discovery(Arc<Mutex<Vec<Worker>>>);

impl Discovery {
    pub(super) fn remember(&self, worker: Worker) {
        let mut workers = self.0.lock().expect("worker exit checks");
        if !workers.contains(&worker) {
            workers.retain(|&old| !Bindings::absent(old));
            workers.push(worker);
        }
    }
}

impl Bindings {
    fn absent(worker: Worker) -> bool {
        use rustix::process::{Pid, test_kill_process};

        // Probe without signalling. Reparenting leaves the start time
        // unchanged, so a surviving worker still prevents replacement.
        i32::try_from(worker.pid)
            .ok()
            .filter(|&raw| raw > 1)
            .and_then(Pid::from_raw)
            .is_some_and(|pid| {
                test_kill_process(pid) == Err(rustix::io::Errno::SRCH)
                    || worker.replaced(std::path::Path::new("/proc"))
            })
    }

    pub(super) fn discovery(&self) -> Option<Discovery> {
        // Pair with workers_gone under the same lock. The router closes
        // admission before it checks for the last outstanding scan.
        let _workers = self.workers.lock().expect("worker exit checks");
        (!self.closed.load(Ordering::Acquire)).then(|| Discovery(self.workers.clone()))
    }

    pub(super) fn workers_gone(&self) -> bool {
        let mut workers = self.workers.lock().expect("worker exit checks");
        workers.retain(|&worker| !Self::absent(worker));
        workers.is_empty() && Arc::strong_count(&self.workers) == 1
    }

    async fn checked_worker(&self, gate: &LlamaGate) -> Result<Identity, LlamaError> {
        // A replacement can fail the identity check or outlive a cancelled
        // check. Track it during discovery, before comparing it to the load.
        let scan = self.discovery().ok_or(LlamaError::Busy)?;
        gate.loader.fixed_worker(scan).await
    }

    fn current(&self) -> std::sync::MutexGuard<'_, Option<Arc<Binding>>> {
        self.current.lock().expect("fixed worker mutex")
    }

    pub(super) fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.retiring.load(Ordering::Acquire)
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.closing.cancel();
        self.drain();
    }

    pub(super) fn confirm_exit(&self) {
        self.close();
        self.exited.cancel();
        if let Some(worker) = self.current().as_ref() {
            worker.settle_drains();
        }
        self.notify();
    }

    /// Stop new sends and wake waiters without retiring the whole router.
    pub(super) fn drain(&self) {
        if let Some(worker) = self.current().as_ref() {
            worker.ledger.close();
        }
    }

    fn superseded(&self, worker: &Binding) {
        if self.recoverable() && !self.closed.load(Ordering::Acquire) {
            worker.ledger.unloaded_fixed(&self.retiring);
        } else {
            worker.ledger.close();
        }
    }

    /// A dispatch may have reloaded a model on the same router. Close
    /// the old ledger before any more callers enter its queue.
    pub(super) async fn after_load(&self, gate: &LlamaGate) {
        let previous = self.current().clone();
        // The supervised first load can be withdrawn before slot binding.
        if previous.is_none() && !self.recoverable() {
            return;
        }
        if let Ok(Ok(identity)) = timeout(CONTROL_TIMEOUT, self.checked_worker(gate)).await
            && let Some(previous) = previous
            && identity != previous.identity
        {
            self.superseded(&previous);
        }
    }

    fn release(&self, reservation: Reservation) -> bool {
        if !reservation.release_fixed(&self.retiring) {
            return false;
        }
        self.redirect();
        true
    }

    pub(super) fn retire_idle(&self) -> bool {
        let current = self.current();
        let Some(worker) = current.as_ref() else {
            return false;
        };
        if self.wake.get().is_none() || self.closed() {
            return false;
        }
        worker.ledger.retire_fixed(&self.retiring);
        true
    }

    pub(super) fn redirect(&self) {
        // The ledger has closed. Wake the rest of the router's waiters
        // outside its lock, including callers still waiting for memory.
        if let Some((_, retiring)) = self.wake.get() {
            retiring.cancel();
        }
        self.close();
        self.notify();
    }

    pub(super) fn recoverable(&self) -> bool {
        self.failed.get().is_some()
    }

    /// Only escalate a repeated shortage when a fresh GPU reading is
    /// bracketed by idle checks on the same worker. Siblings can borrow
    /// memory during prefill or decode. A busy sample is inconclusive.
    pub(super) async fn confirm_pressure(&self, gate: &LlamaGate, worker: Worker) {
        if !self.recoverable() || self.closed() {
            return;
        }
        let Ok((identity, slots)) = observe_checked(gate).await else {
            return;
        };
        if identity.worker == worker
            && slots.active == 0
            && gate.loader.short_reserve(&gate.activity, worker).await
            && let Ok((fresh, slots)) = observe_checked(gate).await
            && fresh == identity
            && slots.active == 0
        {
            self.failed_check();
        }
    }

    /// Close the dispatch ledger before signalling the controller. A
    /// checked worker may have failed while another stream was running.
    /// Its lease still pins this generation until that stream finishes.
    pub(super) fn failed_check(&self) {
        let Some(failed) = self.failed.get() else {
            return;
        };
        {
            let current = self.current();
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            // A held but unsent grant must see the redirect before
            // either closure or failure becomes visible to the caller.
            if let Some(worker) = current.as_ref() {
                worker.ledger.retire_fixed(&self.retiring);
            } else {
                self.retiring.store(true, Ordering::Release);
            }
            self.closed.store(true, Ordering::Release);
            failed.store(true, Ordering::Release);
        }
        self.closing.cancel();
        if let Some((_, retiring)) = self.wake.get() {
            retiring.cancel();
        }
        self.notify();
    }

    fn notify(&self) {
        if let Some(wake) = self.wake.get().and_then(|(wake, _)| wake.upgrade()) {
            wake.notify_one();
        }
    }

    fn bind(&self, identity: Identity, active: u16) -> Result<Arc<Binding>, LlamaError> {
        let mut current = self.current();
        if self.closed.load(Ordering::Acquire) {
            return Err(LlamaError::Busy);
        }
        if let Some(worker) = current.as_ref() {
            if worker.identity == identity {
                return Ok(worker.clone());
            }
            // Close before inspecting outstanding grants. Late checks,
            // queued callers and prepared sends are all fenced by close.
            self.superseded(worker);
            let activity = worker.ledger.activity();
            if !activity.drained() || activity.orphaned > 0 {
                return Err(LlamaError::Busy);
            }
        }
        if active != 0 {
            return Err(LlamaError::Busy);
        }
        let plan = match identity.shared_pool {
            Some(pool) => Plan::shared_llama(identity.devices, identity.count, pool)
                .map_err(|_| LlamaError::InvalidStatus)?,
            None => Plan::Llama {
                devices: vec![identity.window * identity.count as u64; identity.devices],
                sequences: identity.count,
                layout: Layout::Fixed,
                host_cache: false,
            },
        };
        let ledger = Ledger::new(plan).map_err(|_| LlamaError::InvalidStatus)?;
        let binding = Arc::new(Binding { identity, ledger });
        *current = Some(binding.clone());
        Ok(binding)
    }

    /// Only the current worker left. Keep the router open for a freshly
    /// checked load and retain any outstanding charges until settlement.
    pub(super) fn unloaded(&self) {
        let mut current = self.current();
        if let Some(worker) = current.as_ref() {
            self.superseded(worker);
            let activity = worker.ledger.activity();
            if activity.drained() && activity.orphaned == 0 {
                *current = None;
            }
        }
    }
}

#[derive(Clone)]
pub(in crate::engine) struct FixedPool(Arc<LlamaGate>);

impl LlamaEngine {
    pub(in crate::engine) fn fixed_pools(&self) -> impl Iterator<Item = FixedPool> + '_ {
        self.gates.values().filter_map(FixedPool::new)
    }
}

impl FixedPool {
    pub(super) fn new(gate: &Arc<LlamaGate>) -> Option<Self> {
        // Every managed worker needs a release path after a rejected
        // load, including a single-slot worker with no idle timer.
        gate.activity.track_gate(gate);
        gate.loader.fixed_count()?;
        Some(Self(gate.clone()))
    }

    pub(in crate::engine) fn matches(&self, alias: &str, gate: &Arc<dyn InferenceGate>) -> bool {
        let staged: Arc<dyn InferenceGate> = self.0.clone();
        self.0.loader.router.model_id == alias && Arc::ptr_eq(&staged, gate)
    }

    #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
    pub(in crate::engine) fn recover_on_failure(&self, failed: Arc<AtomicBool>) {
        self.0
            .slots
            .failed
            .set(failed)
            .expect("one recovery owner per worker");
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(in crate::engine) fn require_approval(
        &self,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        // The loader belongs to this gate. The check must not pin the
        // router once its last outstanding answer has finished.
        let gate = Arc::downgrade(&self.0);
        self.0
            .loader
            .approval
            .set(Box::new(move || {
                let Some(gate) = gate.upgrade() else {
                    return false;
                };
                if !current() {
                    gate.slots.failed_check();
                    return false;
                }
                !gate.slots.closed.load(Ordering::Acquire)
            }))
            .unwrap_or_else(|_| panic!("one approval per worker"));
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(in crate::engine) fn reject_for_test(&self) {
        self.0.slots.failed_check();
    }

    pub(in crate::engine) fn observe(&self, wake: &Arc<Notify>, retiring: &Cancellation) {
        self.0
            .slots
            .wake
            .get_or_init(|| (Arc::downgrade(wake), retiring.clone()));
    }

    pub(in crate::engine) fn close(&self) {
        self.0.slots.close();
    }

    pub(in crate::engine) fn retiring(&self) -> bool {
        self.0.slots.retiring.load(Ordering::Acquire)
    }

    pub(in crate::engine) fn activity(
        &self,
        slots: Option<&mut crate::engine::pool::SlotSnapshot>,
    ) -> (u64, u64) {
        let current = self.0.slots.current();
        let Some(worker) = current.as_ref() else {
            return (0, 0);
        };
        let a = match slots {
            Some(rows) => {
                let activity = worker.ledger.snapshot(rows);
                if self.0.slots.closed.load(Ordering::Acquire)
                    || !self.0.accepting.load(Ordering::Acquire)
                {
                    rows.pool = None;
                }
                activity
            }
            None => worker.ledger.activity(),
        };
        // An orphan is never reused. Once its drain lease ends a graceful
        // stop still requires an authenticated idle check by the router.
        ((a.in_flight + a.draining) as u64, a.in_flight as u64)
    }

    fn limits(&self) -> (u32, Option<quip_types::PoolStatus>) {
        let current = self.0.slots.current();
        let Some(worker) = current.as_ref() else {
            return (1, None);
        };
        let (accepting, mut status) = worker.ledger.admission_status();
        if !accepting
            || self.0.slots.closed.load(Ordering::Acquire)
            || !self.0.accepting.load(Ordering::Acquire)
        {
            // Preserve the cancellation notice while the router retires,
            // without advertising the previous worker's pressure cap.
            status.max_requests = None;
            return (1, status.waiting_for_idle.then_some(status));
        }
        let checked = worker.identity.count;
        let sequences = status.max_requests.unwrap_or(checked).min(checked) as u32;
        (sequences, Some(status))
    }

    pub(in crate::engine) fn status(&self) -> Option<quip_types::PoolStatus> {
        self.limits().1
    }

    pub(in crate::engine) fn shared_window(&self) -> Option<u64> {
        self.0.loader.shared_window()
    }

    pub(in crate::engine) fn sequences(&self) -> u32 {
        self.limits().0
    }
}

#[derive(Clone)]
pub(super) struct FixedSlots {
    gate: Arc<LlamaGate>,
    binding: Arc<Binding>,
}

impl FixedSlots {
    pub(super) async fn bind(gate: Arc<LlamaGate>) -> Result<Self, LlamaError> {
        let binding = {
            let _refresh = gate.slots.refresh.lock().await;
            let previous = gate.slots.current().clone();
            let idle = previous.as_ref().map(|old| old.ledger.idle_prefixes());
            let (identity, slots) = observe_checked(&gate).await?;
            let binding = gate.slots.bind(identity, slots.active)?;
            if let (Some(old), Some(idle)) = (previous, idle)
                && Arc::ptr_eq(&old, &binding)
            {
                binding.ledger.refresh_prefixes(&idle, &slots.prefixes);
            }
            binding
        };
        Ok(Self { gate, binding })
    }

    #[cfg(test)]
    pub(super) async fn reserve(&self, request: Request) -> Result<Reservation, LlamaError> {
        self.reserve_at(request, None).await
    }

    async fn reserve_at(
        &self,
        request: Request,
        position: Option<Position>,
    ) -> Result<Reservation, LlamaError> {
        if request.tokens > self.binding.identity.window {
            return Err(LlamaError::Invalid("request exceeds the chat window"));
        }
        let report = |ahead, waiting_for: Option<quip_types::PoolWait>| {
            name_route_wait(TurnWait::Queued { ahead, waiting_for })
        };
        let grant = self
            .binding
            .ledger
            .acquire_at(request, position, Some(&report))
            .await
            .map_err(|error| match error {
                Refusal::Draining => LlamaError::Busy,
                Refusal::ContextOverflow => {
                    LlamaError::Invalid("request exceeds the llama.cpp slot window")
                }
                Refusal::InvalidPlan | Refusal::UnknownCopy => LlamaError::InvalidStatus,
            })?;
        name_route_wait(TurnWait::Model);
        self.check(grant.slot()).await?;
        Ok(grant)
    }

    async fn check(&self, slot: usize) -> Result<(), LlamaError> {
        // The previous reading may predate an arbitrarily long queue.
        // Check identity again *after* any new GPU wait, including when
        // the provider calls this for a later summary on the same lease.
        let started = tokio::select! {
            biased;
            () = self.gate.slots.closing.cancelled() => return Err(LlamaError::Busy),
            result = self.gate.loader.fixed_dispatch(&self.gate, self.binding.identity.worker) => result?,
        };
        let active = self.active().await?;
        if active & (1 << slot) != 0 {
            return Err(LlamaError::Busy);
        }
        // A slow slot check can outlive a physical allocation decision.
        // The normal synchronous guard still runs before the send marker.
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        if let Some(review) = self.gate.slots.survey.get()
            && !review().await
        {
            return Err(LlamaError::Busy);
        }
        if self.binding.identity.count >= 2 {
            self.binding
                .ledger
                .checked_slots(started.into_std(), active);
        }
        Ok(())
    }

    pub(super) async fn active(&self) -> Result<u16, LlamaError> {
        let (identity, slots) = observe_checked(&self.gate).await?;
        if identity != self.binding.identity {
            self.gate.slots.superseded(&self.binding);
            return Err(LlamaError::InvalidStatus);
        }
        Ok(slots.active)
    }

    #[cfg(test)]
    pub(super) fn ledger(&self) -> &Ledger {
        &self.binding.ledger
    }
}

// Busy is a valid concurrent transition. Closing a ledger on a
// worker identity change also does not in itself disqualify a new worker.
async fn observe_checked(gate: &LlamaGate) -> Result<(Identity, SlotStatus), LlamaError> {
    let result = observe(gate).await;
    // The provider calls this again after prompt encoding, immediately
    // before committing the reservation to the send.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    gate.loader
        .check_approval()
        .map_err(LlamaError::Admission)?;
    if matches!(
        result,
        Err(LlamaError::InvalidStatus | LlamaError::Unreachable)
    ) {
        gate.slots.failed_check();
    }
    result
}

async fn observe(gate: &LlamaGate) -> Result<(Identity, SlotStatus), LlamaError> {
    timeout(CONTROL_TIMEOUT, async {
        let _lease = gate.acquire().map_err(|_| LlamaError::ListenerUnverified)?;
        gate.activity.settled().await;
        let router = &gate.loader.router;
        let check = || {
            if !gate.accepting.load(Ordering::Acquire) || gate.slots.closed.load(Ordering::Acquire)
            {
                return Err(LlamaError::ListenerUnverified);
            }
            router.verify()
        };
        check()?;
        if router.state().await? != ModelState::Loaded {
            return Err(LlamaError::InvalidStatus);
        }
        let identity = gate.slots.checked_worker(gate).await?;
        let id = &router.model_id;
        // The slot list and request gauges are separate reads. A
        // sibling can start or finish between them. Only that mismatch
        // merits a fresh observation, within the same control deadline.
        for _ in 0..3 {
            check()?;
            let props = router
                .control
                .get(&format!("/props?model={id}&autoload=false"))
                .await?;
            check_properties(&props, id, identity.count, identity.backend_window())?;
            check()?;
            let slots = router
                .control
                .get(&format!("/slots?model={id}&autoload=false"))
                .await?;
            let status = active_slots(&slots, identity)?;
            check()?;
            // A deferred request could still be waiting to occupy a slot.
            let (processing, deferred) = router.control.requests(id).await?;
            if deferred != 0 {
                return Err(LlamaError::Busy);
            }
            check()?;
            if router.state().await? != ModelState::Loaded
                || gate.slots.checked_worker(gate).await? != identity
            {
                return Err(LlamaError::InvalidStatus);
            }
            check()?;
            if processing == u64::from(status.active.count_ones()) {
                return Ok((identity, status));
            }
        }
        Err(LlamaError::Busy)
    })
    .await
    .map_err(|_| LlamaError::Unreachable)?
}

pub(super) fn check_properties(
    bytes: &[u8],
    model: &str,
    count: usize,
    backend_window: u64,
) -> Result<(), LlamaError> {
    // Require named fields for the worker, its settings and each slot.
    // Flattening keeps extra fields compatible but rules out positional arrays.
    #[derive(Deserialize)]
    struct Properties {
        model_alias: String,
        total_slots: usize,
        endpoint_slots: bool,
        is_sleeping: bool,
        default_generation_settings: Generation,
        #[serde(flatten)]
        _other: IgnoredAny,
    }
    #[derive(Deserialize)]
    struct Generation {
        n_ctx: u64,
        #[serde(flatten)]
        _other: IgnoredAny,
    }
    let p: Properties = serde_json::from_slice(bytes).map_err(|_| LlamaError::InvalidStatus)?;
    if p.model_alias != model
        || !p.endpoint_slots
        || p.is_sleeping
        || p.total_slots != count
        || p.default_generation_settings.n_ctx != backend_window
    {
        return Err(LlamaError::InvalidStatus);
    }
    Ok(())
}

struct SlotStatus {
    active: u16,
    prefixes: Vec<Option<u64>>,
}

fn active_slots(bytes: &[u8], identity: Identity) -> Result<SlotStatus, LlamaError> {
    #[derive(Deserialize)]
    struct Slot {
        id: usize,
        n_ctx: u64,
        is_processing: bool,
        id_task: Option<u64>,
        n_prompt_tokens: Option<u64>,
        #[serde(flatten)]
        _other: IgnoredAny,
    }
    let rows: Vec<Slot> = serde_json::from_slice(bytes).map_err(|_| LlamaError::InvalidStatus)?;
    if rows.len() != identity.count {
        return Err(LlamaError::InvalidStatus);
    }
    let mut active = 0;
    let mut prefixes = Vec::with_capacity(identity.count);
    let mut tasks = std::collections::BTreeSet::new();
    for (id, row) in rows.into_iter().enumerate() {
        // The pinned server emits slots in index order. An idle slot
        // may omit the task entirely or retain its previous task ID.
        if row.id != id || row.n_ctx != identity.backend_window() {
            return Err(LlamaError::InvalidStatus);
        }
        if row.is_processing {
            if !tasks.insert(row.id_task.ok_or(LlamaError::InvalidStatus)?) {
                return Err(LlamaError::InvalidStatus);
            }
            active |= 1 << id;
        }
        // Older workers may omit the count. Missing data cannot prove
        // eviction. Active slots have no stable prefix measurement.
        prefixes.push(
            row.n_prompt_tokens
                .filter(|&n| !row.is_processing && n <= identity.backend_window()),
        );
    }
    Ok(SlotStatus { active, prefixes })
}
