use super::*;
use crate::engine::llama::idle::{Release, run};

#[tokio::test]
async fn only_unambiguous_public_slots_report_the_live_charge() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let req = request();
    let run = RunId::new();
    let visible = route_for(&routes, req.session, Some(run)).await;
    let queued = quip_types::EngineAssignment {
        run,
        admitted: false,
        slot: None,
        reserved_tokens: None,
    };
    assert_eq!(routes.requested_activity().1, [queued]);
    let held = worker.reserve(req).await.unwrap();
    let held = held.settle(12_345).await.unwrap();
    let active = quip_types::EngineAssignment {
        run,
        admitted: true,
        slot: Some(held.slot()),
        reserved_tokens: Some(12_345),
    };
    assert_eq!(routes.requested_activity().1, [active]);
    // The ledger cannot say which request owns this slot, including
    // when the other route has no public run to display.
    for (other, private) in [
        (Some(RunId::new()), false),
        (Some(RunId::new()), true),
        (None, false),
        (None, true),
    ] {
        let duplicate = routes
            .route_model(req.session, other, private, MODEL, None)
            .await
            .unwrap();
        assert!(routes.requested_activity().1.is_empty());
        drop(duplicate);
        assert_eq!(routes.requested_activity().1, [active]);
    }
    let other = worker.reserve(req).await.unwrap();
    assert!(routes.requested_activity().1.is_empty());
    drop(other);
    assert_eq!(routes.requested_activity().1, [active]);
    drop(held);
    assert_eq!(routes.requested_activity().1, [queued]);
    drop(visible);
    let _private = routes
        .route_model(req.session, Some(RunId::new()), true, MODEL, None)
        .await
        .unwrap();
    let _held = worker.reserve(req).await.unwrap();
    assert_eq!(routes.requested_activity(), ((1, 0), vec![]));
}

#[tokio::test]
async fn idle_unload_hides_capacity_until_the_next_checked_worker() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let plan = || routes.child_load(MODEL).unwrap().request_plan();
    let old = FixedSlots::bind(gate.clone()).await.unwrap();
    assert_eq!(routes.agent_sequences(), 2);
    assert!(routes.pool_status(MODEL).is_some());
    assert!(plan().is_some());

    let idle = IdleRelease(tokio::spawn(run(
        gate.activity.clone(),
        gate.transition.clone(),
        harness.fake.router(true),
        Duration::from_millis(200),
    )));
    harness.fake.wait_for("unloaded").await;
    // The router's reply can precede the controller's final poll.
    eventually("withdrawal of the unloaded slots", || {
        routes.agent_sequences() == 1
    })
    .await;
    gate.activity.settled().await;
    drop(idle);
    assert!(routes.pool_status(MODEL).is_none());
    assert_eq!(plan(), None);
    assert!(!old.ledger().admission_status().0);
    assert!(old.reserve(request()).await.is_err());

    let fresh = route(&routes).await;
    assert_eq!(routes.agent_sequences(), 1);
    assert_eq!(plan(), None);
    let _held = admit(&fresh).await;
    assert_eq!(routes.agent_sequences(), 2);
    assert!(routes.pool_status(MODEL).is_some());
    assert!(plan().is_some());
    assert_eq!(harness.fake.load_requests(), 2);
    assert!(!old.ledger().admission_status().0);
    assert!(old.reserve(request()).await.is_err());
}

#[tokio::test]
async fn switching_keeps_a_busy_worker_but_withdraws_a_confirmed_unload() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let old = FixedSlots::bind(gate.clone()).await.unwrap();

    harness.fake.with(|state| state.processing = 1);
    let router = &gate.loader.router;
    assert_eq!(gate.activity.release(router).await.unwrap(), Release::Busy);
    assert_eq!(routes.agent_sequences(), 2);
    assert!(routes.pool_status(MODEL).is_some());

    harness.fake.with(|state| state.processing = 0);
    assert_eq!(
        gate.activity.release(router).await.unwrap(),
        Release::Unloaded
    );
    assert_eq!(routes.agent_sequences(), 1);
    assert!(routes.pool_status(MODEL).is_none());
    assert!(!old.ledger().admission_status().0);
    assert!(old.reserve(request()).await.is_err());
}

