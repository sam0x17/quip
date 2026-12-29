//! Admission for one managed memory domain. A split llama.cpp copy spans
//! all its GPUs. Mac aliases share a byte budget, even across model copies.
//! Reservations cover a single inference call. A caller must release its
//! reservation before running tools, reading mail or waiting for a child.

use quip_agent::compaction::SummaryRetry;
use quip_models::{ErrorKind, LlamaSlot, ModelError};
use quip_types::SessionId;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

pub mod workers;

const MAX_SEQUENCES: usize = 16;
const MAX_BACKFILL: Duration = Duration::from_secs(30);
pub(super) const ORPHAN_AFTER: Duration = Duration::from_secs(10);

/// A measured plan, including the memory kept free by the probe.
#[derive(Clone, Debug)]
pub enum Plan {
    /// Usable token capacity on each participating GPU, before the margin.
    Llama {
        devices: Vec<u64>,
        sequences: usize,
        layout: Layout,
        host_cache: bool,
    },
    /// The byte budget excludes the system reserve and the probe's margin.
    Mac { bytes: u64, copies: Vec<MacCopy> },
}

#[derive(Clone, Copy, Debug)]
pub enum Layout {
    Unified { margin: u64 },
    Fixed,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct MacCopy {
    /// Concurrent grants permitted by Quip.
    pub sequences: usize,
    /// Staged rows for this copy. All aliases share the largest cap.
    // The measured copy and plan already bind this cap in the validation digest.
    #[serde(skip)]
    pub staged_sequences: usize,
    pub weights: u64,
    pub bytes_per_token: u64,
    pub attention_bytes_per_token: u64,
    pub bytes_per_row: u64,
    /// The largest window validated for this copy.
    pub window: u64,
    pub store_fixed: Duration,
    pub store_per_token: Duration,
}

impl MacCopy {
    /// Leave room for token accounting differences up to the reserved window.
    pub(crate) fn settled_tokens(total: u64, window: u64) -> u64 {
        total.saturating_add(64).min(window)
    }

    /// oMLX pads every row to the longest. With overlapping dispatches
    /// attention can grow to a power-of-two rung while the old cache still
    /// lives. Charge the old half-rung until the batch is gone.
    pub(crate) fn charge(&self, rows: usize, longest: u64, growth: bool) -> u128 {
        let n = u128::from(longest);
        let mut row = n * u128::from(self.bytes_per_token);
        if growth && rows > 0 {
            let rung = n.max(8192).next_power_of_two();
            row = row.saturating_add(
                (rung + rung / 2 - n).saturating_mul(u128::from(self.attention_bytes_per_token)),
            );
        }
        row.saturating_add(u128::from(self.bytes_per_row))
            .saturating_mul(rows as u128)
    }

