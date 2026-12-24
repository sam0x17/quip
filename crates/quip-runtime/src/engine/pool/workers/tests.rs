use super::*;
use std::task::{Context, Waker};

pub(in crate::engine) fn pair() -> Workers {
    let (host, candidate) = Candidate::two_card_fixture();
    let workers = candidate
        .gpu_groups()
        .iter()
        .zip(candidate.evaluation().domains())
        .map(|(ids, plan)| Worker {
            devices: ids.clone(),
            ledger: Ledger::new(plan.clone()).unwrap(),
        })
        .collect();
    Workers::bind(
        &host,
        &candidate,
        &CapacityPins::default(),
        None,
        &GpuChoice::All,
        workers,
    )
    .unwrap()
}

pub(in crate::engine) fn request() -> Request {
    let session = SessionId::new();
    Request {
        root: session,
        session,
        copy: 0,
        tokens: 512,
        exclusive: false,
    }
}

#[tokio::test]
async fn identical_chat_requests_retry_in_original_order_with_fresh_grants() {
    let workers = pair();
    let req = request();
    let older = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, first) = workers.wait_ranked(&older).await.unwrap();
    let earlier = older.0.order;
    let newer = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, second) = workers.wait_ranked(&newer).await.unwrap();
    let mut last = Box::pin(workers.acquire(req));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let newer = newer.requeue().unwrap();
    let older = older.requeue().unwrap();
    assert_eq!(workers.queued(), 3);
    let head = *workers.queue().orders().waiting.values().next().unwrap();
    assert_eq!((head.rank, head.since), (earlier.rank, earlier.since));
    assert_eq!(head.request.tokens, ROOT_WINDOW);
    drop((first, second));
    let mut second_wait = Box::pin(workers.wait_ranked(&newer));
    assert!(second_wait.as_mut().poll(&mut cx).is_pending());
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let (_, first) = workers.wait_ranked(&older).await.unwrap();
    assert_eq!(first.order.ticket, 1);
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let (_, second) = second_wait.await.unwrap();
    assert_eq!(second.order.ticket, 1);
    assert_eq!(workers.queued(), 1);
    drop((first, second));
    assert!(last.await.is_ok());
    assert_eq!(workers.queued(), 0);
}

#[tokio::test]
async fn dropping_a_retry_removes_only_that_ticket_and_a_different_group_cannot_use_it() {
    let workers = pair();
    let other = pair();
    let req = request();
    let older = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, first) = workers.wait_ranked(&older).await.unwrap();
    let newer = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, second) = workers.wait_ranked(&newer).await.unwrap();
    let older = older.requeue().unwrap();
    let newer = newer.requeue().unwrap();
    drop((first, second));
    assert!(matches!(
        other.wait_ranked(&older).await,
        Err(Refusal::InvalidPlan)
    ));
    assert_eq!(other.queued(), 0);
    let mut waiting = Box::pin(workers.wait_ranked(&newer));
    assert!(
        waiting
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(older);
    assert_eq!(workers.queued(), 1);
    assert!(waiting.await.is_ok());
    workers.close();
    assert!(newer.requeue().is_none());
    assert_eq!(workers.queued(), 0);
}

#[tokio::test]
async fn restored_queue_counts_only_earlier_waiters_and_recounts_after_cancellation() {
    use quip_types::TurnWait;

    let workers = pair();
    let held = [
        workers.acquire(request()).await.unwrap(),
        workers.acquire(request()).await.unwrap(),
    ];
    let older = workers.rank(request(), ROOT_WINDOW).unwrap();
    let retry = workers.rank(request(), ROOT_WINDOW).unwrap();
    retry.park();
    let newer = workers.rank(request(), ROOT_WINDOW).unwrap();
    assert_eq!(newer.wait_status(), TurnWait::Queued { ahead: 1 });
    let retry = retry.requeue().unwrap();
    assert_eq!(newer.wait_status(), TurnWait::Queued { ahead: 2 });

    let (reports, mut next) = tokio::sync::mpsc::unbounded_channel();
    let mut wait = Box::pin(workers.wait(&retry.0, || {
        reports.send(retry.wait_status()).unwrap();
    }));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    assert_eq!(next.try_recv().unwrap(), TurnWait::Queued { ahead: 1 });
    drop(older);
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    assert_eq!(next.try_recv().unwrap(), TurnWait::Queued { ahead: 0 });
    drop(held);
    let grant = wait.await.unwrap();
    assert_eq!(newer.wait_status(), TurnWait::Queued { ahead: 0 });
    assert!(next.try_recv().is_err());
    drop((grant, newer));
    assert_eq!(workers.queued(), 0);
}