#[tokio::test]
async fn closing_the_ledger_alone_withdraws_the_worker_count_and_status() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let old = FixedSlots::bind(gate.clone()).await.unwrap();
    assert_eq!(routes.agent_sequences(), 2);
    assert!(routes.child_load(MODEL).unwrap().request_plan().is_some());
    // A placement identity change closes only the previous ledger.
    old.ledger().close();
    assert_eq!(routes.agent_sequences(), 1);
    assert!(routes.pool_status(MODEL).is_none());
    let load = routes.child_load(MODEL).unwrap();
    assert_eq!(load.chats_at_once, 1);
    assert_eq!(load.request_plan(), None);
    assert!(gate.accepting.load(Ordering::Acquire));
    assert_eq!(harness.fake.unload_requests(), 0);
}

#[tokio::test]
async fn an_unload_cannot_discard_a_draining_charge() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let old = FixedSlots::bind(gate.clone()).await.unwrap();
    // Simulate an outstanding charge independently of the idle guard.
    interrupted(old.ledger()).await;
    gate.slots.unloaded();
    assert_eq!(routes.agent_sequences(), 1);
    assert!(!old.ledger().admission_status().0);
    assert_eq!(old.ledger().drains().len(), 1);
    assert!(!routes.is_idle());
}

#[tokio::test]
async fn pressure_recovery_requires_a_new_gpu_and_slot_check_on_the_same_worker() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let checked = FixedSlots::bind(gate.clone()).await.unwrap();
    let mut a = checked.reserve(request()).await.unwrap();
    let mut b = checked.reserve(request()).await.unwrap();
    a.dispatched();
    b.dispatched();
    assert!(a.stream_ended(Some(ErrorKind::MemoryAdmission)));
    b.stream_ended(None);
    drop((a, b));
    assert_eq!(routes.agent_sequences(), 1);
    let test = request();
    let mut solo = checked.reserve(test).await.unwrap();
    solo.dispatched();
    assert!(!solo.stream_ended(None));
    drop(solo);
    harness.clock.advance(Duration::from_secs(60));
    // Elapsed time and reading status do not prove the other slot.
    assert_eq!(routes.agent_sequences(), 1);
    harness.fake.with(|s| {
        s.slots[0]["is_processing"] = json!(true);
        s.slots[0]["id_task"] = json!(44);
        s.processing = 1;
    });
    let grant = checked.reserve(test).await.unwrap();
    assert_eq!(grant.slot(), 1);
    assert_eq!(routes.agent_sequences(), 1);
    drop(grant);
    harness.fake.with(|s| {
        s.processing = 0;
        s.slots = idle();
        s.more_gpus[0].worker_mib = Some(s.more_gpus[0].idle_free_mib - 1087);
    });
    let mut healthy = Box::pin(checked.reserve(request()));
    tokio::select! {
        _=&mut healthy=>panic!("granted without the second card reserve"),
        ()=harness.clock.slept(1)=>{}
    }
    assert_eq!(routes.agent_sequences(), 1);
    harness
        .fake
        .with(|s| s.more_gpus[0].worker_mib = Some(WORKER_MIB));
    harness.clock.advance(timing().gpu_poll);
    let first = timeout(Duration::from_secs(3), healthy)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(routes.agent_sequences(), 2);
    let second = timeout(Duration::from_secs(3), checked.reserve(request()))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(first.slot(), second.slot());
    drop((first, second));
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
    assert!(routes.is_idle());
}

