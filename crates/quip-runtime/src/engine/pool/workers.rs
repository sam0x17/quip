//! Queue once across the verified fixed workers. A row belongs to the
//! actual worker ledger, including during cancellation and drain.
use super::*;
use crate::capacity::{
    CapacityProfile,
    elastic::{Candidate, CapacityPins, ROOT_WINDOW, Role, RootDemand, select_for_demand},
    host::GpuChoice,
};
use tokio::sync::Notify;

#[cfg(test)]
pub(in crate::engine) mod tests;

/// A worker after loading and checking its fixed slots. Device order is
/// significant for a split. Use the same ledger as its provider guard.
pub struct Worker {
    pub devices: Vec<String>,
    pub ledger: Ledger,
}

struct Domain {
    worker: Worker,
    role: Role,
    preference: u32,
}

/// Admissions for one verified group of resident Linux workers.
pub struct Workers {
    queue: Mutex<Queue>,
    changed: Arc<Notify>,
    child_window: u64,
}

#[derive(Default)]
struct Queue {
    domains: Vec<Domain>,
    closed: bool,
    // Only a supervisor retaining process ownership can promise a
    // replacement when the last compatible ledger closes.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    members: Vec<Member>,
    waiters: Arc<Mutex<Waiters>>,
    #[cfg(test)]
    handed_off: Option<std::sync::Weak<Mutex<Waiters>>>,
    #[cfg(test)]
    inherited: bool,
}

// Only these orders and their clock can move between compatible groups.
// A ticket never retains a worker, its lease or its local reservation.
#[derive(Default)]
struct Waiters {
    changed: Option<Arc<Notify>>,
    waiting: BTreeMap<u64, Order>,
    next: u64,
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[derive(Clone, Copy, PartialEq)]
enum Member {
    Ready,
    Loading,
    Owned,
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl Queue {
    fn demand(&self, waiting: usize) -> usize {
        let idle = self
            .domains
            .iter()
            .zip(&self.members)
            .filter(|(domain, member)| {
                if **member != Member::Owned {
                    return false;
                }
                let state = domain.worker.ledger.lock();
                state.accepting && state.rows.is_empty()
            })
            .count();
        waiting.saturating_sub(idle)
    }
}

impl Queue {
    fn orders(&self) -> MutexGuard<'_, Waiters> {
        self.waiters.lock().unwrap_or_else(|err| err.into_inner())
    }
}

struct Ticket {
    waiters: Arc<Mutex<Waiters>>,
    order: Order,
}

/// A single owner keeps this queue identity through each proven refusal.
/// Worker reservations still get fresh, ledger-local ticket numbers.
#[cfg(test)]
pub(in crate::engine) struct Rank(Ticket);

#[cfg(test)]
impl Rank {
    pub(in crate::engine) fn session(&self) -> SessionId {
        self.0.order.request.session
    }

    /// Count earlier tickets in the current queue. A parked retry rejoins
    /// at its old rank, potentially ahead of several newer requests.
    fn wait_status(&self) -> quip_types::TurnWait {
        let waiters = self.0.orders();
        let ahead = waiters.waiting.range(..self.0.order.ticket).count();
        quip_types::TurnWait::Queued {
            ahead: u32::try_from(ahead).unwrap_or(u32::MAX),
        }
    }

    pub(in crate::engine) fn park(&self) {
        self.0.withdraw();
    }

