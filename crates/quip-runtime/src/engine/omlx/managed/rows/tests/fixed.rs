use super::*;

fn fixed() -> ManagedInference {
    let (admission, provider) = super::super::super::tests::row_fixture();
    let rows = (Rows::new(2, 65_536).unwrap(), Duration::from_millis(10), 1);
    ManagedInference::new(admission, provider, None, Some(rows)).unwrap()
}

fn finish_chunk(pool: &dyn PoolAdmission) {
    assert!(pool.settle(1_024, 4_096).is_none());
    pool.begin(1_024, 4_096).unwrap();
    pool.dispatched().unwrap();
    pool.end(None);
}

async fn drained(gate: &StoreGate) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.ledger.activity() != Activity::default() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(gate.admission.0.transition.try_write().is_ok());
}

#[tokio::test]
async fn a_busy_mac_plan_shows_the_fixed_row_size_without_counting_free_slots() {
    let routes = fixed();
    let route = routes.route_model(SessionId::new(), MODEL).unwrap();
    let _lease = enter(&route).await;
    let load = routes.child_load(MODEL).unwrap();
    assert_eq!(load.running, 1);
    assert_eq!(
        load.request_plan(),
        Some(quip_types::RequestPlan::Fixed {
            requests: 2,
            tokens: 65_536
        })
    );
}

#[tokio::test]
async fn cancellation_before_or_during_the_fixed_hold_keeps_the_last_store() {
    for stage in 0..3 {
        let routes = fixed();
        let gate = routes.checked_pool(MODEL).unwrap();
        let route = routes.route_model(SessionId::new(), MODEL).unwrap();
        let lease = enter(&route).await;
        let pool = route.gate.pool().unwrap();
        finish_chunk(pool);
        let writer = (stage == 1).then(|| gate.writer.try_acquire().unwrap());
        let mut next = pool.settle(8_192, 4_096).unwrap();
        if stage > 0 {
            assert!(poll(&mut next).is_pending());
            assert_eq!(gate.writer.available_permits(), 0);
        }
        assert!(pool.begin(8_192, 4_096).is_err());
        assert!(pool.dispatched().is_err());
        assert_eq!(gate.ledger.activity().in_flight, 1);
        drop((next, lease));
        assert_eq!(gate.ledger.activity().storing, 1);
        assert!(gate.admission.0.transition.try_write().is_err());
        drop(writer);
        let start = tokio::time::Instant::now();
        drained(gate).await;
        assert!(start.elapsed() >= gate.hold);
    }
}

#[tokio::test]
async fn rebuilding_after_a_fixed_hold_releases_the_row_without_a_second_write() {
    let routes = fixed();
    let gate = routes.checked_pool(MODEL).unwrap();
    let route = routes.route_model(SessionId::new(), MODEL).unwrap();
    let lease = enter(&route).await;
    let pool = route.gate.pool().unwrap();
    finish_chunk(pool);
    assert!(pool.begin(8_192, 4_096).is_err());
    let writer = gate.writer.acquire().await.unwrap();
    let mut next = pool.settle(8_192, 4_096).unwrap();
    assert!(poll(&mut next).is_pending());
    drop(writer);
    next.await.unwrap();
    let _writer = gate.writer.try_acquire().unwrap();
    assert_eq!(gate.ledger.activity().in_flight, 1);
    assert!(pool.begin(8_192, 4_097).is_err());
    assert!(pool.dispatched().is_err());
    // An edit detected on the executor's post-settlement check discards
    // the route without preparing or dispatching the obsolete reply.
    drop(lease);
    assert_eq!(gate.ledger.activity(), Activity::default());
    assert!(gate.admission.0.transition.try_write().is_ok());
    assert!(pool.dispatched().is_err());
}

#[tokio::test]
async fn a_stale_fixed_hold_cannot_clear_the_store_on_a_new_lease() {
    let routes = fixed();
    let gate = routes.checked_pool(MODEL).unwrap();
    let route = routes.route_model(SessionId::new(), MODEL).unwrap();
    let lease = enter(&route).await;
    let pool = route.gate.pool().unwrap();
    finish_chunk(pool);
    let writer = gate.writer.acquire().await.unwrap();
    let mut next = pool.settle(8_192, 4_096).unwrap();
    assert!(poll(&mut next).is_pending());
    drop(lease);
    let replacement = enter(&route).await;
    finish_chunk(pool);
    drop(writer);
    assert!(next.await.is_err());
    assert!(pool.begin(8_192, 4_096).is_err());
    drop(replacement);
    drained(gate).await;
}

