//! The codex-pipe provider's C2 behaviour against `quip-fake-codex-appserver`
//! (CP §6, §11, §12): Codex's turn errors as EP's classes, the interrupt at
//! Codex's first visible retry, and the pre-flight echo audit.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_models::{
    AssistantPart, ErrorKind, RequestMessage, TransientCause,
    wire::{
        codex_pipe::{CodexPipeSettings, PURITY, PureCatalog, RATE_LIMIT_FLOOR_MS},
        seals::SealMemory,
    },
};
use quip_types::{ReasoningSeal, SealFamily, SealKind};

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

/// A mismatched echo refuses the turn before any request: the fake counts
/// no `turn/start` and no request, and the error names the item by kind,
/// never by content (CP §12.1).
#[tokio::test(flavor = "multi_thread")]
async fn a_mismatched_echo_refuses_the_turn_before_any_request() {
    for (scenario, what) in [
        ("echo_extra_developer", "an extra developer message"),
        (
            "echo_functions_namespace",
            "Codex's own tools (the functions namespace)",
        ),
        ("echo_changed", "a user message Codex changed"),
    ] {
        let mut fake = Fake::start(scenario);
        let provider = fake.provider(fake.settings(PROVIDER));
        let error = provider.stream(hello()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused, "{scenario}");
        assert_eq!(error.provider_code.as_deref(), Some(PURITY), "{scenario}");
        assert!(
            error.message.contains(what),
            "{scenario}: {}",
            error.message
        );
        assert!(!error.message.contains("permissions"), "{}", error.message);
        assert!(!error.message.contains("exec_command"), "{}", error.message);
        let record = fake.released(1).await;
        no_violations(&record);
        assert!(frames(&record, "turn/start").is_empty(), "{scenario}");
        assert_eq!(len(&record, "requests"), 0, "{scenario}");
    }
}

/// A model that takes its tools in the request's `tools` field has no
/// `additional_tools` echo; its scaffold is the system prompt alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_without_the_lite_shape_has_no_tools_echo() {
    let mut fake = Fake::start("text");
    let source = serde_json::json!({"models": [{"slug": MODEL}]});
    let catalog = PureCatalog::build(source.to_string().as_bytes(), &[MODEL])
        .unwrap()
        .write(&fake.state().join("catalog"))
        .unwrap();
    assert!(!catalog.lite(MODEL));
    let provider = fake.provider(CodexPipeSettings::new(MODEL, PROVIDER, catalog));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(stream.echoes(), 2);
    drop(stream);
    no_violations(&fake.released(1).await);
}

/// Answered calls have no pre-flight point: Codex sends the request as soon
/// as the last answer arrives. Its records of the outputs are checked after
/// the fact, and one Codex changed fails the step as impure (CP §12.1).
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_result_codex_records_changed_fails_the_step_after_the_fact() {
    let mut fake = Fake::start("changed_output");
    let mut settings = fake.settings(PROVIDER);
    settings.session = Some("chat-1".into());
    let provider = fake.provider(settings);
    let opening = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    let mut first = provider
        .stream(request(opening.clone(), &["read", "write"]))
        .await
        .unwrap();
    let (_, error) = drain(&mut first).await;
    assert_eq!(error, None);
    assert!(first.parked());
    let response = first.result().unwrap().clone();
    drop(first);
    let mut answered = opening;
    answered.push(RequestMessage::Assistant {
        parts: response.parts.clone(),
    });
    for (call, text) in [("call_1_1", "one"), ("call_1_2", "two")] {
        answered.push(RequestMessage::tool(call, text));
    }
    let mut second = provider
        .stream(request(answered, &["read", "write"]))
        .await
        .unwrap();
    let (_, error) = drain(&mut second).await;
    let error = error.expect("the step failed");
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    assert!(
        error.message.contains("a tool result Codex changed"),
        "{}",
        error.message
    );
    assert!(second.audit_failed());
    assert!(!second.parked());
    drop(second);
    no_violations(&fake.released(1).await);
}

/// A bad request about replayed reasoning is retried once, on a fresh
/// thread, with every seal stripped; the chat's seal memory retires the
/// seals and the stream says so (CP §6.3).
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_request_about_seals_is_retried_once_without_them() {
    let mut fake = Fake::start("bad_request_seals");
    let memory = std::sync::Arc::new(SealMemory::default());
    let mut settings = fake.settings(PROVIDER);
    settings.seals = Some(std::sync::Arc::clone(&memory));
    let provider = fake.provider(settings);
    let seal = ReasoningSeal {
        family: SealFamily::OpenAiResponses,
        model: MODEL.into(),
        endpoint: provider.endpoint_key().as_str().into(),
        kind: SealKind::Encrypted,
        payload: "gAAAA-earlier-sealed".into(),
        item_id: Some("rs_earlier".into()),
        summary: vec!["Earlier.".into()],
    };
    let history = request(
        vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::user("hi"),
            RequestMessage::Assistant {
                parts: vec![
                    AssistantPart::Thinking {
                        text: "Earlier.".into(),
                        seal: Some(Box::new(seal)),
                    },
                    AssistantPart::text("Hello."),
                ],
            },
            RequestMessage::user("again"),
        ],
        &["read"],
    );
    assert!(provider.project(&history).unwrap().carries_seals);
    let mut stream = provider.stream(history).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["Hello", " from Codex."]);
    assert!(stream.seals_stripped());
    assert!(memory.is_stale("gAAAA-earlier-sealed"));
    assert_eq!(memory.epoch(), 1);
    drop(stream);
    let record = fake.released(2).await;
    no_violations(&record);
    assert_eq!(record["threads_started"], 2);
    let requests = record["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    let reasoning = |request: &serde_json::Value| {
        request["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "reasoning")
    };
    assert!(reasoning(&requests[0]));
    assert!(!reasoning(&requests[1]));
}
