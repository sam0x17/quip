use super::*;

#[tokio::test]
async fn a_late_provider_check_cannot_send_on_a_reassigned_slot() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let a = route(&routes).await;
    let first = admit(&a).await;
    let b = route(&routes).await;
    let sibling = admit(&b).await;
    let c = route(&routes).await;
    let mut grant = Box::pin(admit(&c));
    tokio::select! {
        _ = &mut grant => panic!("both slots are still reserved"),
        () = eventually("third request in queue", || worker.ledger().activity().queued == 1) => {}
    }

    // Let the provider take A's preparation, then pause its last GPU check.
    pool(&a).begin(128, 64).unwrap();
    harness.fake.with(|s| s.gpu.foreign = python(600));
    let mut stale = Box::pin(a.provider.complete(chat(A)));
    tokio::select! {
        result = &mut stale => panic!("expected a compute wait, got {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    assert!(gate.loader.wait_status().is_some());

    // B retains its slot. Dropping A grants its slot to C synchronously,
    // even though C's own GPU check must wait for A to release the mutex.
    drop(first);
    let activity = worker.ledger().activity();
    assert_eq!((activity.queued, activity.in_flight), (0, 2));
    assert!(worker.ledger().admission_status().0);
    harness.fake.with(|s| s.gpu.foreign.clear());
    harness.clock.advance(timing().gpu_poll);
    let error = timeout(Duration::from_secs(5), stale)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Backend);
    assert_eq!(error.message, "llama.cpp slot unavailable");
    assert!(harness.fake.with(|s| s.chats.is_empty()));

    let replacement = timeout(Duration::from_secs(5), grant).await.unwrap();
    pool(&c).begin(128, 64).unwrap();
    let answer = c.provider.complete(chat(C)).await.unwrap();
    pool(&c).end(None);
    assert!(answer.text.contains("222222222"));
    harness.fake.with(|s| {
        assert_eq!(s.chat_markers, ["222222222"]);
        assert_eq!(s.chat_slots, [Some(1)]);
    });
    drop((replacement, sibling, c, b, a));
    assert!(worker.ledger().activity().drained());
    assert!(worker.ledger().drains().is_empty());
    assert!(routes.is_idle());
}

