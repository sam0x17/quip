use super::*;
use crate::engine::pool::{
    Refusal,
    workers::{Worker, Workers},
};
use std::{
    pin::Pin,
    task::{Context, Poll, Waker},
};

fn root() -> Request {
    let session = SessionId::new();
    Request {
        root: session,
        session,
        copy: 0,
        tokens: WINDOW,
        exclusive: false,
    }
}
fn pending<T>(f: &mut Pin<Box<impl Future<Output = T>>>) {
    assert!(matches!(
        f.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));
}
fn actual(candidate: &Candidate) -> Vec<Worker> {
    candidate
        .gpu_groups()
        .iter()
        .zip(candidate.evaluation().domains())
        .map(|(ids, plan)| Worker {
            devices: ids.clone(),
            ledger: Ledger::new(plan.clone()).unwrap(),
        })
        .collect()
}
fn bind(plan: &Candidate, workers: Vec<Worker>) -> Result<Workers, Refusal> {
    Workers::bind(
        &profile("llama.cpp"),
        plan,
        &CapacityPins::default(),
        None,
        &GpuChoice::All,
        workers,
    )
}
fn pair() -> (Workers, Vec<Ledger>) {
    let checked = candidate(&[(&[FIRST], 1), (&[SECOND], 1)]);
    let workers = actual(&checked);
    let ledgers = workers.iter().map(|w| w.ledger.clone()).collect();
    (bind(&checked, workers).unwrap(), ledgers)
}

#[tokio::test]
async fn one_shared_queue_never_reserves_both_cards_for_the_same_request() {
    let (pool, ledgers) = pair();
    let chat = root();
    let (i, first) = pool.acquire(chat).await.unwrap();
    let (j, second) = pool.acquire(root()).await.unwrap();
    assert_eq!((i, j), (1, 0));
    let mut third = Box::pin(pool.acquire(root()));
    let mut fourth = Box::pin(pool.acquire(root()));
    pending(&mut third);
    pending(&mut fourth);
    assert_eq!(pool.queued(), 2);
    assert!(
        ledgers
            .iter()
            .all(|l| l.activity().in_flight == 1 && l.activity().queued == 0)
    );
    drop(third);
    assert_eq!(pool.queued(), 1);
    assert!(matches!(
        ledgers[0].acquire(root()).await,
        Err(Refusal::Draining)
    ));
    second.finish(512);
    let (worker, granted) = fourth.await.unwrap();
    assert_eq!(worker, 0);
    assert_eq!(pool.queued(), 0);
    drop(granted);
    first.finish(512);
    assert_eq!(pool.acquire(chat).await.unwrap().0, 1);
}

#[tokio::test]
async fn a_cancelled_stream_blocks_only_its_worker_until_idle_confirmation() {
    let (group, ledgers) = pair();
    let (idx, mut held) = group.acquire(root()).await.unwrap();
    held.dispatched();
    drop(held);
    let mut waiter = Box::pin(group.acquire(root()));
    let (healthy, mut other) = group.acquire(root()).await.unwrap();
    assert_ne!(healthy, idx);
    other.dispatched();
    pending(&mut waiter);
    let drains = ledgers[idx].drains();
    assert_eq!(drains.len(), 1);
    ledgers[idx].confirm_idle(drains[0]);
    let (worker, grant) = waiter.await.unwrap();
    assert_eq!(worker, idx);
    assert_eq!(ledgers[healthy].activity().in_flight, 1);
    drop(grant);
    other.finish(0);
}

#[tokio::test]
async fn a_closed_worker_cannot_receive_a_waiter_or_interrupt_a_sibling() {
    let (group, ledgers) = pair();
    let (idx, mut old) = group.acquire(root()).await.unwrap();
    let (other, mut good) = group.acquire(root()).await.unwrap();
    old.dispatched();
    good.dispatched();
    let mut waiting = Box::pin(group.acquire(root()));
    pending(&mut waiting);
    ledgers[idx].close();
    old.finish(0);
    pending(&mut waiting);
    assert_eq!(ledgers[other].activity().in_flight, 1);
    good.finish(0);
    let (worker, mut solo) = waiting.await.unwrap();
    assert_eq!(worker, other);
    solo.dispatched();
    let mut last = Box::pin(group.acquire(root()));
    pending(&mut last);
    group.close();
    assert!(matches!(last.await, Err(Refusal::Draining)));
    assert_eq!(group.queued(), 0);
    assert_eq!(ledgers[worker].activity().in_flight, 1);
    solo.finish(0);
}

