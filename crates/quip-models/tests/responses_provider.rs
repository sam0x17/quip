//! The OpenAI Responses provider against the loopback fake: request
//! goldens, stream mapping, reasoning replay and strip-and-retry, the §9.1
//! Responses rows, the ChatGPT guards and the privacy sentinels (EP §5.3,
//! §5.4, §9.1, §11).
//!
//! The request goldens live in `tests/fixtures/external/responses/`. Run
//! the tests with `QUIP_UPDATE_GOLDENS=1` to rewrite them after an intended
//! change, then review the diff.

mod support;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use quip_external_config::{
    Secret,
    claude::credentials::{BaseUrl, TransportEnv},
    command::CredentialValue,
};
use quip_models::{
    AssistantPart, BlockKind, CompletionRequest, ErrorKind, FinishReason, ImageSource, ModelError,
    ModelEvent, ModelProvider, RequestMessage, ToolCall, TransientCause, UserContent,
    external::{
        egress,
        http::{Bearer, ProviderHeader, ResponsesEndpoint},
    },
    vision::ImageTokenProfile,
    wire::{
        anthropic::Reachability,
        responses::{
            ResponsesProvider, ResponsesSettings, ResponsesStream,
            request::{COMPACT_AT_ITEMS, MAX_INPUT_ITEMS},
        },
        seals::SealMemory,
    },
};
use quip_types::{ItemTag, ReasoningSeal, SealFamily, SealKind, TokenUsage, ToolDefinition};
use serde_json::{Map, Value, json};
use std::{path::PathBuf, sync::Arc};
use support::{
    fake_providers::{CapturedRequest, FakeResponses, Scripted, SseFrame, responses},
    sentinel::Sentinel,
};

const MODEL: &str = "gpt-5.5";
const KEY: &str = "test-api-key-not-a-secret";

fn endpoint_at(base: &str, bearer: Option<&str>) -> ResponsesEndpoint {
    ResponsesEndpoint {
        provider_id: "gateway".into(),
        base_url: BaseUrl::parse(base).unwrap(),
        bearer: bearer.map(|value| Bearer {
            value: CredentialValue::Fixed(Secret::new(value)),
            variable: "OPENAI_API_KEY".into(),
            source: "OPENAI_API_KEY from the environment".into(),
        }),
        headers: Vec::new(),
        query: Vec::new(),
        transport: TransportEnv::default(),
        chatgpt_host: None,
    }
}

fn provider(fake: &FakeResponses, settings: ResponsesSettings) -> ResponsesProvider {
    ResponsesProvider::new(endpoint_at(&fake.base_url(), Some(KEY)), settings).unwrap()
}

fn settings() -> ResponsesSettings {
    ResponsesSettings::new(MODEL)
}

fn request(messages: Vec<RequestMessage>) -> CompletionRequest {
    CompletionRequest {
        messages,
        ..CompletionRequest::default()
    }
}

fn simple() -> CompletionRequest {
    request(vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("hi"),
    ])
}

fn read_tool() -> ToolDefinition {
    ToolDefinition {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        }),
    }
}

fn seal(payload: &str, endpoint: &str, model: &str) -> Option<Box<ReasoningSeal>> {
    Some(Box::new(ReasoningSeal {
        family: SealFamily::OpenAiResponses,
        model: model.into(),
        endpoint: endpoint.into(),
        kind: SealKind::Encrypted,
        payload: payload.into(),
        item_id: Some("rs_synth".into()),
        summary: vec!["Reading the file.".into()],
    }))
}

/// A conversation whose assistant turn carries reasoning sealed by
/// `endpoint` for `model`.
fn sealed(endpoint: &str, model: &str) -> CompletionRequest {
    request(vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Read the file."),
        RequestMessage::Assistant {
            parts: vec![
                AssistantPart::Thinking {
                    text: "Reading the file.".into(),
                    seal: seal("ENCRYPTED-SEALED-1", endpoint, model),
                },
                AssistantPart::text("Done."),
            ],
        },
        RequestMessage::user("Thanks. Now summarize it."),
    ])
}

fn png() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend_from_slice(&64u32.to_be_bytes());
    bytes.extend_from_slice(&32u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

async fn drain(stream: &mut ResponsesStream) -> (Vec<ModelEvent>, Option<ModelError>) {
    let mut events = Vec::new();
    loop {
        match stream.next_event().await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => return (events, None),
            Err(error) => return (events, Some(error)),
        }
    }
}