    /// Re-enter before the old assignment is dropped. Retain the original
    /// family, window, exclusivity and backfill deadline. Dropping the rank
    /// removes this wait even if its owner never polls the retry.
    pub(in crate::engine) fn requeue(self) -> Option<Self> {
        let changed = {
            let mut waiters = self.0.orders();
            let changed = waiters.changed.clone()?;
            let order = self.0.order;
            let previous = waiters.waiting.insert(order.ticket, order);
            debug_assert!(previous.is_none());
            changed
        };
        changed.notify_waiters();
        Some(self)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.withdraw();
    }
}

impl Ticket {
    fn orders(&self) -> MutexGuard<'_, Waiters> {
        self.waiters.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn withdraw(&self) {
        let changed = {
            let mut waiters = self.orders();
            if waiters.waiting.remove(&self.order.ticket).is_none() {
                return;
            }
            waiters.changed.clone()
        };
        if let Some(changed) = changed {
            changed.notify_waiters();
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.close();
    }
}

impl Workers {
    /// Check the selection before loading any worker and again at bind.
    pub(in crate::engine) fn eligible(
        profile: &CapacityProfile,
        candidate: &Candidate,
        pins: &CapacityPins,
        cap: Option<u64>,
        current: &GpuChoice,
    ) -> bool {
        let selection = select_for_demand(
            profile,
            std::slice::from_ref(candidate),
            pins,
            cap,
            RootDemand::new(1),
            current,
        );
        selection.candidate.is_some()
    }

    /// Bind a simultaneous validation to this generation. Do not construct
    /// a group from separate single-worker measurements. The controller
    /// owns the matching process, model and staged configuration checks.
    pub fn bind(
        profile: &CapacityProfile,
        candidate: &Candidate,
        pins: &CapacityPins,
        cap: Option<u64>,
        current: &GpuChoice,
        workers: Vec<Worker>,
    ) -> Result<Self, Refusal> {
        if !Self::eligible(profile, candidate, pins, cap, current)
            || workers.len() != candidate.gpu_groups().len()
        {
            return Err(Refusal::InvalidPlan);
        }
        let changed = Arc::new(Notify::new());
        // Acquire the complete set before changing any ledger. Another
        // group can be binding overlapping candidates in a different
        // order. Never wait while holding a partial set.
        let mut states: Vec<_> = workers
            .iter()
            .map(|w| w.ledger.0.try_lock().map_err(|_| Refusal::InvalidPlan))
            .collect::<Result<_, _>>()?;
        let shape = |plan: &Plan| match plan {
            Plan::Llama {
                devices,
                sequences,
                layout: Layout::Fixed,
                host_cache: false,
            } => Some((devices.len(), *sequences, devices.iter().copied().min()?)),
            _ => None,
        };
        for ((worker, ids), (expected, state)) in workers
            .iter()
            .zip(candidate.gpu_groups())
            .zip(candidate.evaluation().domains().zip(&states))
        {
            if ids != &worker.devices
                || shape(expected).is_none()
                || shape(expected) != shape(&state.plan)
                || !state.accepting
                || !state.waiting.is_empty()
                || !state.rows.is_empty()
                || state.group.is_some()
            {
                return Err(Refusal::InvalidPlan);
            }
        }
        for state in &mut states {
            state.group = Some(Arc::downgrade(&changed));
        }
        drop(states);
        let domains = workers
            .into_iter()
            .enumerate()
            .map(|(index, worker)| Domain {
                worker,
                role: candidate.plan().copies[index].role,
                preference: candidate.worker_preference(index),
            })
            .collect();
        Ok(Self {
            queue: Mutex::new(Queue {
                domains,
                waiters: Arc::new(Mutex::new(Waiters {
                    changed: Some(changed.clone()),
                    ..Waiters::default()
                })),
                ..Queue::default()
            }),
            changed,
            child_window: candidate.evaluation().child_window,
        })
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|err| err.into_inner())
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(in crate::engine) fn standby(&self) {
        let mut queue = self.queue();
        for domain in &queue.domains {
            domain.worker.ledger.close();
        }
        queue.members = vec![Member::Ready; queue.domains.len()];
    }

