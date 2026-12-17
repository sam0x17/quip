use super::*;
use quip_agent::executor::{RouteTurn, Routing};

fn launch(group: Arc<Group>, server: &Server) -> EngineRoutes {
    let config = execution(&server.3, &server.0);
    EngineRoutes::launched(
        ManagedInference::independent(group),
        Arc::new(GenerationCapacity::new(&config)),
    )
}

#[tokio::test]
async fn real_routing_preserves_large_windows_and_cancels_queued_demand() {
    let (group, held) = pair().await;
    let group = Arc::new(group);
    let routes = launch(group.clone(), &held[0]);
    assert!(matches!(
        routes
            .routing(SessionId::new(), None, false, MODEL, Some(262_144))
            .await,
        Routing::Blocked(_)
    ));
    assert_eq!(group.queued(), 0);
    let first = RunId::new();
    let second = RunId::new();
    let one = route_for(&routes, SessionId::new(), Some(first)).await;
    assert_eq!(one.context_tokens, Some(u64::from(SLOT)));
    let lease1 = admit(&one).await;
    let two = route_for(&routes, SessionId::new(), Some(second)).await;
    let lease2 = admit(&two).await;
    let mut third = Box::pin(route(&routes));
    assert!(
        timeout(Duration::from_millis(25), &mut third)
            .await
            .is_err()
    );
    assert_eq!(group.queued(), 1);
    let (counts, placements) = routes.requested_activity();
    assert_eq!(counts, (2, 1));
    for (run, slot) in [(first, 1), (second, 0)] {
        assert!(
            placements
                .iter()
                .any(|row| row.run == run && row.admitted && row.slot == Some(slot))
        );
    }
    drop(third);
    assert_eq!(group.queued(), 0);
    assert_eq!(routes.requested_activity().0, (2, 0));
    pool(&one).begin(128, 64).unwrap();
    pool(&two).begin(128, 64).unwrap();
    let (a, b) = tokio::join!(
        one.provider.complete(chat(A)),
        two.provider.complete(chat(B))
    );
    assert!(a.unwrap().text.contains("123456789"));
    assert!(b.unwrap().text.contains("987654321"));
    pool(&one).end(None);
    pool(&two).end(None);
    drop((one, two, lease1, lease2));
    assert_eq!(routes.requested_activity().0, (0, 0));
    for (index, marker) in [(1, "123456789"), (0, "987654321")] {
        held[index].0.with(|s| assert_eq!(s.chat_markers, [marker]));
    }
}