/// The parts of a captured request a golden pins: the method, path, query,
/// the protocol headers and the body. The credential, `host`,
/// `content-length` and `user-agent` are checked elsewhere.
fn wire(captured: &CapturedRequest) -> Value {
    let mut headers = Map::new();
    for name in ["content-type", "accept"] {
        if let Some(value) = captured.header(name) {
            headers.insert(name.into(), json!(value));
        }
    }
    json!({
        "method": captured.method,
        "path": captured.path(),
        "query": captured.query(),
        "headers": headers,
        "body": captured.json(),
    })
}

/// Compares `actual` with the golden `name`, or rewrites the golden under
/// `QUIP_UPDATE_GOLDENS=1`. Key order counts: the body is what the prompt
/// cache sees.
fn golden(name: &str, actual: &Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/external/responses")
        .join(format!("{name}.json"));
    let rendered = format!("{}\n", serde_json::to_string_pretty(actual).unwrap());
    if std::env::var("QUIP_UPDATE_GOLDENS").as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, rendered).unwrap();
        return;
    }
    let stored = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "{} is missing; run with QUIP_UPDATE_GOLDENS=1 to write it",
            path.display()
        )
    });
    let expected: Value = serde_json::from_str(&stored).unwrap();
    let expected = format!("{}\n", serde_json::to_string_pretty(&expected).unwrap());
    assert!(
        expected == rendered,
        "{name} differs from its golden; run with QUIP_UPDATE_GOLDENS=1 to accept the change.\n\
         --- expected\n{expected}--- actual\n{rendered}"
    );
}

/// Streams `request` to the end and returns what the fake captured for it.
async fn capture_drained(
    fake: &FakeResponses,
    provider: &ResponsesProvider,
    request: CompletionRequest,
) -> CapturedRequest {
    let before = fake.requests().len();
    fake.push(responses::text(provider.model(), "ok"));
    let mut stream = provider.stream(request).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    fake.requests()[before].clone()
}

async fn complete(
    provider: &ResponsesProvider,
    request: CompletionRequest,
) -> quip_models::AssistantResponse {
    let mut stream = provider.stream(request).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    stream.into_result().unwrap()
}

async fn stream_error(provider: &ResponsesProvider) -> ModelError {
    match provider.stream(simple()).await {
        Err(error) => error,
        Ok(mut stream) => {
            let (_, error) = drain(&mut stream).await;
            error.expect("the stream failed")
        }
    }
}

/// EP §5.3.2's synthetic request: instructions, tools, reasoning sealed by
/// this endpoint and model, reasoning sealed elsewhere, a `commentary`
/// preamble and a tool call sent back with their ids, the call's result with
/// an image, and a later system message, with effort, summary and the
/// chat's cache key.
#[tokio::test]
async fn the_synthetic_conversation_matches_its_golden() {
    let fake = FakeResponses::start().await;
    let mut settings = settings();
    settings.effort = Some("medium".into());
    settings.summary = Some("auto".into());
    settings.prompt_cache_key = Some("0193a5d2-0000-7000-8000-00000000c0de".into());
    let provider = provider(&fake, settings);
    let here = provider.endpoint_key().as_str().to_owned();
    let call = "call_0193a5d2-7c1e-7f00-8000-000000000001";
    let mut conversation = request(vec![
        RequestMessage::system("You are Quip, a coding agent..."),
        RequestMessage::user("What does src/lib.rs export?"),
        RequestMessage::Assistant {
            parts: vec![
                AssistantPart::Thinking {
                    text: "From another endpoint.".into(),
                    seal: seal("ENCRYPTED-ELSEWHERE", "0123456789abcdef", MODEL),
                },
                AssistantPart::Thinking {
                    text: "Reading the file.".into(),
                    seal: seal("ENCRYPTED-SYNTHETIC-1", &here, MODEL),
                },
                AssistantPart::Text {
                    text: "I'll read it.".into(),
                    item: ItemTag {
                        id: Some("msg_synth".into()),
                        phase: Some("commentary".into()),
                        replay: None,
                    }
                    .boxed(),
                },
                AssistantPart::ToolCall {
                    call: ToolCall {
                        id: call.into(),
                        name: "read".into(),
                        arguments: json!({"path": "src/lib.rs"}),
                    },
                    item: ItemTag {
                        id: Some("fc_synth".into()),
                        phase: None,
                        replay: None,
                    }
                    .boxed(),
                },
            ],
        },
        RequestMessage::Tool {
            call_id: call.into(),
            content: "pub mod parser;\npub use parser::parse;".into(),
            images: vec![ImageSource::Inline {
                media_type: "image/png".into(),
                bytes: png(),
            }],
            image_frame: None,
        },
        RequestMessage::system("The user switched to the main branch."),
    ]);
    conversation.tools = vec![read_tool()];
    let captured = capture_drained(&fake, &provider, conversation).await;
    golden("synthetic", &wire(&captured));
}