    // All supervised domains have one interchangeable slot. Count
    // warm idle slots and pending loads once, under the admission lock.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(in crate::engine) fn claim_load(&self, index: usize) -> bool {
        let queue = &mut *self.queue();
        // A cancellation can take the order lock without the group lock.
        // Hold both from the demand check through the load claim.
        let orders = queue.waiters.lock().unwrap_or_else(|err| err.into_inner());
        if queue.closed || orders.waiting.is_empty() || queue.members[index] != Member::Ready {
            return false;
        }
        let mut loading = 0;
        let mut preferred = None;
        for (i, (member, domain)) in queue.members.iter().zip(&queue.domains).enumerate() {
            match member {
                Member::Ready => {
                    // An earlier unsent grant may outlive its process.
                    // It must leave the old ledger before a new launch.
                    if domain.worker.ledger.lock().rows.is_empty() {
                        preferred = preferred.max(Some((domain.preference, std::cmp::Reverse(i))));
                    }
                }
                Member::Loading => loading += 1,
                Member::Owned => {}
            }
        }
        if loading >= queue.demand(orders.waiting.len())
            || preferred.map(|(_, i)| i.0) != Some(index)
        {
            return false;
        }
        queue.members[index] = Member::Loading;
        true
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(in crate::engine) fn member_ready(&self, index: usize, ready: bool) {
        self.queue().members[index] = if ready { Member::Ready } else { Member::Owned };
    }

    #[cfg(test)]
    pub(in crate::engine) fn available_members(&self) -> u32 {
        let queue = self.queue();
        queue
            .domains
            .iter()
            .filter(|item| item.worker.ledger.lock().accepting)
            .count() as u32
    }

    pub fn queued(&self) -> usize {
        self.queue().orders().waiting.len()
    }

    /// A closed generation refuses all still-unsent work. Running streams
    /// stay charged until the original worker confirms completion.
    pub fn close(&self) {
        let mut queue = self.queue();
        queue.closed = true;
        queue.orders().changed = None;
        self.changed.notify_waiters();
        for domain in &queue.domains {
            domain.worker.ledger.close();
        }
    }

    /// Switch one failed worker in the same checked layout. The owner
    /// proves the old router has exited before staging the new one.
    /// Outstanding grants always stay on the old ledger. A different
    /// layout or changed device selection needs a new group.
    #[cfg(test)]
    pub(in crate::engine) fn replace_idle(
        &self,
        index: usize,
        worker: Worker,
    ) -> Result<(), Refusal> {
        let queue = &mut *self.queue();
        if queue.closed {
            return Err(Refusal::Draining);
        }
        // The caller checked demand before loading. Commit only if
        // there is still work after concurrent arrivals and cancellations.
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        let orders = queue.waiters.lock().unwrap_or_else(|err| err.into_inner());
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        if !queue.members.is_empty()
            && (queue.members.get(index) != Some(&Member::Loading)
                || queue.demand(orders.waiting.len()) == 0)
        {
            return Err(Refusal::Draining);
        }
        let prior = &mut queue
            .domains
            .get_mut(index)
            .ok_or(Refusal::UnknownCopy)?
            .worker;
        if prior.devices != worker.devices {
            return Err(Refusal::InvalidPlan);
        }
        {
            let old = prior.ledger.lock();
            if old.accepting || !old.rows.is_empty() || !old.waiting.is_empty() {
                return Err(Refusal::Draining);
            }
            let mut fresh = worker
                .ledger
                .0
                .try_lock()
                .map_err(|_| Refusal::InvalidPlan)?;
            if !fresh.accepting
                || !fresh.rows.is_empty()
                || !fresh.waiting.is_empty()
                || fresh.group.is_some()
            {
                return Err(Refusal::InvalidPlan);
            }
            match (&old.plan, &fresh.plan) {
                (
                    Plan::Llama {
                        devices, sequences, ..
                    },
                    Plan::Llama {
                        devices: next,
                        sequences: count,
                        host_cache: false,
                        layout: Layout::Fixed,
                    },
                ) if devices == next && sequences == count => {}
                _ => return Err(Refusal::InvalidPlan),
            }
            fresh.group = Some(Arc::downgrade(&self.changed));
        }
        *prior = worker;
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        if let Some(member) = queue.members.get_mut(index) {
            *member = Member::Owned;
        }
        self.changed.notify_waiters();
        Ok(())
    }

    /// Return a worker index in validation order and its real reservation.
    /// A split is one candidate, regardless of how many GPUs it spans.
    pub async fn acquire(&self, request: Request) -> Result<(usize, Reservation), Refusal> {
        self.acquire_window(request, ROOT_WINDOW).await
    }

