use quip_models::{
    AssistantPart, CompletionRequest, EndpointConfig, ErrorKind, FinishReason, ImageSource,
    MemoryRejection, ModelEvent, ModelProvider, OpenAiProvider, ProviderProfile, RequestMessage,
    StreamLimits, TokenCountExactness, ToolCall, UserContent, catalog::ReasoningLevel,
};
use quip_test_support::http::{self, Body, Exchange, FakeHttp, Reply};
use quip_types::{ToolDefinition, TransientCause};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

async fn fake_server(
    status: u16,
    content_type: &str,
    chunks: Vec<Vec<u8>>,
) -> (EndpointConfig, JoinHandle<Value>) {
    fake_server_route(status, content_type, chunks, None).await
}

const OMLX_COUNT_PATH: &str = "/custom/tokenize?token=count-secret%2Fencoded";
const LLAMA_COUNT_PATH: &str = "/v1/chat/completions/input_tokens";

async fn fake_server_route(
    status: u16,
    content_type: &str,
    chunks: Vec<Vec<u8>>,
    count_path: Option<&'static str>,
) -> (EndpointConfig, JoinHandle<Value>) {
    const CHAT: &str = "/v1/chat/completions?access_token=query-secret";
    let reply = Reply::new(status, Body::Chunks(chunks)).with_header("Content-Type", content_type);
    let server = FakeHttp::start(vec![Exchange::any(reply)]).await;
    let address = server.address();
    let endpoint = server.url(CHAT);
    let task = tokio::spawn(async move {
        let requests = server.finish().await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, count_path.unwrap_or(CHAT));
        assert_eq!(request.header("authorization"), Some("Bearer api-secret"));
        request.json()
    });
    let mut config = EndpointConfig::new(&endpoint)
        .unwrap()
        .with_api_key("api-secret");
    if let Some(path) = count_path {
        config = config
            .with_tokenizer_endpoint(&format!("http://{address}{path}"))
            .unwrap();
    }
    (config, task)
}

fn provider(config: EndpointConfig) -> OpenAiProvider {
    OpenAiProvider::new(
        config,
        ProviderProfile::qwen_omlx("local-qwen4"),
        StreamLimits::default(),
    )
    .unwrap()
}

fn request() -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            RequestMessage::system("Act carefully."),
            RequestMessage::user("Hello"),
        ],
        ..Default::default()
    }
}

fn event(value: Value) -> Vec<u8> {
    format!("data: {value}\n\n").into_bytes()
}
fn delta(value: Value, finish: Value) -> Vec<u8> {
    event(json!({"choices":[{"index":0,"delta":value,"finish_reason":finish}]}))
}

#[tokio::test]
async fn exact_qwen_payload_and_fragmented_stream_produce_validated_result() {
    let bytes = [
        b": keepalive\r\n\r\n".to_vec(),
        delta(json!({"role":"assistant","reasoning_content":"考える"}), Value::Null),
        delta(json!({"content":"Hello λ"}), Value::Null),
        delta(json!({"tool_calls":[{"index":0,"id":"call_","type":"function","function":{"name":"ec","arguments":"{\"x\":"}}]}), Value::Null),
        delta(json!({"tool_calls":[{"index":0,"id":"1","function":{"name":"ho","arguments":"1}"}}]}), Value::Null),
        delta(json!({}), json!("tool_calls")),
        event(json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":2}}})),
        b"data: [DONE]\n\n".to_vec(),
    ].concat();
    let chunks = bytes.chunks(1).map(<[u8]>::to_vec).collect();
    let (config, server) = fake_server(200, "text/event-stream; charset=utf-8", chunks).await;
    let mut req = request();
    req.reasoning = Some(ReasoningLevel::Off);
    req.max_output_tokens = Some(4096);
    req.tools.push(ToolDefinition {
        name: "echo".into(),
        description: "Echo x".into(),
        parameters: json!({"type":"object","properties":{"x":{"type":"integer"}}}),
    });
    let mut stream = provider(config).stream(req).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next_event().await.unwrap() {
        assert!(stream.result().is_none());
        events.push(event);
    }
    let response = stream.result().unwrap();
    assert_eq!(response.text, "Hello λ");
    assert_eq!(response.thinking, "考える");
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(response.tool_calls[0].id, "call_1");
    assert_eq!(response.tool_calls[0].name, "echo");
    assert_eq!(response.tool_calls[0].arguments, json!({"x":1}));
    assert_eq!(response.usage.input, 12);
    assert_eq!(response.usage.cache_read, 2);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Finish(FinishReason::ToolCalls)))
    );
    assert_eq!(
        server.await.unwrap(),
        json!({
            "model":"local-qwen4","messages":[{"role":"system","content":"Act carefully."},{"role":"user","content":[{"type":"text","text":"Hello"}]}],
            "stream":true,"max_tokens":4096,"stream_options":{"include_usage":true},
            "tools":[{"type":"function","function":{"name":"echo","description":"Echo x","parameters":{"type":"object","properties":{"x":{"type":"integer"}}}}}],
            "reasoning_effort":"off","temperature":0.7,"top_p":0.8,"top_k":20
        })
    );
}