/// The request controls one golden row sets.
#[derive(Default)]
struct Controls {
    effort: Option<&'static str>,
    summary: Option<&'static str>,
    verbosity: Option<&'static str>,
    cache_key: Option<&'static str>,
    tools: bool,
}

/// One golden row per combination of the request controls.
#[tokio::test]
async fn each_control_combination_matches_its_golden() {
    let fake = FakeResponses::start().await;
    let rows = [
        ("defaults", Controls::default()),
        (
            "effort",
            Controls {
                effort: Some("high"),
                ..Controls::default()
            },
        ),
        (
            "effort_none",
            Controls {
                effort: Some("none"),
                ..Controls::default()
            },
        ),
        (
            "summary",
            Controls {
                summary: Some("auto"),
                ..Controls::default()
            },
        ),
        (
            "effort_summary",
            Controls {
                effort: Some("xhigh"),
                summary: Some("detailed"),
                tools: true,
                ..Controls::default()
            },
        ),
        (
            "verbosity",
            Controls {
                verbosity: Some("low"),
                ..Controls::default()
            },
        ),
        (
            "everything",
            Controls {
                effort: Some("medium"),
                summary: Some("concise"),
                verbosity: Some("high"),
                cache_key: Some("chat-session-uuid"),
                tools: true,
            },
        ),
    ];
    let mut table = Map::new();
    for (name, controls) in rows {
        let mut settings = settings();
        settings.effort = controls.effort.map(str::to_owned);
        settings.summary = controls.summary.map(str::to_owned);
        settings.verbosity = controls.verbosity.map(str::to_owned);
        settings.prompt_cache_key = controls.cache_key.map(str::to_owned);
        let provider = provider(&fake, settings);
        let mut conversation = simple();
        if controls.tools {
            conversation.tools = vec![read_tool()];
        }
        let captured = capture_drained(&fake, &provider, conversation).await;
        table.insert(name.into(), captured.json());
    }
    golden("controls", &Value::Object(table));
}

#[tokio::test]
async fn images_match_their_golden_and_a_text_model_refuses_them() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    let conversation = request(vec![
        RequestMessage::User {
            content: vec![
                UserContent::Text("What is in this screenshot?".into()),
                UserContent::Image(ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: png(),
                }),
            ],
        },
        RequestMessage::Assistant {
            parts: vec![AssistantPart::tool_call(ToolCall {
                id: "call_1".into(),
                name: "screenshot".into(),
                arguments: json!({}),
            })],
        },
        RequestMessage::Tool {
            call_id: "call_1".into(),
            content: String::new(),
            images: vec![ImageSource::DataUrl(
                "data:image/jpeg;base64,/9j/4AAQ".into(),
            )],
            image_frame: None,
        },
        RequestMessage::Tool {
            call_id: "call_2".into(),
            content: "no image here".into(),
            images: Vec::new(),
            image_frame: None,
        },
    ]);
    let captured = capture_drained(&fake, &provider, conversation.clone()).await;
    golden("images", &captured.json());

    let mut text_only = settings();
    text_only.images = false;
    let refused = provider
        .with_settings(text_only)
        .stream(conversation)
        .await
        .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::InvalidRequest);
    assert_eq!(fake.requests().len(), 1, "a refused image sends nothing");
}

#[tokio::test]
async fn requests_post_to_the_responses_path_with_the_providers_query_and_headers() {
    let fake = FakeResponses::start().await;
    let mut endpoint = endpoint_at(&fake.base_url(), Some(KEY));
    endpoint.headers = vec![ProviderHeader {
        name: "x-gateway-tenant".into(),
        value: Secret::new("tenant-7"),
        source: "http_headers of model_providers.gateway".into(),
    }];
    endpoint.query = vec![("api-version".into(), Secret::new("2026-01-01"))];
    let provider = ResponsesProvider::new(endpoint, settings()).unwrap();
    let captured = capture_drained(&fake, &provider, simple()).await;
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.path(), "/v1/responses");
    assert_eq!(captured.query(), Some("api-version=2026-01-01"));
    assert_eq!(
        captured.header("authorization"),
        Some(format!("Bearer {KEY}").as_str())
    );
    assert_eq!(captured.header("x-gateway-tenant"), Some("tenant-7"));
    assert_eq!(captured.header("accept"), Some("text/event-stream"));
    assert!(
        captured
            .header("user-agent")
            .is_some_and(|agent| agent.starts_with("quip/"))
    );
    for absent in [
        "originator",
        "chatgpt-account-id",
        "openai-beta",
        "session_id",
    ] {
        assert_eq!(captured.header(absent), None, "{absent}");
    }
}