    /// Reserve the whole promised window even if a root sends a short
    /// prompt. A child keeps its own, separately bounded reservation.
    pub async fn acquire_window(
        &self,
        request: Request,
        root_window: u64,
    ) -> Result<(usize, Reservation), Refusal> {
        let ticket = self.enqueue(request, root_window)?;
        self.wait(&ticket, || {}).await
    }

    #[cfg(test)]
    pub(in crate::engine) fn rank(
        &self,
        request: Request,
        root_window: u64,
    ) -> Result<Rank, Refusal> {
        self.enqueue(request, root_window).map(Rank)
    }

    #[cfg(test)]
    pub(in crate::engine) async fn wait_ranked(
        &self,
        rank: &Rank,
    ) -> Result<(usize, Reservation), Refusal> {
        self.wait(&rank.0, || {
            quip_agent::executor::name_route_wait(rank.wait_status())
        })
        .await
    }

    fn enqueue(&self, mut request: Request, root_window: u64) -> Result<Ticket, Refusal> {
        if request.copy != 0 {
            return Err(Refusal::UnknownCopy);
        }
        if request.tokens == 0
            || (request.root != request.session && request.tokens > self.child_window)
        {
            return Err(Refusal::ContextOverflow);
        }
        if request.root == request.session {
            request.tokens = request.tokens.max(ROOT_WINDOW).max(root_window);
        }
        let queue = self.queue();
        if queue.closed {
            return Err(Refusal::Draining);
        }
        // Every supervised member has exactly one 128K slot. Do
        // not publish a ticket that none can ever serve.
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        if !queue.members.is_empty() && request.tokens > ROOT_WINDOW {
            return Err(Refusal::ContextOverflow);
        }
        let mut waiters = queue.orders();
        let ticket = waiters.next;
        waiters.next = ticket.checked_add(1).ok_or(Refusal::Draining)?;
        let order = Order {
            ticket,
            rank: ticket,
            since: Instant::now(),
            request,
        };
        waiters.waiting.insert(ticket, order);
        Ok(Ticket {
            waiters: queue.waiters.clone(),
            order,
        })
    }

    async fn wait(
        &self,
        ticket: &Ticket,
        mut on_wait: impl FnMut(),
    ) -> Result<(usize, Reservation), Refusal> {
        loop {
            let change = self.changed.notified();
            tokio::pin!(change);
            change.as_mut().enable();
            if let Some(grant) = self.try_grant(ticket)? {
                self.changed.notify_waiters();
                return Ok(grant);
            }
            on_wait();
            // An abandoned stream may be the last event in this group.
            // A waiter owns its deadline even without a status reader or
            // a drain monitor. Expiry flags uncertainty, never frees a slot.
            let deadline = self
                .queue()
                .domains
                .iter()
                .filter_map(|domain| {
                    let state = domain.worker.ledger.lock();
                    state
                        .rows
                        .values()
                        .filter_map(|row| match row.phase {
                            Phase::Draining(since) => since.checked_add(ORPHAN_AFTER),
                            _ => None,
                        })
                        .min()
                })
                .min();
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = change => {},
                    () = tokio::time::sleep_until(deadline.into()) => {
                        for domain in &self.queue().domains {
                            domain.worker.ledger.lock().expire(Instant::now());
                        }
                    }
                }
            } else {
                change.await;
            }
        }
    }