#[tokio::test]
async fn a_fixed_hold_cannot_prepare_after_ledger_closure() {
    let routes = fixed();
    let gate = routes.checked_pool(MODEL).unwrap();
    let route = routes.route_model(SessionId::new(), MODEL).unwrap();
    let lease = enter(&route).await;
    let pool = route.gate.pool().unwrap();
    finish_chunk(pool);
    let writer = gate.writer.acquire().await.unwrap();
    let mut next = pool.settle(8_192, 4_096).unwrap();
    assert!(poll(&mut next).is_pending());
    assert!(pool.settle(8_192, 4_096).unwrap().await.is_err());
    assert_eq!(routes.checked_sequences(MODEL), Some(2));
    gate.ledger.close();
    assert_eq!(routes.checked_sequences(MODEL), Some(1));
    assert!(routes.child_load(MODEL).is_none());
    assert!(routes.pool_status(MODEL).is_none());
    drop(writer);
    assert!(next.await.is_err());
    assert!(pool.begin(8_192, 4_096).is_err());
    assert!(pool.dispatched().is_err());
    drop(lease);
    assert_eq!(gate.ledger.activity().storing, 1);
    drained(gate).await;
}

#[tokio::test]
async fn a_closed_fixed_generation_refuses_a_prepared_send() {
    let routes = fixed();
    let gate = routes.checked_pool(MODEL).unwrap();
    let route = routes.route_model(SessionId::new(), MODEL).unwrap();
    let lease = enter(&route).await;
    let pool = route.gate.pool().unwrap();
    assert_eq!(pool.child_room(1), Some((1, 2)));
    assert_eq!(pool.child_room(65_537), None);
    pool.begin(1_024, 4_096).unwrap();
    gate.admission.0.open.store(false, Ordering::Release);
    assert_eq!(pool.child_room(1), None);
    assert!(pool.dispatched().is_err());
    drop(lease);
    assert_eq!(gate.ledger.activity(), Activity::default());
}

#[tokio::test]
async fn fixed_provider_has_no_writer_wait_after_preparation() {
    use quip_models::{CompletionRequest, RequestMessage};

    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("fixed-rows"), []).unwrap();
    let mut engine = crate::engine::omlx::tests::start_mock(root.path())
        .await
        .unwrap();
    let admission = engine.admission();
    let first = admission.try_acquire(0).unwrap();
    let provider = OpenAiProvider::new(
        first.endpoint_config().unwrap(),
        ProviderProfile::qwen_omlx(first.alias()),
        StreamLimits::default(),
    )
    .unwrap();
    drop(first);
    let rows = (
        Rows::new(2, 65_536).unwrap(),
        Duration::from_millis(1),
        engine.pid(),
    );
    let routes = ManagedInference::new(admission, provider, None, Some(rows)).unwrap();
    let gate = routes.checked_pool(MODEL).unwrap();
    for private in [false, true] {
        let route = routes.route_model(SessionId::new(), MODEL).unwrap();
        let lease = enter(&route).await;
        let pool = route.gate.pool().unwrap();
        let provider = if private {
            route.provider.without_cache_store()
        } else {
            route.provider
        };
        for chunk in 0..2 {
            let mut writer = gate.writer.try_acquire().unwrap();
            let wait = pool.settle(1_024, 4_096);
            assert_eq!(wait.is_some(), chunk == 1 && !private);
            if let Some(mut wait) = wait {
                assert!(poll(&mut wait).is_pending());
                drop(writer);
                wait.await.unwrap();
                writer = gate.writer.try_acquire().unwrap();
            }
            // A sibling can take the writer after settlement, even before
            // the provider encodes the request. This send must still finish.
            pool.begin(1_024, 4_096).unwrap();
            let request = CompletionRequest {
                messages: vec![RequestMessage::user("Next")],
                max_output_tokens: Some(4_096),
                ..Default::default()
            };
            let mut error = tokio::time::timeout(Duration::from_secs(2), provider.stream(request))
                .await
                .expect("the provider waited for the writer after preparation")
                .unwrap_err();
            assert_eq!(error.status, Some(503));
            pool.end(Some(&mut error));
            drop(writer);
        }
        drop(lease);
        assert_eq!(gate.ledger.activity().storing, 1);
        drained(gate).await;
    }
    engine.stop(false).await.unwrap();
}
