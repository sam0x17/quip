//! What a turn waits for before its model request goes out, so that its
//! preview can say so: the engine, a free inference slot or the model.

use super::{Cancellation, InferenceGate, PoolAdmission, PoolSettlement, preview::Progress};
use quip_models::{ErrorKind, ModelError};
use quip_types::{TURN_WAIT_GRACE_MS, TurnPhase, TurnWait};
use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{AcquireError, Semaphore, SemaphorePermit, watch},
    time::Instant,
};

const GRACE: Duration = Duration::from_millis(TURN_WAIT_GRACE_MS);
/// How often a queued turn recounts the turns ahead of it.
const QUEUE_RECOUNT: Duration = Duration::from_millis(500);

tokio::task_local! {
    /// What a request waiting for its route waits for, which the router
    /// may name while it routes.
    static ROUTE_WAIT: watch::Sender<TurnWait>;
}

/// Name what a route, dispatch check or reservation waits for. For example,
/// a router whose request waits for the engine to load the model calls it
/// with [`TurnWait::Model`]. Outside routing or dispatch it does nothing.
pub fn name_route_wait(wait: TurnWait) {
    let _ = ROUTE_WAIT.try_with(|named| {
        named.send_if_modified(|current| {
            if *current == wait {
                return false;
            }
            *current = wait;
            true
        });
    });
}

/// Awaits `route`, a router's future. Once it has taken longer than the
/// grace, the preview names the engine, or what the router names with
/// [`name_route_wait`], until it completes.
pub(super) async fn routed<F: Future>(progress: &mut Progress, route: F) -> F::Output {
    named(progress, TurnWait::Engine, route).await
}

/// A dispatch check can first queue for the whole engine and then
/// wait for its model. Keep the same grace period across the change.
pub(super) async fn named<F: Future>(
    progress: &mut Progress,
    initial: TurnWait,
    route: F,
) -> F::Output {
    observe(progress, initial, route, false).await
}

/// In-turn compaction can queue for more space on each summary chunk.
/// Leave its phase alone unless the wait actually becomes visible.
pub(crate) struct SummaryWait<'a> {
    progress: &'a mut Progress,
    pub(super) stop: &'a Cancellation,
    pub(super) context_changes: Option<&'a watch::Receiver<()>>,
}

impl<'a> SummaryWait<'a> {
    pub(super) fn new(
        progress: &'a mut Progress,
        stop: &'a Cancellation,
        context_changes: Option<&'a watch::Receiver<()>>,
    ) -> Self {
        Self {
            progress,
            stop,
            context_changes,
        }
    }

    pub(crate) fn summarized(&mut self, bytes: u64) {
        self.progress.summarized(bytes);
    }

    pub(crate) async fn settle(&mut self, wait: PoolSettlement<'_>) -> Result<(), ModelError> {
        // A boundary pause must also drop a queued summary. Compaction
        // already watches the run cancellation and engine revocation.
        tokio::select! {
            biased;
            _ = self.stop.cancelled() =>
                Err(ModelError::new(ErrorKind::Cancelled, "summary cancelled before dispatch")),
            _ = super::wait_for_resize(self.context_changes) =>
                Err(ModelError::new(ErrorKind::Cancelled, "context changed before summary dispatch")),
            result = observe(self.progress, TurnWait::Queued { ahead: 0 }, wait, true) => result,
        }
    }
}

async fn observe<F: Future>(
    progress: &mut Progress,
    initial: TurnWait,
    route: F,
    compacting: bool,
) -> F::Output {
    let (named, mut wait) = watch::channel(initial);
    let route = ROUTE_WAIT.scope(named, route);
    tokio::pin!(route);
    tokio::select! {
        biased;
        output = &mut route => return output,
        () = tokio::time::sleep(GRACE) => {}
    }
    if compacting {
        progress.phase(TurnPhase::WaitingForModel);
    }
    loop {
        progress.wait(Some(*wait.borrow_and_update()));
        tokio::select! {
            biased;
            output = &mut route => {
                if compacting {
                    progress.phase(TurnPhase::Compacting);
                } else {
                    progress.wait(None);
                }
                return output;
            }
            Ok(()) = wait.changed() => {}
        }
    }
}

