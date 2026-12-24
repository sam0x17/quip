use super::*;

#[tokio::test]
async fn unloading_an_orphan_releases_the_engine_without_waiting_for_the_writer() {
    let routes = routes();
    let gate = routes.checked_pool(MODEL).unwrap();
    let route = routes.route_model(SessionId::new(), MODEL).unwrap();
    let lease = enter(&route).await;
    let pool = route.gate.pool().unwrap();
    pool.settle(4_096, 4_032).unwrap().await.unwrap();
    pool.begin(4_096, 4_032).unwrap();
    pool.dispatched().unwrap();
    let writer = gate.writer.acquire().await.unwrap();

    // Dropping the lease enters Row::release. Advance the ledger and
    // acknowledge the unload before the detached task gets its first poll.
    drop(lease);
    assert_eq!(gate.ledger.activity().draining, 1);
    assert!(gate.admission.0.transition.try_write().is_err());
    assert!(!gate.ledger.unloaded(0));
    gate.ledger.expire_orphans();
    assert!(gate.ledger.unloaded(0));
    let guard = tokio::time::timeout(Duration::from_secs(2), gate.admission.0.transition.write())
        .await
        .expect("the retired poll still holds the engine");
    assert_eq!(gate.ledger.activity(), Activity::default());
    drop((guard, writer));
}

#[tokio::test]
async fn an_unload_wakes_a_pending_poll_and_rejects_a_stale_writer_claim() {
    let routes = routes();
    let ledger = &routes.checked_pool(MODEL).unwrap().ledger;
    let session = SessionId::new();
    let request = Request {
        session,
        root: session,
        copy: 0,
        tokens: 8_192,
        exclusive: false,
    };
    let mut first = ledger.acquire(request).await.unwrap();
    first.dispatched();
    let old = first.abandon();
    let mut released = std::pin::pin!(ledger.drain_removed(old));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(released.as_mut().poll(&mut cx).is_pending());
    ledger.expire_orphans();
    assert!(released.as_mut().poll(&mut cx).is_pending());
    assert!(ledger.unloaded(0));

    let mut second = ledger.acquire(request).await.unwrap();
    second.dispatched();
    let fresh = second.abandon();
    assert_eq!(fresh.slot, old.slot);
    assert!(released.as_mut().poll(&mut cx).is_ready());
    assert!(!ledger.drain_writing(old));
    assert_eq!(ledger.drains(), [fresh]);
    assert!(ledger.drain_writing(fresh));
    assert!(!ledger.drain_writing(fresh));
    ledger.confirm_idle(old);
    assert_eq!(ledger.activity().storing, 1);
    ledger.confirm_idle(fresh);
    assert_eq!(ledger.activity(), Activity::default());
}