    fn try_grant(&self, ticket: &Ticket) -> Result<Option<(usize, Reservation)>, Refusal> {
        // The group lock comes first. Only ticket order and cancellation
        // can bypass it. Neither needs a ledger lock or the group lock.
        let queue = self.queue();
        if !Arc::ptr_eq(&queue.waiters, &ticket.waiters) {
            // A retired owner recognizes only its own outgoing waiters.
            #[cfg(test)]
            if queue
                .handed_off
                .as_ref()
                .is_some_and(|old| old.ptr_eq(&Arc::downgrade(&ticket.waiters)))
            {
                return Err(Refusal::Draining);
            }
            return Err(Refusal::InvalidPlan);
        }
        if queue.closed {
            return Err(Refusal::Draining);
        }
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        let recovering = !queue.members.is_empty();
        let domains = &queue.domains;
        let mut orders = queue.orders();
        let waiting = &mut orders.waiting;
        let mut states: Vec<_> = domains.iter().map(|d| d.worker.ledger.lock()).collect();
        let allowed = |index: usize, req: Request| {
            let role = domains[index].role;
            (if req.session == req.root {
                role != Role::Agents
            } else {
                role != Role::Main
            }) && states[index]
                .plan
                .window(0)
                .is_some_and(|limit| req.tokens <= limit)
        };
        let req = ticket.order.request;
        if !(0..states.len()).any(|i| allowed(i, req)) {
            return Err(Refusal::ContextOverflow);
        }
        if !(0..states.len()).any(|i| allowed(i, req) && states[i].accepting) {
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            if recovering {
                return Ok(None);
            }
            return Err(Refusal::Draining);
        }
        let active = |order: &Order| {
            states
                .iter()
                .flat_map(|s| s.rows.values())
                .filter(|row| row.order.request.root == order.request.root)
                .count()
        };
        let now = Instant::now();
        let mut choices = Vec::new();
        for (index, state) in states.iter().enumerate() {
            if !state.accepting || !allowed(index, req) || !state.waiting.is_empty() {
                continue;
            }
            let eligible = waiting.values().filter(|o| allowed(index, o.request));
            let Some(first) = eligible.clone().next() else {
                continue;
            };
            let barrier = eligible.clone().find(|o| {
                o.request.exclusive || now.saturating_duration_since(o.since) >= MAX_BACKFILL
            });
            let next = eligible
                .take_while(|o| {
                    o.ticket == first.ticket || barrier.is_none_or(|b| o.ticket < b.ticket)
                })
                .filter(|o| state.fits(o.request))
                .min_by_key(|o| (active(o), o.ticket));
            if next.is_none_or(|o| o.ticket != ticket.order.ticket) {
                continue;
            }
            if let Some(slot) = state.slot(req) {
                let same = state.copies[0].slots[slot].session == Some(req.session);
                choices.push((
                    !same,
                    state.rows.len(),
                    std::cmp::Reverse(domains[index].preference),
                    index,
                    slot,
                ));
            }
        }
        let Some((_, _, _, index, slot)) = choices.into_iter().min() else {
            // The drain monitor expires abandoned streams and wakes us.
            // If every compatible worker is now waiting solely on an
            // orphan, the controller must be free to retire the generation.
            if states
                .iter()
                .enumerate()
                .filter(|(i, state)| state.accepting && allowed(*i, req))
                .all(|(_, state)| {
                    !state.rows.is_empty()
                        && state
                            .rows
                            .values()
                            .all(|row| matches!(row.phase, Phase::Orphaned))
                })
            {
                return Err(Refusal::Draining);
            }
            return Ok(None);
        };
        let state = &mut states[index];
        let local = state.next;
        state.next = local.checked_add(1).ok_or(Refusal::Draining)?;
        let order = Order {
            ticket: local,
            rank: local,
            ..ticket.order
        };
        state.reserve(order, slot);
        waiting.remove(&ticket.order.ticket);
        Ok(Some((
            index,
            Reservation {
                ledger: domains[index].worker.ledger.clone(),
                window: order.request.tokens,
                order,
                slot,
                summary: SummaryRetry::default(),
            },
        )))
    }
}

/// Ownership of a waiting set while the old processes are being reaped.
/// Abandoning a handoff closes it even for parked, unpolled retries.
#[cfg(test)]
pub(in crate::engine) struct Transfer {
    orders: Option<Arc<Mutex<Waiters>>>,
    child_window: u64,
}

#[cfg(test)]
impl Drop for Transfer {
    fn drop(&mut self) {
        if let Some(orders) = self.orders.take() {
            orders.lock().unwrap_or_else(|err| err.into_inner()).changed = None;
        }
    }
}

#[cfg(test)]
impl Queue {
    // Independent admission only. An ordinary split or a different role
    // would need its own check for every outstanding and parked request.
    fn idle_independent(&self) -> bool {
        !self.closed
            && !self.domains.is_empty()
            && self.domains.iter().all(|domain| {
                let state = domain.worker.ledger.lock();
                domain.role == Role::Any
                    && state.rows.is_empty()
                    && state.waiting.is_empty()
                    && matches!(&state.plan,
                        Plan::Llama { devices, sequences: 1, layout: Layout::Fixed, host_cache: false }
                        if devices.as_slice() == [ROOT_WINDOW])
            })
    }