#[tokio::test]
async fn withdrawal_wakes_the_worker_queue_and_fences_prepared_sends() {
    let (group, held) = pair().await;
    let group = Arc::new(group);
    let routes = launch(group.clone(), &held[0]);
    let one = route(&routes).await;
    let lease = admit(&one).await;
    pool(&one).begin(128, 64).unwrap();
    let two = route(&routes).await;
    let mut third = Box::pin(routes.routing(SessionId::new(), None, false, MODEL, None));
    assert!(
        timeout(Duration::from_millis(25), &mut third)
            .await
            .is_err()
    );
    routes.stopped();
    assert!(matches!(
        timeout(Duration::from_secs(2), third).await.unwrap(),
        Routing::Blocked(_)
    ));
    assert!(one.revoked.is_cancelled());
    assert!(one.provider.complete(chat(A)).await.is_err());
    assert!(
        held.iter()
            .all(|server| server.0.with(|s| s.chats.is_empty()))
    );
    drop((one, two, lease));
    assert_eq!(group.queued(), 0);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_refused_turn_reclaims_its_place_without_a_second_read_of_the_proof() {
    for (prepared, park) in [(false, false), (true, false), (false, true), (true, true)] {
        let (group, held) = pair().await;
        let group = Arc::new(group);
        let routes = launch(group.clone(), &held[0]);
        let session = SessionId::new();
        let run = RunId::new();
        let turn = RouteTurn::new(session, false);
        let enter = || routes.routing_turn(session, Some(run), false, MODEL, None, turn.clone());
        let Routing::Ready(original) = enter().await else {
            panic!("first route")
        };
        let gate = original.gate.as_ref().unwrap();
        let lease = gate.acquire().unwrap();
        pool(&original).prepare(session, false);
        if prepared {
            gate.check_dispatch().await.unwrap();
            pool(&original).begin(128, 64).unwrap();
        }
        let peer = route(&routes).await;
        let other = admit(&peer).await;
        let mut newcomer = Box::pin(route(&routes));
        assert!(
            timeout(Duration::from_millis(25), &mut newcomer)
                .await
                .is_err()
        );
        let fixed = FixedPool::new(&held[1].3).unwrap();
        fixed.recover_on_failure(Arc::default());
        held[1].3.slots.failed_check();
        let ticket = if prepared {
            assert!(gate.reassign_before_send().is_none());
            assert!(gate.reassign_refused().is_none());
            assert!(original.provider.complete(chat(A)).await.is_err());
            gate.reassign_refused()
        } else {
            assert!(gate.check_dispatch().await.is_err());
            gate.reassign_before_send()
        }
        .unwrap();
        assert!(gate.reassign_before_send().is_none());
        assert!(gate.reassign_refused().is_none());
        drop((lease, original));
        assert_eq!(group.queued(), 2);
        if park {
            turn.park();
            turn.park();
            assert_eq!(group.queued(), 1);
            drop((peer, other));
            let admitted = timeout(Duration::from_secs(2), newcomer).await.unwrap();
            let active = admit(&admitted).await;
            assert_eq!(group.queued(), 0);
            if prepared {
                drop(ticket);
                drop((active, admitted));
                assert_eq!(group.queued(), 0);
                continue;
            }
            newcomer = Box::pin(route(&routes));
            assert!(
                timeout(Duration::from_millis(25), &mut newcomer)
                    .await
                    .is_err()
            );
            let mut resume = Box::pin(enter());
            assert!(
                timeout(Duration::from_millis(25), &mut resume)
                    .await
                    .is_err()
            );
            assert_eq!(group.queued(), 2);
            drop((active, admitted));
            assert!(
                timeout(Duration::from_millis(25), &mut newcomer)
                    .await
                    .is_err()
            );
            let Routing::Ready(retried) = timeout(Duration::from_secs(2), resume).await.unwrap()
            else {
                panic!("settings retry")
            };
            drop((ticket, retried));
            drop(timeout(Duration::from_secs(2), newcomer).await.unwrap());
            assert_eq!(group.queued(), 0);
            continue;
        }
        drop((peer, other));
        assert!(
            timeout(Duration::from_millis(25), &mut newcomer)
                .await
                .is_err()
        );
        let Routing::Ready(retried) = timeout(Duration::from_secs(2), enter()).await.unwrap()
        else {
            panic!("retry")
        };
        drop(ticket);
        pool(&retried).prepare(session, false);
        let lease = admit(&retried).await;
        pool(&retried).begin(128, 64).unwrap();
        retried.provider.complete(chat(A)).await.unwrap();
        pool(&retried).end(None);
        drop((retried, lease));
        drop(timeout(Duration::from_secs(2), newcomer).await.unwrap());
        held[0]
            .0
            .with(|s| assert_eq!(s.chat_markers, ["123456789"]));
        held[1].0.with(|s| assert!(s.chat_markers.is_empty()));
        assert_eq!(group.queued(), 0);
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn idle_unload_after_assignment_redirects_before_the_monitor_wakes() {
    let (group, held) = pair().await;
    let group = Arc::new(group);
    let routes = launch(group.clone(), &held[0]);
    let fixed = FixedPool::new(&held[1].3).unwrap();
    fixed.recover_on_failure(Arc::default());
    let original = route(&routes).await;
    let gate = original.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    held[1].3.slots.unloaded();
    assert!(fixed.retiring());
    assert!(gate.check_dispatch().await.is_err());
    let ticket = gate.reassign_before_send().unwrap();
    assert_eq!(group.queued(), 1);
    drop((lease, original));
    drop(ticket);
    assert_eq!(group.queued(), 0);
    assert!(
        held.iter()
            .all(|server| server.0.with(|s| s.chats.is_empty()))
    );
}

#[tokio::test]
async fn child_summary_reclaims_a_refused_assignment_and_capacity_retry_gets_a_fresh_grant() {
    let (group, held) = pair().await;
    let group = Arc::new(group);
    let routes = launch(group.clone(), &held[0]);
    let root = SessionId::new();
    let child = SessionId::new();
    let mut pending = None;
    let turn = RouteTurn::for_request(&mut pending, false, root, false);
    let Routing::Ready(one) = routes
        .routing_turn(child, None, false, MODEL, None, turn)
        .await
    else {
        panic!("original grant")
    };
    let gate = one.gate.as_ref().unwrap();
    assert!(gate.needs_fresh_assignment());
    pool(&one).prepare(root, false);
    let lease = gate.acquire().unwrap();
    let first = FixedPool::new(&held[1].3).unwrap();
    first.recover_on_failure(Arc::default());
    held[1].3.slots.failed_check();
    assert!(gate.check_dispatch().await.is_err());
    let priority = gate.reassign_before_send().unwrap();
    drop((lease, one));
    assert_eq!(group.queued(), 1);
    let turn = RouteTurn::for_request(&mut pending, true, root, false);
    let Routing::Ready(two) = timeout(
        Duration::from_secs(2),
        routes.routing_turn(child, None, false, MODEL, None, turn),
    )
    .await
    .unwrap() else {
        panic!("refusal retry")
    };
    drop(priority);
    assert_eq!(group.queued(), 0);
    pool(&two).prepare(root, false);
    let lease = admit(&two).await;
    let prior = pool(&two).retry_position();
    drop((lease, two));
    let turn = RouteTurn::for_request(&mut pending, false, root, true);
    let Routing::Ready(three) = timeout(
        Duration::from_secs(2),
        routes.routing_turn(child, None, false, MODEL, None, turn),
    )
    .await
    .unwrap() else {
        panic!("exclusive retry")
    };
    pool(&three).prepare_retry(root, &prior);
    let lease = admit(&three).await;
    summary(&three).await;
    drop((lease, three));
    assert_eq!(group.queued(), 0);
    held[1].0.with(|s| assert!(s.chats.is_empty()));
    held[0].0.with(|s| assert_eq!(s.chats.len(), 1));
}

#[tokio::test]
async fn lower_health_ceiling_refuses_pending_and_prepared_worker_windows() {
    use crate::capacity::{
        AppliedCapacity, CAPACITY_RECORD_SCHEMA_VERSION, health::CapacityErrorKind,
    };
    for requested in [None, Some(u64::from(SLOT))] {
        let (group, held) = pair().await;
        let group = Arc::new(group);
        let routes = launch(group.clone(), &held[0]);
        routes.health().launched(
            &AppliedCapacity {
                schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
                applied_at_ms: crate::now_ms(),
                backend: "llama.cpp".into(),
                model: MODEL.into(),
                receipt_digest: None,
                context_tokens: u64::from(SLOT),
                instances: 2,
                automatic: true,
                reason: "fixture".into(),
                gpus: vec![],
                models: vec![],
            },
            None,
        );
        let enter = || routes.routing(SessionId::new(), None, false, MODEL, requested);
        let Routing::Ready(first) = enter().await else {
            panic!("first grant")
        };
        let active = admit(&first).await;
        pool(&first).begin(128, 64).unwrap();
        let Routing::Ready(second) = enter().await else {
            panic!("second grant")
        };
        let mut waiting = Box::pin(enter());
        assert!(
            timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        assert_eq!(group.queued(), 1);
        let mut small =
            Box::pin(routes.routing(SessionId::new(), None, false, MODEL, Some(32_768)));
        assert!(
            timeout(Duration::from_millis(20), &mut small)
                .await
                .is_err()
        );
        assert_eq!(group.queued(), 2);
        for _ in 0..2 {
            routes
                .health()
                .capacity_error(65_536, CapacityErrorKind::MemoryAdmission, None);
        }
        let cap = routes.health().cap().unwrap();
        assert!(cap < u64::from(SLOT));
        // Both leases remain unavailable. Neither cancellation of the
        // prepared turn nor a free slot should be needed to wake a waiter.
        let refusal = timeout(Duration::from_secs(2), waiting).await.unwrap();
        for result in [refusal, enter().await] {
            let Routing::Blocked(reason) = result else {
                panic!("an oversized request was granted")
            };
            assert!(reason.contains(&SLOT.to_string()), "{reason}");
        }
        assert!(
            timeout(Duration::from_millis(20), &mut small)
                .await
                .is_err()
        );
        assert_eq!(group.queued(), 1);
        drop(second);
        let Routing::Ready(eligible) = timeout(Duration::from_secs(2), small).await.unwrap() else {
            panic!("the smaller queued window should remain eligible")
        };
        assert_eq!(eligible.context_tokens, Some(32_768));
        assert_eq!(group.queued(), 0);
        assert!(first.provider.complete(chat(A)).await.is_err());
        drop((active, first, eligible));
        assert!(
            held.iter()
                .all(|server| server.0.with(|s| s.chats.is_empty()))
        );
        let Routing::Ready(smaller) = routes
            .routing(SessionId::new(), None, false, MODEL, Some(cap))
            .await
        else {
            panic!("eligible smaller window")
        };
        assert_eq!(smaller.context_tokens, Some(cap));
        let _lease = admit(&smaller).await;
    }
}