/// A managed pool acquires its own reservation in the cancellable
/// dispatch check. Do not hold a semaphore while waiting for that row.
/// Other routes retain the existing FIFO permit and queue display.
#[derive(Clone, Copy)]
pub enum RouteAdmission<'a> {
    Permit(&'a Semaphore),
    Pool(&'a dyn PoolAdmission),
}

impl<'a> RouteAdmission<'a> {
    pub fn new(permit: &'a Semaphore, gate: Option<&'a dyn InferenceGate>) -> Self {
        match gate.and_then(InferenceGate::pool) {
            Some(pool) => Self::Pool(pool),
            None => Self::Permit(permit),
        }
    }

    pub fn pool(self) -> Option<&'a dyn PoolAdmission> {
        match self {
            Self::Pool(pool) => Some(pool),
            Self::Permit(_) => None,
        }
    }

    /// Summaries have no turn preview but still count in the same queue.
    pub async fn acquire(self) -> Result<Option<SemaphorePermit<'a>>, AcquireError> {
        match self {
            Self::Pool(_) => Ok(None),
            Self::Permit(permit) => {
                let _place = queue_place(permit);
                permit.acquire().await.map(Some)
            }
        }
    }

    pub(super) async fn queued(
        self,
        progress: &mut Progress,
    ) -> Result<Option<SemaphorePermit<'a>>, AcquireError> {
        match self {
            Self::Pool(_) => Ok(None),
            Self::Permit(permit) => queued(progress, permit).await.map(Some),
        }
    }
}

/// Acquires an inference slot of `admission`. Once the turn has waited
/// longer than the grace, the preview says it is queued and how many turns
/// started waiting for the same slots earlier. Tokio's semaphore serves
/// waiters in order, so those turns get a slot first.
pub(super) async fn queued<'a>(
    progress: &mut Progress,
    admission: &'a Semaphore,
) -> Result<SemaphorePermit<'a>, AcquireError> {
    let ticket = Ticket::enter(admission);
    let acquire = admission.acquire();
    tokio::pin!(acquire);
    let mut recount = Instant::now() + GRACE;
    let mut shown = false;
    loop {
        tokio::select! {
            biased;
            permit = &mut acquire => {
                drop(ticket);
                if shown {
                    progress.wait(None);
                }
                return permit;
            }
            () = tokio::time::sleep_until(recount) => {
                progress.wait(Some(TurnWait::Queued { ahead: ticket.ahead() }));
                shown = true;
                recount = Instant::now() + QUEUE_RECOUNT;
            }
        }
    }
}

/// A place in the queue for a semaphore's inference slots, held by work
/// that waits for one outside a turn, such as a branch summary, so that a
/// turn queued behind it counts it among those ahead. Take it before
/// acquiring the slot and drop it once the wait ends, however it ends.
pub struct QueuePlace {
    ticket: Ticket,
}

impl QueuePlace {
    /// Requests that entered this queue earlier and still wait.
    pub fn ahead(&self) -> u32 {
        self.ticket.ahead()
    }
}

/// Enters the queue for `semaphore`'s slots; see [`QueuePlace`].
pub fn queue_place(semaphore: &Semaphore) -> QueuePlace {
    QueuePlace {
        ticket: Ticket::enter(semaphore),
    }
}

/// The turns waiting for each semaphore, by the order they began to wait.
/// A semaphore's entry goes when its last waiter does, so an address that
/// is reused later starts empty.
static WAITING: LazyLock<Mutex<HashMap<usize, BTreeSet<u64>>>> = LazyLock::new(Default::default);
static NEXT_TICKET: AtomicU64 = AtomicU64::new(0);

/// A turn's place in the queue for a semaphore's slots, held while it waits.
struct Ticket {
    semaphore: usize,
    number: u64,
}

impl Ticket {
    fn enter(semaphore: &Semaphore) -> Self {
        let ticket = Self {
            semaphore: std::ptr::from_ref(semaphore) as usize,
            number: NEXT_TICKET.fetch_add(1, Ordering::Relaxed),
        };
        waiting()
            .entry(ticket.semaphore)
            .or_default()
            .insert(ticket.number);
        ticket
    }

    /// How many turns that began to wait earlier still wait.
    fn ahead(&self) -> u32 {
        waiting().get(&self.semaphore).map_or(0, |numbers| {
            u32::try_from(numbers.range(..self.number).count()).unwrap_or(u32::MAX)
        })
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut waiting = waiting();
        if let Some(numbers) = waiting.get_mut(&self.semaphore) {
            numbers.remove(&self.number);
            if numbers.is_empty() {
                waiting.remove(&self.semaphore);
            }
        }
    }
}