#[tokio::test]
async fn idle_handoff_preserves_age_and_cancellation_without_importing_a_reservation() {
    let old = pair();
    let req = request();
    let first = old.rank(req, ROOT_WINDOW).unwrap();
    let (_, held) = old.wait_ranked(&first).await.unwrap();
    let active = old.acquire(req).await.unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let waiting = old.rank(req, ROOT_WINDOW).unwrap();
    let mut prior = Box::pin(old.wait_ranked(&waiting));
    assert!(prior.as_mut().poll(&mut cx).is_pending());
    assert!(old.handoff().is_none());
    assert!(!old.handed_off());

    let first = first.requeue().unwrap();
    first.park();
    let initial = first.0.order;
    drop((held, active));
    let handoff = old.handoff().unwrap();
    assert!(old.handed_off());
    assert!(old.handoff().is_none());
    assert!(matches!(prior.await, Err(Refusal::Draining)));
    assert!(matches!(old.rank(req, ROOT_WINDOW), Err(Refusal::Draining)));
    assert_eq!(old.queued(), 0);
    // Restore a parked retry during reap, before the new workers exist.
    let first = first.requeue().unwrap();
    old.close();
    drop(old);

    let next = pair();
    assert!(matches!(
        next.wait_ranked(&first).await,
        Err(Refusal::InvalidPlan)
    ));
    next.adopt(handoff).unwrap();
    assert_eq!(next.queued(), 2);
    let newcomer = next.rank(req, ROOT_WINDOW).unwrap();
    assert_eq!(
        newcomer.wait_status(),
        quip_types::TurnWait::Queued { ahead: 2 }
    );
    let mut last = std::pin::pin!(next.wait_ranked(&newcomer));
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let (_, grant) = next.wait_ranked(&first).await.unwrap();
    assert_eq!(grant.order.ticket, 0);
    assert_eq!(grant.order.since, initial.since);
    assert_eq!(grant.order.request, initial.request);
    assert!(last.as_mut().poll(&mut cx).is_pending());
    drop(waiting);
    assert_eq!(next.queued(), 1);
    assert!(last.as_mut().poll(&mut cx).is_ready());
    assert_eq!(next.queued(), 0);
}

#[tokio::test]
async fn a_handoff_never_merges_histories_or_shrinks_a_window() {
    for case in [
        "abandoned",
        "used",
        "inherited",
        "closed",
        "failed",
        "smaller",
        "role",
        "child",
    ] {
        let old = pair();
        let parked = old.rank(request(), ROOT_WINDOW).unwrap();
        parked.park();
        let handoff = old.handoff().unwrap();
        let mut next = pair();
        match case {
            "abandoned" => {
                drop(handoff);
                assert!(parked.requeue().is_none());
                continue;
            }
            "used" => drop(next.acquire(request()).await.unwrap()),
            "inherited" => next.adopt(pair().handoff().unwrap()).unwrap(),
            "closed" => next.close(),
            "failed" => next.queue().domains[0].worker.ledger.close(),
            "smaller" => {
                let queue = next.queue();
                let mut state = queue.domains[0].worker.ledger.lock();
                let Plan::Llama { devices, .. } = &mut state.plan else {
                    unreachable!()
                };
                devices[0] /= 2;
            }
            "role" => next.queue().domains[0].role = Role::Main,
            "child" => next.child_window /= 2,
            _ => unreachable!(),
        }
        assert_eq!(next.adopt(handoff), Err(Refusal::InvalidPlan), "{case}");
        assert!(parked.requeue().is_none(), "{case}");
        assert_eq!(next.queued(), 0);
    }
}

#[tokio::test]
async fn queued_children_keep_their_root_exclusivity_and_window_through_two_handoffs() {
    let old = pair();
    let child = Request {
        root: SessionId::new(),
        exclusive: true,
        ..request()
    };
    let rank = old.rank(child, ROOT_WINDOW).unwrap();
    let first = old.handoff().unwrap();
    let middle = pair();
    middle.adopt(first).unwrap();
    let second = middle.handoff().unwrap();
    let next = pair();
    next.adopt(second).unwrap();
    assert!(matches!(
        middle.wait_ranked(&rank).await,
        Err(Refusal::Draining)
    ));
    let (index, grant) = next.wait_ranked(&rank).await.unwrap();
    assert_eq!(grant.order.request, child);
    assert!(Arc::ptr_eq(
        &grant.ledger.0,
        &next.queue().domains[index].worker.ledger.0
    ));
    assert!(!Arc::ptr_eq(
        &grant.ledger.0,
        &old.queue().domains[index].worker.ledger.0
    ));
    assert!(next.handoff().is_none());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn inherited_demand_loads_only_while_the_registered_request_still_waits() {
    let old = pair();
    let rank = old.rank(request(), ROOT_WINDOW).unwrap();
    let next = pair();
    next.standby();
    next.adopt(old.handoff().unwrap()).unwrap();
    let worker = || {
        let queue = next.queue();
        let worker = &queue.domains[1].worker;
        Worker {
            devices: worker.devices.clone(),
            ledger: Ledger::new(worker.ledger.lock().plan.clone()).unwrap(),
        }
    };
    assert!(!next.claim_load(0));
    assert!(next.claim_load(1));
    drop(rank);
    assert_eq!(next.replace_idle(1, worker()), Err(Refusal::Draining));
    next.member_ready(1, true);
    assert!(!next.claim_load(1));
    let request = next.rank(request(), ROOT_WINDOW).unwrap();
    assert!(next.claim_load(1));
    next.replace_idle(1, worker()).unwrap();
    let (index, _grant) = next.wait_ranked(&request).await.unwrap();
    assert_eq!(index, 1);
    assert_eq!(next.queued(), 0);
}
