use super::*;
use crate::engine::llama::idle::{Release, run};

#[tokio::test]
async fn idle_unload_hides_capacity_until_the_next_checked_worker() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let old = FixedSlots::bind(gate.clone()).await.unwrap();
    assert_eq!(routes.agent_sequences(), 2);
    assert!(routes.pool_status(MODEL).is_some());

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
    assert!(!old.ledger().admission_status().0);
    assert!(old.reserve(request()).await.is_err());

    let fresh = route(&routes).await;
    assert_eq!(routes.agent_sequences(), 1);
    let _held = admit(&fresh).await;
    assert_eq!(routes.agent_sequences(), 2);
    assert!(routes.pool_status(MODEL).is_some());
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
    // A placement identity change closes only the previous ledger.
    old.ledger().close();
    assert_eq!(routes.agent_sequences(), 1);
    assert!(routes.pool_status(MODEL).is_none());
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