#[tokio::test]
async fn a_streamed_answer_maps_to_events_parts_and_usage() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    let mut frames = vec![responses::created(MODEL)];
    frames.extend(responses::reasoning(0, "rs_1", "Reading.", "ENC-ANSWER"));
    frames.extend(responses::message(1, "Let me read it."));
    frames.extend(responses::function_call(
        2,
        "call_1",
        "read",
        json!({"path": "src/lib.rs"}),
    ));
    frames.push(responses::completed(MODEL, 5_200, 4_096, 58));
    fake.push(Scripted::sse(frames));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    assert_eq!(events[0], ModelEvent::Boundary(BlockKind::Thinking));
    assert!(events.contains(&ModelEvent::Thinking("Reading.".into())));
    assert!(events.contains(&ModelEvent::Boundary(BlockKind::ToolCall)));
    let usage = TokenUsage {
        input: 1_104,
        output: 58,
        cache_read: 4_096,
        cache_write: 0,
        generation: None,
    };
    assert!(events.contains(&ModelEvent::Usage(usage.clone())));
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Finish(FinishReason::ToolCalls))
    );
    let response = stream.into_result().unwrap();
    assert_eq!(response.usage, usage);
    assert_eq!(response.text, "Let me read it.");
    assert_eq!(response.thinking, "Reading.");
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(
        response.tool_calls[0].arguments,
        json!({"path": "src/lib.rs"})
    );
    let AssistantPart::Thinking {
        seal: Some(seal), ..
    } = &response.parts[0]
    else {
        panic!("{:?}", response.parts);
    };
    assert_eq!(seal.family, SealFamily::OpenAiResponses);
    assert_eq!(seal.kind, SealKind::Encrypted);
    assert_eq!(seal.endpoint, provider.endpoint_key().as_str());
    assert_eq!(seal.model, MODEL);
    assert_eq!(seal.item_id.as_deref(), Some("rs_1"));
    assert_eq!(response.parts.len(), 3);
}

/// A seal the provider returned is replayed by the next request to the same
/// endpoint and model, and dropped for another endpoint or model.
#[tokio::test]
async fn reasoning_round_trips_only_to_the_same_endpoint_and_model() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    fake.push(responses::reasoning_then_text(
        MODEL,
        "Thinking it over.",
        "ENC-ROUND-TRIP",
        "Answer.",
    ));
    let response = complete(&provider, simple()).await;
    let mut conversation = simple();
    conversation.messages.push(RequestMessage::Assistant {
        parts: response.parts.clone(),
    });
    conversation.messages.push(RequestMessage::user("more"));

    let same = capture_drained(&fake, &provider, conversation.clone()).await;
    let replayed: Vec<Value> = same.json()["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "reasoning")
        .cloned()
        .collect();
    assert_eq!(
        replayed,
        [json!({"type": "reasoning", "id": "rs_fake",
                "summary": [{"type": "summary_text", "text": "Thinking it over."}],
                "encrypted_content": "ENC-ROUND-TRIP"})]
    );
    assert_eq!(
        same.json()["include"],
        json!(["reasoning.encrypted_content"])
    );
    assert_eq!(same.json()["store"], false);

    let other_model = {
        let mut settings = settings();
        settings.model = "gpt-5.4".into();
        provider.with_settings(settings)
    };
    let dropped = capture_drained(&fake, &other_model, conversation.clone()).await;
    assert!(!String::from_utf8_lossy(&dropped.body).contains("ENC-ROUND-TRIP"));

    let elsewhere = FakeResponses::start().await;
    let other_endpoint = self::provider(&elsewhere, settings());
    assert_ne!(other_endpoint.endpoint_key(), provider.endpoint_key());
    let dropped = capture_drained(&elsewhere, &other_endpoint, conversation).await;
    let body = String::from_utf8_lossy(&dropped.body).into_owned();
    assert!(!body.contains("ENC-ROUND-TRIP"));
    assert!(!body.contains("Thinking it over."));
}