/// The queue table survives a panic of another waiter: it holds only
/// counters, so a poisoned lock still has a usable value.
fn waiting() -> std::sync::MutexGuard<'static, HashMap<usize, BTreeSet<u64>>> {
    WAITING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::TurnObserver;
    use quip_types::{RunId, RunLease, TurnPreview};
    use std::sync::Arc;

    #[derive(Default)]
    struct Waits(Mutex<Vec<Option<TurnWait>>>);

    impl TurnObserver for Waits {
        fn observe(&self, preview: &TurnPreview) {
            self.0.lock().unwrap().push(preview.wait);
        }
    }

    impl Waits {
        fn seen(&self) -> Vec<Option<TurnWait>> {
            self.0.lock().unwrap().clone()
        }
    }

    fn progress() -> (Progress, Arc<Waits>) {
        let waits = Arc::new(Waits::default());
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        (Progress::new(lease, Some(waits.clone())), waits)
    }

    #[tokio::test]
    async fn a_short_wait_is_never_named_and_a_long_one_is_until_it_ends() {
        let (mut progress, waits) = progress();
        assert_eq!(named(&mut progress, TurnWait::Engine, async { 1 }).await, 1);
        assert!(waits.seen().is_empty(), "{:?}", waits.seen());

        let slow = tokio::time::sleep(GRACE * 2);
        named(&mut progress, TurnWait::Model, slow).await;
        assert_eq!(waits.seen(), [Some(TurnWait::Model), None]);
    }

    /// A route's wait is named the engine's, unless the router names the
    /// model's while it routes; a quick route names none, and a router
    /// outside a turn's routing names nothing.
    #[tokio::test]
    async fn a_router_names_the_model_wait_while_it_routes() {
        let (mut engine, waits) = progress();
        assert_eq!(routed(&mut engine, async { 1 }).await, 1);
        assert!(waits.seen().is_empty(), "{:?}", waits.seen());

        routed(&mut engine, tokio::time::sleep(GRACE * 2)).await;
        assert_eq!(waits.seen(), [Some(TurnWait::Engine), None]);

        let (mut named, waits) = progress();
        routed(&mut named, async {
            tokio::time::sleep(GRACE * 2).await;
            name_route_wait(TurnWait::Model);
            tokio::time::sleep(GRACE).await;
        })
        .await;
        assert_eq!(
            waits.seen(),
            [Some(TurnWait::Engine), Some(TurnWait::Model), None]
        );
        name_route_wait(TurnWait::Model);
    }

    #[tokio::test]
    async fn a_free_slot_is_taken_without_naming_a_queue() {
        let (mut progress, waits) = progress();
        let admission = Semaphore::new(1);
        let permit = queued(&mut progress, &admission).await.unwrap();
        drop(permit);
        assert!(waits.seen().is_empty(), "{:?}", waits.seen());
        assert!(
            waiting()
                .get(&std::ptr::from_ref(&admission).addr())
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_queued_turn_counts_the_turns_ahead_of_it_until_its_slot_frees() {
        let admission = Arc::new(Semaphore::new(1));
        let running = admission.clone().try_acquire_owned().unwrap();
        let (mut first, first_waits) = progress();
        let (mut second, second_waits) = progress();
        let ahead = admission.clone();
        let first_turn = tokio::spawn(async move {
            let permit = queued(&mut first, &ahead).await.unwrap();
            // The second turn waits while this one runs.
            tokio::time::sleep(QUEUE_RECOUNT * 2).await;
            drop(permit);
        });
        // The second turn begins to wait after the first.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let behind = admission.clone();
        let second_turn = tokio::spawn(async move {
            drop(queued(&mut second, &behind).await.unwrap());
        });
        tokio::time::sleep(GRACE * 2).await;
        assert_eq!(first_waits.seen(), [Some(TurnWait::Queued { ahead: 0 })]);
        assert_eq!(second_waits.seen(), [Some(TurnWait::Queued { ahead: 1 })]);

        drop(running);
        first_turn.await.unwrap();
        second_turn.await.unwrap();
        assert_eq!(
            first_waits.seen(),
            [Some(TurnWait::Queued { ahead: 0 }), None]
        );
        assert_eq!(
            second_waits.seen(),
            [
                Some(TurnWait::Queued { ahead: 1 }),
                Some(TurnWait::Queued { ahead: 0 }),
                None
            ]
        );
        assert!(
            waiting()
                .get(&std::ptr::from_ref(&*admission).addr())
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_turn_queued_behind_a_branch_summary_counts_it() {
        let admission = Arc::new(Semaphore::new(1));
        let running = admission.clone().try_acquire_owned().unwrap();
        // A branch summary begins to wait for the slot first.
        let summary = queue_place(&admission);
        let (mut turn, waits) = progress();
        let behind = admission.clone();
        let queued_turn = tokio::spawn(async move {
            drop(queued(&mut turn, &behind).await.unwrap());
        });
        tokio::time::sleep(GRACE * 2).await;
        assert_eq!(waits.seen(), [Some(TurnWait::Queued { ahead: 1 })]);
        // The summary got its slot or stopped waiting.
        drop(summary);
        tokio::time::sleep(QUEUE_RECOUNT * 2).await;
        assert_eq!(
            waits.seen(),
            [
                Some(TurnWait::Queued { ahead: 1 }),
                Some(TurnWait::Queued { ahead: 0 })
            ]
        );
        drop(running);
        queued_turn.await.unwrap();
    }
}
