//! A chat that needs both cards keeps its full window and its place,
//! while smaller requests use the card that can actually load.
use super::*;

async fn pending<T>(future: &mut (impl Future<Output = T> + Unpin)) {
    tokio::select! {
        biased;
        _ = future => panic!("request unexpectedly ready"),
        () = std::future::ready(()) => {}
    }
}

// Mirror the executor's pre-send waits. A ticket survives until routing
// the same session again, with no inference lease held across the swap.
async fn admitted(routes: &EngineRoutes, window: u64) -> InferenceRoute {
    let session = SessionId::new();
    let mut priority = None;
    loop {
        let route = routes
            .route_model(session, None, false, PRIMARY, Some(window))
            .await
            .unwrap();
        drop(priority.take());
        assert_eq!(route.context_tokens, Some(window));
        let gate = route.gate.as_ref().unwrap();
        let lease = gate.acquire().unwrap();
        let send = async {
            let _permit = route.permit.acquire().await.unwrap();
            gate.check_dispatch().await
        };
        priority = tokio::select! {
            biased;
            ticket = gate.reroute() => Some(ticket),
            result = send => match result {
                Ok(()) => None,
                Err(reason) => Some(gate.reassign_before_send().expect(&reason)),
            }
        };
        assert!(!route.revoked.is_cancelled());
        drop(lease);
        if priority.is_none() {
            assert_eq!(routes.resident().as_deref(), Some(PRIMARY));
            return route;
        }
    }
}

pub(super) async fn exercise(
    controller: &mut EngineController,
    paths: &RuntimePaths,
    pressure: &Pressure,
    case: Demand,
) {
    let routes = controller.routes().unwrap();
    let mut watcher = controller.gpu_watch().unwrap();
    let mut large = Box::pin(admitted(&routes, LARGE));
    if case == Demand::LargeFirst {
        // Require a real wait in the fixture loader before the first
        // small chat arrives. Granting context alone is insufficient.
        while controller.process().unwrap().gpu_wait().is_none() {
            tokio::select! {
                _ = &mut large => panic!("split loaded on an occupied device"),
                () = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    } else {
        let mut first = Box::pin(admitted(&routes, SMALL));
        pending(&mut first).await;
        assert!(matches!(
            swap(controller, paths).await,
            SwapEnd::WindowChanged
        ));
        let first = first.await;
        let held = first.permit.acquire().await.unwrap();
        let mut cancelled = Box::pin(admitted(&routes, LARGE));
        pending(&mut cancelled).await;
        pending(&mut large).await;
        drop(cancelled);
        assert_eq!(routes.swap_check(), SwapCheck::None);
        assert!(!first.revoked.is_cancelled());
        drop(held);
    }

    // Drive admission and the inventory watcher together as the server
    // does, without releasing the foreign job or withdrawing the large chat.
    let mut small = Box::pin(admitted(&routes, SMALL));
    if case == Demand::LargeFirst {
        pending(&mut small).await;
        controller.observe_gpu_wait();
        watcher.changed().await;
        watcher.finish_read_during_assignment().await;
    }
    let active = timeout(Duration::from_secs(10), async {
        loop {
            controller.observe_gpu_wait();
            tokio::select! {
                biased;
                _ = &mut large => panic!("large chat dispatched before capacity returned"),
                ready = &mut small => break ready,
                () = watcher.changed() => {}
                () = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
            if routes.swap_check() == SwapCheck::Due {
                assert!(matches!(
                    swap(controller, paths).await,
                    SwapEnd::WindowChanged
                ));
            }
        }
    })
    .await
    .expect("the free card must keep serving small chats");
    assert_eq!(active.context_limit, Some(SMALL));
    let held = active.permit.acquire().await.unwrap();
    pending(&mut large).await;
    assert_eq!(routes.swap_check(), SwapCheck::None);

    // One active small chat plus the parked large request must suffice
    // to notice recovery. Do not ask for another route to trigger it.
    pressure.foreign.store(false, Ordering::SeqCst);
    timeout(Duration::from_secs(8), async {
        while routes.swap_check() == SwapCheck::None {
            tokio::select! {
                _ = &mut large => panic!("restored during an active answer"),
                () = watcher.changed() => {}
            }
        }
    })
    .await
    .expect("a parked chat must recover when the other GPU becomes free");
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    assert!(!active.revoked.is_cancelled());
    drop(held);
    drop(active);
    assert!(matches!(
        swap(controller, paths).await,
        SwapEnd::WindowChanged
    ));

    // Poll a new arrival first to prove the earlier ticket still wins.
    let mut later =
        Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, Some(LARGE)));
    pending(&mut later).await;
    let full = large.await;
    assert_eq!(full.context_limit, Some(LARGE));
    drop(full);
    assert_eq!(later.await.unwrap().context_tokens, Some(LARGE));
}

#[tokio::test]
async fn a_waiting_split_yields_to_a_later_small_chat_until_both_cards_are_free() {
    timeout(Duration::from_secs(30), switches(Demand::LargeFirst))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_busy_split_cannot_displace_the_small_worker_or_lose_a_parked_ticket() {
    timeout(Duration::from_secs(30), switches(Demand::SmallFirst))
        .await
        .unwrap();
}

pub(super) async fn parked(
    controller: &mut EngineController,
    paths: &RuntimePaths,
    pressure: &Pressure,
    case: Demand,
) {
    let routes = controller.routes().unwrap();
    let mut first = Box::pin(admitted(&routes, SMALL));
    pending(&mut first).await;
    assert!(matches!(
        swap(controller, paths).await,
        SwapEnd::WindowChanged
    ));
    drop(first.await);
    let mut waiting = Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, None));
    pending(&mut waiting).await;
    assert_eq!(routes.requested_activity().0, (0, 1));
    assert_eq!(routes.swap_check(), SwapCheck::None);
    let error = controller
        .command(paths, EngineCommand::Stop { force: false })
        .await
        .unwrap_err();
    assert_eq!(error.code, quip_types::ErrorCode::Busy);
    if case == Demand::StopParked {
        controller
            .command(paths, EngineCommand::Stop { force: true })
            .await
            .unwrap();
        assert!(waiting.await.is_none());
    } else {
        // The optional placement read can fail independently of the
        // loader. Restore its admission checks even with no active chats.
        pressure.unreadable.store(true, Ordering::SeqCst);
        let mut watch = controller.gpu_watch().unwrap();
        watch.changed().await;
        watch.changed().await;
        assert!(matches!(
            swap(controller, paths).await,
            SwapEnd::WindowChanged
        ));
        let full = waiting.await.unwrap();
        assert_eq!(full.context_tokens, Some(LARGE));
        dispatch(&full, &routes).await;
        drop(full);
        controller
            .command(paths, EngineCommand::Stop { force: true })
            .await
            .unwrap();
    }
    assert_eq!(routes.requested_activity().0, (0, 0));
}

#[tokio::test]
async fn a_parked_chat_survives_a_failed_pressure_read_after_the_last_small_chat_exits() {
    timeout(Duration::from_secs(25), switches(Demand::Unreadable))
        .await
        .unwrap();
}

#[tokio::test]
async fn only_a_forced_stop_can_revoke_a_parked_chat() {
    timeout(Duration::from_secs(25), switches(Demand::StopParked))
        .await
        .unwrap();
}
