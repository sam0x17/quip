//! The codex-pipe provider's C2 behaviour against `quip-fake-codex-appserver`
//! (CP §6, §11, §12): Codex's turn errors as EP's classes, the interrupt at
//! Codex's first visible retry, and the pre-flight echo audit.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_models::{
    ErrorKind, RequestMessage, TransientCause,
    wire::codex_pipe::{CodexPipeSettings, RATE_LIMIT_FLOOR_MS},
};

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

/// What Codex reported that the parsed blocks don't hold, a call's spacing
/// and a message's annotations, goes back on a fresh thread for the same
/// pipe endpoint and model (CP §6.3), and not for another model.
#[tokio::test(flavor = "multi_thread")]
async fn raw_items_replay_on_a_fresh_thread_for_the_same_endpoint_and_model() {
    let mut fake = Fake::start("raw_items");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    let response = stream.into_result().unwrap();
    let call = response.tool_calls[0].clone();
    let follow_up = |parts| {
        request(
            vec![
                RequestMessage::system("You are Quip."),
                RequestMessage::user("hi"),
                RequestMessage::Assistant { parts },
                RequestMessage::tool(call.id.clone(), "contents"),
            ],
            &["read"],
        )
    };
    fake.released(1).await;
    let mut stream = provider
        .stream(follow_up(response.parts.clone()))
        .await
        .unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    let record = fake.released(2).await;
    no_violations(&record);
    let input = record["requests"][1]["input"].as_array().unwrap().clone();
    let message = input
        .iter()
        .find(|item| item["role"] == "assistant")
        .unwrap();
    assert_eq!(
        message["content"][0]["annotations"][0]["url"],
        "https://docs.invalid/"
    );
    let replayed = input
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(replayed["arguments"], "{\"path\": \"a.txt\",  \"n\": 1}");

    // The same parts for another model on the same pipe: Quip's own
    // projection, with no record.
    let parts = response.parts.clone();
    let renamed = provider.with_settings(CodexPipeSettings {
        model: "gpt-other".into(),
        ..fake.settings(PROVIDER)
    });
    let projected = renamed.project(&follow_up(parts)).unwrap();
    let call_item = projected
        .items
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call_item["arguments"], "{\"path\":\"a.txt\",\"n\":1}");
    let message = projected
        .items
        .iter()
        .find(|item| item["role"] == "assistant")
        .unwrap();
    assert_eq!(
        message["content"],
        serde_json::json!([{"type": "output_text", "text": "See the docs."}])
    );
}
