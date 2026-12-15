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