/// A tool round goes back whole in one request: the reasoning, the
/// preamble with its `commentary` phase, and each item's own id next to
/// the reasoning it was paired with. Nothing is rejected, so nothing is
/// stripped or sent twice.
#[tokio::test]
async fn a_tool_round_goes_back_with_its_phase_and_paired_ids_in_one_request() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    fake.push(responses::reasoning_preamble_call(
        MODEL,
        "ENC-TOOL-ROUND",
        "I'll read it.",
        "call_round",
        json!({"path": "src/lib.rs"}),
    ));
    let response = complete(&provider, simple()).await;
    let mut conversation = simple();
    conversation.messages.push(RequestMessage::Assistant {
        parts: response.parts.clone(),
    });
    conversation
        .messages
        .push(RequestMessage::tool("call_round", "pub mod parser;"));
    fake.push(responses::text(MODEL, "It exports parser."));
    let mut stream = provider.stream(conversation).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    assert!(!stream.seals_stripped());
    let requests = fake.requests();
    assert_eq!(requests.len(), 2, "one request per turn");
    let input = requests[1].json()["input"].clone();
    assert_eq!(
        input.as_array().unwrap()[1..],
        [
            json!({"type": "reasoning", "id": "rs_fake",
                   "summary": [{"type": "summary_text", "text": "Planning the read."}],
                   "encrypted_content": "ENC-TOOL-ROUND"}),
            json!({"type": "message", "id": "msg_fake", "status": "completed",
                   "role": "assistant",
                   "content": [{"type": "output_text", "text": "I'll read it."}],
                   "phase": "commentary"}),
            json!({"type": "function_call", "id": "fc_fake", "status": "completed",
                   "call_id": "call_round", "name": "read",
                   "arguments": "{\"path\":\"src/lib.rs\"}"}),
            json!({"type": "function_call_output", "call_id": "call_round",
                   "output": "pub mod parser;"}),
        ]
    );
}

#[tokio::test]
async fn a_rejected_seal_is_stripped_and_retried_once_then_remembered() {
    let fake = FakeResponses::start().await;
    let memory = Arc::new(SealMemory::default());
    let mut settings = settings();
    settings.seals = Some(Arc::clone(&memory));
    let provider = provider(&fake, settings);
    let here = provider.endpoint_key().as_str().to_owned();
    fake.push(responses::error(
        400,
        "invalid_request_error",
        Some("invalid_encrypted_content"),
        "The encrypted content for item rs_synth could not be verified.",
    ));
    fake.push(responses::text(MODEL, "recovered"));
    let mut stream = provider.stream(sealed(&here, MODEL)).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    assert!(stream.seals_stripped());
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[0].body).contains("ENCRYPTED-SEALED-1"));
    let retried = String::from_utf8_lossy(&requests[1].body).into_owned();
    assert!(!retried.contains("ENCRYPTED-SEALED-1"));
    assert!(!retried.contains("\"reasoning\""));
    assert_eq!(memory.epoch(), 1);

    // Later requests leave the rejected seal out without a failure first.
    let later = capture_drained(&fake, &provider, sealed(&here, MODEL)).await;
    assert!(!String::from_utf8_lossy(&later.body).contains("ENCRYPTED-SEALED-1"));
    assert_eq!(fake.requests().len(), 3);
}

#[tokio::test]
async fn a_second_rejection_or_an_unrelated_400_is_final() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    let here = provider.endpoint_key().as_str().to_owned();
    for _ in 0..2 {
        fake.push(responses::error(
            400,
            "invalid_request_error",
            None,
            "Item 'rs_synth' of type 'reasoning' was provided without its required following item.",
        ));
    }
    let error = provider.stream(sealed(&here, MODEL)).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(fake.requests().len(), 2, "one strip-and-retry only");

    fake.push(responses::error(
        400,
        "invalid_request_error",
        Some("unsupported_value"),
        "Unsupported value: 'xhigh' is not supported with this model.",
    ));
    let error = provider.stream(sealed(&here, MODEL)).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(fake.requests().len(), 3, "no retry for an unrelated 400");

    // Without seals, a seal-shaped 400 is final at once too.
    fake.push(responses::error(
        400,
        "invalid_request_error",
        Some("invalid_encrypted_content"),
        "The encrypted content could not be verified.",
    ));
    provider.stream(simple()).await.unwrap_err();
    assert_eq!(fake.requests().len(), 4);
}

