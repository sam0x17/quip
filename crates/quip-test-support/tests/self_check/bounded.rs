use super::panic_message;
use quip_test_support::bounded::{DEFAULT, bounded, bounded_for, eventually};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[tokio::test]
async fn bounded_waits_return_values_and_name_what_timed_out() {
    assert_eq!(DEFAULT, Duration::from_secs(10));
    assert_eq!(bounded(async { 7 }).await, 7);
    let error = tokio::spawn(bounded_for(
        Duration::from_millis(20),
        "a reply that never comes",
        std::future::pending::<()>(),
    ))
    .await
    .unwrap_err();
    assert_eq!(
        panic_message(error),
        "timed out after 20ms waiting for a reply that never comes"
    );
}

#[tokio::test]
async fn eventually_polls_until_the_condition_holds_and_fails_with_its_name() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    eventually("the third poll", Duration::from_secs(5), move || {
        counter.fetch_add(1, Ordering::SeqCst) >= 2
    })
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let error = tokio::spawn(eventually("a flag", Duration::from_millis(20), || false))
        .await
        .unwrap_err();
    assert_eq!(
        panic_message(error),
        "timed out after 20ms waiting for a flag"
    );
}
