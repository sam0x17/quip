use serde_json::{Value, json};
use std::time::Duration;
use strapon_models::{
    CompletionRequest, EndpointConfig, ErrorKind, FinishReason, ImageSource, ModelEvent,
    OpenAiProvider, ProviderProfile, RequestMessage, StreamLimits, TokenCountExactness, ToolCall,
    UserContent, catalog::ReasoningLevel,
};
use strapon_types::ToolDefinition;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

async fn read_request(stream: TcpStream) -> (TcpStream, Value, Vec<String>) {
    let mut reader = BufReader::new(stream);
    let mut headers = Vec::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>().unwrap();
        }
        headers.push(line);
    }
    assert!(length < 1024 * 1024);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    (
        reader.into_inner(),
        serde_json::from_slice(&body).unwrap(),
        headers,
    )
}

async fn fake_server(
    status: u16,
    content_type: &str,
    chunks: Vec<Vec<u8>>,
) -> (EndpointConfig, JoinHandle<Value>) {
    fake_server_mode(status, content_type, chunks, false).await
}

async fn fake_server_mode(
    status: u16,
    content_type: &str,
    chunks: Vec<Vec<u8>>,
    tokenizer: bool,
) -> (EndpointConfig, JoinHandle<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions?access_token=query-secret",
        listener.local_addr().unwrap()
    );
    let count_endpoint = format!(
        "http://{}/custom/tokenize?token=count-secret%2Fencoded",
        listener.local_addr().unwrap()
    );
    let expected_path = if tokenizer {
        "POST /custom/tokenize?token=count-secret%2Fencoded "
    } else {
        "POST /v1/chat/completions?access_token=query-secret "
    };
    let content_type = content_type.to_owned();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut stream, body, headers) = read_request(stream).await;
        assert!(headers[0].starts_with(expected_path));
        assert!(
            headers
                .iter()
                .any(|line| line.eq_ignore_ascii_case("authorization: Bearer api-secret\r\n"))
        );
        stream.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        for chunk in chunks {
            let frame = [
                format!("{:x}\r\n", chunk.len()).into_bytes(),
                chunk,
                b"\r\n".to_vec(),
            ]
            .concat();
            if stream.write_all(&frame).await.is_err() {
                return body;
            }
            tokio::task::yield_now().await;
        }
        let _ = stream.write_all(b"0\r\n\r\n").await;
        body
    });
    let mut config = EndpointConfig::new(&endpoint)
        .unwrap()
        .with_api_key("api-secret");
    if tokenizer {
        config = config.with_tokenizer_endpoint(&count_endpoint).unwrap();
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
    assert_eq!(error.kind, ErrorKind::Protocol);
    assert_eq!(stream.partial().text, "Working");
    assert_eq!(stream.partial().tool_calls[0].arguments, "{unfinished");
    assert!(stream.result().is_none());
    server.await.unwrap();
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
async fn cancellation_closes_the_response_and_preserves_partial_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = EndpointConfig::new(&format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut stream, _, _) = read_request(stream).await;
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
    req.messages.push(RequestMessage::Assistant {
        text: String::new(),
        thinking: Some("previous thought".into()),
        tool_calls: vec![ToolCall {
            id: "call_1".into(),
            name: "echo".into(),
            arguments: json!({"x":1}),
        }],
    });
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

    let (config, counting_server) = fake_server_mode(
        200,
        "application/json",
        vec![
            br#"{"count":3,"max_model_len":1048576,"tokens":[1,22,333],"token_strs":null}"#
                .to_vec(),
        ],
        true,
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
async fn counting_requires_explicit_endpoint_and_refuses_images_without_http() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let config = EndpointConfig::new(&endpoint).unwrap();
    let unconfigured = provider(config.clone());
    assert!(!unconfigured.supports_token_counting());
    assert_eq!(
        unconfigured
            .count_tokens(&request())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unsupported
    );
    let model = provider(
        config
            .with_tokenizer_endpoint(&format!(
                "http://{}/tokenize",
                listener.local_addr().unwrap()
            ))
            .unwrap(),
    );
    let req = CompletionRequest {
        messages: vec![RequestMessage::User {
            content: vec![UserContent::Image(ImageSource::Inline {
                media_type: "image/png".into(),
                bytes: vec![1, 2, 3],
            })],
        }],
        ..Default::default()
    };
    assert_eq!(
        model.count_tokens(&req).await.unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn count_response_limits_and_backend_errors_preserve_the_transport_contract() {
    let (config, server) = fake_server_mode(
        200,
        "application/json",
        vec![br#"{"count":0,"tokens":[]}"#.to_vec()],
        true,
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

    let (config, server) = fake_server_mode(
        200,
        "application/json",
        vec![br#"{"count":2,"tokens":[1]}"#.to_vec()],
        true,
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

    let (config, server) = fake_server_mode(507, "application/json", vec![br#"{"detail":"Model does not fit under the memory ceiling; api-secret count-secret%2Fencoded count-secret/encoded"}"#.to_vec()], true).await;
    let error = provider(config).count_tokens(&request()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::MemoryAdmission);
    for secret in [
        "api-secret",
        "count-secret%2Fencoded",
        "count-secret/encoded",
    ] {
        assert!(!format!("{error:?}").contains(secret));
    }
    server.await.unwrap();
}
