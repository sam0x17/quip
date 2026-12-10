//! Time bounds for fixture waits.
//!
//! A fixture never waits without a bound: a hang becomes a failure that names
//! what it was waiting for.

use std::{
    future::Future,
    time::{Duration, Instant},
};

/// The bound for one fixture operation.
pub const DEFAULT: Duration = Duration::from_secs(10);

/// How often [`eventually`] re-evaluates its condition.
const POLL: Duration = Duration::from_millis(5);

/// Awaits `future`, panicking if it takes longer than [`DEFAULT`].
pub async fn bounded<T>(future: impl Future<Output = T>) -> T {
    bounded_for(DEFAULT, "a fixture operation", future).await
}

/// Awaits `future`, panicking with `what` if it takes longer than `timeout`.
pub async fn bounded_for<T>(timeout: Duration, what: &str, future: impl Future<Output = T>) -> T {
    match tokio::time::timeout(timeout, future).await {
        Ok(value) => value,
        Err(_) => panic!("timed out after {timeout:?} waiting for {what}"),
    }
}

/// Polls `condition` until it holds, panicking with `what` after `timeout`.
///
/// The condition is checked once more after the deadline, so a condition that
/// became true while the poll slept still passes.
pub async fn eventually(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        if Instant::now() >= deadline {
            assert!(
                condition(),
                "timed out after {timeout:?} waiting for {what}"
            );
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}