    fn ready_for_orders(&self) -> bool {
        // Supervised groups start with closed placeholder ledgers. An
        // unsupervised group must have a live ledger for every worker.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if !self.members.is_empty() {
            return self.members.iter().all(|member| *member == Member::Ready);
        }
        self.domains
            .iter()
            .all(|domain| domain.worker.ledger.lock().accepting)
    }
}

#[cfg(test)]
impl Workers {
    /// Close the generation and take its orders only at an idle boundary.
    /// A concurrent grant wins or loses under the same lock. Even an
    /// unpublished grant prevents a handoff until its row is released.
    pub(in crate::engine) fn handoff(&self) -> Option<Transfer> {
        let mut queue = self.queue();
        if !queue.idle_independent() {
            return None;
        }
        queue.closed = true;
        let orders = std::mem::take(&mut queue.waiters);
        queue.handed_off = Some(Arc::downgrade(&orders));
        for domain in &queue.domains {
            domain.worker.ledger.close();
        }
        self.changed.notify_waiters();
        Some(Transfer {
            orders: Some(orders),
            child_window: self.child_window,
        })
    }

    pub(in crate::engine) fn handed_off(&self) -> bool {
        self.queue().handed_off.is_some()
    }

    /// Install the original ordering before publishing this fresh group.
    /// All admission, grants and stream receipts use its own ledgers.
    pub(in crate::engine) fn adopt(&self, mut transfer: Transfer) -> Result<(), Refusal> {
        let mut queue = self.queue();
        if self.child_window != transfer.child_window
            || queue.inherited
            || queue.orders().next != 0
            || !queue.idle_independent()
            || !queue.ready_for_orders()
        {
            return Err(Refusal::InvalidPlan);
        }
        queue.waiters = transfer.orders.take().expect("owned transfer");
        queue.inherited = true;
        queue.orders().changed = Some(self.changed.clone());
        self.changed.notify_waiters();
        Ok(())
    }
}

// A single, nonrenewable reservation for the private calibration. Use
// the checked worker's real ledger. Neither a Candidate nor a queue that
// can accept further assignments is returned to the caller.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl Worker {
    pub(in crate::engine) fn reserve_probe(
        self,
        card: crate::engine::llama::ProbeCard<'_>,
    ) -> Result<(SessionId, Reservation, impl Send + use<>), Refusal> {
        let uuid = card.uuid();
        let changed = Arc::new(Notify::new());
        {
            let mut state = self.ledger.lock();
            if self.devices != [uuid]
                || uuid.is_empty()
                || state.next != 0
                || !matches!(&state.plan, Plan::Llama {
                    devices, sequences: 1, layout: Layout::Fixed, host_cache: false
                } if devices == &[ROOT_WINDOW])
                || !state.accepting
                || state.group.is_some()
                || !state.waiting.is_empty()
                || !state.rows.is_empty()
            {
                return Err(Refusal::InvalidPlan);
            }
            state.group = Some(Arc::downgrade(&changed));
        }
        let queue = Workers {
            changed: changed.clone(),
            queue: Mutex::new(Queue {
                domains: vec![Domain {
                    worker: self,
                    role: Role::Main,
                    preference: 0,
                }],
                waiters: Arc::new(Mutex::new(Waiters {
                    changed: Some(changed),
                    ..Waiters::default()
                })),
                ..Queue::default()
            }),
            child_window: 0,
        };
        let session = SessionId::new();
        let ticket = queue.enqueue(
            Request {
                session,
                root: session,
                copy: 0,
                tokens: ROOT_WINDOW,
                exclusive: true,
            },
            ROOT_WINDOW,
        )?;
        let (_, reservation) = queue.try_grant(&ticket)?.ok_or(Refusal::Draining)?;
        Ok((session, reservation, queue))
    }
}
