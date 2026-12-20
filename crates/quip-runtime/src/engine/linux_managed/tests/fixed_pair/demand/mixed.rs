//! A chat that needs both cards keeps its full window and its place,
//! while smaller requests use the card that can actually load.
use super::*;

pub(super) async fn pending<T>(future: &mut (impl Future<Output = T> + Unpin)) {
    tokio::select! {
        biased;
        _ = future => panic!("request unexpectedly ready"),
        () = std::future::ready(()) => {}
    }
}

async fn hold_read<T>(
    pressure: &Pressure,
    next: &mut (impl Future<Output = T> + Unpin),
) -> std::sync::mpsc::Sender<()> {
    let (started, read) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    *pressure.after_apps.lock().unwrap() = Some(Box::new(move || {
        started.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(15)).unwrap();
    }));
    pending(next).await;
    timeout(Duration::from_secs(5), read)
        .await
        .unwrap()
        .unwrap();
    release
}

// Mirror the executor's pre-send waits. A ticket survives until routing
// the same session again, with no inference lease held across the swap.
async fn admitted(routes: &EngineRoutes, window: u64) -> InferenceRoute {
    admit_request(routes, Some(window), window).await
}

async fn admit_request(
    routes: &EngineRoutes,
    requested: Option<u64>,
    window: u64,
) -> InferenceRoute {
    let session = SessionId::new();
    let mut priority = None;
    loop {
        let route = routes
            .route_model(session, None, false, PRIMARY, requested)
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

pub(super) async fn default_small(controller: &mut EngineController, paths: &RuntimePaths) {
    let routes = controller.routes().unwrap();
    assert_eq!(routes.choices_of(PRIMARY).effective(None), SMALL);
    let mut watch = controller.gpu_watch().unwrap();
    let mut next = Box::pin(admit_request(&routes, None, SMALL));
    let active = loop {
        controller.observe_gpu_wait();
        tokio::select! {
            ready = &mut next => break ready,
            () = watch.changed() => {}
            () = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
        if routes.swap_check() == SwapCheck::Due {
            assert!(matches!(
                swap(controller, paths).await,
                SwapEnd::WindowChanged
            ));
        }
    };
    assert_eq!(active.context_limit, Some(SMALL));
    drop(active);
    // An explicitly larger request keeps its rank and waits for the split.
    let mut large =
        Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, Some(LARGE)));
    pending(&mut large).await;
    assert_eq!(routes.swap_check(), SwapCheck::None);
    drop(large);
    drop(admit_request(&routes, None, SMALL).await);
}

#[tokio::test]
async fn the_default_128k_window_can_leave_a_blocked_split_and_reuse_the_free_gpu() {
    timeout(Duration::from_secs(25), switches(Demand::DefaultSmall))
        .await
        .unwrap();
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
    if matches!(case, Demand::LargeFirst | Demand::EarlyRecovery) {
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
        if case == Demand::RestartDuringRead {
            let request = || {
                Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, Some(LARGE)))
            };
            let mut head = request();
            let release = hold_read(pressure, &mut head).await;
            let mut behind = request();
            pending(&mut behind).await;
            controller
                .command(paths, EngineCommand::Restart { force: true })
                .await
                .unwrap();
            assert!(first.revoked.is_cancelled());
            drop(held);
            drop(first);
            // Neither the queue nor the replacement engine should have to
            // wait for the old driver read to return.
            assert!(
                timeout(Duration::from_secs(2), head)
                    .await
                    .unwrap()
                    .is_none(),
                "the old head crossed a forced restart"
            );
            assert!(
                behind.await.is_none(),
                "the old queue survived a forced restart"
            );
            assert_eq!(request().await.unwrap().context_tokens, Some(LARGE));
            release.send(()).unwrap();
            return;
        }
        if matches!(
            case,
            Demand::LatePressure | Demand::RenewedPressure | Demand::StaleReading
        ) {
            if case == Demand::RenewedPressure {
                // Let the original pressure clear while one answer is
                // active. The same GPU will become busy a second time.
                pressure.foreign.store(false, Ordering::SeqCst);
                watcher.changed().await;
                watcher.changed().await;
                assert_eq!(routes.swap_check(), SwapCheck::None);
            }
            let mut next =
                Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, Some(SMALL)));
            if case == Demand::StaleReading {
                // Hold a free reading on the driver thread. An edit and its
                // reversal invalidate the reading even on the same worker.
                let release = hold_read(pressure, &mut next).await;
                routes.tighten_dispatch_order();
                watcher.changed().await;
                pressure.foreign.store(true, Ordering::SeqCst);
                release.send(()).unwrap();
            } else {
                // A foreign job starts on SECOND after FIRST is already warm.
                // Request another route before the next background poll.
                pressure.foreign.store(true, Ordering::SeqCst);
            }
            if case == Demand::RenewedPressure {
                pending(&mut large).await;
            }
            assert_eq!(routes.swap_check(), SwapCheck::None);
            let queued = timeout(Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut large, if case == Demand::RenewedPressure => {
                            panic!("large chat dispatched on the small worker")
                        }
                        route = &mut next => break route.unwrap(),
                        () = tokio::time::sleep(Duration::from_millis(10)) => {
                            assert_eq!(routes.swap_check(), SwapCheck::None);
                        }
                    }
                }
            })
            .await
            .expect("small chat must be able to queue on the warm card");
            assert_eq!(queued.context_limit, Some(SMALL));
            assert_eq!(routes.swap_check(), SwapCheck::None);
            assert!(!first.revoked.is_cancelled());
            drop(held);
            drop(first);
            dispatch(&queued, &routes).await;
            pending(&mut large).await;
        } else {
            let mut cancelled = Box::pin(admitted(&routes, LARGE));
            pending(&mut cancelled).await;
            pending(&mut large).await;
            drop(cancelled);
            assert_eq!(routes.swap_check(), SwapCheck::None);
            assert!(!first.revoked.is_cancelled());
            drop(held);
        }
    }

    if case == Demand::EarlyRecovery {
        let next = |window| {
            Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, Some(window)))
        };
        // A small assignment lets the watcher recall the blocked split.
        let marker = next(SMALL).await.unwrap();
        controller.observe_gpu_wait();
        watcher.changed().await;
        watcher.changed().await;
        drop(marker);
        pending(&mut large).await;
        let mut older = next(LARGE);
        pending(&mut older).await;
        let mut later = next(SMALL);
        pending(&mut later).await;

        // Leave both older tickets parked until the placement check
        // discovers that the other GPU is free.
        pressure.foreign.store(false, Ordering::SeqCst);
        assert!(matches!(swap(controller, paths).await, SwapEnd::Unchanged));
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        pending(&mut later).await;
        pending(&mut older).await;
        drop(large);
        assert_eq!(older.await.unwrap().context_tokens, Some(LARGE));
        assert!(matches!(swap(controller, paths).await, SwapEnd::Unchanged));
        assert_eq!(later.await.unwrap().context_tokens, Some(SMALL));
        assert_eq!(routes.swap_check(), SwapCheck::None);
        return;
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
    assert_eq!(full.context_limit, Some(722_688));
    drop(full);
    assert_eq!(later.await.unwrap().context_tokens, Some(LARGE));
}