// Drop permission during a successful GPU reading, after the check that
// preceded it. This catches a missing check just before the load or send.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
fn revocable(mut gate: LlamaGate) -> (Arc<LlamaGate>, Arc<AtomicBool>, Arc<AtomicBool>) {
    let revoke = Arc::new(AtomicBool::new(false));
    let gpu = &mut gate.loader.offload.as_mut().unwrap().gpu;
    let read = gpu.clone();
    let trigger = revoke.clone();
    let approved = Arc::new(AtomicBool::new(true));
    let permission = approved.clone();
    *gpu = Arc::new(move |router| {
        let result = read(router)?;
        if trigger.load(Ordering::Acquire) {
            permission.store(false, Ordering::Release);
        }
        Ok(result)
    });
    let gate = Arc::new(gate);
    let worker = FixedPool::new(&gate).unwrap();
    let failed = Arc::new(AtomicBool::new(false));
    worker.recover_on_failure(failed.clone());
    worker.require_approval(move || approved.load(Ordering::Acquire));
    (gate, revoke, failed)
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn revoking_a_cold_pair_during_gpu_admission_sends_no_load() {
    let harness = staged().await;
    let (gate, revoke, failed) = revocable(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let request = route(&routes).await;
    let admission = request.gate.as_ref().unwrap();
    let _lease = admission.acquire().unwrap();
    let mut dispatch = admission.check_dispatch();
    harness.fake.with(|s| s.gpu.foreign = python(600));
    tokio::select! {
        result = &mut dispatch => panic!("expected a GPU wait, got {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    assert!(!failed.load(Ordering::Acquire));
    harness.fake.with(|s| s.gpu.foreign.clear());
    revoke.store(true, Ordering::Release);
    harness.clock.advance(timing().gpu_poll);
    assert!(
        timeout(Duration::from_secs(3), dispatch)
            .await
            .unwrap()
            .is_err()
    );
    assert!(failed.load(Ordering::Acquire));
    assert!(admission.reassign_before_send().is_some());
    assert_eq!(harness.fake.load_requests(), 0);
    assert!(harness.fake.with(|s| s.chats.is_empty()));
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_failed_worker_frees_unsent_work_without_interrupting_a_live_answer() {
    check_live_answer(false).await;
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_revoked_worker_frees_unsent_work_without_interrupting_a_live_answer() {
    check_live_answer(true).await;
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
async fn check_live_answer(revoke: bool) {
    let harness = loaded().await;
    let (gate, trigger, failed) = revocable(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let held = admit(&a).await;
    pool(&a).begin(128, 64).unwrap();
    let mut stream = a.provider.stream(chat(A)).await.unwrap();
    let prior = FixedSlots::bind(gate.clone()).await.unwrap();
    let b = route(&routes).await;
    let other = admit(&b).await;
    pool(&b).begin(128, 64).unwrap();
    let c = route(&routes).await;
    let waiting = c.gate.as_ref().unwrap();
    let queued = waiting.acquire().unwrap();
    let mut wait = waiting.check_dispatch();
    tokio::select! {
        result=&mut wait=>panic!("expected a queue, got {result:?}"),
        ()=eventually("waiting for the second slot",||prior.ledger().activity().queued==1)=>{}
    }
    if revoke {
        trigger.store(true, Ordering::Release);
    } else {
        harness
            .fake
            .with(|s| s.properties["total_slots"] = json!(1));
    }
    assert!(b.provider.stream(chat(B)).await.is_err());
    assert!(failed.load(Ordering::Acquire));
    assert!(
        timeout(Duration::from_secs(3), wait)
            .await
            .unwrap()
            .is_err()
    );
    assert!(waiting.reassign_before_send().is_some());
    assert!(b.gate.as_ref().unwrap().reassign_refused().is_some());
    assert!(b.gate.as_ref().unwrap().reassign_refused().is_none());
    assert!(a.gate.as_ref().unwrap().reassign_refused().is_none());
    drop((other, queued, b, c));
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    assert!(!prior.ledger().admission_status().0);
    while stream.next_event().await.unwrap().is_some() {}
    assert!(stream.into_result().unwrap().text.contains("123456789"));
    pool(&a).end(None);
    drop((held, a));
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    assert!(prior.ledger().drains().is_empty());
    assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["123456789"]);
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn persistent_idle_shortage_retires_the_pair_before_the_only_send() {
    for prepared in [false, true] {
        let harness = loaded().await;
        let (gate, _, failed) = revocable(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let next = route(&routes).await;
        let admission = next.gate.as_ref().unwrap();
        let lease = if prepared {
            let lease = admit(&next).await;
            pool(&next).begin(128, 64).unwrap();
            lease
        } else {
            admission.acquire().unwrap()
        };
        harness.fake.with(|s| {
            let gpu = &mut s.more_gpus[0];
            gpu.worker_mib = Some(gpu.idle_free_mib - 1_087);
        });
        let mut waiting = Box::pin(async {
            if prepared {
                next.provider
                    .complete(chat(B))
                    .await
                    .unwrap_err()
                    .to_string()
            } else {
                admission.check_dispatch().await.unwrap_err()
            }
        });
        for tick in 1..LOW_RESERVE_READINGS {
            tokio::select! {
                error = &mut waiting => panic!("premature refusal: {error}"),
                () = harness.clock.slept(usize::from(tick)) => {}
            }
            assert!(!failed.load(Ordering::Acquire));
            assert!(gate.loader.wait_status().unwrap().contains("1,087 MiB"));
            harness.clock.advance(timing().gpu_poll);
        }
        let error = timeout(Duration::from_secs(5), waiting).await.unwrap();
        assert!(error.contains("1,087 MiB"), "{error}");
        assert!(failed.load(Ordering::Acquire));
        assert!(gate.loader.wait_status().is_none());
        assert_eq!(admission.reassign_before_send().is_some(), !prepared);
        assert_eq!(admission.reassign_refused().is_some(), prepared);
        assert!(admission.reassign_refused().is_none());
        assert!(harness.fake.with(|s| s.chats.is_empty()));
        drop((lease, next));
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        assert_eq!(harness.fake.unload_requests(), 0);
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn recovery_needs_a_fresh_short_reading_on_an_idle_pair() {
    use std::sync::atomic::AtomicUsize;

    for busy in [false, true] {
        let mut harness = loaded().await;
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        let gpu = &mut harness.gate.loader.offload.as_mut().unwrap().gpu;
        let read = gpu.clone();
        *gpu = Arc::new(move |router| {
            let mut reading = read(router)?;
            let index = counter.fetch_add(1, Ordering::Relaxed);
            if index < usize::from(LOW_RESERVE_READINGS) {
                reading.devices[1].free_mib = 1_087;
            }
            Ok(reading)
        });
        let (gate, _, failed) = revocable(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let next = route(&routes).await;
        let admission = next.gate.as_ref().unwrap();
        let lease = admission.acquire().unwrap();
        let sibling = if busy {
            let worker = FixedSlots::bind(gate.clone()).await.unwrap();
            let mut grant = worker.ledger().acquire(request()).await.unwrap();
            grant.dispatched();
            harness.fake.with(|s| {
                s.processing = 1;
                s.slots[grant.slot()]["is_processing"] = json!(true);
                s.slots[grant.slot()]["id_task"] = json!(44);
            });
            Some(grant)
        } else {
            None
        };
        let mut wait = admission.check_dispatch();
        for tick in 1..LOW_RESERVE_READINGS {
            tokio::select! {
                result = &mut wait => panic!("premature admission: {result:?}"),
                () = harness.clock.slept(usize::from(tick)) => {}
            }
            harness.clock.advance(timing().gpu_poll);
        }
        timeout(Duration::from_secs(5), wait)
            .await
            .unwrap()
            .unwrap();
        assert!(reads.load(Ordering::Relaxed) > usize::from(LOW_RESERVE_READINGS));
        assert!(!failed.load(Ordering::Acquire));
        assert!(admission.reassign_before_send().is_none());
        harness.fake.with(|s| {
            s.processing = 0;
            s.slots = idle();
        });
        if let Some(mut grant) = sibling {
            grant.stream_ended(None);
        }
        pool(&next).begin(128, 64).unwrap();
        next.provider.complete(chat(C)).await.unwrap();
        pool(&next).end(None);
        drop(lease);
        assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["222222222"]);
        assert_eq!(harness.fake.load_requests(), 1);
        assert_eq!(harness.fake.unload_requests(), 0);
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn an_oversized_cold_pool_can_redirect_before_loading_but_never_around_foreign_work() {
    let mut harness = staged().await;
    let pool = harness.gate.loader.pool.as_mut().unwrap();
    pool.free_mib[1] = 23_000;
    let gpu = &mut harness.gate.loader.offload.as_mut().unwrap().gpu;
    let read = gpu.clone();
    let competing = Arc::new(AtomicBool::new(true));
    let foreign = competing.clone();
    *gpu = Arc::new(move |pid| {
        let mut state = read(pid)?;
        state.devices[1].free_mib = 21_500;
        if foreign.load(Ordering::Acquire) {
            state.devices[0].foreign = python(120);
        }
        Ok(state)
    });
    let (gate, _, failed) = revocable(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let next = route(&routes).await;
    let admission = next.gate.as_ref().unwrap();
    let _lease = admission.acquire().unwrap();
    let mut wait = admission.check_dispatch();
    for tick in 1..2 * LOW_RESERVE_READINGS {
        tokio::select! {
            result = &mut wait => panic!("premature admission: {result:?}"),
            () = harness.clock.slept(usize::from(tick)) => {}
        }
        assert!(!failed.load(Ordering::Acquire));
        if tick == LOW_RESERVE_READINGS {
            competing.store(false, Ordering::Release);
        }
        harness.clock.advance(timing().gpu_poll);
    }
    let error = timeout(Duration::from_secs(5), wait)
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.contains("smaller allocation"), "{error}");
    assert!(failed.load(Ordering::Acquire));
    assert!(admission.reassign_before_send().is_some());
    assert_eq!(harness.fake.load_requests(), 0);
    assert!(harness.fake.with(|s| s.chats.is_empty()));
}
