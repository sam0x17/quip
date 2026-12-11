//! The codex-pipe provider's C2 behaviour against `quip-fake-codex-appserver`
//! (CP §6, §11, §12): Codex's turn errors as EP's classes, the interrupt at
//! Codex's first visible retry, and the pre-flight echo audit.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_models::{ErrorKind, TransientCause, wire::codex_pipe::RATE_LIMIT_FLOOR_MS};

/// A usage limit stops the run with Codex's message, which names the reset
/// time; nothing retries it.
#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_is_quota_exhausted_with_codex_message() {
    let mut fake = Fake::start("usage_limit");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    let error = error.expect("the turn failed");
    assert_eq!(error.kind, ErrorKind::QuotaExhausted);
    assert!(
        error.message.contains("try again at 3:05 PM"),
        "{}",
        error.message
    );
    assert!(!error.is_transient());
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(len(&record, "requests"), 1);
}

/// A rate limit is retried by Quip after the message's hint.
#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limit_waits_for_the_hint() {
    let mut fake = Fake::start("rate_limited");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    let error = error.expect("the turn failed");
    assert_eq!(error.kind, ErrorKind::RateLimited);
    assert_eq!(error.transient, Some(TransientCause::RateLimited));
    assert_eq!(error.retry_after_ms, Some(7_000));
    assert!(error.retry_after_ms >= Some(RATE_LIMIT_FLOOR_MS));
    fake.released(1).await;
}

/// At the first error Codex says it will retry, the step fails as
/// transient and the turn is interrupted, so Codex makes no further
/// request and Quip's model-retry decides (CP §11.2, §25 D3).
#[tokio::test(flavor = "multi_thread")]
async fn the_first_visible_retry_interrupts_the_turn() {
    let mut fake = Fake::start("stream_retry");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let turn = stream.turn_id().as_str().to_owned();
    let (events, error) = drain(&mut stream).await;
    assert!(texts(&events).is_empty());
    let error = error.expect("the step failed");
    assert!(error.is_transient(), "{error:?}");
    assert_eq!(error.kind, ErrorKind::Backend);
    assert!(stream.codex_retried());
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(len(&record, "requests"), 1);
    assert!(
        record["interrupts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|interrupt| interrupt["turn"] == turn.as_str()),
        "{}",
        summary(&record)
    );
}
