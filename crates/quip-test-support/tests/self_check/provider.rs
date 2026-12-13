//! The provider fakes, checked against Quip's own streaming client.

use quip_models::{
    AssistantResponse, CompletionRequest, CompletionStream, EndpointConfig, ErrorKind,
    FinishReason, ModelError, ModelEvent, OpenAiProvider, ProviderProfile, RequestMessage,
    StreamLimits,
};
use quip_test_support::{
    http::{Body, Reply, WireFault},
    provider::{COMPLETIONS_PATH, FakeProvider, TOKENIZE_PATH, token_count},
    sse,
};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Notify;

fn client(config: EndpointConfig) -> OpenAiProvider {
    OpenAiProvider::new(
        config,
        ProviderProfile::qwen_omlx("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
}

fn connect(provider: &FakeProvider) -> OpenAiProvider {
    client(EndpointConfig::new(&provider.endpoint()).unwrap())
}

fn request(text: &str) -> CompletionRequest {
    CompletionRequest {
        messages: vec![RequestMessage::user(text)],
        ..Default::default()
    }
}

/// Reads a stream to its end and returns its events and outcome.
async fn drain(
    mut stream: CompletionStream,
) -> (
    Vec<ModelEvent>,
    Result<AssistantResponse, ModelError>,
    CompletionStream,
) {
    let mut events = Vec::new();
    let outcome = loop {
        match stream.next_event().await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => break Ok(stream.result().cloned().expect("completed stream")),
            Err(error) => break Err(error),
        }
    };
    (events, outcome, stream)
}

async fn complete(
    client: &OpenAiProvider,
    text: &str,
) -> (
    Vec<ModelEvent>,
    Result<AssistantResponse, ModelError>,
    CompletionStream,
) {
    match client.stream(request(text)).await {
        Ok(stream) => drain(stream).await,
        Err(error) => panic!("request {text:?} failed before streaming: {error:?}"),
    }
}

#[tokio::test]
async fn answers_tools_thinking_and_usage_round_trip_through_the_stream_client() {
    let provider = FakeProvider::start(vec![
        sse::answer("Hello λ"),
        sse::tool("call_1", "read", json!({"path": "a b.txt"})),
        Reply::sse(vec![
            sse::thinking("considering"),
            sse::text("shown"),
            sse::tool_call("call_2", "ls", json!({})),
            sse::finish("tool_calls"),
            sse::usage(12, 5),
            sse::done(),
        ]),
    ])
    .await;
    let client = connect(&provider);

    let (_, answer, _) = complete(&client, "first prompt").await;
    let answer = answer.unwrap();
    assert_eq!(answer.text, "Hello λ");
    assert_eq!(answer.finish_reason, FinishReason::Stop);

    let (_, tool, _) = complete(&client, "say \"hi\"").await;
    let tool = tool.unwrap();
    assert_eq!(tool.finish_reason, FinishReason::ToolCalls);
    assert_eq!(tool.tool_calls[0].id, "call_1");
    assert_eq!(tool.tool_calls[0].name, "read");
    assert_eq!(tool.tool_calls[0].arguments, json!({"path": "a b.txt"}));

    let (events, mixed, _) = complete(&client, "third").await;
    let mixed = mixed.unwrap();
    assert_eq!(mixed.thinking, "considering");
    assert_eq!(mixed.text, "shown");
    assert_eq!(mixed.tool_calls[0].name, "ls");
    assert_eq!((mixed.usage.input, mixed.usage.output), (12, 5));
    assert!(events.contains(&ModelEvent::Thinking("considering".into())));

    assert_eq!(provider.request_bodies().len(), 3);
    assert_eq!(provider.count_containing("first prompt"), 1);
    // The quotes are escaped in the JSON body.
    assert_eq!(provider.count_containing("say \"hi\""), 1);
    assert_eq!(provider.count_containing("never sent"), 0);
    let bodies = provider.finish().await;
    assert_eq!(bodies[0]["model"], "fixture-qwen");
    assert_eq!(bodies[0]["stream"], true);
}

#[tokio::test]
async fn capacity_and_backend_errors_are_classified_as_their_names_say() {
    let provider = FakeProvider::start(vec![
        sse::context_overflow(),
        sse::memory_admission(),
        sse::transient_503(),
    ])
    .await;
    let client = connect(&provider);
    for (kind, status) in [
        (ErrorKind::ContextOverflow, 400),
        (ErrorKind::MemoryAdmission, 500),
        (ErrorKind::Backend, 503),
    ] {
        let error = client.stream(request("prompt")).await.unwrap_err();
        assert_eq!((error.kind, error.status), (kind, Some(status)));
    }
    provider.finish().await;
}

#[tokio::test]
async fn malformed_split_duplicate_and_interrupted_streams_behave_as_named() {
    let split = sse::utf8_split_across_chunks("雪 λ");
    let Body::Chunks(pieces) = split.body() else {
        panic!("a split reply has exact chunks");
    };
    assert!(pieces.len() >= 3);
    assert!(
        pieces
            .iter()
            .any(|piece| std::str::from_utf8(piece).is_err()),
        "some chunk must end inside a character"
    );
    let provider = FakeProvider::start(vec![
        sse::malformed_json_chunk(),
        split,
        sse::duplicate_done(),
        sse::partial_tool_then(WireFault::TruncateAfter(usize::MAX)),
        sse::partial_tool_then(WireFault::ResetAfter(usize::MAX)),
    ])
    .await;
    let client = connect(&provider);

    let (_, outcome, stream) = complete(&client, "malformed").await;
    assert_eq!(outcome.unwrap_err().kind, ErrorKind::Protocol);
    assert_eq!(stream.partial().text, "visible");

    let (_, outcome, _) = complete(&client, "split").await;
    assert_eq!(outcome.unwrap().text, "雪 λ");

    let (_, outcome, _) = complete(&client, "duplicate").await;
    assert_eq!(outcome.unwrap().text, "Completed.");

    let (_, outcome, stream) = complete(&client, "truncated").await;
    assert_eq!(outcome.unwrap_err().kind, ErrorKind::UncertainResponse);
    assert_eq!(stream.partial().text, "Working");
    let call = &stream.partial().tool_calls[0];
    assert_eq!(
        (
            call.id.as_str(),
            call.name.as_str(),
            call.arguments.as_str()
        ),
        ("call_partial", "bash", "{\"command\":\"ech")
    );
    assert!(stream.result().is_none());

    let (_, outcome, stream) = complete(&client, "reset").await;
    let kind = outcome.unwrap_err().kind;
    assert!(
        matches!(kind, ErrorKind::UncertainResponse | ErrorKind::Transport),
        "{kind:?}"
    );
    assert!(stream.result().is_none());

    provider.finish().await;
}

#[tokio::test]
async fn token_counts_use_their_own_route_and_waits_count_only_completions() {
    let release = Arc::new(Notify::new());
    let provider = FakeProvider::with_tokenizer(
        vec![sse::answer("counted").with_fault(WireFault::HoldBeforeReply(release.clone()))],
        vec![token_count(42)],
    )
    .await;
    assert!(provider.endpoint().ends_with(COMPLETIONS_PATH));
    assert!(provider.tokenizer_endpoint().ends_with(TOKENIZE_PATH));
    let client = client(
        EndpointConfig::new(&provider.endpoint())
            .unwrap()
            .with_tokenizer_endpoint(&provider.tokenizer_endpoint())
            .unwrap(),
    );
    let count = client.count_tokens(&request("count me")).await.unwrap();
    assert_eq!(count.input_tokens, 42);

    let streaming = tokio::spawn(async move { complete(&client, "now answer").await.1 });
    let body = provider.wait_for_request(1).await;
    assert_eq!(body["messages"][0]["content"][0]["text"], "now answer");
    release.notify_one();
    assert_eq!(streaming.await.unwrap().unwrap().text, "counted");

    let paths: Vec<String> = provider
        .http()
        .requests()
        .iter()
        .map(|request| request.path().to_owned())
        .collect();
    assert_eq!(paths, [TOKENIZE_PATH, COMPLETIONS_PATH]);
    assert_eq!(provider.finish().await.len(), 1);
}