    pub(crate) fn store_time(&self, tokens: u64) -> Duration {
        self.store_fixed.saturating_add(
            self.store_per_token
                .saturating_mul(u32::try_from(tokens).unwrap_or(u32::MAX)),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub root: SessionId,
    pub session: SessionId,
    /// Index of the resident model copy. Zero on Linux.
    pub copy: usize,
    pub tokens: u64,
    /// A full-window chat or a retry after pressure may need the domain
    /// alone. Do not let later requests keep it waiting indefinitely.
    pub exclusive: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    InvalidPlan,
    UnknownCopy,
    ContextOverflow,
    /// Admission has closed for an engine transition. Re-route after it.
    Draining,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Activity {
    pub queued: usize,
    pub in_flight: usize,
    pub storing: usize,
    pub draining: usize,
    pub orphaned: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine) struct SlotOwner {
    pub session: SessionId,
    pub slot: usize,
    pub reserved_tokens: u64,
}

/// Read slot owners and pool usage under the same ledger lock. Monitoring
/// must never expire a reservation or promote a waiting request.
#[derive(Default)]
pub(in crate::engine) struct SlotSnapshot {
    pub owners: Vec<SlotOwner>,
    pub pool: Option<quip_types::EnginePool>,
    /// Only an explicit agent capacity query asks for a price.
    pub child: Option<Request>,
    pub parallel_now: Option<u16>,
    pub orphaned: bool,
}

impl Activity {
    /// A restart is itself a way to clear orphaned backend reservations.
    pub fn drained(self) -> bool {
        self.queued + self.in_flight + self.storing + self.draining == 0
    }
}

/// For backend cleanup. The ticket fences replies from an earlier poll
/// after a slot has been reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Drain {
    generation: u64,
    ticket: u64,
    pub copy: usize,
    pub slot: usize,
    pub orphaned: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct Cache {
    session: Option<SessionId>,
    // None until the backend supplies an actual count. A successful
    // request gives us a routing hint, never a memory credit.
    tokens: Option<u64>,
    last_used: u64,
}

impl Cache {
    fn set_tokens(&mut self, tokens: u64) {
        self.tokens = Some(tokens);
        if tokens == 0 {
            self.session = None;
        }
    }

    fn occupied(self) -> bool {
        self.tokens.map_or(self.session.is_some(), |n| n > 0)
    }
}

struct CopyState {
    resident: bool,
    slots: Vec<Cache>,
}

#[derive(Clone, Copy)]
struct Order {
    // A fresh identity fences old stream cleanup. Only queue rank and
    // age carry over from a refusal on this generation.
    ticket: u64,
    rank: u64,
    since: Instant,
    request: Request,
}

#[derive(Clone)]
pub(crate) struct Position {
    summary: SummaryRetry,
    ledger: std::sync::Weak<Mutex<State>>,
    order: Order,
}

impl Position {
    fn matches(&self, ledger: &Ledger, request: Request) -> bool {
        let prior = self.order.request;
        request.exclusive
            && self.ledger.ptr_eq(&Arc::downgrade(&ledger.0))
            && prior.root == request.root
            && prior.session == request.session
            && prior.copy == request.copy
            && prior.tokens == request.tokens
    }
}

struct Waiting {
    order: Order,
    ready: oneshot::Sender<Result<usize, Refusal>>,
}

#[derive(Clone, Copy)]
enum Phase {
    Reserved,
    /// This admission still owns its row between streams. Its preceding
    /// cache store can overlap another row until the next writer hold.
    PendingStore,
    Streaming,
    Draining(Instant),
    Orphaned,
    Storing(Instant),
    /// An existing fixed-window admission uses a common writer with
    /// intermediate summary requests. The writer releases this guard.
    Writing,
}

struct Row {
    order: Order,
    slot: usize,
    phase: Phase,
    // Removing an orphan on a confirmed unload drops this sender and
    // interrupts the detached poll even if the next model stays busy.
    drain_watch: Option<oneshot::Sender<()>>,
    overlap: bool,
    /// A count observes dispatched neighbours but does not itself take
    /// backend sequence memory or require stream cancellation.
    count_overlap: Option<bool>,
    /// Identity of the one prepared llama.cpp request. Encoding can fail
    /// without a dispatch and a subsequent grant may reuse the same slot.
    prepared: std::sync::Weak<()>,
    growth: bool,
    // An older grant cannot certify a later reduction in concurrency.
    after_pressure: bool,
}

/// Recover one checked sequence at a time within the same allocation.
struct SlotPressure {
    delay: Duration,
    after: Instant,
    clean: Option<Instant>,
}

struct State {
    generation: u64,
    plan: Plan,
    copies: Vec<CopyState>,
    next: u64,
    accepting: bool,
    /// A pressure refusal on checked fixed rows can limit simultaneous
    /// grants in this generation. The per-chat window never shrinks.
    row_cap: Option<usize>,
    slot_pressure: Option<SlotPressure>,
    /// A cross-worker queue waits for a slot on any eligible ledger.
    group: Option<std::sync::Weak<tokio::sync::Notify>>,
    waiting: BTreeMap<u64, Waiting>,
    rows: BTreeMap<u64, Row>,
}

impl Plan {
    /// A split worker needs space on every device for the same tokens.
    /// Cache precision affects how many fit, not the token margin itself.
    pub(in crate::engine) fn shared_llama(
        devices: usize,
        sequences: usize,
        pool: u64,
    ) -> Result<Self, Refusal> {
        let layout = crate::capacity::plan::LinuxLayout::shared(
            u8::try_from(sequences).map_err(|_| Refusal::InvalidPlan)?,
            Default::default(),
            u32::try_from(pool).map_err(|_| Refusal::InvalidPlan)?,
        )
        .map_err(|_| Refusal::InvalidPlan)?;
        Ok(Self::Llama {
            devices: vec![pool; devices],
            sequences,
            layout: Layout::Unified {
                margin: layout.margin(),
            },
            host_cache: false,
        })
    }

    /// oMLX uses a single scheduler across aliases. Lowering a live
    /// grant limit cannot make the backend wait for an earlier request
    /// or cache write, even on an alias with a single grant.
    fn backend_serializes(&self) -> bool {
        match self {
            Self::Mac { copies, .. } => copies.iter().all(|copy| copy.staged_sequences == 1),
            Self::Llama { sequences, .. } => *sequences == 1,
        }
    }

    fn validate(&self) -> Result<Vec<CopyState>, Refusal> {
        let copy = |n| {
            if !(1..=MAX_SEQUENCES).contains(&n) {
                return Err(Refusal::InvalidPlan);
            }
            Ok(CopyState {
                resident: false,
                slots: vec![Cache::default(); n],
            })
        };
        match self {
            Self::Llama {
                devices,
                sequences,
                layout,
                ..
            } => {
                let pool = devices.iter().min().copied().unwrap_or(0);
                let state = copy(*sequences)?;
                let usable = match layout {
                    Layout::Unified { margin } => pool.saturating_sub(*margin),
                    Layout::Fixed => pool / *sequences as u64,
                };
                if usable == 0 {
                    return Err(Refusal::InvalidPlan);
                }
                Ok(vec![state])
            }
            Self::Mac { bytes, copies } if !copies.is_empty() => copies
                .iter()
                .map(|model| {
                    if !(model.sequences..=MAX_SEQUENCES).contains(&model.staged_sequences)
                        || model.window == 0
                        || model.window > u64::from(u32::MAX)
                        || model.bytes_per_token == 0
                        || model.attention_bytes_per_token > model.bytes_per_token
                        || model.weights >= *bytes
                        || model.charge(1, model.window, false) > u128::from(bytes - model.weights)
                    {
                        return Err(Refusal::InvalidPlan);
                    }
                    copy(model.sequences)
                })
                .collect(),
            Self::Mac { .. } => Err(Refusal::InvalidPlan),
        }
    }

    fn window(&self, copy: usize) -> Option<u64> {
        match self {
            Self::Llama {
                devices,
                sequences,
                layout,
                ..
            } if copy == 0 => {
                let pool = *devices.iter().min()?;
                Some(match layout {
                    Layout::Unified { margin } => pool.saturating_sub(*margin),
                    Layout::Fixed => pool / *sequences as u64,
                })
            }
            Self::Mac { copies, .. } => copies.get(copy).map(|model| model.window),
            _ => None,
        }
    }
}

impl State {
    fn draining_row(&mut self, drain: Drain) -> Option<&mut Row> {
        if self.generation != drain.generation {
            return None;
        }
        self.rows.get_mut(&drain.ticket).filter(|row| {
            row.slot == drain.slot
                && row.order.request.copy == drain.copy
                && matches!(row.phase, Phase::Draining(_) | Phase::Orphaned)
        })
    }

    fn close(&mut self) {
        self.accepting = false;
        self.wake_group();
        for (_, waiter) in std::mem::take(&mut self.waiting) {
            let _ = waiter.ready.send(Err(Refusal::Draining));
        }
    }

    /// A split cache stores the same tokens on each participating GPU.
    /// Only the smallest usable budget counts, and fixed slots cannot pool it.
    fn shared_tokens(&self) -> Option<u64> {
        match &self.plan {
            Plan::Llama {
                layout: Layout::Unified { .. },
                ..
            } if self.accepting => self.plan.window(0),
            _ => None,
        }
    }

    fn validate(&self, request: Request) -> Result<(), Refusal> {
        if !self.accepting {
            return Err(Refusal::Draining);
        }
        let window = self.plan.window(request.copy).ok_or(Refusal::UnknownCopy)?;
        if request.tokens == 0 || request.tokens > window {
            return Err(Refusal::ContextOverflow);
        }
        Ok(())
    }

    /// Price the *resulting* batch, including all existing rows whose
    /// padding would grow. Storing rows hold their own linear cache cost.
    fn fits(&self, request: Request) -> bool {
        self.fits_batch(request, 1, None)
    }

    /// Admission adds one request. A child estimate prices several equal
    /// requests, optionally after releasing one known reservation.
    fn fits_batch(&self, request: Request, count: usize, release: Option<u64>) -> bool {
        let kept = || {
            self.rows
                .values()
                .filter(|row| Some(row.order.ticket) != release)
        };
        let total = self.rows.len() + count - usize::from(release.is_some());
        if self.row_cap.is_some_and(|cap| total > cap)
            || (request.exclusive && total > 1)
            || kept().any(|row| row.order.request.exclusive)
        {
            return false;
        }
        match &self.plan {
            Plan::Llama {
                layout: Layout::Fixed,
                ..
            } => true,
            Plan::Llama {
                layout: Layout::Unified { .. },
                ..
            } => {
                let Some(free) = self
                    .plan
                    .window(0)
                    .and_then(|limit| limit.checked_sub(request.tokens.checked_mul(count as u64)?))
                else {
                    return false;
                };
                kept()
                    .try_fold(free, |free, row| free.checked_sub(row.order.request.tokens))
                    .is_some()
            }
            Plan::Mac { bytes, copies } => {
                let mut free = u128::from(*bytes);
                for (index, model) in copies.iter().enumerate() {
                    let here = request.copy == index;
                    if !here
                        && !self.copies[index].resident
                        && !kept().any(|row| row.order.request.copy == index)
                    {
                        continue;
                    }
                    let mut cost = u128::from(model.weights);
                    let mut longest = if here { request.tokens } else { 0 };
                    let mut rows = if here { count } else { 0 };
                    let mut growth = here && total > 1;
                    for row in kept().filter(|row| row.order.request.copy == index) {
                        let tokens = row.order.request.tokens;
                        if matches!(row.phase, Phase::Storing(_)) {
                            cost = cost.saturating_add(
                                u128::from(tokens) * u128::from(model.bytes_per_token),
                            );
                        } else {
                            rows += 1;
                            longest = longest.max(tokens);
                            growth |= row.growth;
                        }
                    }
                    let charge = cost.saturating_add(model.charge(rows, longest, growth));
                    let Some(left) = free.checked_sub(charge) else {
                        return false;
                    };
                    free = left;
                }
                true
            }
        }
    }

    /// Price equal requests without reserving anything. A release, if
    /// supplied, is the caller's own active ticket on the same copy.
    fn child_room(&self, child: Request, release: Option<u64>) -> Option<u16> {
        self.validate(child).ok()?;
        // Neither a chat nor its model can predict backfill, cross-worker
        // routing or when an orphaned request will release the engine.
        if self.group.is_some() || !self.waiting.is_empty() {
            return None;
        }
        let mut occupied = 0;
        for row in self.rows.values() {
            if matches!(row.phase, Phase::Orphaned) {
                return None;
            }
            occupied += usize::from(row.order.request.copy == child.copy);
        }
        let slots = self.copies[child.copy].slots.len() - occupied + usize::from(release.is_some());
        Some(
            (1..=slots)
                .rev()
                .find(|&n| self.fits_batch(child, n, release))
                .unwrap_or_default() as u16,
        )
    }

    fn slot(&self, request: Request) -> Option<usize> {
        let slots = &self.copies[request.copy].slots;
        slots
            .iter()
            .enumerate()
            .filter(|(slot, _)| {
                !self
                    .rows
                    .values()
                    .any(|row| row.order.request.copy == request.copy && row.slot == *slot)
            })
            .min_by_key(|(slot, cache)| {
                let order = if request.root == request.session {
                    slots.len() - slot
                } else {
                    *slot
                };
                let same = cache.session == Some(request.session);
                // If concurrent requests left more than one prefix for
                // this session, try the newest first. Otherwise evict LRU.
                // Even an empty slot keeps its ticket to fence late
                // samples. Its age must not override the purge order.
                let age = if !cache.occupied() {
                    0
                } else if same {
                    u64::MAX - cache.last_used
                } else {
                    cache.last_used
                };
                (!same, cache.occupied(), age, order)
            })
            .map(|(slot, _)| slot)
    }

    /// Reduce only future admissions. Until a cancelled stream clears,
    /// a refusal need not indicate a smaller usable capacity.
    fn pressure(&mut self, copy: usize, overlap: bool) {
        // A lone refusal cannot establish contention, but invalidates
        // a recovery already in progress. Keep the caller's error kind.
        if !overlap && (self.row_cap.is_none() || self.slot_pressure.is_none()) {
            return;
        }
        if self
            .rows
            .values()
            .any(|row| matches!(row.phase, Phase::Draining(_) | Phase::Orphaned))
        {
            return;
        }
        // Round the initial 5% reduction down to whole rows. On another
        // miss, retain at most 90% of occupancy, with one row usable.
        let slots = self.copies[copy].slots.len();
        if overlap {
            let mut cap = self
                .row_cap
                .map_or(slots * 95 / 100, |cap| cap.min(self.rows.len() * 90 / 100));
            // A shared pool can run out with two large chats even though
            // several physical sequences remain available.
            if matches!(
                self.plan,
                Plan::Llama {
                    layout: Layout::Unified { .. },
                    ..
                }
            ) {
                cap = cap.min(self.rows.len().saturating_sub(1));
            }
            self.row_cap = Some(cap.max(1));
        }
        if matches!(self.plan, Plan::Llama { sequences: 2.., .. }) {
            let now = Instant::now();
            let delay = self
                .slot_pressure
                .as_ref()
                .filter(|last| now.saturating_duration_since(last.after) < Duration::from_secs(300))
                .map_or(Duration::from_secs(15), |last| {
                    (last.delay * 2).min(Duration::from_secs(300))
                });
            self.slot_pressure = Some(SlotPressure {
                delay,
                after: now + delay,
                clean: None,
            });
            for row in self.rows.values_mut() {
                row.after_pressure = false;
            }
        }
    }

    /// Describe the first ranked waiter, without advancing the queue or
    /// assuming that fairness and backfill will grant it next.
    fn waiting_for(&self) -> Option<quip_types::PoolWait> {
        let request = self
            .waiting
            .values()
            .map(|wait| wait.order)
            .min_by_key(|order| (order.rank, order.ticket))?
            .request;
        self.blocker(request)
    }

    fn blocker(&self, request: Request) -> Option<quip_types::PoolWait> {
        use quip_types::PoolWait;
        if request.exclusive && !self.rows.is_empty() {
            return Some(PoolWait::ExclusiveAccess);
        }
        if self.rows.values().any(|row| row.order.request.exclusive) {
            return Some(PoolWait::ExclusiveRequest);
        }
        if self.row_cap.is_some_and(|cap| self.rows.len() >= cap) {
            return Some(PoolWait::AdmissionLimit);
        }
        if self.slot(request).is_none() {
            return Some(PoolWait::FreeSlot);
        }
        if self.fits(request) {
            return None;
        }
        match self.plan {
            Plan::Llama {
                layout: Layout::Unified { .. },
                ..
            } => Some(PoolWait::SharedContext),
            Plan::Mac { .. } => Some(PoolWait::BatchMemory),
            Plan::Llama { .. } => None,
        }
    }

    fn next_grant(&self, now: Instant) -> Option<(u64, usize)> {
        let mut candidates: Vec<_> = self.waiting.values().map(|wait| wait.order).collect();
        candidates.sort_unstable_by_key(|order| (order.rank, order.ticket));
        // An exclusive request is a queue barrier. Earlier callers keep
        // their places even if another root has fewer active reservations.
        // Freeze the prefix before sorting by root. A later root with
        // no running request must not bypass a timed-out sibling.
        if let Some(index) = candidates.iter().position(|order| {
            order.request.exclusive || now.saturating_duration_since(order.since) >= MAX_BACKFILL
        }) {
            candidates.truncate(index.max(1));
        }
        candidates.sort_by_key(|order| {
            let active = self
                .rows
                .values()
                .filter(|row| row.order.request.root == order.request.root)
                .count();
            (active, order.rank, order.ticket)
        });
        for order in candidates {
            if let Some(slot) = self.slot(order.request)
                && self.fits(order.request)
            {
                return Some((order.ticket, slot));
            }
        }
        None
    }

    fn grant(&mut self, now: Instant) {
        while let Some((ticket, slot)) = self.next_grant(now) {
            let wait = self.waiting.remove(&ticket).expect("selected waiter");
            if wait.ready.send(Ok(slot)).is_ok() {
                self.reserve(wait.order, slot);
            }
        }
        self.wake_group();
    }

    fn wake_group(&self) {
        if let Some(group) = self.group.as_ref().and_then(std::sync::Weak::upgrade) {
            group.notify_waiters();
        }
    }

    fn reserve(&mut self, order: Order, slot: usize) {
        let ticket = order.ticket;
        let index = order.request.copy;
        let growth = !self.rows.is_empty();
        for row in self.rows.values_mut() {
            row.growth |= row.order.request.copy == index;
        }
        self.rows.insert(
            ticket,
            Row {
                order,
                slot,
                phase: Phase::Reserved,
                drain_watch: None,
                overlap: false,
                count_overlap: None,
                prepared: std::sync::Weak::new(),
                growth,
                after_pressure: self.row_cap.is_some(),
            },
        );
    }

    fn enqueue(&mut self, order: Order) -> oneshot::Receiver<Result<usize, Refusal>> {
        let (ready, receive) = oneshot::channel();
        self.waiting.insert(order.ticket, Waiting { order, ready });
        self.grant(Instant::now());
        receive
    }

    fn expire(&mut self, now: Instant) {
        self.rows.retain(|_, row| {
            match row.phase {
                Phase::Storing(until) if until <= now => return false,
                Phase::Draining(since) if now.saturating_duration_since(since) >= ORPHAN_AFTER => {
                    row.phase = Phase::Orphaned
                }
                _ => {}
            }
            true
        });
        self.grant(now);
    }
}

/// One ledger per backend generation and memory domain.
#[derive(Clone)]
pub struct Ledger(Arc<Mutex<State>>);

impl Ledger {
    /// Restore one previously verified slot only after a successful new
    /// completion, a cooldown and a *later* live placement and slot check.
    /// A status reader or elapsed time alone cannot schedule any work.
    pub(crate) fn checked_slots(&self, started: Instant, mut active: u16) {
        let mut state = self.lock();
        if active != 0 {
            // A busy pool need not drain completely to restore a slot.
            // Only verified streams on this ledger can account for active rows.
            for row in state
                .rows
                .values()
                .filter(|r| matches!(r.phase, Phase::Streaming))
            {
                active &= !(1 << row.slot);
            }
        }
        if active == 0
            && state.accepting
            && let Some(cap) = state.row_cap
            && state
                .slot_pressure
                .as_ref()
                .is_some_and(|p| started >= p.after && p.clean.is_some_and(|at| started >= at))
            && !state
                .rows
                .values()
                .any(|row| matches!(row.phase, Phase::Draining(_) | Phase::Orphaned))
        {
            state.row_cap = (cap + 1 < state.copies[0].slots.len()).then_some(cap + 1);
            if let Some(recovery) = &mut state.slot_pressure {
                recovery.clean = None;
                recovery.after = started + recovery.delay;
            }
            for row in state.rows.values_mut() {
                row.after_pressure = false;
            }
            state.grant(Instant::now());
        }
    }

    pub fn new(plan: Plan) -> Result<Self, Refusal> {
        let copies = plan.validate()?;
        // Tickets are local to each worker. Fence idle replies even if
        // the old worker has been replaced or its slot number reused.
        static NEXT: Mutex<u64> = Mutex::new(0);
        let generation = {
            let mut next = NEXT.lock().unwrap_or_else(|err| err.into_inner());
            *next = next.checked_add(1).ok_or(Refusal::InvalidPlan)?;
            *next
        };
        Ok(Self(Arc::new(Mutex::new(State {
            generation,
            plan,
            copies,
            next: 0,
            accepting: true,
            row_cap: None,
            slot_pressure: None,
            group: None,
            waiting: BTreeMap::new(),
            rows: BTreeMap::new(),
        }))))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Snapshot a fixed-row pool without scheduling work on a model
    /// refresh. The drain task advances expired rows itself.
    #[cfg(test)]
    pub(crate) fn pool_status(&self) -> quip_types::PoolStatus {
        self.admission_status().1
    }

    /// Sample closure and capacity together. A ledger can outlive its
    /// worker while old grants are released or a stream is draining.
    pub(crate) fn admission_status(&self) -> (bool, quip_types::PoolStatus) {
        let state = self.lock();
        let status = quip_types::PoolStatus {
            waiting_for_idle: state
                .rows
                .values()
                .any(|row| matches!(row.phase, Phase::Orphaned)),
            max_requests: state.row_cap,
        };
        (state.accepting, status)
    }

    pub fn activity(&self) -> Activity {
        let mut state = self.lock();
        state.expire(Instant::now());
        Self::summarize(&state, None, None)
    }

    /// Sample slots and counters under one lock. Unlike scheduler activity
    /// checks a display refresh never expires a row or grants a waiter.
    pub(in crate::engine) fn snapshot(&self, snapshot: &mut SlotSnapshot) -> Activity {
        let state = self.lock();
        let activity = Self::summarize(&state, Some(&mut snapshot.owners), None);
        snapshot.orphaned = activity.orphaned != 0;
        snapshot.parallel_now = snapshot
            .child
            .and_then(|child| state.child_room(child, None));
        // An oMLX worker switches aliases. Show the active alias's cap,
        // or its largest checked allocation before the first reservation.
        let slots = if matches!(state.plan, Plan::Mac { .. }) {
            state
                .rows
                .values()
                .next()
                .map(|row| &state.copies[row.order.request.copy])
                .or_else(|| state.copies.iter().find(|copy| copy.resident))
                .or_else(|| state.copies.iter().max_by_key(|copy| copy.slots.len()))
                .map_or(0, |copy| copy.slots.len())
        } else {
            state.copies.iter().map(|copy| copy.slots.len()).sum()
        };
        let shared_tokens = state.shared_tokens();
        snapshot.pool = state.accepting.then(|| quip_types::EnginePool {
            slots,
            limit: state.row_cap.unwrap_or(slots).min(slots),
            occupied: state.rows.len(),
            queued: activity.queued,
            waiting_for: state.waiting_for(),
            storing: activity.storing,
            draining: activity.draining + activity.orphaned,
            shared_tokens,
            reserved_tokens: shared_tokens.map(|_| {
                state
                    .rows
                    .values()
                    .map(|row| row.order.request.tokens)
                    .sum()
            }),
        });
        activity
    }

    /// Price a child on one Mac alias. Its activity and pressure limit
    /// belong to the same observation as the padded batch cost. A query
    /// must never expire old stores or advance the queue.
    pub(in crate::engine) fn mac_child_load(
        &self,
        copy: usize,
        child: Option<(SessionId, u64)>,
    ) -> (Activity, Option<u32>, Option<u16>) {
        let state = self.lock();
        let activity = Self::summarize(&state, None, Some(copy));
        if !state.accepting
            || state
                .rows
                .values()
                .any(|row| matches!(row.phase, Phase::Orphaned))
        {
            return (activity, None, None);
        }
        let slots = state.copies[copy].slots.len();
        let limit = state.row_cap.unwrap_or(slots).min(slots) as u32;
        let room = child.and_then(|(session, tokens)| {
            // The switch gate admits only one alias at a time. A late
            // drain or store can outlive its route assignment.
            if activity.draining != 0
                || state
                    .rows
                    .values()
                    .any(|row| row.order.request.copy != copy)
                || state
                    .copies
                    .iter()
                    .enumerate()
                    .any(|(i, other)| i != copy && other.resident)
            {
                return None;
            }
            state.child_room(
                Request {
                    root: session,
                    session,
                    tokens,
                    copy,
                    exclusive: false,
                },
                None,
            )
        });
        (activity, Some(limit), room)
    }

    fn summarize(
        state: &State,
        mut slots: Option<&mut Vec<SlotOwner>>,
        copy: Option<usize>,
    ) -> Activity {
        let mut activity = Activity {
            queued: match copy {
                None => state.waiting.len(),
                Some(index) => state
                    .waiting
                    .values()
                    .filter(|wait| wait.order.request.copy == index)
                    .count(),
            },
            ..Default::default()
        };
        for row in state.rows.values() {
            if copy.is_some_and(|index| index != row.order.request.copy) {
                continue;
            }
            match row.phase {
                Phase::Reserved | Phase::PendingStore | Phase::Streaming => {
                    activity.in_flight += 1;
                    if let Some(slots) = &mut slots {
                        slots.push(SlotOwner {
                            session: row.order.request.session,
                            slot: row.slot,
                            reserved_tokens: row.order.request.tokens,
                        });
                    }
                }
                Phase::Storing(_) | Phase::Writing => activity.storing += 1,
                Phase::Draining(_) => activity.draining += 1,
                Phase::Orphaned => activity.orphaned += 1,
            }
        }
        activity
    }

    /// A structural verification failure prevents any further sends.
    /// Publish the redirect bit before waking the first refused waiter.
    pub(crate) fn retire_fixed(&self, retiring: &AtomicBool) {
        let mut state = self.lock();
        retiring.store(true, Ordering::Release);
        state.close();
    }

    // An idle unload normally needs no redirect. The independent queue
    // can already have granted a slot before the caller takes its lease.
    // Close and check that race under the very same dispatch lock.
    pub(in crate::engine) fn unloaded_fixed(&self, retiring: &AtomicBool) {
        let mut state = self.lock();
        if state.accepting && !state.rows.is_empty() {
            retiring.store(true, Ordering::Release);
        }
        state.close();
    }

    /// First stop admission, then let accepted streams finish. Waiting
    /// callers re-route on the replacement generation with no tokens held.
    pub fn close(&self) {
        self.lock().close();
    }

    /// Capture the idle bindings before asynchronous slot inspection. A
    /// chat can finish another turn in the same slot during the read.
    pub(crate) fn idle_prefixes(&self) -> Vec<(usize, u64)> {
        let state = self.lock();
        state.copies[0]
            .slots
            .iter()
            .enumerate()
            .filter_map(|(slot, cache)| {
                (cache.session.is_some() && !state.rows.values().any(|row| row.slot == slot))
                    .then_some((slot, cache.last_used))
            })
            .collect()
    }

    /// Apply only readings for the same idle reservation. Slot identity
    /// alone cannot distinguish two requests from the same session.
    pub(crate) fn refresh_prefixes(&self, previous: &[(usize, u64)], observed: &[Option<u64>]) {
        let mut state = self.lock();
        for &(slot, ticket) in previous {
            if let Some(&Some(tokens)) = observed.get(slot)
                && !state.rows.values().any(|row| row.slot == slot)
                && let Some(cache) = state.copies[0].slots.get_mut(slot)
                && cache.last_used == ticket
                && cache.session.is_some()
            {
                cache.set_tokens(tokens);
            }
        }
    }

    /// Update an idle slot after reading the backend's prompt cache size.
    /// A reply for a different chat cannot invalidate an active binding.
    pub fn cached(&self, slot: usize, session: SessionId, tokens: u64) {
        let mut state = self.lock();
        if matches!(state.plan, Plan::Llama { .. })
            && !state.rows.values().any(|row| row.slot == slot)
            && let Some(cache) = state.copies[0].slots.get_mut(slot)
            && cache.session == Some(session)
        {
            cache.set_tokens(tokens);
        }
    }

    /// Call inside the residency switch after the backend confirmed the
    /// unload, before admitting fresh work on this alias. A freed oMLX
    /// alias clears even streams that never acknowledged cancellation.
    pub fn unloaded(&self, copy: usize) -> bool {
        let mut state = self.lock();
        let mac = matches!(state.plan, Plan::Mac { .. });
        if (mac && !state.accepting)
            || copy >= state.copies.len()
            || state.rows.values().any(|row| {
                row.order.request.copy == copy && !(mac && matches!(row.phase, Phase::Orphaned))
            })
        {
            return false;
        }
        // Validate the whole alias before releasing any orphan or weight.
        state.rows.retain(|_, row| row.order.request.copy != copy);
        state.copies[copy].resident = false;
        state.copies[copy].slots.fill(Cache::default());
        state.grant(Instant::now());
        true
    }

    pub fn drains(&self) -> Vec<Drain> {
        let mut state = self.lock();
        state.expire(Instant::now());
        state
            .rows
            .iter()
            .filter_map(|(&ticket, row)| {
                matches!(row.phase, Phase::Draining(_) | Phase::Orphaned).then_some(Drain {
                    generation: state.generation,
                    ticket,
                    copy: row.order.request.copy,
                    slot: row.slot,
                    orphaned: matches!(row.phase, Phase::Orphaned),
                })
            })
            .collect()
    }

    /// Only the detached owner of an abandoned Mac stream watches it.
    /// A removal before the first poll is also a completed wait.
    pub(in crate::engine) async fn drain_removed(&self, drain: Drain) {
        let removed = {
            let mut state = self.lock();
            let Some(row) = state.draining_row(drain) else {
                return;
            };
            let (watch, removed) = oneshot::channel();
            row.drain_watch = Some(watch);
            removed
        };
        let _ = removed.await;
    }

    /// Claim the writer only if the idle reply still refers to the
    /// abandoned stream. An unload can race the last poll of that reply.
    pub(crate) fn drain_writing(&self, drain: Drain) -> bool {
        let mut state = self.lock();
        let Some(row) = state.draining_row(drain) else {
            return false;
        };
        row.phase = Phase::Writing;
        true
    }

    pub fn confirm_idle(&self, drain: Drain) {
        let mut state = self.lock();
        if state.generation == drain.generation
            && state.rows.get(&drain.ticket).is_some_and(|row| {
                row.slot == drain.slot
                    && row.order.request.copy == drain.copy
                    && matches!(
                        row.phase,
                        Phase::Draining(_) | Phase::Orphaned | Phase::Writing
                    )
            })
        {
            state.rows.remove(&drain.ticket);
            state.grant(Instant::now());
        }
    }

    pub async fn acquire(&self, request: Request) -> Result<Reservation, Refusal> {
        self.acquire_reporting(request, None).await
    }

    /// Count the earlier requests still waiting, excluding grants and
    /// cancelled tickets. Stop an unserviceable wait for an orphan so a
    /// controller drain can replace the generation.
    pub(crate) async fn acquire_reporting(
        &self,
        request: Request,
        report: Option<&(dyn Fn(u32, Option<quip_types::PoolWait>) + Sync)>,
    ) -> Result<Reservation, Refusal> {
        self.acquire_at(request, None, report).await
    }

    pub(crate) async fn acquire_at(
        &self,
        request: Request,
        previous: Option<Position>,
        report: Option<&(dyn Fn(u32, Option<quip_types::PoolWait>) + Sync)>,
    ) -> Result<Reservation, Refusal> {
        let (order, receive, summary) = {
            let mut state = self.lock();
            if state
                .group
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .is_some()
            {
                return Err(Refusal::Draining);
            }
            state.validate(request)?;
            let now = Instant::now();
            state.expire(now);
            let previous = previous.filter(|pos| pos.matches(self, request));
            let order = Order {
                ticket: state.next,
                rank: previous.as_ref().map_or(state.next, |pos| pos.order.rank),
                since: previous.as_ref().map_or(now, |pos| pos.order.since),
                request,
            };
            state.next = state.next.checked_add(1).expect("ticket space");
            // Carry a partial summary only when the queue position
            // survived all generation and request identity checks.
            let summary = previous.map(|pos| pos.summary).unwrap_or_default();
            (order, state.enqueue(order), summary)
        };
        let mut held = Reservation {
            window: request.tokens,
            summary,
            ledger: self.clone(),
            order,
            slot: 0,
        };
        held.slot = self.wait_for_slot(order, receive, report).await?;
        Ok(held)
    }

    // Initial grants and growth after counting share one queue. The
    // caller keeps the reservation guard until it collects the grant.
    async fn wait_for_slot(
        &self,
        order: Order,
        mut receive: oneshot::Receiver<Result<usize, Refusal>>,
        report: Option<&(dyn Fn(u32, Option<quip_types::PoolWait>) + Sync)>,
    ) -> Result<usize, Refusal> {
        let Some(report) = report else {
            return receive.await.map_err(|_| Refusal::Draining)?;
        };
        loop {
            let (ahead, orphaned, reason) = {
                let state = self.lock();
                (
                    state
                        .waiting
                        .values()
                        .filter(|wait| {
                            (wait.order.rank, wait.order.ticket) < (order.rank, order.ticket)
                        })
                        .count(),
                    !state.rows.is_empty()
                        && state
                            .rows
                            .values()
                            .all(|row| matches!(row.phase, Phase::Orphaned)),
                    state
                        .waiting
                        .get(&order.ticket)
                        .and_then(|wait| state.blocker(wait.order.request)),
                )
            };
            tokio::select! {
                biased;
                result = &mut receive => return result.map_err(|_| Refusal::Draining)?,
                _ = std::future::ready(()), if orphaned => return Err(Refusal::Draining),
                _ = async {
                    report(u32::try_from(ahead).unwrap_or(u32::MAX), reason);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                } => {}
            }
        }
    }
}

/// The guard exists before the first await. Dropping an unanswered wait
/// and dropping a grant its task has not polled yet both give room back.
pub struct Reservation {
    // The live charge may change after counting. Only the original
    // window identifies a retry, including its saved summary chunks.
    window: u64,
    pub(crate) summary: SummaryRetry,
    ledger: Ledger,
    order: Order,
    slot: usize,
}

impl Reservation {
    /// Verify both generation and request after waiting for a worker.
    pub(crate) fn assigned_to(&self, ledger: &Ledger, request: Request) -> bool {
        let held = self.order.request;
        Arc::ptr_eq(&self.ledger.0, &ledger.0)
            && held.root == request.root
            && held.session == request.session
            && held.exclusive == request.exclusive
            && held.copy == request.copy
            && held.tokens <= request.tokens
            && self.ledger.lock().accepting
    }

    pub(in crate::engine) fn window(&self) -> u64 {
        self.window
    }

    /// Additional same-model requests this allocation could hold now and
    /// after this ticket (including any cache write) has cleared. Other
    /// charges stay put. An earlier waiter makes both estimates unknown.
    pub(in crate::engine) fn child_room(&self, tokens: u64) -> Option<(u16, u16)> {
        let state = self.ledger.lock();
        let held = state.rows.get(&self.order.ticket)?;
        if !matches!(
            held.phase,
            Phase::Reserved | Phase::PendingStore | Phase::Streaming
        ) {
            return None;
        }
        let child = Request {
            tokens,
            exclusive: false,
            ..held.order.request
        };
        Some((
            state.child_room(child, None)?,
            state.child_room(child, Some(self.order.ticket))?,
        ))
    }

    fn original_request(&self) -> Request {
        Request {
            tokens: self.window,
            ..self.order.request
        }
    }

    pub(crate) fn resume_summary(&mut self, position: &Position) {
        if position.matches(&self.ledger, self.original_request()) {
            self.summary = position.summary.clone();
        }
    }

    pub(crate) fn position(&self) -> Position {
        Position {
            summary: self.summary.clone(),
            ledger: Arc::downgrade(&self.ledger.0),
            order: Order {
                request: self.original_request(),
                ..self.order
            },
        }
    }

    pub fn slot(&self) -> usize {
        self.slot
    }

    /// Serialize cancellation with the provider's last dispatch check.
    /// Once a sent request is abandoned, even a sibling finishing before
    /// the router wakes must not give an old slot to a queued caller.
    pub(crate) fn release_fixed(self, retiring: &AtomicBool) -> bool {
        let mut state = self.ledger.lock();
        let row = state
            .rows
            .get_mut(&self.order.ticket)
            .expect("held reservation");
        if !matches!(row.phase, Phase::Streaming) {
            // Invalidate the preparation before unlocking. Drop returns
            // the unsent slot to the still-open ledger.
            row.prepared = std::sync::Weak::new();
            return false;
        }
        // Publish the redirect before waking any refused waiter. Drop
        // keeps the stream charged for the existing drain interval.
        retiring.store(true, Ordering::Release);
        state.close();
        true
    }

    /// Race a redirect against the final send marker under the same
    /// ledger lock. A prepared handle may already be with the provider.
    pub(crate) fn withdraw_preparation(&self) -> bool {
        let mut state = self.ledger.lock();
        let row = state
            .rows
            .get_mut(&self.order.ticket)
            .expect("held reservation");
        if !matches!(row.phase, Phase::Reserved | Phase::PendingStore) {
            return false;
        }
        row.prepared = std::sync::Weak::new();
        true
    }

    pub(crate) fn streaming(&self) -> bool {
        matches!(
            self.ledger.lock().rows[&self.order.ticket].phase,
            Phase::Streaming
        )
    }

    pub fn overlapped(&self) -> bool {
        self.ledger.lock().rows[&self.order.ticket].overlap
    }

    /// Before sending any model bytes, adjust for the measured count.
    /// Growth that needs more space releases the old reservation and waits
    /// with its original ticket. Two growers cannot deadlock each other.
    pub async fn settle(self, tokens: u64) -> Result<Self, Refusal> {
        self.settle_reporting(tokens, None).await
    }

    pub(crate) async fn settle_reporting(
        mut self,
        tokens: u64,
        report: Option<&(dyn Fn(u32, Option<quip_types::PoolWait>) + Sync)>,
    ) -> Result<Self, Refusal> {
        let ticket = self.order.ticket;
        let receive = {
            let mut state = self.ledger.lock();
            if state.group.is_some() {
                // A group reserves a complete fixed window. Never grow
                // past that allowance or jump the shared queue locally.
                if tokens == 0 || tokens > self.order.request.tokens {
                    return Err(Refusal::ContextOverflow);
                }
            } else {
                self.order.request.tokens = tokens;
            }
            state.validate(self.order.request)?;
            let row = state.rows.get_mut(&ticket).expect("held reservation");
            assert!(matches!(row.phase, Phase::Reserved));
            if tokens <= row.order.request.tokens {
                row.prepared = std::sync::Weak::new();
                row.order = self.order;
                state.grant(Instant::now());
                None
            } else {
                state.rows.remove(&ticket);
                Some(state.enqueue(self.order))
            }
        };
        if let Some(receive) = receive {
            self.slot = self
                .ledger
                .wait_for_slot(self.order, receive, report)
                .await?;
        }
        Ok(self)
    }

    /// Retry a terminal pool error with the original queue position.
    /// Only a completed backend response can free the slot this way.
    /// A cancelled stream instead drains through Drop.
    pub async fn retry(mut self, exclusive: bool) -> Result<Self, Refusal> {
        let receive = {
            let mut state = self.ledger.lock();
            let ticket = self.order.ticket;
            if state.group.is_some() {
                // The backend has replied. Release this slot before the
                // caller retries through the cross-worker scheduler.
                state.rows.remove(&ticket);
                state.copies[self.order.request.copy].slots[self.slot] = Cache::default();
                state.grant(Instant::now());
                return Err(Refusal::Draining);
            }
            self.order.request.exclusive |= exclusive;
            state.validate(self.order.request)?;
            let row = state.rows.remove(&ticket).expect("held reservation");
            debug_assert!(matches!(row.phase, Phase::Streaming));
            state.copies[self.order.request.copy].slots[self.slot] = Cache::default();
            state.enqueue(self.order)
        };
        self.slot = receive.await.map_err(|_| Refusal::Draining)??;
        Ok(self)
    }

    /// Observe a tokenizer request without changing the reservation's
    /// phase. Dropping the lease while counting keeps any earlier store.
    pub(crate) fn begin_count(&mut self) {
        let mut state = self.ledger.lock();
        let ticket = self.order.ticket;
        let overlap = state
            .rows
            .iter()
            .any(|(&other, row)| other != ticket && !matches!(row.phase, Phase::Reserved));
        let row = state.rows.get_mut(&ticket).expect("held reservation");
        debug_assert!(matches!(row.phase, Phase::Reserved | Phase::PendingStore));
        debug_assert!(row.count_overlap.is_none());
        row.prepared = std::sync::Weak::new();
        row.count_overlap = Some(overlap);
    }

    pub(crate) fn end_count(&mut self, memory_error: bool) -> bool {
        let mut state = self.ledger.lock();
        let row = state
            .rows
            .get_mut(&self.order.ticket)
            .expect("held reservation");
        let overlap = row.count_overlap.take().expect("pending token count");
        if memory_error {
            state.pressure(self.order.request.copy, overlap);
        }
        overlap
    }

    /// Bind one completion after counting on a checked llama.cpp worker.
    /// The route holds the reservation across all summary chunks and the
    /// generation. Dropping this handle before dispatch leaves no drain.
    pub fn prepare_fixed(&mut self, prompt: u64, output: u64) -> Result<LlamaSlot, ModelError> {
        let order = self.order;
        let slot = self.slot();
        let mut state = self.ledger.lock();
        if !matches!(
            state.plan,
            Plan::Llama {
                layout: Layout::Fixed | Layout::Unified { margin: 1.. },
                host_cache: false,
                sequences,
                ..
            } if sequences >= 2 || state.group.as_ref().and_then(std::sync::Weak::upgrade).is_some()
        ) {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "the route requires checked llama.cpp slots",
            ));
        }
        if output == 0
            || output > u64::from(u32::MAX)
            || prompt
                .checked_add(output)
                .is_none_or(|n| n > order.request.tokens)
        {
            return Err(ModelError::new(
                ErrorKind::ContextOverflow,
                "the request exceeds its reserved llama.cpp window",
            ));
        }
        let expired = || ModelError::new(ErrorKind::Backend, "llama.cpp slot unavailable");
        if !state.accepting {
            return Err(expired());
        }
        let row = state.rows.get_mut(&order.ticket).ok_or_else(expired)?;
        if !matches!(row.phase, Phase::Reserved)
            || row.count_overlap.is_some()
            || row.prepared.upgrade().is_some()
        {
            return Err(expired());
        }
        let current = Arc::new(());
        row.prepared = Arc::downgrade(&current);
        let ledger = Arc::downgrade(&self.ledger.0);
        // Check the same grant under the dispatch lock, after encoding
        // and before the first network write. Neither the provider nor
        // an abandoned check keeps its reservation or generation alive.
        Ok(LlamaSlot::new(slot as u32, output as u32, move || {
            let ledger = Ledger(ledger.upgrade().ok_or_else(expired)?);
            let mut state = ledger.lock();
            if !state.accepting
                || !state.rows.get(&order.ticket).is_some_and(|row| {
                    row.slot == slot
                        && matches!(row.phase, Phase::Reserved)
                        && row.count_overlap.is_none()
                        && row.prepared.ptr_eq(&Arc::downgrade(&current))
                })
            {
                return Err(expired());
            }
            Self::record_dispatch(&mut state, order);
            Ok(())
        }))
    }

    /// A dropped stream now has to drain. Until dispatch cancellation
    /// releases its reservation immediately.
    pub fn dispatched(&mut self) {
        Self::record_dispatch(&mut self.ledger.lock(), self.order);
    }

    fn record_dispatch(state: &mut State, order: Order) {
        state.copies[order.request.copy].resident = true;
        // Reservations awaiting a count haven't sent any model bytes.
        // Only dispatched work can explain a pressure error. Preserve the
        // overlap on both streams even after one has left the ledger.
        let mut overlap = false;
        for (&ticket, row) in &mut state.rows {
            if ticket == order.ticket {
                continue;
            }
            if let Some(observed) = &mut row.count_overlap {
                *observed = true;
            }
            if !matches!(row.phase, Phase::Reserved) {
                row.overlap = true;
                overlap = true;
            }
        }
        let row = state.rows.get_mut(&order.ticket).expect("held reservation");
        debug_assert!(matches!(row.phase, Phase::Reserved | Phase::PendingStore));
        debug_assert!(row.count_overlap.is_none());
        row.prepared = std::sync::Weak::new();
        row.phase = Phase::Streaming;
        row.overlap = overlap;
        if matches!(
            state.plan,
            Plan::Llama {
                host_cache: true,
                layout: Layout::Unified { .. },
                ..
            }
        ) {
            let copy = order.request.copy;
            for slot in 0..state.copies[copy].slots.len() {
                if !state.rows.values().any(|row| row.slot == slot) {
                    state.copies[copy].slots[slot] = Cache::default();
                }
            }
        }
    }

    /// A terminal reply to one request within a fixed-window row. Keep
    /// its entire reservation for the next summary chunk or generation.
    /// A new stream tracks only the overlap during its own dispatch.
    pub(crate) fn stream_ended(&mut self, error: Option<ErrorKind>) -> bool {
        let mut state = self.ledger.lock();
        let next = match state.plan {
            Plan::Mac { .. } => Phase::PendingStore,
            Plan::Llama { .. } => Phase::Reserved,
        };
        let row = state
            .rows
            .get_mut(&self.order.ticket)
            .expect("held reservation");
        debug_assert!(matches!(row.phase, Phase::Streaming));
        row.phase = next;
        let overlap = std::mem::take(&mut row.overlap);
        let after_pressure = row.after_pressure;
        if matches!(state.plan, Plan::Llama { .. }) {
            // The row stays reserved through compaction. Update the hint
            // before dropping it can hand this slot to a waiting chat.
            state.copies[self.order.request.copy].slots[self.slot] = Cache {
                session: error.is_none().then_some(self.order.request.session),
                tokens: None,
                last_used: self.order.ticket,
            };
        }
        if error == Some(ErrorKind::MemoryAdmission) {
            state.pressure(self.order.request.copy, overlap);
        } else if after_pressure && let Some(recovery) = &mut state.slot_pressure {
            recovery.clean = error.is_none().then(Instant::now);
        }
        overlap
    }

    /// Only the writer responsible for this reservation may acknowledge
    /// the previous store. Growth must never give up an unfinished write.
    pub(crate) fn stored(&mut self) {
        let mut state = self.ledger.lock();
        let row = state.rows.get_mut(&self.order.ticket).expect("held row");
        assert!(matches!(row.phase, Phase::PendingStore));
        row.phase = Phase::Reserved;
    }

    /// A fixed row stays fully charged while it queues for the same
    /// serialized writer used between successive requests on that row.
    pub(crate) fn writing(&mut self) {
        let mut state = self.ledger.lock();
        let row = state
            .rows
            .get_mut(&self.order.ticket)
            .expect("held reservation");
        debug_assert!(matches!(row.phase, Phase::PendingStore));
        row.phase = Phase::Writing;
    }

    /// Fence this poll to the abandoned stream, including when a later
    /// request reuses the slot. Drop moves the request into Draining.
    pub(crate) fn abandon(self) -> Drain {
        Drain {
            generation: self.ledger.lock().generation,
            ticket: self.order.ticket,
            copy: self.order.request.copy,
            slot: self.slot,
            orphaned: false,
        }
    }

    /// A completed response can leave a prompt cache in the slot. The
    /// backend's reported token count also covers eviction of that cache.
    pub fn finish(self, cached_tokens: u64) {
        let mut state = self.ledger.lock();
        let request = self.order.request;
        let copy = request.copy;
        let slot = self.slot;
        let ticket = self.order.ticket;
        let now = Instant::now();
        let store = match &state.plan {
            Plan::Mac { copies, .. } if !state.plan.backend_serializes() => {
                Some(copies[copy].store_time(request.tokens))
            }
            _ => None,
        };
        if let Some(duration) = store {
            // A single cache writer serializes simultaneous completions.
            let start = state
                .rows
                .values()
                .filter_map(|row| match row.phase {
                    Phase::Storing(end) => Some(end),
                    _ => None,
                })
                .max()
                .unwrap_or(now)
                .max(now);
            let Some(until) = start.checked_add(duration) else {
                // A nonsensical bound cannot justify releasing live memory.
                state.rows.get_mut(&ticket).expect("held reservation").phase = Phase::Orphaned;
                return;
            };
            state.rows.get_mut(&ticket).expect("held reservation").phase = Phase::Storing(until);
            let ledger = Arc::downgrade(&self.ledger.0);
            tokio::spawn(async move {
                tokio::time::sleep_until(until.into()).await;
                if let Some(ledger) = ledger.upgrade() {
                    Ledger(ledger).lock().expire(Instant::now());
                }
            });
        } else {
            state.copies[copy].slots[slot] = Cache {
                session: (cached_tokens > 0).then_some(request.session),
                tokens: Some(cached_tokens),
                last_used: ticket,
            };
            state.rows.remove(&ticket);
        }
        state.grant(now);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self.ledger.lock();
        let ticket = self.order.ticket;
        state.waiting.remove(&ticket);
        let copy = self.order.request.copy;
        let single = state.plan.backend_serializes() && state.group.is_none();
        let now = Instant::now();
        if let Some(row) = state.rows.get_mut(&ticket) {
            match row.phase {
                Phase::Streaming if !single => {
                    row.phase = Phase::Draining(now);
                    state.copies[copy].slots[self.slot] = Cache::default();
                }
                Phase::Streaming | Phase::Reserved | Phase::PendingStore | Phase::Writing => {
                    if matches!(row.phase, Phase::Streaming) {
                        state.copies[copy].slots[self.slot] = Cache::default();
                    }
                    state.rows.remove(&ticket);
                }
                _ => {}
            }
        }
        state.grant(now);
    }
}

#[cfg(test)]
mod tests;