#[tokio::test]
async fn split_recovery_during_selection_preserves_priority_across_cancellation() {
    timeout(Duration::from_secs(25), switches(Demand::EarlyRecovery))
        .await
        .unwrap();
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

#[tokio::test]
async fn late_pressure_on_the_other_gpu_keeps_a_warm_worker_for_competing_small_chats() {
    timeout(Duration::from_secs(30), switches(Demand::LatePressure))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_forced_restart_interrupts_the_peer_read_and_the_waiters_behind_it() {
    timeout(Duration::from_secs(30), switches(Demand::RestartDuringRead))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_gpu_edit_and_reversal_discard_the_free_reading_before_promotion() {
    timeout(Duration::from_secs(30), switches(Demand::StaleReading))
        .await
        .unwrap();
}

#[tokio::test]
async fn renewed_pressure_parks_a_large_chat_and_keeps_the_warm_card_available() {
    timeout(Duration::from_secs(30), switches(Demand::RenewedPressure))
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

// Retain the real shared reservation across other arrivals. Preparing
// the whole window catches a route that advertises more than it grants.
async fn reserve(route: InferenceRoute, window: u64) -> (InferenceRoute, Box<dyn Send>) {
    assert_eq!(route.context_tokens, Some(window));
    assert_eq!(route.context_limit, Some(722_688));
    let gate = route.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    gate.check_dispatch().await.unwrap();
    let pool = gate.pool().unwrap();
    assert_eq!(
        pool.begin(window, 1).unwrap_err().kind,
        quip_models::ErrorKind::ContextOverflow
    );
    pool.begin(window - 64, 64).unwrap();
    (route, lease)
}

pub(super) fn save_budget(store: &SettingsStore, percent: u8) {
    choose(
        store,
        Some(&format!(r#"{{ "{FIRST}" = 100, "{SECOND}" = {percent} }}"#)),
    );
}

pub(super) async fn tighten(
    controller: &mut EngineController,
    paths: &RuntimePaths,
    pressure: &Pressure,
    store: &SettingsStore,
) {
    let routes = controller.routes().unwrap();
    let next = |owner| Box::pin(routes.route_model(owner, None, false, PRIMARY, Some(SMALL)));
    let mut start = next(SessionId::new());
    pending(&mut start).await;
    assert!(matches!(
        swap(controller, paths).await,
        SwapEnd::WindowChanged
    ));
    let active = start.await.unwrap();
    let gate = active.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    let permit = active.permit.acquire().await.unwrap();
    gate.check_dispatch().await.unwrap();

    // B is occupied. Both waiters have assignments on the temporary
    // worker on A but neither can send while the answer holds its permit.
    let (first, second) = (SessionId::new(), SessionId::new());
    let older = next(first).await.unwrap();
    let younger = next(second).await.unwrap();
    let first_gate = older.gate.as_ref().unwrap();
    let second_gate = younger.gate.as_ref().unwrap();
    let unsent = (
        first_gate.acquire().unwrap(),
        second_gate.acquire().unwrap(),
    );
    let mut one = Box::pin(older.permit.acquire());
    let mut two = Box::pin(younger.permit.acquire());
    pending(&mut one).await;
    pending(&mut two).await;
    assert_eq!(routes.requested_activity().0, (1, 2));

    // Redirect in reverse order before the watcher observes the edit.
    save_budget(store, 1);
    let later = second_gate.reroute().await;
    let earlier = first_gate.reroute().await;
    drop((one, two, unsent));
    drop((older, younger));

    // A failed inventory must keep the fence. Reverting the edit
    // before either owner retries must preserve their priority.
    pressure.fail_inventory.store(true, Ordering::SeqCst);
    let mut watch = controller.gpu_watch().unwrap();
    watch.changed().await;
    watch.changed().await;
    assert!(!pressure.fail_inventory.load(Ordering::SeqCst));
    assert!(next(SessionId::new()).await.is_none());
    save_budget(store, 60);
    controller.gpu_watch().unwrap().changed().await;
    let mut survivor = next(second);
    pending(&mut survivor).await;
    assert_eq!(routes.swap_check(), SwapCheck::None);

    save_budget(store, 1);
    let mut watch = controller.gpu_watch().unwrap();
    watch.changed().await;
    watch.changed().await;
    let mut cancelled = next(first);
    pending(&mut cancelled).await;
    assert_eq!(routes.requested_activity().0, (1, 2));
    drop((cancelled, earlier));
    pending(&mut survivor).await;
    assert_eq!(routes.requested_activity().0, (1, 1));
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    assert!(!active.revoked.is_cancelled());
    assert!(gate.reassign_refused().is_none());
    drop((permit, lease));
    drop(active);
    assert!(matches!(
        swap(controller, paths).await,
        SwapEnd::GpusChanged
    ));

    let resumed = survivor.await.unwrap();
    drop(later);
    assert_eq!(resumed.context_limit, Some(166_400));
    assert_eq!(resumed.context_tokens, Some(SMALL));
    dispatch(&resumed, &routes).await;
    drop(resumed);
    assert_eq!(routes.requested_activity().0, (0, 0));
    assert_eq!(routes.swap_check(), SwapCheck::None);
}

#[tokio::test]
async fn a_skipped_budget_preserves_the_pressure_worker_until_the_answer_finishes() {
    timeout(Duration::from_secs(30), switches(Demand::SkippedBudget))
        .await
        .unwrap();
}

pub(super) async fn sustained(
    controller: &mut EngineController,
    paths: &RuntimePaths,
    pressure: &Pressure,
) {
    let routes = controller.routes().unwrap();
    let next =
        |window| Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, Some(window)));
    let mut start = next(SMALL);
    pending(&mut start).await;
    assert!(matches!(
        swap(controller, paths).await,
        SwapEnd::WindowChanged
    ));
    let active = start.await.unwrap();
    let gate = active.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    let permit = active.permit.acquire().await.unwrap();
    gate.check_dispatch().await.unwrap();

    // Two chats park before another small chat queues at the busy
    // worker. A third arrives during the inventory read that frees it.
    let mut first = next(LARGE);
    let mut second = next(LARGE);
    pending(&mut first).await;
    pending(&mut second).await;
    let session = SessionId::new();
    let small = || Box::pin(routes.route_model(session, None, false, PRIMARY, Some(SMALL)));
    let queued = small().await.unwrap();
    let waiting = queued.gate.as_ref().unwrap();
    let unsent = waiting.acquire().unwrap();
    let mut turn = Box::pin(queued.permit.acquire());
    pending(&mut turn).await;
    let mut redirect = waiting.reroute();
    pending(&mut redirect).await;
    assert_eq!(routes.requested_activity().0, (1, 3));
    let mut watch = controller.gpu_watch().unwrap();
    pressure.foreign.store(false, Ordering::SeqCst);
    watch.changed().await;
    let mut third = next(LARGE);
    pending(&mut third).await;
    watch.changed().await;
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);

    // Only the unsent request gets another assignment. Poll a late
    // arrival before it can rejoin, without ever emptying the queue.
    let ticket = redirect.await;
    pending(&mut turn).await;
    drop(turn);
    drop((unsent, queued));
    let mut late = next(SMALL);
    pending(&mut late).await;
    let mut retry = small();
    pending(&mut retry).await;
    assert_eq!(routes.requested_activity().0, (1, 5));
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    assert!(!active.revoked.is_cancelled());
    assert!(gate.reassign_refused().is_none());
    drop((permit, lease));
    drop(active);
    assert!(matches!(
        swap(controller, paths).await,
        SwapEnd::WindowChanged
    ));

    // Poll out of order. The two earlier parked requests must get
    // simultaneous full reservations before the unsent small one.
    pending(&mut late).await;
    pending(&mut third).await;
    pending(&mut retry).await;
    pending(&mut second).await;
    let first = reserve(first.await.unwrap(), LARGE).await;
    pending(&mut retry).await;
    let second = reserve(second.await.unwrap(), LARGE).await;
    assert_eq!(routes.requested_activity().0, (2, 3));
    let pool = controller.monitor().pool.unwrap();
    assert_eq!(pool.occupied, 2);
    assert_eq!(pool.reserved_tokens, Some(2 * LARGE));
    pending(&mut third).await;
    let resumed = retry.await.unwrap();
    drop(ticket);
    pending(&mut late).await;
    let third = third.await.unwrap();
    let late = late.await.unwrap();

    // Keep the split busy as requests turn over. Neither class may
    // require a quiet period or an additional generation to get a slot.
    drop(first);
    let resumed = reserve(resumed, SMALL).await;
    drop(second);
    let mut full = reserve(third, LARGE).await;
    let mut short = reserve(late, SMALL).await;
    for _ in 0..3 {
        let next_full = next(LARGE).await.unwrap();
        let next_short = next(SMALL).await.unwrap();
        assert_eq!(routes.requested_activity().0, (3, 2));
        // Neither newly assigned request has entered the ledger yet.
        let pool = controller.monitor().pool.unwrap();
        assert_eq!((pool.occupied, pool.queued), (3, 0));
        assert_eq!(pool.reserved_tokens, Some(LARGE + 2 * SMALL));
        assert!(pool.shared_tokens.unwrap() >= LARGE + 2 * SMALL);
        drop(full);
        full = reserve(next_full, LARGE).await;
        drop(short);
        short = reserve(next_short, SMALL).await;
        assert!(!resumed.0.revoked.is_cancelled());
    }
    assert_eq!(routes.requested_activity().0, (3, 0));
    drop((resumed, full, short));
    assert_eq!(routes.requested_activity().0, (0, 0));
    let pool = controller.monitor().pool.unwrap();
    assert_eq!((pool.occupied, pool.queued), (0, 0));
    assert_eq!(pool.reserved_tokens, Some(0));
}

#[tokio::test]
async fn sustained_mixed_demand_restores_full_windows_in_ticket_order() {
    timeout(Duration::from_secs(30), switches(Demand::Sustained))
        .await
        .unwrap();
}