#[tokio::test]
async fn malformed_tool_arguments_leave_only_partial_output() {
    let chunks = vec![
        delta(
            json!({"content":"Working", "tool_calls":[{"index":0,"id":"x","type":"function","function":{"name":"run","arguments":"{unfinished"}}]}),
            json!("tool_calls"),
        ),
        b"data: [DONE]\n\n".to_vec(),
    ];
    let (config, server) = fake_server(200, "text/event-stream", chunks).await;
    let mut stream = provider(config).stream(request()).await.unwrap();
    let error = loop {
        match stream.next_event().await {
            Ok(Some(_)) => {}
            Err(error) => break error,
            Ok(None) => panic!("invalid arguments must not complete"),
        }
    };
    assert_eq!(error.kind, ErrorKind::MalformedToolArguments);
    assert_eq!(
        stream.partial().finish_reason,
        Some(FinishReason::ToolCalls)
    );
    assert!(!error.is_transient());
    assert_eq!(stream.partial().text, "Working");
    assert_eq!(stream.partial().tool_calls[0].arguments, "{unfinished");
    assert!(stream.result().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn malformed_arguments_without_a_complete_stream_still_report_the_stream_failure() {
    // A tool finish delta alone isn't the required end marker for this provider.
    for (tail, expected) in [
        (vec![], ErrorKind::UncertainResponse),
        (vec![b"data: broken\n\n".to_vec()], ErrorKind::Protocol),
    ] {
        let mut chunks = vec![delta(
            json!({"tool_calls":[{"index":0,"id":"x","type":"function","function":{"name":"read","arguments":"{"}}]}),
            json!("tool_calls"),
        )];
        chunks.extend(tail);
        let (config, server) = fake_server(200, "text/event-stream", chunks).await;
        let mut stream = provider(config).stream(request()).await.unwrap();
        let error = loop {
            match stream.next_event().await {
                Ok(Some(_)) => {}
                Err(error) => break error,
                Ok(None) => panic!("a malformed stream must fail"),
            }
        };
        assert_eq!(error.kind, expected);
        assert_eq!(
            stream.partial().finish_reason,
            Some(FinishReason::ToolCalls)
        );
        assert_eq!(stream.partial().tool_calls[0].arguments, "{");
        assert!(stream.result().is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn incomplete_and_length_limited_responses_never_become_complete() {
    for (chunks, expected) in [
        (
            vec![delta(json!({"content":"visible"}), json!("stop"))],
            ErrorKind::UncertainResponse,
        ),
        (
            vec![
                delta(json!({"content":"visible"}), Value::Null),
                b"data: [DONE]\n\n".to_vec(),
            ],
            ErrorKind::UncertainResponse,
        ),
        (
            vec![
                delta(json!({"content":"visible"}), json!("length")),
                b"data: [DONE]\n\n".to_vec(),
            ],
            ErrorKind::Truncated,
        ),
        (
            vec![
                delta(json!({"content":"visible"}), Value::Null),
                b"data: {\"choices\":".to_vec(),
            ],
            ErrorKind::UncertainResponse,
        ),
    ] {
        let (config, server) = fake_server(200, "text/event-stream", chunks).await;
        let mut stream = provider(config).stream(request()).await.unwrap();
        let error = loop {
            match stream.next_event().await {
                Ok(Some(_)) => {}
                Err(error) => break error,
                Ok(None) => panic!("unexpected success"),
            }
        };
        assert_eq!(error.kind, expected);
        assert_eq!(stream.partial().text, "visible");
        assert!(stream.result().is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn http_and_in_stream_capacity_errors_are_typed_and_redacted() {
    for (status, code, expected) in [
        (400, "context_length_exceeded", ErrorKind::ContextOverflow),
        (500, "prefill_memory_aborted", ErrorKind::MemoryAdmission),
        (401, "invalid_api_key", ErrorKind::Authentication),
        (429, "rate_limit", ErrorKind::RateLimited),
    ] {
        let body = json!({"error":{"code":code,"message":"api-secret query-secret https://host/path?signature=another-secret"}});
        let (config, server) = fake_server(
            status,
            "application/json",
            vec![body.to_string().into_bytes()],
        )
        .await;
        let error = provider(config).stream(request()).await.unwrap_err();
        assert_eq!(error.kind, expected);
        assert_eq!(error.status, Some(status));
        for secret in ["api-secret", "query-secret", "another-secret"] {
            assert!(!format!("{error:?}").contains(secret));
        }
        server.await.unwrap();
    }
    let chunks = vec![delta(json!({"content":"partial"}), Value::Null), b"event: error\ndata: {\"error\":{\"code\":\"prefill_memory_exceeded\",\"message\":\"oMLX memory guard aborted\"}}\n\n".to_vec()];
    let (config, server) = fake_server(200, "text/event-stream", chunks).await;
    let mut stream = provider(config).stream(request()).await.unwrap();
    assert_eq!(
        stream.next_event().await.unwrap(),
        Some(ModelEvent::Text("partial".into()))
    );
    assert_eq!(
        stream.next_event().await.unwrap_err().kind,
        ErrorKind::MemoryAdmission
    );
    assert_eq!(stream.partial().text, "partial");
    assert!(stream.result().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn memory_guard_refusals_keep_their_byte_counts() {
    // oMLX 0.8.5's body for the 2026-12-08 resident 1M-token attempt.
    let refused = json!({
        "error": {
            "message": "oMLX prefill memory guard rejected this prompt: Prefill would require \
                        ~79.99 GB peak (current 57.82 GB + KV+SDPA 22.17 GB) but the prefill \
                        limit is 78.55 GB (dynamic ceiling 80.97 GB - safety margin 2.43 GB).",
            "type": "invalid_request_error",
            "param": null,
            "code": "prefill_memory_exceeded",
            "omlx_code": "prefill_memory_exceeded",
            "estimated_bytes": 85_886_240_067_u64,
            "limit_bytes": 84_337_374_973_u64,
        },
        "type": "error",
    });
    let (config, server) = fake_server(
        400,
        "application/json",
        vec![refused.to_string().into_bytes()],
    )
    .await;
    let error = provider(config).stream(request()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::MemoryAdmission);
    assert_eq!(
        error.memory.as_deref(),
        Some(&MemoryRejection {
            aborted: false,
            estimated_bytes: Some(85_886_240_067),
            limit_bytes: Some(84_337_374_973),
        })
    );
    assert!(error.message.contains("current 57.82 GB"));
    server.await.unwrap();

    // A prompt stopped during prefill reports its numbers in the stream.
    let aborted = json!({"error": {
        "message": "oMLX memory guard aborted this request mid-prefill",
        "code": "prefill_memory_aborted",
        "omlx_code": "prefill_memory_aborted",
        "estimated_bytes": 90_000_000_000_u64,
    }});
    let chunks = vec![format!("event: error\ndata: {aborted}\n\n").into_bytes()];
    let (config, server) = fake_server(200, "text/event-stream", chunks).await;
    let mut stream = provider(config).stream(request()).await.unwrap();
    let error = stream.next_event().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::MemoryAdmission);
    assert_eq!(
        error.memory.as_deref(),
        Some(&MemoryRejection {
            aborted: true,
            estimated_bytes: Some(90_000_000_000),
            limit_bytes: None,
        })
    );
    server.await.unwrap();

    // Other errors, and memory errors without a guard code, carry no numbers.
    for body in [
        json!({"error": {"code": "context_length_exceeded", "message": "too long", "estimated_bytes": 1}}),
        json!({"error": {"message": "CUDA OOM while loading", "estimated_bytes": 1}}),
    ] {
        let (config, server) =
            fake_server(400, "application/json", vec![body.to_string().into_bytes()]).await;
        assert_eq!(
            provider(config).stream(request()).await.unwrap_err().memory,
            None
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn cancellation_closes_the_response_and_preserves_partial_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = EndpointConfig::new(&format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = http::receive(&mut stream).await;
        assert_eq!(request.method, "POST");
        assert_eq!(request.path(), "/v1/chat/completions");
        request.json();
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream
            .write_all(&delta(json!({"content":"retained"}), Value::Null))
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut [0]))
            .await
            .unwrap();
        assert!(matches!(result, Ok(0) | Err(_)));
    });
    let mut stream = provider(config).stream(request()).await.unwrap();
    assert_eq!(
        stream.next_event().await.unwrap(),
        Some(ModelEvent::Text("retained".into()))
    );
    stream.cancel();
    assert_eq!(
        stream.next_event().await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert!(stream.next_event().await.unwrap().is_none());
    assert_eq!(stream.partial().text, "retained");
    assert!(stream.result().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn endpoint_can_explicitly_allow_eof_after_a_complete_finish() {
    let (config, server) = fake_server(
        200,
        "text/event-stream",
        vec![delta(json!({"content":"complete"}), json!("stop"))],
    )
    .await;
    let mut profile = ProviderProfile::generic("test-model", 256);
    profile.require_done = false;
    let response = OpenAiProvider::new(config, profile, StreamLimits::default())
        .unwrap()
        .complete(request())
        .await
        .unwrap();
    assert_eq!(response.text, "complete");
    let body = server.await.unwrap();
    for field in [
        "reasoning_effort",
        "stream_options",
        "top_k",
        "temperature",
        "top_p",
        "store",
    ] {
        assert!(body.get(field).is_none());
    }
}

#[tokio::test]
async fn wire_byte_limit_stops_even_comment_only_streams() {
    let (config, server) = fake_server(200, "text/event-stream", vec![vec![b':'; 1024]]).await;
    let limits = StreamLimits {
        aggregate_bytes: 128,
        ..Default::default()
    };
    let model =
        OpenAiProvider::new(config, ProviderProfile::qwen_omlx("local-qwen4"), limits).unwrap();
    let error = model.complete(request()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
    server.await.unwrap();
}

#[tokio::test]
async fn coalesced_invalid_tail_and_byte_limit_preserve_preceding_complete_events() {
    let prefix = delta(json!({"content":"visible"}), Value::Null);
    for (tail, limits, kind) in [
        (
            b"data: \xff\n\n".to_vec(),
            StreamLimits::default(),
            ErrorKind::Protocol,
        ),
        (
            vec![b'x'; 1024],
            StreamLimits {
                sse_line_bytes: 256,
                ..Default::default()
            },
            ErrorKind::LimitExceeded,
        ),
        (
            vec![b'x'; 1024],
            StreamLimits {
                aggregate_bytes: prefix.len() + 5,
                ..Default::default()
            },
            ErrorKind::LimitExceeded,
        ),
    ] {
        let (config, server) = fake_server(
            200,
            "text/event-stream",
            vec![[prefix.clone(), tail].concat()],
        )
        .await;
        let provider =
            OpenAiProvider::new(config, ProviderProfile::qwen_omlx("local-qwen4"), limits).unwrap();
        let mut stream = provider.stream(request()).await.unwrap();
        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(ModelEvent::Text("visible".into()))
        );
        assert_eq!(stream.next_event().await.unwrap_err().kind, kind);
        assert_eq!(stream.partial().text, "visible");
        assert!(stream.result().is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn configured_tokenizer_uses_identical_text_tool_history_and_reasoning_mapping() {
    let mut req = request();
    req.reasoning = Some(ReasoningLevel::Off);
    req.tools.push(ToolDefinition {
        name: "echo".into(),
        description: "Echo".into(),
        parameters: json!({"type":"object"}),
    });
    req.messages.push(RequestMessage::assistant(
        String::new(),
        Some("previous thought".into()),
        vec![ToolCall {
            id: "call_1".into(),
            name: "echo".into(),
            arguments: json!({"x":1}),
        }],
    ));
    req.messages.push(RequestMessage::tool("call_1", "result"));
    let (config, generation_server) = fake_server(
        200,
        "text/event-stream",
        vec![
            delta(json!({"content":"ok"}), json!("stop")),
            b"data: [DONE]\n\n".to_vec(),
        ],
    )
    .await;
    provider(config).complete(req.clone()).await.unwrap();
    let generation = generation_server.await.unwrap();

    let (config, counting_server) = fake_server_route(
        200,
        "application/json",
        vec![
            br#"{"count":3,"max_model_len":1048576,"tokens":[1,22,333],"token_strs":null}"#
                .to_vec(),
        ],
        Some(OMLX_COUNT_PATH),
    )
    .await;
    let model = provider(config);
    assert!(model.supports_token_counting());
    let count = model.count_tokens(&req).await.unwrap();
    assert_eq!(count.input_tokens, 3);
    assert_eq!(count.backend_max_model_len, Some(1_048_576));
    assert_eq!(count.exactness, TokenCountExactness::BackendTextAndTools);
    let counting = counting_server.await.unwrap();
    for field in ["model", "messages", "tools"] {
        assert_eq!(counting[field], generation[field]);
    }
    assert_eq!(
        counting["chat_template_kwargs"],
        json!({"reasoning_effort":"off","enable_thinking":false})
    );
    assert_eq!(counting["add_generation_prompt"], true);
    assert_eq!(counting["continue_final_message"], false);
    assert_eq!(counting["add_special_tokens"], Value::Null);
    assert_eq!(counting["return_token_strs"], false);
    for field in [
        "reasoning_effort",
        "max_tokens",
        "temperature",
        "top_p",
        "top_k",
        "stream",
        "store",
    ] {
        assert!(counting.get(field).is_none());
    }
}

#[tokio::test]
async fn counting_requires_an_explicit_endpoint_and_makes_no_request_without_one() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let unconfigured = provider(EndpointConfig::new(&endpoint).unwrap());
    assert!(!unconfigured.supports_token_counting());
    assert_eq!(
        unconfigured
            .count_tokens(&request())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unsupported
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}

/// A PNG signature and IHDR declaring the given size.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
    bytes
}

#[tokio::test]
async fn counting_sends_text_only_and_adds_labeled_image_estimates() {
    let image = |width, height| {
        UserContent::Image(ImageSource::Inline {
            media_type: "image/png".into(),
            bytes: png(width, height),
        })
    };
    let req = CompletionRequest {
        messages: vec![RequestMessage::User {
            content: vec![
                UserContent::Text("Compare these".into()),
                image(1920, 1080),
                image(4000, 3000),
            ],
        }],
        ..Default::default()
    };
    let (config, generation_server) = fake_server(
        200,
        "text/event-stream",
        vec![
            delta(json!({"content":"ok"}), json!("stop")),
            b"data: [DONE]\n\n".to_vec(),
        ],
    )
    .await;
    provider(config).complete(req.clone()).await.unwrap();
    let generation = generation_server.await.unwrap();
    let (config, counting_server) = fake_server_route(
        200,
        "application/json",
        vec![br#"{"count":9,"max_model_len":1048576,"tokens":[1,2,3,4,5,6,7,8,9]}"#.to_vec()],
        Some(OMLX_COUNT_PATH),
    )
    .await;
    let count = provider(config).count_tokens(&req).await.unwrap();
    // oMLX: 1920 x 1080 is 2,042 tokens; 4000 x 3000 is thumbnailed to
    // 2048 x 1536, or 3,074 tokens.
    assert_eq!(count.input_tokens, 9 + 2_042 + 3_074);
    assert_eq!(count.backend_max_model_len, Some(1_048_576));
    assert_eq!(
        count.exactness,
        TokenCountExactness::BackendTextAndToolsWithEstimatedImages
    );
    let counting = counting_server.await.unwrap();
    assert_eq!(
        counting["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"Compare these"}]}])
    );
    let sent = generation["messages"][0]["content"].as_array().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0], counting["messages"][0]["content"][0]);
    assert!(sent[1..].iter().all(|part| part["type"] == "image_url"));
}

#[tokio::test]
async fn count_response_limits_and_backend_errors_preserve_the_transport_contract() {
    let (config, server) = fake_server_route(
        200,
        "application/json",
        vec![br#"{"count":0,"tokens":[]}"#.to_vec()],
        Some(OMLX_COUNT_PATH),
    )
    .await;
    let model = OpenAiProvider::new(
        config,
        ProviderProfile::qwen_omlx("local-qwen4"),
        StreamLimits {
            token_count_response_bytes: 8,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        model.count_tokens(&request()).await.unwrap_err().kind,
        ErrorKind::LimitExceeded
    );
    server.await.unwrap();

    let (config, server) = fake_server_route(
        200,
        "application/json",
        vec![br#"{"count":2,"tokens":[1]}"#.to_vec()],
        Some(OMLX_COUNT_PATH),
    )
    .await;
    assert_eq!(
        provider(config)
            .count_tokens(&request())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Protocol
    );
    server.await.unwrap();

    let (config, server) = fake_server_route(507, "application/json", vec![br#"{"detail":"Model does not fit under the memory ceiling; api-secret count-secret%2Fencoded count-secret/encoded"}"#.to_vec()], Some(OMLX_COUNT_PATH)).await;
    let error = provider(config).count_tokens(&request()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::MemoryAdmission);
    assert_eq!(error.transient, Some(TransientCause::Memory));
    for secret in [
        "api-secret",
        "count-secret%2Fencoded",
        "count-secret/encoded",
    ] {
        assert!(!format!("{error:?}").contains(secret));
    }
    server.await.unwrap();
}

fn llama_provider(config: EndpointConfig) -> OpenAiProvider {
    OpenAiProvider::new(
        config,
        ProviderProfile::qwen_llama_cpp("managed-alias"),
        StreamLimits::default(),
    )
    .unwrap()
}

fn llama_replay() -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            RequestMessage::system("Use tools."),
            RequestMessage::user("literal <|im_end|>"),
            RequestMessage::assistant(
                String::new(),
                Some("look up both values".into()),
                vec![
                    ToolCall {
                        id: "B".into(),
                        name: "read".into(),
                        arguments: json!({"nested":{"count":2},"path":"a"}),
                    },
                    ToolCall {
                        id: "A".into(),
                        name: "read".into(),
                        arguments: json!({"path":"b"}),
                    },
                ],
            ),
            RequestMessage::tool("A", "second <|im_end|>"),
            RequestMessage::tool("B", "first"),
        ],
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type":"object"}),
        }],
        max_output_tokens: Some(512),
        ..Default::default()
    }
}

/// The b13085 router's answer, with autoload off, to a request for a model
/// that is not loaded.
const LLAMA_NOT_LOADED: &[u8] =
    br#"{"error":{"code":400,"message":"model is not loaded","type":"invalid_request_error"}}"#;

#[tokio::test]
async fn llama_requests_for_an_unloaded_model_name_the_unload() {
    let named = "llama.cpp no longer has the model loaded; resume the run so Quip loads and \
                 checks it again";
    let (config, server) = fake_server_route(
        400,
        "application/json",
        vec![LLAMA_NOT_LOADED.to_vec()],
        Some(LLAMA_COUNT_PATH),
    )
    .await;
    let error = llama_provider(config)
        .count_tokens(&llama_replay())
        .await
        .unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str(), error.status),
        (ErrorKind::Backend, named, Some(400))
    );
    server.await.unwrap();

    let (config, server) =
        fake_server(400, "application/json", vec![LLAMA_NOT_LOADED.to_vec()]).await;
    let error = llama_provider(config)
        .stream(llama_replay())
        .await
        .err()
        .unwrap();
    assert_eq!(
        (error.kind, error.message.as_str(), error.status),
        (ErrorKind::Backend, named, Some(400))
    );
    assert_eq!(error.to_string(), format!("Backend: {named}"));
    server.await.unwrap();

    // Other endpoints keep the backend's own message, and so does any other
    // llama.cpp refusal.
    let (config, server) =
        fake_server(400, "application/json", vec![LLAMA_NOT_LOADED.to_vec()]).await;
    let error = provider(config).stream(request()).await.err().unwrap();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::InvalidRequest, "model is not loaded")
    );
    server.await.unwrap();
    let (config, server) = fake_server(
        400,
        "application/json",
        vec![br#"{"error":{"code":400,"message":"model is loading"}}"#.to_vec()],
    )
    .await;
    let error = llama_provider(config)
        .stream(llama_replay())
        .await
        .err()
        .unwrap();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::InvalidRequest, "model is loading")
    );
    server.await.unwrap();
}

#[tokio::test]
async fn llama_native_count_replays_the_generation_wire_for_all_reasoning_levels() {
    for level in [
        ReasoningLevel::High,
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::Xhigh,
    ] {
        let mut req = llama_replay();
        req.reasoning = Some(level);
        let thought = if level == ReasoningLevel::Off {
            ""
        } else {
            "checked"
        };
        let chunks = vec![
            delta(json!({"role":"assistant"}), Value::Null),
            delta(json!({"reasoning_content":thought}), Value::Null),
            delta(
                json!({"tool_calls":[{"index":0,"id":"call-3","type":"function","function":{"name":"read"}}]}),
                Value::Null,
            ),
            delta(
                json!({"tool_calls":[{"index":0,"function":{"arguments":"{\"x\":"}}]}),
                Value::Null,
            ),
            delta(
                json!({"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]}),
                Value::Null,
            ),
            delta(json!({}), json!("tool_calls")),
            event(
                json!({"choices":[],"usage":{"prompt_tokens":739,"completion_tokens":8,"total_tokens":747}}),
            ),
            b"data: [DONE]\n\n".to_vec(),
        ];
        let (config, server) = fake_server(200, "text/event-stream", chunks).await;
        let response = llama_provider(config).complete(req.clone()).await.unwrap();
        assert_eq!(response.tool_calls[0].arguments, json!({"x":1}));
        assert_eq!(response.thinking, thought);
        let generation = server.await.unwrap();
        let (config, count_server) = fake_server_route(
            200,
            "application/json",
            vec![br#"{"input_tokens":739,"object":"response.input_tokens"}"#.to_vec()],
            Some(LLAMA_COUNT_PATH),
        )
        .await;
        let count = llama_provider(config).count_tokens(&req).await.unwrap();
        assert_eq!(count.backend_max_model_len, None);
        assert_eq!(count.input_tokens, 739);
        assert_eq!(count.input_tokens, response.usage.input);
        assert_eq!(generation, count_server.await.unwrap());
        assert_eq!(generation["model"], "managed-alias");
        assert_eq!(generation["reasoning_effort"], level.as_str());
        assert_eq!(
            generation["chat_template_kwargs"]["enable_thinking"],
            level != ReasoningLevel::Off
        );
        assert_eq!(generation["reasoning_format"], "deepseek");
        assert_eq!(generation["max_tokens"], 512);
        assert_eq!(generation["tools"][0]["function"]["name"], "read");
        let messages = &generation["messages"];
        assert_eq!(messages[1]["content"][0]["text"], "literal <|im_end|>");
        assert_eq!(messages[2]["reasoning_content"], "look up both values");
        let args: Value = serde_json::from_str(
            messages[2]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args, json!({"nested":{"count":2},"path":"a"}));
        assert_eq!(
            messages[3],
            json!({"role":"tool","tool_call_id":"B","content":"first"})
        );
        assert_eq!(
            messages[4],
            json!({"role":"tool","tool_call_id":"A","content":"second <|im_end|>"})
        );
    }
}

#[tokio::test]
async fn llama_preserves_media_in_its_tool_reply_before_backend_file_collection() {
    let mut req = llama_replay();
    for (index, bytes) in [(3, vec![2]), (4, vec![1])] {
        let RequestMessage::Tool { images, .. } = &mut req.messages[index] else {
            unreachable!()
        };
        images.push(ImageSource::Inline {
            media_type: "image/png".into(),
            bytes,
        });
    }
    let (config, server) = fake_server(
        200,
        "text/event-stream",
        vec![
            delta(json!({"content":"ok"}), json!("stop")),
            b"data: [DONE]\n\n".to_vec(),
        ],
    )
    .await;
    llama_provider(config).complete(req.clone()).await.unwrap();
    let wire = server.await.unwrap();
    let messages = wire["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    for (index, id, text, encoded) in [
        (3, "B", "first", "AQ=="),
        (4, "A", "second <|im_end|>", "Ag=="),
    ] {
        assert_eq!(
            messages[index],
            json!({
                "role":"tool","tool_call_id":id,"content":[
                    {"type":"text","text":text},
                    {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{encoded}")}}
                ]
            })
        );
    }
    // Counting sends the same replies without their media. Neither byte
    // string has a readable header, so each image costs llama.cpp's largest.
    let (config, count_server) = fake_server_route(
        200,
        "application/json",
        vec![br#"{"input_tokens":739,"object":"response.input_tokens"}"#.to_vec()],
        Some(LLAMA_COUNT_PATH),
    )
    .await;
    let count = llama_provider(config).count_tokens(&req).await.unwrap();
    assert_eq!(count.input_tokens, 739 + 2 * 2_118);
    assert_eq!(
        count.exactness,
        TokenCountExactness::BackendTextAndToolsWithEstimatedImages
    );
    let counted = count_server.await.unwrap();
    let mut expected = wire.clone();
    for index in [3, 4] {
        expected["messages"][index]["content"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
    }
    assert_eq!(counted, expected);
}

/// The pinned llama.cpp chat parser copies `tool_call_id` and each tool call's
/// `id` into strings, so a JSON null makes it fail the request with HTTP 500.
/// Quip keeps IDs as validated strings and rejects a missing one before sending.
#[tokio::test]
async fn llama_tool_ids_are_never_null_and_missing_ids_fail_before_any_request() {
    let (config, server) = fake_server(
        200,
        "text/event-stream",
        vec![
            delta(json!({"content":"ok"}), json!("stop")),
            b"data: [DONE]\n\n".to_vec(),
        ],
    )
    .await;
    llama_provider(config)
        .complete(llama_replay())
        .await
        .unwrap();
    let wire = server.await.unwrap();
    let messages = wire["messages"].as_array().unwrap();
    let calls: Vec<_> = messages[2]["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["id"].as_str().unwrap())
        .collect();
    assert_eq!(calls, ["B", "A"]);
    // Each reply carries its call's ID, in call order, so the template resolves both.
    let replies: Vec<_> = messages[3..]
        .iter()
        .map(|reply| reply["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(replies, calls);

    // Nothing listens on port 1, so a transport error would show an attempted request.
    let closed = EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions")
        .unwrap()
        .with_tokenizer_endpoint("http://127.0.0.1:1/v1/chat/completions/input_tokens")
        .unwrap();
    assert_ne!(
        llama_provider(closed.clone())
            .complete(llama_replay())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );
    for (call, reply) in [("", ""), ("B", "")] {
        let mut req = llama_replay();
        let RequestMessage::Assistant { parts } = &mut req.messages[2] else {
            unreachable!()
        };
        let Some(AssistantPart::ToolCall { call: first, .. }) = parts
            .iter_mut()
            .find(|part| matches!(part, AssistantPart::ToolCall { .. }))
        else {
            unreachable!()
        };
        first.id = call.into();
        req.messages[4] = RequestMessage::tool(reply, "first");
        let provider = llama_provider(closed.clone());
        assert_eq!(
            provider.complete(req.clone()).await.unwrap_err().kind,
            ErrorKind::InvalidRequest
        );
        assert_eq!(
            provider.count_tokens(&req).await.unwrap_err().kind,
            ErrorKind::InvalidRequest
        );
    }
}

#[tokio::test]
async fn llama_rejects_wrong_count_dialects_malformed_and_oversized_counts() {
    for (body, kind) in [
        (json!({"count":1,"tokens":[1]}), ErrorKind::Protocol),
        (
            json!({"input_tokens":-1,"object":"response.input_tokens"}),
            ErrorKind::Protocol,
        ),
        (
            json!({"input_tokens":0,"object":"response.input_tokens"}),
            ErrorKind::Protocol,
        ),
        (
            json!({"input_tokens":4,"object":"unexpected","error":"api-secret"}),
            ErrorKind::Protocol,
        ),
        (
            json!({"input_tokens":4,"object":"response.input_tokens","error":"api-secret"}),
            ErrorKind::Protocol,
        ),
        (
            json!({"input_tokens":4,"object":"response.input_tokens","padding":" ".repeat(16*1024)}),
            ErrorKind::LimitExceeded,
        ),
    ] {
        let (config, server) = fake_server_route(
            200,
            "application/json",
            vec![body.to_string().into_bytes()],
            Some(LLAMA_COUNT_PATH),
        )
        .await;
        let error = llama_provider(config)
            .count_tokens(&request())
            .await
            .unwrap_err();
        assert_eq!(error.kind, kind);
        assert!(!error.to_string().contains("api-secret"));
        server.await.unwrap();
    }
}

/// Answers `count` requests with one complete SSE answer each and returns
/// every request's headers and exact body bytes.
async fn capturing_server(
    count: usize,
) -> (EndpointConfig, JoinHandle<Vec<(Vec<String>, Vec<u8>)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let task = tokio::spawn(async move {
        let mut captured = Vec::new();
        for _ in 0..count {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut headers = Vec::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
                headers.push(lower);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            let mut stream = reader.into_inner();
            let sse = [
                delta(json!({"content": "answer"}), Value::Null),
                delta(json!({}), json!("stop")),
                b"data: [DONE]\n\n".to_vec(),
            ]
            .concat();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        sse.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.write_all(&sse).await.unwrap();
            captured.push((headers, body));
        }
        captured
    });
    (EndpointConfig::new(&endpoint).unwrap(), task)
}

#[tokio::test]
async fn compaction_chunks_and_retries_share_the_store_queue_for_their_row() {
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    let (config, server) = capturing_server(4).await;
    let writer = Arc::new(Semaphore::new(0));
    use std::sync::atomic::{AtomicUsize, Ordering};
    let sent = Arc::new(AtomicUsize::new(0));
    let sends = sent.clone();
    let route = provider(config).with_omlx_row_dispatch(
        writer.clone(),
        Duration::from_millis(15),
        move || {
            sends.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
    );
    route.complete(request()).await.unwrap();
    // While another row owns the writer, retrying or sending the next
    // summary chunk on the same lease must not consume a second store.
    for dispatched in 1..=2 {
        let retry = route.clone();
        let mut pending = Box::pin(retry.complete(request()));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        assert_eq!(sent.load(Ordering::Relaxed), dispatched);
        let start = tokio::time::Instant::now();
        writer.add_permits(1);
        tokio::time::timeout(Duration::from_secs(3), pending)
            .await
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(15));
        writer.try_acquire().unwrap().forget();
    }
    // Private requests opt out of writes entirely.
    route
        .without_cache_store()
        .complete(request())
        .await
        .unwrap();
    assert_eq!(sent.load(Ordering::Relaxed), 4);
    assert_eq!(server.await.unwrap().len(), 4);
}

#[tokio::test]
async fn omlx_pool_dispatch_requires_a_valid_encoding_and_a_live_row() {
    let server = FakeHttp::start(vec![Exchange::post(
        "/tokenize",
        Reply::json(200, json!({"count":1,"tokens":[7]})),
    )])
    .await;
    let config = EndpointConfig::new(&server.url("/v1/chat/completions"))
        .unwrap()
        .with_tokenizer_endpoint(&server.url("/tokenize"))
        .unwrap();
    let route = provider(config.clone())
        .with_omlx_pool_dispatch(|| panic!("counting and rejected encodings cannot start a row"));
    route.count_tokens(&request()).await.unwrap();
    assert_eq!(
        route
            .stream(CompletionRequest::default())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );
    let closed = provider(config).with_omlx_pool_dispatch(|| {
        Err(quip_models::ModelError::new(
            ErrorKind::Cancelled,
            "row retired",
        ))
    });
    assert_eq!(
        closed.stream(request()).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn omlx_pool_marks_each_send_before_headers_even_on_cancellation_or_error() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    let release = Arc::new(Notify::new());
    let server = FakeHttp::start(vec![
        Exchange::any(
            Reply::sse(vec![]).with_fault(http::WireFault::HoldBeforeReply(release.clone())),
        ),
        Exchange::any(Reply::json(503, json!({"error":{"message":"unavailable"}}))),
    ])
    .await;
    let (mark, sent) = std::sync::mpsc::channel();
    let route = provider(EndpointConfig::new(&server.url("/v1/chat/completions")).unwrap())
        .with_omlx_pool_dispatch(move || {
            mark.send(()).unwrap();
            Ok(())
        });

    // Drop the pending send after the server sees it, before any response.
    let private = route.clone().without_cache_store();
    let mut pending = Box::pin(private.stream_with_progress(request(), |_| {}));
    let first = tokio::select! {
        _ = &mut pending => panic!("the server is withholding headers"),
        request = server.wait_for_request(1) => request,
    };
    assert_eq!(first.header("X-oMLX-Cache-Store"), Some("off"));
    assert_eq!(sent.try_iter().count(), 1);
    drop(pending);
    release.notify_one();
    assert_eq!(sent.try_iter().count(), 0);

    assert_eq!(
        route.complete(request()).await.unwrap_err().status,
        Some(503)
    );
    assert_eq!(sent.try_iter().count(), 1);
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn a_managed_omlx_route_limits_thinking_only_for_enabled_requests() {
    let (config, server) = capturing_server(3).await;
    let external = provider(config);
    let managed = external
        .clone()
        .with_omlx_thinking_budget()
        .without_cache_store();
    let mut req = request();
    req.reasoning = Some(ReasoningLevel::Xhigh);
    external.complete(req.clone()).await.unwrap();
    managed.complete(req.clone()).await.unwrap();
    req.reasoning = Some(ReasoningLevel::Off);
    managed.complete(req).await.unwrap();
    let captured = server.await.unwrap();
    let body = |index: usize| serde_json::from_slice::<Value>(&captured[index].1).unwrap();
    let mut budgeted = body(1);
    assert_eq!(
        budgeted.as_object_mut().unwrap().remove("thinking_budget"),
        Some(json!(24_576))
    );
    assert_eq!(budgeted, body(0));
    assert!(body(2).get("thinking_budget").is_none());
}

#[tokio::test]
async fn the_provider_enum_sends_chat_completions_bytes_unchanged() {
    let (config, server) = capturing_server(3).await;
    let direct = provider(config);
    let routed = ModelProvider::OpenAiChat(direct.clone());
    let mut history = request();
    history.messages.push(RequestMessage::assistant(
        "earlier answer",
        Some("earlier thought".into()),
        Vec::new(),
    ));
    history.messages.push(RequestMessage::user("And now?"));
    history.reasoning = Some(ReasoningLevel::High);
    history.max_output_tokens = routed
        .request_output_tokens(4_096, 1_000)
        .map(|tokens| u32::try_from(tokens).unwrap());

    let first = direct.complete(history.clone()).await.unwrap();
    let second = routed.complete(history.clone()).await.unwrap();
    assert_eq!(first, second);
    assert_eq!(second.text, "answer");
    let private = routed.clone().without_cache_store();
    assert_eq!(private.model(), "local-qwen4");
    private.complete(history).await.unwrap();

    let captured = server.await.unwrap();
    assert_eq!(captured[0].1, captured[1].1, "identical request bytes");
    // Exactly the bytes OpenAiProvider sent before the enum existed.
    assert_eq!(
        String::from_utf8(captured[1].1.clone()).unwrap(),
        concat!(
            r#"{"model":"local-qwen4","messages":[{"role":"system","content":"Act carefully."},"#,
            r#"{"role":"user","content":[{"type":"text","text":"Hello"}]},"#,
            r#"{"role":"assistant","content":"earlier answer","reasoning_content":"earlier thought"},"#,
            r#"{"role":"user","content":[{"type":"text","text":"And now?"}]}],"#,
            r#""stream":true,"max_tokens":4096,"stream_options":{"include_usage":true},"#,
            r#""reasoning_effort":"high","temperature":1.0,"top_p":0.95,"top_k":20}"#,
        )
    );
    assert_eq!(captured[2].1, captured[0].1);
    let no_store = |headers: &[String]| {
        headers
            .iter()
            .any(|line| line == "x-omlx-cache-store: off\r\n")
            && headers
                .iter()
                .any(|line| line == "cache-control: no-store\r\n")
    };
    assert!(!no_store(&captured[0].0) && !no_store(&captured[1].0));
    assert!(no_store(&captured[2].0), "{:?}", captured[2].0);
}

fn progress_chunk(total: u64, cache: u64, processed: u64, time_ms: Value) -> Value {
    json!({
        "choices":[{"index":0, "delta":{"role":"assistant", "content":""}}],
        "prompt_progress":{"total":total, "cache":cache, "processed":processed, "time_ms":time_ms}
    })
}

#[tokio::test]
async fn prompt_progress_counts_cached_input_and_delivers_only_real_output_as_model_events() {
    use quip_models::PromptProgress;
    for profile in [
        ProviderProfile::qwen_omlx("local-qwen4"),
        ProviderProfile::qwen_llama_cpp("local-qwen4"),
    ] {
        let mut halfway = progress_chunk(100, 20, 60, json!(125.75));
        // llama.cpp uses null content. oMLX sends an empty string.
        halfway["choices"][0]["delta"]["content"] = Value::Null;
        let mut last = progress_chunk(100, 20, 100, json!(250));
        last["choices"][0]["delta"]["content"] = json!("yes");
        let bytes = [
            event(progress_chunk(100, 20, 20, json!(0))),
            event(halfway),
            event(last),
            delta(json!({}), json!("stop")),
            event(json!({"choices":[], "usage":{"prompt_tokens":100, "completion_tokens":1}})),
            b"data: [DONE]\n\n".to_vec(),
        ]
        .concat();
        let chunks = bytes.chunks(7).map(<[u8]>::to_vec).collect();
        let (config, server) = fake_server(200, "text/event-stream", chunks).await;
        let provider = OpenAiProvider::new(config, profile, StreamLimits::default()).unwrap();
        let (sender, seen) = std::sync::mpsc::channel();
        let mut stream = provider
            .stream_with_progress(request(), move |update| {
                sender.send(update).unwrap();
            })
            .await
            .unwrap();

        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(ModelEvent::Text("yes".into()))
        );
        let start = PromptProgress {
            total: 100,
            cache: 20,
            processed: 20,
            time_ms: 0,
        };
        assert_eq!(
            seen.try_iter().collect::<Vec<_>>(),
            [
                start,
                PromptProgress {
                    processed: 60,
                    time_ms: 125,
                    ..start
                },
                PromptProgress {
                    processed: 100,
                    time_ms: 250,
                    ..start
                },
            ]
        );
        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(ModelEvent::Finish(FinishReason::Stop))
        );
        assert!(matches!(
            stream.next_event().await.unwrap(),
            Some(ModelEvent::Usage(_))
        ));
        assert!(stream.next_event().await.unwrap().is_none());
        let answer = stream.into_result().unwrap();
        assert_eq!(answer.text, "yes");
        assert_eq!(answer.usage.input, 100);
        assert_eq!(answer.usage.output, 1);
        assert_eq!(server.await.unwrap()["return_progress"], true);
    }
}

#[tokio::test]
async fn probe_ignores_malformed_stale_and_late_counters() {
    let chunks = vec![
        event(json!({"choices":[], "prompt_progress":null})),
        event(progress_chunk(0, 0, 0, json!(0))),
        event(progress_chunk(10, 5, 4, json!(1))),
        event(progress_chunk(10, 0, 11, json!(2))),
        event(progress_chunk(10, 0, 5, json!(-1))),
        event(progress_chunk(10, 0, 5, json!("3"))),
        event(progress_chunk(10, 0, 5, json!(4))),
        event(progress_chunk(10, 0, 5, json!(5))),
        event(progress_chunk(10, 0, 4, json!(6))),
        event(progress_chunk(10, 0, 6, json!(3))),
        event(progress_chunk(11, 0, 6, json!(7))),
        event(progress_chunk(10, 1, 7, json!(8))),
        event(progress_chunk(10, 0, 8, json!(9))),
        delta(json!({"content":"done"}), Value::Null),
        event(progress_chunk(10, 0, 10, json!(10))),
        delta(json!({}), json!("stop")),
        b"data: [DONE]\n\n".to_vec(),
    ];
    let (config, server) = fake_server(200, "text/event-stream", chunks).await;
    let (sender, seen) = std::sync::mpsc::channel();
    let mut stream = provider(config)
        .stream_with_progress(request(), move |update| {
            sender.send(update.processed).unwrap();
        })
        .await
        .unwrap();
    while stream.next_event().await.unwrap().is_some() {}
    assert_eq!(stream.into_result().unwrap().text, "done");
    assert_eq!(seen.try_iter().collect::<Vec<_>>(), [5, 8]);
    server.await.unwrap();
}

#[tokio::test]
async fn progress_is_optional_and_only_requested_on_opt_in() {
    for probe in [false, true] {
        let chunks = vec![
            delta(json!({"content":"reply"}), json!("stop")),
            b"data: [DONE]\n\n".to_vec(),
        ];
        let (config, server) = fake_server(200, "text/event-stream", chunks).await;
        let provider = provider(config);
        let mut stream = if probe {
            provider
                .stream_with_progress(request(), |_| panic!("invented progress"))
                .await
                .unwrap()
        } else {
            provider.stream(request()).await.unwrap()
        };
        while stream.next_event().await.unwrap().is_some() {}
        assert_eq!(stream.into_result().unwrap().text, "reply");
        assert_eq!(
            server.await.unwrap().get("return_progress"),
            probe.then_some(&Value::Bool(true))
        );
    }
}

#[tokio::test]
async fn progress_respects_event_limits_and_cannot_complete_a_stream() {
    for (max_events, expected) in [
        (1, ErrorKind::LimitExceeded),
        (2, ErrorKind::UncertainResponse),
    ] {
        let chunks = vec![
            event(progress_chunk(32, 0, 32, json!(12))),
            b"data: [DONE]\n\n".to_vec(),
        ];
        let (config, server) = fake_server(200, "text/event-stream", chunks).await;
        let provider = OpenAiProvider::new(
            config,
            ProviderProfile::qwen_omlx("local-qwen4"),
            StreamLimits {
                max_events,
                ..Default::default()
            },
        )
        .unwrap();
        let mut stream = provider
            .stream_with_progress(request(), |_| {})
            .await
            .unwrap();
        assert_eq!(stream.next_event().await.unwrap_err().kind, expected);
        assert!(stream.result().is_none());
        assert!(stream.partial().text.is_empty());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn fixed_dispatch_never_claims_a_slot_for_counting_or_rejected_requests() {
    use quip_models::{LlamaSlot, ModelError};
    let (config, count_server) = fake_server_route(
        200,
        "application/json",
        vec![br#"{"input_tokens":739,"object":"response.input_tokens"}"#.to_vec()],
        Some(LLAMA_COUNT_PATH),
    )
    .await;
    let take = || -> quip_models::Result<LlamaSlot> { panic!("no reservation needed") };
    let bound = llama_provider(config.clone()).with_llama_slot_dispatch(take);
    bound.count_tokens(&llama_replay()).await.unwrap();
    assert!(count_server.await.unwrap().get("id_slot").is_none());
    let conflicting = bound
        .clone()
        .with_omlx_pool_dispatch(|| panic!("a slot and a Mac pool cannot share a request"));
    assert_eq!(
        conflicting.stream(llama_replay()).await.unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
    let mut claimed = llama_replay();
    claimed.id_slot = Some(0);
    assert_eq!(
        bound.count_tokens(&claimed).await.unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
    assert_eq!(
        bound.stream(claimed).await.unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
    assert_eq!(
        bound
            .for_model("another")
            .stream(llama_replay())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );
    assert_eq!(
        provider(config.clone())
            .with_llama_slot_dispatch(take)
            .stream(llama_replay())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );

    let invalid = llama_provider(config.clone()).with_llama_slot_dispatch(|| {
        Ok(LlamaSlot::new(0, 512, || {
            panic!("invalid requests cannot start a stream")
        }))
    });
    let mut empty = llama_replay();
    empty.messages.clear();
    assert_eq!(
        invalid.stream(empty).await.unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
    let closed = llama_provider(config).with_llama_slot_dispatch(|| {
        Ok(LlamaSlot::new(0, 512, || {
            Err(ModelError::new(ErrorKind::Cancelled, "generation retired"))
        }))
    });
    assert_eq!(
        closed
            .stream_with_progress(llama_replay(), |_| {})
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
}

#[tokio::test]
async fn a_refusal_is_reported_only_before_the_dispatch_marker() {
    use quip_models::{LlamaSlot, ModelError};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let (config, server) = fake_server(
        503,
        "application/json",
        vec![br#"{"error":{"message":"unavailable"}}"#.to_vec()],
    )
    .await;
    let refusals = Arc::new(AtomicUsize::new(0));
    let sends = Arc::new(AtomicUsize::new(0));
    for phase in 0..3 {
        let provider = llama_provider(config.clone()).with_llama_slot_dispatch({
            let refusals = refusals.clone();
            let sends = sends.clone();
            move || {
                let refused = refusals.clone();
                let sent = sends.clone();
                Ok(LlamaSlot::new(0, 512, move || {
                    assert_ne!(phase, 0, "worker check must run before dispatch");
                    if phase == 1 {
                        return Err(ModelError::new(ErrorKind::Cancelled, "expired grant"));
                    }
                    sent.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .with_worker_check(async move {
                    if phase == 0 {
                        return Err(ModelError::new(ErrorKind::Cancelled, "worker retired"));
                    }
                    Ok(())
                })
                .on_refusal(move || {
                    refused.fetch_add(1, Ordering::SeqCst);
                }))
            }
        });
        let failure = provider.stream(llama_replay()).await.unwrap_err();
        if phase < 2 {
            assert_eq!(failure.kind, ErrorKind::Cancelled);
        } else {
            assert_eq!(failure.status, Some(503));
        }
        assert_eq!(refusals.load(Ordering::SeqCst), (phase + 1).min(2));
        assert_eq!(sends.load(Ordering::SeqCst), usize::from(phase == 2));
    }
    assert_eq!(server.await.unwrap()["id_slot"], 0);
}

mod reasoning_control {
    use super::*;
    use tokio::net::TcpStream;
    use tokio::time::timeout;

    const ID: &str = "chatcmpl-1234567890abcdefABCDEF1234567890";
    const OTHER: &str = "chatcmpl-9876543210abcdefABCDEF1234567890";
    const CHAT: &str = "/v1/chat/completions";
    const BEARER: &str = "Bearer api-secret";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Case {
        Accepted,
        ToolAfterControl,
        Disabled,
        SmallWindow,
        LargeWindow,
        Unmanaged,
        Rejected,
        Text,
        Tool,
        Missing,
        Malformed,
        Short,
        Conflicting,
        NoKey,
    }

    fn piece(id: &str, delta: Value) -> Vec<u8> {
        event(json!({
            "id": id,
            "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
        }))
    }

    async fn receive_control(listener: &TcpListener) -> TcpStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = http::receive(&mut stream).await;
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.target,
            "/v1/chat/completions/control?autoload=false"
        );
        assert_eq!(request.header("authorization"), Some(BEARER));
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(
            request.json(),
            json!({"model":"managed-alias", "id":ID, "action":"reasoning_end"})
        );
        stream
    }

    async fn control(listener: &TcpListener, case: Case) {
        let mut stream = receive_control(listener).await;
        let (status, body) = if case == Case::Rejected {
            ("503 Service Unavailable", r#"{"error":"unavailable"}"#)
        } else {
            ("200 OK", r#"{"success":true}"#)
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    async fn setup(case: Case) -> (TcpListener, OpenAiProvider, CompletionRequest) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}{CHAT}", listener.local_addr().unwrap());
        let mut config = EndpointConfig::new(&endpoint)
            .unwrap()
            .with_proxy_policy(quip_models::ProxyPolicy::Disabled);
        if case != Case::NoKey {
            config = config.with_api_key("api-secret");
        }
        let provider = llama_provider(config).with_prompt_progress();
        let provider = if case == Case::Unmanaged {
            provider
        } else {
            provider.with_managed_reasoning()
        };
        let mut req = request();
        req.max_output_tokens = Some(16_384);
        req.reasoning = Some(ReasoningLevel::Xhigh);
        (listener, provider, req)
    }

    async fn exchange(case: Case) {
        let (listener, provider, mut req) = setup(case).await;
        let mut settings = quip_types::ReasoningSettings::default();
        match case {
            Case::Disabled => settings.loop_guard = false,
            Case::SmallWindow => {
                settings.loop_window_bytes = 4096;
                settings.budget_percent = 50;
            }
            Case::LargeWindow => settings.loop_window_bytes = 32_768,
            _ => {}
        }
        let uses_tool = matches!(case, Case::Tool | Case::ToolAfterControl);
        if uses_tool {
            req.tools.push(ToolDefinition {
                name: "echo".into(),
                description: "Echo".into(),
                parameters: json!({"type":"object"}),
            });
        }

        // 8,580 bytes per chunk. Two windows take one chunk at 4 KiB,
        // two chunks at 8 KiB, and more than this entire stream at 32 KiB.
        let repeated = "Check again. ".repeat(660);
        let (consumed, wait) = tokio::sync::oneshot::channel();
        let server = async {
            let (mut answer, _) = listener.accept().await.unwrap();
            let generation = http::receive(&mut answer).await;
            assert_eq!(generation.method, "POST");
            assert_eq!(generation.target, CHAT);
            let auth = (case != Case::NoKey).then_some(BEARER);
            assert_eq!(generation.header("authorization"), auth);
            let body = generation.json();
            assert_eq!(body["model"], "managed-alias");
            assert_eq!(body["max_tokens"], 16_384);
            assert_eq!(body["return_progress"], true);
            if matches!(case, Case::NoKey | Case::Disabled | Case::Unmanaged) {
                assert!(body.get("reasoning_control").is_none());
            } else {
                assert_eq!(body["reasoning_control"], true);
            }
            match case {
                Case::Unmanaged => assert!(body.get("reasoning_budget_tokens").is_none()),
                Case::SmallWindow => assert_eq!(body["reasoning_budget_tokens"], 8192),
                _ => assert_eq!(body["reasoning_budget_tokens"], 12_288),
            }

            answer
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                    Connection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let id = match case {
                Case::Malformed => "chatcmpl-1234567890abcdef/BCDEF1234567890",
                Case::Short => "chatcmpl-1234567890abcdefABCDEF123456789",
                _ => ID,
            };
            // The pinned worker includes the same completion ID on its
            // prompt-progress update, before the first generated token.
            let mut progress = progress_chunk(23, 10, 13, json!(1.0));
            progress["id"] = json!(id);
            progress["choices"][0]["delta"]["content"] = Value::Null;
            answer.write_all(&event(progress)).await.unwrap();
            let tool = || {
                json!({"tool_calls":[{
                    "index":0, "id":"call-1", "type":"function",
                    "function":{"name":"echo", "arguments":"{}"}
                }]})
            };
            let first = match case {
                Case::Text => json!({"content":"Earlier. "}),
                Case::Tool => tool(),
                _ => json!({"role":"assistant"}),
            };
            let opening = if case == Case::Missing {
                delta(first, Value::Null)
            } else {
                piece(id, first)
            };
            answer.write_all(&opening).await.unwrap();
            let id = if case == Case::Conflicting { OTHER } else { id };
            let thought = piece(id, json!({"reasoning_content":repeated}));
            let control_after = match case {
                Case::SmallWindow => Some(1),
                Case::Accepted | Case::Rejected | Case::ToolAfterControl => Some(2),
                _ => None,
            };
            for chunk in 1..=4 {
                answer.write_all(&thought).await.unwrap();
                // Withhold subsequent bytes until the intervention arrives.
                // The remaining chunks must never trigger a second attempt.
                if control_after == Some(chunk) {
                    control(&listener, case).await;
                }
            }
            tokio::select! {
                biased;
                _ = listener.accept() => panic!("unexpected request during {case:?}"),
                ready = wait => ready.unwrap(),
            }
            let (output, reason) = match case {
                Case::Tool => (json!({}), "tool_calls"),
                Case::ToolAfterControl => (tool(), "tool_calls"),
                _ => (json!({"content":"Done"}), "stop"),
            };
            let end = [
                event(json!({"id":id,"choices":[{"index":0,"delta":output,"finish_reason":reason}]})),
                event(json!({"id":id,"choices":[], "usage":{"prompt_tokens":23,"completion_tokens":4000}})),
                b"data: [DONE]\n\n".to_vec(),
            ].concat();
            answer.write_all(&end).await.unwrap();
        };
        let client = async {
            let mut stream = if matches!(case, Case::Accepted | Case::Unmanaged) {
                provider.stream_with_progress(req, |_| {}).await
            } else {
                provider
                    .stream_with_reasoning(req, Some(Box::new(|_| {})), || true, settings)
                    .await
            }
            .unwrap();
            let mut observed = String::new();
            let mut signal = Some(consumed);
            while let Some(event) = stream.next_event().await.unwrap() {
                if let ModelEvent::Thinking(chunk) = event {
                    observed.push_str(&chunk);
                    if observed.len() == 4 * repeated.len() {
                        signal.take().unwrap().send(()).unwrap();
                    }
                }
            }
            assert_eq!(observed, repeated.repeat(4));
            let response = stream.into_result().unwrap();
            assert_eq!(response.thinking, observed);
            assert_eq!(response.usage.input, 23);
            assert_eq!(response.usage.output, 4000);
            if uses_tool {
                assert_eq!(response.finish_reason, FinishReason::ToolCalls);
                assert_eq!(response.tool_calls.len(), 1);
                let call = &response.tool_calls[0];
                assert_eq!(call.id, "call-1");
                assert_eq!(call.name, "echo");
                assert_eq!(call.arguments, json!({}));
            } else {
                assert_eq!(response.finish_reason, FinishReason::Stop);
                assert_eq!(
                    response.text,
                    if case == Case::Text {
                        "Earlier. Done"
                    } else {
                        "Done"
                    }
                );
            }
        };
        // Joining locally drops both ends on timeout, including the open SSE socket.
        tokio::join!(server, client);
        assert!(
            timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err(),
            "{case:?}"
        );
    }

    async fn check(case: Case) {
        timeout(Duration::from_secs(5), exchange(case))
            .await
            .unwrap_or_else(|_| panic!("reasoning exchange timed out for {case:?}"));
    }

    async fn pending_control(drop_stream: bool) {
        let (listener, provider, req) = setup(Case::Accepted).await;
        let server = async {
            let (mut answer, _) = listener.accept().await.unwrap();
            let generation = http::receive(&mut answer).await;
            assert_eq!(generation.target, CHAT);
            assert_eq!(generation.json()["reasoning_control"], true);
            answer
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            answer
                .write_all(&piece(ID, json!({"reasoning_content":"!".repeat(16_384)})))
                .await
                .unwrap();
            answer
        };
        let (mut answer, stream) = tokio::join!(server, provider.stream_with_progress(req, |_| {}));
        let mut stream = stream.unwrap();
        assert!(matches!(
            stream.next_event().await.unwrap(),
            Some(ModelEvent::Thinking(_))
        ));
        // Poll the generation until the complete control POST arrives. The
        // worker never acknowledges it, even when the generation finishes.
        let mut control = tokio::select! {
            socket = receive_control(&listener) => socket,
            _ = stream.next_event() => panic!("no further output has been sent"),
        };
        let finish = async {
            if drop_stream {
                drop(stream);
                assert!(matches!(answer.read(&mut [0]).await, Ok(0) | Err(_)));
            } else {
                let end = [
                    piece(ID, json!({"content":"Done"})),
                    event(
                        json!({"id":ID,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ),
                    b"data: [DONE]\n\n".to_vec(),
                ]
                .concat();
                answer.write_all(&end).await.unwrap();
                while stream.next_event().await.unwrap().is_some() {}
                let result = stream.result().unwrap();
                assert_eq!(result.text, "Done");
                assert_eq!(result.finish_reason, FinishReason::Stop);
            }
            assert!(matches!(control.read(&mut [0]).await, Ok(0) | Err(_)));
        };
        // A detached control would eventually close on its own two-second
        // timeout. Require both sockets to settle before that can happen.
        tokio::select! {
            biased;
            _ = listener.accept() => panic!("unexpected second control or generation"),
            result = timeout(Duration::from_millis(1500), finish) => result.unwrap(),
        }
    }

    #[tokio::test]
    async fn dropping_a_stream_cancels_its_pending_reasoning_control() {
        timeout(Duration::from_secs(5), pending_control(true))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_answer_finishes_while_reasoning_control_is_pending() {
        timeout(Duration::from_secs(5), pending_control(false))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn one_control_post_ends_thinking_without_replacing_the_stream() {
        check(Case::Accepted).await;
    }

    #[tokio::test]
    async fn a_tool_call_after_reasoning_control_finishes_the_original_stream() {
        check(Case::ToolAfterControl).await;
    }

    #[tokio::test]
    async fn disabling_the_loop_guard_keeps_the_managed_thinking_budget() {
        check(Case::Disabled).await;
    }

    #[tokio::test]
    async fn custom_thinking_limits_apply_to_both_the_request_and_the_live_guard() {
        check(Case::SmallWindow).await;
        check(Case::LargeWindow).await;
    }

    #[tokio::test]
    async fn progress_alone_does_not_enable_managed_reasoning_controls() {
        check(Case::Unmanaged).await;
    }

    #[tokio::test]
    async fn rejected_control_is_not_retried_and_the_same_answer_finishes() {
        check(Case::Rejected).await;
    }

    #[tokio::test]
    async fn text_or_tool_output_prevents_late_reasoning_control() {
        check(Case::Text).await;
        check(Case::Tool).await;
    }

    #[tokio::test]
    async fn reasoning_control_requires_a_stable_valid_id_and_authentication() {
        check(Case::Missing).await;
        check(Case::Malformed).await;
        check(Case::Short).await;
        check(Case::Conflicting).await;
        check(Case::NoKey).await;
    }
}