/// The Responses rows of EP §9.1, over HTTP and in the stream.
#[tokio::test]
async fn the_responses_error_rows_classify_exactly() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());

    fake.push(responses::error(
        503,
        "server_error",
        Some("server_is_overloaded"),
        "busy",
    ));
    let error = stream_error(&provider).await;
    assert_eq!(
        (error.kind, error.transient, error.status),
        (
            ErrorKind::Backend,
            Some(TransientCause::Overloaded),
            Some(503)
        )
    );
    assert_eq!(error.message, "Codex servers are overloaded");
    assert_eq!(error.provider_code.as_deref(), Some("server_is_overloaded"));

    fake.push(responses::failed(MODEL, "server_is_overloaded", "busy"));
    let error = stream_error(&provider).await;
    assert_eq!(
        (error.kind, error.transient, error.status),
        (ErrorKind::Backend, Some(TransientCause::Overloaded), None)
    );

    fake.push(responses::failed(
        MODEL,
        "slow_down",
        "Rate limit reached. Please try again in 1.5s.",
    ));
    let error = stream_error(&provider).await;
    assert_eq!(
        (error.kind, error.transient, error.retry_after_ms),
        (
            ErrorKind::RateLimited,
            Some(TransientCause::RateLimited),
            Some(1_500)
        )
    );
    assert_eq!(error.message, "Codex rate limit");

    fake.push(
        responses::error(
            429,
            "requests",
            Some("rate_limit_exceeded"),
            "try again in 20s",
        )
        .header("retry-after", "7"),
    );
    let error = stream_error(&provider).await;
    assert_eq!(
        (error.kind, error.retry_after_ms),
        (ErrorKind::RateLimited, Some(7_000))
    );

    let resets_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3_600;
    fake.push(Scripted::json(
        429,
        json!({"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached",
                         "plan_type": "plus", "resets_at": resets_at, "limit_window_minutes": 300}}),
    ));
    let error = stream_error(&provider).await;
    assert_eq!(
        (error.kind, error.transient, error.resets_at),
        (ErrorKind::QuotaExhausted, None, Some(resets_at * 1_000))
    );
    assert!(
        error.message.starts_with("Usage limit reached; resets in "),
        "{}",
        error.message
    );

    fake.push(responses::error(
        429,
        "insufficient_quota",
        Some("insufficient_quota"),
        "You exceeded your current quota.",
    ));
    assert_eq!(
        stream_error(&provider).await.kind,
        ErrorKind::QuotaExhausted
    );

    fake.push(responses::error(
        400,
        "invalid_request_error",
        Some("context_length_exceeded"),
        "Your input exceeds the context window of this model.",
    ));
    assert_eq!(
        stream_error(&provider).await.kind,
        ErrorKind::ContextOverflow
    );
    fake.push(responses::failed(
        MODEL,
        "context_length_exceeded",
        "Your input exceeds the context window of this model.",
    ));
    assert_eq!(
        stream_error(&provider).await.kind,
        ErrorKind::ContextOverflow
    );
    fake.push(responses::error(
        400,
        "invalid_request_error",
        None,
        "Invalid 'input': array too long. Expected an array with maximum length 16384, but got an array with length 16385 instead.",
    ));
    assert_eq!(
        stream_error(&provider).await.kind,
        ErrorKind::ContextOverflow
    );

    fake.push(responses::failed(
        MODEL,
        "cyber_policy",
        "This request was flagged.",
    ));
    let error = stream_error(&provider).await;
    assert_eq!((error.kind, error.transient), (ErrorKind::Refused, None));
    assert_eq!(error.provider_code.as_deref(), Some("cyber_policy"));

    fake.push(responses::error(
        401,
        "invalid_request_error",
        Some("invalid_api_key"),
        "Incorrect API key.",
    ));
    let error = stream_error(&provider).await;
    assert_eq!(error.kind, ErrorKind::Authentication);
    assert_eq!(
        error.message,
        "Codex rejected the Bearer token from OPENAI_API_KEY from the environment at 127.0.0.1 \
         (HTTP 401)."
    );

    fake.push(responses::error(
        404,
        "invalid_request_error",
        Some("model_not_found"),
        "no such model",
    ));
    assert_eq!(
        stream_error(&provider).await.message,
        "gpt-5.5 isn't available at 127.0.0.1."
    );

    fake.push(
        responses::error(500, "server_error", None, "oops").header("x-should-retry", "false"),
    );
    assert_eq!(stream_error(&provider).await.transient, None);
    fake.push(responses::error(502, "server_error", None, "bad gateway"));
    assert_eq!(
        stream_error(&provider).await.transient,
        Some(TransientCause::ServerError)
    );
}