#[tokio::test]
async fn family_fairness_applies_across_workers_and_never_combines_split_slots() {
    let checked = candidate(&[(&[FIRST, SECOND], 1), (&[THIRD], 1)]);
    let group = bind(&checked, actual(&checked)).unwrap();
    let parent = root();
    let child = Request {
        session: SessionId::new(),
        ..parent
    };
    let (_, a) = group.acquire(parent).await.unwrap();
    let (_, b) = group.acquire(root()).await.unwrap();
    let mut relative = Box::pin(group.acquire(child));
    pending(&mut relative);
    let mut unrelated = Box::pin(group.acquire(root()));
    pending(&mut unrelated);
    assert!(matches!(
        group
            .acquire(Request {
                tokens: WINDOW + 1,
                ..root()
            })
            .await,
        Err(Refusal::ContextOverflow)
    ));
    drop(b);
    pending(&mut relative);
    let (_, third) = unrelated.await.unwrap();
    drop(a);
    let (_, fourth) = relative.await.unwrap();
    drop((third, fourth));
}

#[test]
fn changed_devices_duplicate_ledgers_and_wrong_shapes_cannot_borrow_a_measurement() {
    let checked = candidate(&[(&[FIRST], 1), (&[SECOND], 1)]);
    for fault in 0..4 {
        let mut workers = actual(&checked);
        match fault {
            0 => workers[0].devices = vec![THIRD.into()],
            1 => workers[1].ledger = workers[0].ledger.clone(),
            2 => workers[1].ledger.close(),
            _ => workers[0].ledger = actual(&candidate(&[(&[FIRST], 2)])).remove(0).ledger,
        }
        assert!(matches!(bind(&checked, workers), Err(Refusal::InvalidPlan)));
    }
}

#[tokio::test]
async fn a_partial_binding_failure_leaves_independent_ledgers_unchanged() {
    let checked = candidate(&[(&[FIRST], 1), (&[SECOND], 1)]);
    let workers = actual(&checked);
    let available = workers[0].ledger.clone();
    workers[1].ledger.close();
    assert!(matches!(bind(&checked, workers), Err(Refusal::InvalidPlan)));
    let mut isolated = available.acquire(root()).await.unwrap();
    isolated.dispatched();
    drop(isolated);
    assert_eq!(available.activity(), pool::Activity::default());
}

#[tokio::test]
async fn designated_workers_keep_their_roles_and_do_not_trade_context_for_progress() {
    let (mut spec, memory) = layout(&[(&[FIRST], 1), (&[SECOND], 1)]);
    spec.copies[0].role = Role::Main;
    spec.copies[1].role = Role::Agents;
    spec.copies[1].pool_tokens = Some(WINDOW / 4);
    let data = stats(&spec, &memory);
    let checked =
        Candidate::from_inventory(&profile("llama.cpp"), spec, &memory, &data, &inventory())
            .unwrap();
    let group = bind(&checked, actual(&checked)).unwrap();
    let parent = root();
    let mut child = Request {
        session: SessionId::new(),
        ..parent
    };
    assert!(matches!(
        group.acquire(child).await,
        Err(Refusal::ContextOverflow)
    ));
    let (index, ordinary) = group.acquire(parent).await.unwrap();
    assert_eq!(index, 0);
    let mut blocked = Box::pin(group.acquire(Request {
        tokens: WINDOW / 4,
        ..root()
    }));
    pending(&mut blocked);
    child.tokens = WINDOW / 4;
    let (index, agent) = group.acquire(child).await.unwrap();
    assert_eq!(index, 1);
    drop(ordinary);
    assert_eq!(blocked.await.unwrap().0, 0);
    drop(agent);
}

#[tokio::test]
async fn ordinary_workers_hold_a_whole_window_and_queue_the_third_chat() {
    let checked = resident(&[(&[FIRST], 1), (&[SECOND], 1)], 220.);
    let group = bind(&checked, actual(&checked)).unwrap();
    let small = || Request {
        tokens: 512,
        ..root()
    };
    assert!(matches!(
        group.acquire_window(small(), WINDOW).await,
        Err(Refusal::ContextOverflow)
    ));
    assert!(matches!(
        group.acquire(root()).await,
        Err(Refusal::ContextOverflow)
    ));
    let (idx, mut a) = group.acquire(small()).await.unwrap();
    let (j, b) = group.acquire(small()).await.unwrap();
    assert_eq!((idx, j), (1, 0));
    assert!(a.prepare_fixed(ROOT_WINDOW - 64, 65).is_err());
    drop(a.prepare_fixed(ROOT_WINDOW - 64, 64).unwrap());
    let mut third = Box::pin(group.acquire(small()));
    pending(&mut third);
    assert_eq!(group.queued(), 1);
    drop(b);
    assert_eq!(third.await.unwrap().0, j);
    drop(a);
}

