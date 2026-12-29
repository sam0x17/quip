use super::*;

fn price(routes: &ManagedInference, model: &str, tokens: u64) -> (ChildLoad, Option<u16>) {
    routes
        .child_load_priced(model, Some((SessionId::new(), tokens)))
        .unwrap()
}

fn request() -> Request {
    let session = SessionId::new();
    Request {
        root: session,
        session,
        copy: 0,
        tokens: 8_192,
        exclusive: false,
    }
}

#[tokio::test]
async fn variable_child_estimate_prices_the_batch_before_and_after_settlement() {
    let routes = routes();
    let room = |tokens| price(&routes, MODEL, tokens).1;
    assert_eq!(room(8_192), Some(2));
    assert_eq!(room(65_536), Some(1));
    assert_eq!(room(0), None);
    assert_eq!(room(65_537), None);
    assert_eq!(routes.child_load_priced(MODEL, None).unwrap().1, None);

    let first = routes.route_model(SessionId::new(), MODEL).unwrap();
    assert_eq!(room(8_192), None);
    let lease = enter(&first).await;
    assert_eq!(room(8_192), Some(0));
    let pool = first.gate.pool().unwrap();
    pool.settle(4_096, 4_032).unwrap().await.unwrap();
    let (load, now) = price(&routes, MODEL, 8_192);
    assert_eq!(now, Some(1));
    assert_eq!((load.running, load.waiting), (1, 0));
    assert_eq!(load.pool_tokens, None);
    assert_eq!(
        load.request_plan(),
        Some(quip_types::RequestPlan::Limit { requests: 2 })
    );
    assert_eq!(room(65_536), Some(0));
    drop((lease, first));
    assert_eq!(room(8_192), Some(2));
}

#[tokio::test]
async fn variable_child_estimate_respects_each_alias_and_lingering_residency() {
    let routes = two_aliases();
    let room = |model| price(&routes, model, 8_192).1;
    assert_eq!(room(MODEL), Some(2));
    assert_eq!(price(&routes, "second", 32_768).1, Some(1));
    assert_eq!(price(&routes, "second", 32_769).1, None);
    assert!(routes.child_load_priced("missing", None).is_none());

    let second = routes.route_model(SessionId::new(), "second").unwrap();
    let lease = enter(&second).await;
    let (a, available) = price(&routes, MODEL, 8_192);
    assert_eq!((a.chats_at_once, a.running, a.waiting), (2, 0, 0));
    assert_eq!(available, None);
    let (b, available) = price(&routes, "second", 8_192);
    assert_eq!((b.chats_at_once, b.running, b.waiting), (1, 1, 0));
    assert_eq!(available, Some(0));

    // Residency is acquired before the first stream. Even without a
    // dispatch, changing aliases still has to pass the switch gate.
    drop((lease, second));
    assert_eq!(routes.resident().as_deref(), Some("second"));
    assert_eq!(room(MODEL), None);
    assert_eq!(room("second"), Some(1));
}

#[tokio::test]
async fn variable_child_estimate_observes_the_reduced_pressure_limit() {
    let routes = routes();
    let ledger = &routes.checked_pool(MODEL).unwrap().ledger;
    let mut a = ledger.acquire(request()).await.unwrap();
    let mut b = ledger.acquire(request()).await.unwrap();
    a.dispatched();
    b.dispatched();
    b.stream_ended(Some(ErrorKind::MemoryAdmission));
    drop(b);
    let (load, now) = price(&routes, MODEL, 8_192);
    assert_eq!(load.chats_at_once, 1);
    assert_eq!(now, Some(0));
    a.stream_ended(None);
    drop(a);
    assert_eq!(price(&routes, MODEL, 8_192).1, Some(1));
}

#[tokio::test]
async fn variable_child_estimate_never_expires_a_store_or_grants_a_waiter() {
    let (admission, provider) = super::super::super::tests::row_fixture();
    let mut plan = variable_plan(MODEL);
    plan.copies[0].capacity.store_fixed = Duration::ZERO;
    let routes =
        ManagedInference::with_layout(admission, provider, None, None, Some(plan)).unwrap();
    let ledger = &routes.checked_pool(MODEL).unwrap().ledger;
    let mut first = ledger.acquire(request()).await.unwrap();
    first.dispatched();
    let mut next = Box::pin(ledger.acquire(Request {
        exclusive: true,
        ..request()
    }));
    assert!(poll(&mut next).is_pending());
    // The store is already due, but the timer task cannot run until we yield.
    first.finish(8_192);
    for _ in 0..2 {
        assert_eq!(price(&routes, MODEL, 8_192).1, None);
        let seen = ledger.snapshot(&mut Default::default());
        assert_eq!((seen.storing, seen.queued, seen.in_flight), (1, 1, 0));
    }
    assert_eq!(ledger.activity().in_flight, 1);
    drop(next.await.unwrap());
    assert_eq!(price(&routes, MODEL, 8_192).1, Some(2));
}

#[tokio::test]
async fn variable_child_estimate_withholds_room_until_idle_is_confirmed() {
    let routes = routes();
    let ledger = &routes.checked_pool(MODEL).unwrap().ledger;
    let mut row = ledger.acquire(request()).await.unwrap();
    row.dispatched();
    let drain = row.abandon();
    let (load, now) = price(&routes, MODEL, 8_192);
    assert_eq!(load.running, 1);
    assert_eq!(now, None);
    ledger.expire_orphans();
    let (load, now) = price(&routes, MODEL, 8_192);
    assert_eq!(load.request_plan(), None);
    assert_eq!(now, None);
    ledger.confirm_idle(drain);
    assert_eq!(price(&routes, MODEL, 8_192).1, Some(2));
}

#[test]
fn variable_child_estimate_stops_when_the_worker_or_ledger_closes() {
    for close_ledger in [false, true] {
        let routes = routes();
        let gate = routes.checked_pool(MODEL).unwrap();
        assert_eq!(price(&routes, MODEL, 8_192).1, Some(2));
        if close_ledger {
            gate.ledger.close();
        } else {
            gate.admission.0.open.store(false, Ordering::Release);
        }
        let (load, now) = price(&routes, MODEL, 8_192);
        assert_eq!(load.request_plan(), None);
        assert_eq!(now, None);
    }
}

#[tokio::test]
async fn variable_child_estimate_charges_a_store_without_a_waiter_until_writing_ends() {
    let routes = two_aliases();
    let gate = routes.checked_pool(MODEL).unwrap();
    let writer = gate.writer.acquire().await.unwrap();
    let route = routes.route_model(SessionId::new(), MODEL).unwrap();
    let lease = enter(&route).await;
    small(route.gate.pool().unwrap()).await;
    drop((lease, route));
    let (load, now) = price(&routes, MODEL, 8_192);
    assert_eq!((load.running, load.waiting), (1, 0));
    assert_eq!(now, Some(1));
    assert_eq!(price(&routes, "second", 8_192).1, None);

    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.ledger.snapshot(&mut Default::default()).storing != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(price(&routes, MODEL, 8_192).1, Some(2));
}