#[tokio::test]
async fn incomplete_and_unexpected_streams_end_as_the_design_says() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());

    fake.push(responses::incomplete(
        MODEL,
        "partial answer",
        "max_output_tokens",
    ));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error.unwrap().kind, ErrorKind::Truncated);
    assert_eq!(stream.partial().finish_reason, Some(FinishReason::Length));
    assert_eq!(stream.partial().text, "partial answer");

    fake.push(responses::incomplete(MODEL, "half", "content_filter"));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    let response = stream.into_result().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ContentFilter);
    assert!(response.refusal.is_some());

    fake.push(Scripted::sse(vec![
        responses::created(MODEL),
        SseFrame::event(
            "response.output_item.added",
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "custom_tool_call", "call_id": "c", "name": "apply_patch"}}),
        ),
    ]));
    let error = stream_error(&provider).await;
    assert_eq!(error.kind, ErrorKind::Protocol);
    assert_eq!(error.message, "unexpected custom_tool_call item");

    let mut frames = vec![responses::created(MODEL)];
    frames.extend(responses::message(0, "cut off"));
    fake.push(Scripted::sse(frames.clone()));
    let error = stream_error(&provider).await;
    assert_eq!(
        (error.kind, error.transient, error.message.as_str()),
        (
            ErrorKind::UncertainResponse,
            Some(TransientCause::StreamTruncated),
            "the stream ended before response.completed"
        )
    );
    fake.push(Scripted::sse(frames).disconnected());
    let error = stream_error(&provider).await;
    assert!(
        matches!(
            error.transient,
            Some(TransientCause::StreamReset | TransientCause::StreamTruncated)
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_probe_lists_models_without_a_completion_and_maps_the_status() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    fake.push(Scripted::json(200, json!({"object": "list", "data": []})));
    fake.push(Scripted::json(404, json!({"error": {"message": "no"}})));
    fake.push(Scripted::json(
        401,
        json!({"error": {"message": "bad key"}}),
    ));
    fake.push(Scripted::json(503, json!({"error": {"message": "busy"}})));
    let mut seen = Vec::new();
    for _ in 0..4 {
        seen.push(provider.probe().await.unwrap());
    }
    assert_eq!(
        seen,
        [
            Reachability::Listed(200),
            Reachability::NoModelsApi,
            Reachability::Rejected(401),
            Reachability::Status(503),
        ]
    );
    let requests = fake.requests();
    assert!(requests.iter().all(|request| request.method == "GET"
        && request.path() == "/v1/models"
        && request.header("authorization") == Some(format!("Bearer {KEY}").as_str())));
}

#[tokio::test]
async fn the_item_trigger_fires_at_twelve_thousand_input_items() {
    let fake = FakeResponses::start().await;
    let provider = ModelProvider::from(provider(&fake, settings()));
    let conversation = |count: usize| {
        let mut messages = vec![RequestMessage::system("You are Quip.")];
        messages.extend((0..count).map(|index| RequestMessage::user(format!("message {index}"))));
        request(messages)
    };
    assert!(!provider.reaches_item_trigger(&conversation(COMPACT_AT_ITEMS - 1)));
    assert!(provider.reaches_item_trigger(&conversation(COMPACT_AT_ITEMS)));
    const { assert!(COMPACT_AT_ITEMS < MAX_INPUT_ITEMS) };
}

#[tokio::test]
async fn too_many_input_items_overflow_before_any_request() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    let mut messages = vec![RequestMessage::system("You are Quip.")];
    messages.extend((0..16_385).map(|index| RequestMessage::user(format!("message {index}"))));
    let conversation = request(messages);
    assert_eq!(provider.count_items(&conversation), 16_385);
    assert!(ModelProvider::from(provider.clone()).reaches_item_trigger(&conversation));
    let error = provider.stream(conversation).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ContextOverflow);
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn subscription_headers_from_a_gateway_notice_once() {
    let fake = FakeResponses::start().await;
    let provider = provider(&fake, settings());
    capture_drained(&fake, &provider, simple()).await;
    assert!(!provider.memory().take_subscription_notice());
    fake.push(responses::text(MODEL, "ok").header("x-codex-primary-used-percent", "12"));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    assert!(provider.memory().take_subscription_notice());
    assert!(!provider.memory().take_subscription_notice());
}

fn chatgpt_token() -> String {
    let segment = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    format!(
        "{}.{}.c2lnbmF0dXJl",
        segment(json!({"alg": "RS256", "typ": "JWT"})),
        segment(json!({"https://api.openai.com/auth": {"chatgpt_plan_type": "plus"}, "exp": 1}))
    )
}