#[tokio::test]
async fn a_short_turn_in_a_large_chat_waits_for_the_only_compatible_worker() {
    let (mut spec, memory) = layout(&[(&[FIRST], 1), (&[SECOND], 1)]);
    spec.copies[1].pool_tokens = Some(ROOT_WINDOW);
    let data = stats(&spec, &memory);
    let checked =
        Candidate::from_inventory(&profile("llama.cpp"), spec, &memory, &data, &inventory())
            .unwrap();
    let group = bind(&checked, actual(&checked)).unwrap();
    let (_, first) = group.acquire(root()).await.unwrap();
    let mut waiting = Box::pin(group.acquire_window(
        Request {
            tokens: 32,
            ..root()
        },
        WINDOW,
    ));
    pending(&mut waiting);
    let (i, other) = group
        .acquire(Request {
            tokens: ROOT_WINDOW,
            ..root()
        })
        .await
        .unwrap();
    assert_eq!(i, 1);
    drop(first);
    assert_eq!(waiting.await.unwrap().0, 0);
    drop(other);
}

#[tokio::test]
async fn cancelled_workers_cannot_consume_each_others_idle_receipt() {
    let (group, ledgers) = pair();
    let (i, mut a) = group.acquire(root()).await.unwrap();
    let (j, mut b) = group.acquire(root()).await.unwrap();
    a.dispatched();
    b.dispatched();
    let drain = a.abandon();
    drop(b);
    ledgers[j].drain_writing(drain);
    ledgers[j].confirm_idle(drain);
    assert_eq!(ledgers[j].activity().draining, 1);
    let mut waiting = Box::pin(group.acquire(root()));
    pending(&mut waiting);
    ledgers[i].confirm_idle(drain);
    assert_eq!(waiting.await.unwrap().0, i);
}

#[tokio::test]
async fn a_group_recount_cannot_grow_or_skip_a_waiter() {
    let (group, _) = pair();
    let child = Request {
        session: SessionId::new(),
        tokens: ROOT_WINDOW,
        ..root()
    };
    let (_, a) = group.acquire(child).await.unwrap();
    assert!(matches!(
        a.settle(WINDOW).await,
        Err(Refusal::ContextOverflow)
    ));
    let (i, mut a) = group.acquire(root()).await.unwrap();
    let (_, b) = group.acquire(root()).await.unwrap();
    a.dispatched();
    let mut queued = Box::pin(group.acquire(root()));
    pending(&mut queued);
    assert!(matches!(a.retry(true).await, Err(Refusal::Draining)));
    assert_eq!(queued.await.unwrap().0, i);
    drop(b);
}

#[test]
fn missing_mixed_parent_and_child_measurement_prevents_binding() {
    let (mut spec, memory) = layout(&[(&[FIRST], 1), (&[SECOND], 1)]);
    spec.copies[0].role = Role::Main;
    spec.copies[1].role = Role::Agents;
    let mut data = stats(&spec, &memory);
    data.aggregate.remove(&2);
    let checked =
        Candidate::from_inventory(&profile("llama.cpp"), spec, &memory, &data, &inventory())
            .unwrap();
    assert!(matches!(
        bind(&checked, actual(&checked)),
        Err(Refusal::InvalidPlan)
    ));
}

#[tokio::test]
async fn abandoned_streams_retire_without_a_status_reader() {
    let (pool, ledgers) = pair();
    let (_, mut a) = pool.acquire(root()).await.unwrap();
    let (_, mut b) = pool.acquire(root()).await.unwrap();
    a.dispatched();
    b.dispatched();
    let mut waiting = Box::pin(pool.acquire(root()));
    pending(&mut waiting);
    drop((a, b));
    // Use a real time bound. No activity polling or idle confirmation
    // can wake this waiter after it observes the abandoned streams.
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), waiting)
        .await
        .unwrap();
    assert!(matches!(result, Err(Refusal::Draining)));
    assert_eq!(pool.queued(), 0);
    assert!(ledgers.iter().all(|ledger| ledger.activity().orphaned == 1));
}