#[tokio::test]
async fn a_queued_request_checks_each_gpu_again_after_grant_and_at_send() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let first = admit(&a).await;
    let b = route(&routes).await;
    let _sibling = admit(&b).await;
    let c = route(&routes).await;
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let waiting = c.gate.as_ref().unwrap();
    let _lease = waiting.acquire().unwrap();
    let mut grant = waiting.check_dispatch();
    tokio::select! {
        result = &mut grant => panic!("expected a slot wait, got {result:?}"),
        () = eventually("third request in queue", || worker.ledger().activity().queued == 1) => {}
    }
    harness.fake.with(|s| {
        let gpu = &mut s.more_gpus[0];
        gpu.worker_mib = Some(gpu.idle_free_mib - 1_087);
    });
    drop(first);
    tokio::select! {
        result = &mut grant => panic!("expected a memory wait, got {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    assert!(gate.loader.wait_status().unwrap().contains("1,087 MiB"));
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    harness
        .fake
        .with(|s| s.more_gpus[0].worker_mib = Some(WORKER_MIB));
    harness.clock.advance(timing().gpu_poll);
    timeout(Duration::from_secs(5), grant)
        .await
        .unwrap()
        .unwrap();
    assert!(gate.loader.wait_status().is_none());

    pool(&c).begin(128, 64).unwrap();
    harness.fake.with(|s| s.gpu.foreign = python(600));
    let mut send = Box::pin(c.provider.complete(chat(C)));
    tokio::select! {
        result = &mut send => panic!("expected a compute wait, got {result:?}"),
        () = harness.clock.slept(2) => {}
    }
    assert!(gate.loader.wait_status().is_some());
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    harness.fake.with(|s| s.gpu.foreign.clear());
    harness.clock.advance(timing().gpu_poll);
    timeout(Duration::from_secs(5), send)
        .await
        .unwrap()
        .unwrap();
    pool(&c).end(None);
    assert!(gate.loader.wait_status().is_none());
    assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["222222222"]);
    assert_eq!(harness.fake.unload_requests(), 0);
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn retirement_can_retry_only_a_preparation_refused_before_dispatch() {
    for prepared in [false, true] {
        let harness = loaded().await;
        let gate = Arc::new(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let active = route(&routes).await;
        let lease = admit(&active).await;
        pool(&active).begin(128, 64).unwrap();
        let stream = active.provider.stream(chat(A)).await.unwrap();
        let next = route(&routes).await;
        let _held = admit(&next).await;
        let waiting = next.gate.as_ref().unwrap();
        if prepared {
            pool(&next).begin(128, 64).unwrap();
        }
        assert!(waiting.reassign_refused().is_none());
        drop((stream, lease));
        assert!(active.gate.as_ref().unwrap().reassign_refused().is_none());
        // The retirement signal alone never proves the outcome.
        assert!(waiting.reassign_refused().is_none());
        if prepared {
            assert!(next.provider.complete(chat(B)).await.is_err());
        } else {
            assert!(pool(&next).begin(128, 64).is_err());
        }
        assert!(waiting.reassign_refused().is_some());
        assert!(waiting.reassign_refused().is_none());
        assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["123456789"]);
    }
}

#[tokio::test]
async fn a_sent_sibling_cannot_claim_a_refusal_when_the_router_retires() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let lease = admit(&a).await;
    pool(&a).begin(128, 64).unwrap();
    let first = a.provider.stream(chat(A)).await.unwrap();
    let b = route(&routes).await;
    let _held = admit(&b).await;
    pool(&b).begin(128, 64).unwrap();
    let second = b.provider.stream(chat(B)).await.unwrap();
    drop((first, lease));
    drop(second);
    let gate = b.gate.as_ref().unwrap();
    assert!(gate.reassign_refused().is_none());
    assert!(gate.reassign_before_send().is_none());
    assert_eq!(harness.fake.with(|s| s.chats.len()), 2);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_probe_yields_the_controller_to_a_turn_waiting_for_a_replacement() {
    use quip_types::CapacityStart;
    for policy in [
        CapacityStart::Idle,
        CapacityStart::TurnBoundary,
        CapacityStart::RequestBoundary,
    ] {
        let harness = loaded().await;
        let gate = Arc::new(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let a = route(&routes).await;
        let lease = admit(&a).await;
        pool(&a).begin(128, 64).unwrap();
        let stream = a.provider.stream(chat(A)).await.unwrap();
        drop((stream, lease, a));
        let (inference, capacity) = generation(&gate, &harness.fake);
        EngineRoutes::check_retiring_probe(inference, capacity, policy).await;
        assert_eq!(harness.fake.load_requests(), 1);
    }
}

#[tokio::test]
async fn sustained_shortage_or_cancellation_releases_an_unsent_grant() {
    for at_send in [false, true] {
        for cancel in [false, true] {
            let harness = loaded().await;
            let gate = Arc::new(harness.gate);
            let routes = controller(&gate, &harness.fake);
            let worker = FixedSlots::bind(gate.clone()).await.unwrap();
            let next = route(&routes).await;
            let lease = if at_send {
                let lease = admit(&next).await;
                pool(&next).begin(128, 64).unwrap();
                Some(lease)
            } else {
                None
            };
            harness.fake.with(|s| {
                let gpu = &mut s.more_gpus[0];
                gpu.worker_mib = Some(gpu.idle_free_mib - 1_087);
            });
            let mut waiting = Box::pin(async {
                if at_send {
                    next.provider
                        .complete(chat(C))
                        .await
                        .err()
                        .map(|err| err.to_string())
                } else {
                    worker
                        .reserve(request())
                        .await
                        .err()
                        .map(|err| err.to_string())
                }
            });
            for tick in 1..LOW_RESERVE_READINGS {
                tokio::select! {
                    result = &mut waiting => panic!("expected reserve wait, got {result:?}"),
                    () = harness.clock.slept(usize::from(tick)) => {}
                }
                assert!(gate.loader.wait_status().unwrap().contains("1,087 MiB"));
                assert_eq!(worker.ledger().activity().in_flight, 1);
                if cancel {
                    break;
                }
                harness.clock.advance(timing().gpu_poll);
            }
            if !cancel {
                let error = timeout(Duration::from_secs(5), &mut waiting)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(error.contains("1,087 MiB"), "{error}");
            }
            drop((waiting, lease));
            assert!(worker.ledger().activity().drained());
            assert!(gate.loader.wait_status().is_none());
            assert!(harness.fake.with(|s| s.chats.is_empty()));
            harness
                .fake
                .with(|s| s.more_gpus[0].worker_mib = Some(WORKER_MIB));
            let _next = timeout(Duration::from_secs(5), worker.reserve(request()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(harness.fake.load_requests(), 1);
            assert_eq!(harness.fake.unload_requests(), 0);
        }
    }
}

#[tokio::test]
async fn returning_chats_keep_their_slots_after_the_lease_ends() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let (a, b, c) = (SessionId::new(), SessionId::new(), SessionId::new());
    for (session, marker) in [(a, A), (b, B), (b, B), (a, A), (c, C)] {
        let turn = route_for(&routes, session, Some(RunId::new())).await;
        let _lease = admit(&turn).await;
        pool(&turn).begin(128, 64).unwrap();
        turn.provider.complete(chat(marker)).await.unwrap();
        pool(&turn).end(None);
    }
    // A cold root takes the highest empty slot. B leaves A's prefix
    // alone. Both return to their own slots. C replaces the older B.
    assert_eq!(
        harness.fake.with(|s| s.chat_slots.clone()),
        [Some(1), Some(0), Some(0), Some(1), Some(0)]
    );
    assert!(routes.is_idle());
}

#[tokio::test]
async fn a_confirmed_empty_prefix_changes_the_next_slot_choice() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let first = SessionId::new();
    for (session, marker) in [(first, A), (SessionId::new(), B)] {
        let turn = route_for(&routes, session, None).await;
        let _lease = admit(&turn).await;
        pool(&turn).begin(128, 64).unwrap();
        turn.provider.complete(chat(marker)).await.unwrap();
        pool(&turn).end(None);
    }
    // Slot 1 was used first. A fresh reading confirms it still has a
    // prefix, while slot 0 has been purged.
    harness.fake.with(|state| {
        state.slots[0]["n_prompt_tokens"] = json!(0);
        state.slots[1]["n_prompt_tokens"] = json!(128);
    });
    let third = route(&routes).await;
    let lease = admit(&third).await;
    pool(&third).begin(128, 64).unwrap();
    third.provider.complete(chat(C)).await.unwrap();
    pool(&third).end(None);
    assert_eq!(
        harness.fake.with(|s| s.chat_slots.clone()),
        [Some(1), Some(0), Some(0)]
    );
    drop((lease, third));
    assert!(routes.is_idle());
}