#[tokio::test]
async fn the_chatgpt_backend_and_its_tokens_send_nothing() {
    // The guard under test is not the only thing between this test and
    // chatgpt.com: the egress guard refuses the host too, even under a plain
    // `cargo test`, should the ChatGPT guard ever let the request through.
    egress::deny_non_loopback();
    let fake = FakeResponses::start().await;
    let backend = ResponsesProvider::new(
        endpoint_at("https://chatgpt.com/backend-api/codex", Some(KEY)),
        settings(),
    )
    .unwrap();
    let error = backend.stream(simple()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(
        error.provider_code.as_deref(),
        Some("codex.chatgpt_backend")
    );

    let token = chatgpt_token();
    let as_bearer =
        ResponsesProvider::new(endpoint_at(&fake.base_url(), Some(&token)), settings()).unwrap();
    let mut as_header = endpoint_at(&fake.base_url(), Some(KEY));
    as_header.headers = vec![ProviderHeader {
        name: "x-upstream-auth".into(),
        value: Secret::new(&format!("Bearer {token}")),
        source: "env_http_headers of model_providers.gateway".into(),
    }];
    let mut as_query = endpoint_at(&fake.base_url(), Some(KEY));
    as_query.query = vec![("token".into(), Secret::new(&token))];
    fake.push(responses::text(MODEL, "never served"));
    for provider in [
        as_bearer,
        ResponsesProvider::new(as_header, settings()).unwrap(),
        ResponsesProvider::new(as_query, settings()).unwrap(),
    ] {
        let error = provider.stream(simple()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused);
        assert_eq!(error.provider_code.as_deref(), Some("codex.chatgpt_token"));
        assert!(!error.message.contains(&token));
        assert!(!format!("{error:?}").contains(&token));
    }
    assert!(fake.requests().is_empty(), "the fake received a request");
    assert_eq!(fake.remaining(), 1);
}

#[tokio::test]
async fn credentials_appear_only_where_sent_and_never_in_errors() {
    let fake = FakeResponses::start().await;
    let key = Sentinel::new();
    let header = Sentinel::new();
    let query = Sentinel::new();
    let mut endpoint = endpoint_at(&fake.base_url(), Some(key.as_str()));
    endpoint.headers = vec![ProviderHeader {
        name: "x-gateway-key".into(),
        value: Secret::new(header.as_str()),
        source: "env_http_headers of model_providers.gateway".into(),
    }];
    endpoint.query = vec![("key".into(), Secret::new(query.as_str()))];
    let provider = ResponsesProvider::new(endpoint, settings()).unwrap();
    let captured = capture_drained(&fake, &provider, simple()).await;
    assert_eq!(
        captured.header("authorization"),
        Some(format!("Bearer {}", key.as_str()).as_str())
    );
    assert_eq!(captured.header("x-gateway-key"), Some(header.as_str()));
    assert_eq!(
        captured.query(),
        Some(format!("key={}", query.as_str()).as_str())
    );
    for sentinel in [&key, &header, &query] {
        sentinel.assert_absent("the body", &captured.body);
    }
    // The query value is in the target, so only whole values are checked
    // there: every sentinel starts with the same eight characters.
    assert!(!captured.target.contains(key.as_str()));
    assert!(!captured.target.contains(header.as_str()));

    // A server that echoes the credentials back: errors and Debug output
    // are scrubbed.
    let echo = format!(
        "bad key {} (header {}, query {})",
        key.as_str(),
        header.as_str(),
        query.as_str()
    );
    let scripted = [
        responses::error(400, "invalid_request_error", Some("weird"), &echo),
        responses::error(401, "invalid_request_error", Some("invalid_api_key"), &echo),
        responses::error(500, "server_error", None, &echo),
        responses::failed(MODEL, "server_error", &echo),
        Scripted::sse(vec![SseFrame::event(
            "error",
            json!({"type": "error", "code": "weird", "message": echo}),
        )]),
        Scripted::raw(502, echo.clone()),
    ];
    for response in scripted {
        fake.push(response);
        let error = stream_error(&provider).await;
        for (what, sentinel) in [
            ("the key", &key),
            ("the header", &header),
            ("the query", &query),
        ] {
            sentinel.assert_absent(what, &error.message);
            sentinel.assert_absent(what, format!("{error:?}"));
            sentinel.assert_absent(what, error.provider_code.clone().unwrap_or_default());
        }
    }
    for sentinel in [&key, &header, &query] {
        sentinel.assert_absent("the provider's Debug", format!("{provider:?}"));
    }
    let credentials = provider.redaction_credentials();
    for sentinel in [&key, &header, &query] {
        sentinel.assert_absent("the credential set's Debug", format!("{credentials:?}"));
    }
}

#[tokio::test]
async fn the_model_provider_routes_responses_without_counting_or_output_limits() {
    let fake = FakeResponses::start().await;
    let mut settings = settings();
    settings.id = Some("codex/gpt-5.5".into());
    let model = ModelProvider::from(provider(&fake, settings));
    assert_eq!(model.model(), "codex/gpt-5.5");
    assert_eq!(model.image_tokens(), ImageTokenProfile::OpenAiResponses);
    assert!(!model.supports_token_counting());
    assert!(!model.counts_unanchored());
    assert_eq!(model.summary_reasoning(), None);
    assert_eq!(model.request_output_tokens(32_768, 1_000), None);
    assert_eq!(
        model.count_tokens(&simple()).await.unwrap_err().kind,
        ErrorKind::Unsupported
    );
    let model = model.without_cache_store();
    fake.push(responses::text(MODEL, "routed"));
    let response = model.complete(simple()).await.unwrap();
    assert_eq!(response.text, "routed");
    let body = fake.requests()[0].json();
    assert_eq!(body["store"], false);
    assert!(body.get("max_output_tokens").is_none());
}
