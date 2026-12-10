//! The benchmark façade decodes, assembles and encodes exactly what the
//! provider does on the same recorded stream and request.
#![cfg(feature = "bench")]

use quip_models::{
    CompletionRequest, EndpointConfig, ModelEvent, OpenAiProvider, ProviderProfile, RequestMessage,
    StreamLimits, bench,
};
use quip_types::ToolDefinition;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

fn event(value: Value) -> Vec<u8> {
    format!("data: {value}\n\n").into_bytes()
}

fn delta(value: Value, finish: Value) -> Vec<u8> {
    event(json!({"choices":[{"index":0,"delta":value,"finish_reason":finish}]}))
}

/// A stream like the ones a Qwen endpoint sends: a keepalive, reasoning,
/// text, two tool calls whose arguments arrive in fragments, the finish, the
/// usage and the marker.
fn recorded() -> Vec<u8> {
    let mut parts = vec![
        b": keepalive\r\n\r\n".to_vec(),
        delta(
            json!({"role":"assistant","reasoning_content":""}),
            Value::Null,
        ),
    ];
    for word in [
        "Check ",
        "the ",
        "parser ",
        "first, ",
        "then ",
        "the λ ",
        "renderer.",
    ] {
        parts.push(delta(json!({"reasoning_content": word}), Value::Null));
    }
    for word in ["Reading ", "both ", "files ", "now ", "→ ", "then editing."] {
        parts.push(delta(json!({"content": word}), Value::Null));
    }
    let path = "src/parser.rs";
    let first = format!("{{\"path\":\"{path}\",\"limit\":2000}}");
    let second = json!({"path": "src/render.rs", "text": "x".repeat(3000)}).to_string();
    for (index, (id, name, arguments)) in [("call_a", "read", &first), ("call_b", "write", &second)]
        .into_iter()
        .enumerate()
    {
        parts.push(delta(
            json!({"tool_calls":[{"index":index,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}),
            Value::Null,
        ));
        for piece in arguments.as_bytes().chunks(7) {
            parts.push(delta(
                json!({"tool_calls":[{"index":index,"function":{"arguments":std::str::from_utf8(piece).unwrap()}}]}),
                Value::Null,
            ));
        }
    }
    parts.push(delta(json!({}), json!("tool_calls")));
    parts.push(event(json!({"choices":[],"usage":{
        "prompt_tokens": 1200, "completion_tokens": 900,
        "prompt_tokens_details": {"cached_tokens": 1024}
    }})));
    parts.push(b"data: [DONE]\n\n".to_vec());
    parts.concat()
}

fn request() -> CompletionRequest {
    let mut request = CompletionRequest {
        messages: vec![
            RequestMessage::system("Act carefully."),
            RequestMessage::user("Fix the parser and the renderer."),
        ],
        max_output_tokens: Some(4096),
        ..Default::default()
    };
    for name in ["read", "write"] {
        request.tools.push(ToolDefinition {
            name: name.into(),
            description: format!("{name} a file"),
            parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        });
    }
    request
}

/// Serves `chunks` as one chunked SSE response and returns the request body.
async fn serve(chunks: Vec<Vec<u8>>) -> (EndpointConfig, JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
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
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        let mut stream = reader.into_inner();
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        for chunk in chunks {
            let frame = [
                format!("{:x}\r\n", chunk.len()).into_bytes(),
                chunk,
                b"\r\n".to_vec(),
            ]
            .concat();
            stream.write_all(&frame).await.unwrap();
        }
        stream.write_all(b"0\r\n\r\n").await.unwrap();
        body
    });
    (EndpointConfig::new(&endpoint).unwrap(), task)
}

#[tokio::test]
async fn the_facade_matches_the_provider_on_a_recorded_stream() {
    let profile = ProviderProfile::qwen_omlx("local-qwen4");
    let bytes = recorded();
    for size in [1, 64, 1024, 16 * 1024, bytes.len()] {
        let chunks: Vec<Vec<u8>> = bytes.chunks(size).map(<[u8]>::to_vec).collect();
        let (config, server) = serve(chunks.clone()).await;
        let provider =
            OpenAiProvider::new(config, profile.clone(), StreamLimits::default()).unwrap();
        let mut stream = provider.stream(request()).await.unwrap();
        let mut events = Vec::new();
        while let Some(event) = stream.next_event().await.unwrap() {
            events.push(event);
        }
        let response = stream.into_result().unwrap();
        let sent = server.await.unwrap();

        let decoded = bench::decode_sse(&chunks).unwrap();
        assert!(!decoded.is_empty() && decoded.data_bytes() > 3000);
        let assembled = bench::assemble(&decoded).unwrap();
        assert_eq!(assembled.events, events, "chunks of {size} bytes");
        assert_eq!(assembled.response, response, "chunks of {size} bytes");
        assert_eq!(bench::request_body(&request(), &profile).unwrap(), sent);
    }
    // The stream exercised every kind of event the benchmarks time.
    let assembled = bench::assemble(&bench::decode_sse([recorded()]).unwrap()).unwrap();
    assert_eq!(assembled.response.tool_calls.len(), 2);
    assert_eq!(
        assembled.response.tool_calls[1].arguments["text"],
        "x".repeat(3000)
    );
    for kind in [
        |event: &ModelEvent| matches!(event, ModelEvent::Thinking(_)),
        |event: &ModelEvent| matches!(event, ModelEvent::Text(_)),
        |event: &ModelEvent| matches!(event, ModelEvent::ToolCallFragment { .. }),
        |event: &ModelEvent| matches!(event, ModelEvent::Usage(_)),
        |event: &ModelEvent| matches!(event, ModelEvent::Finish(_)),
    ] {
        assert!(assembled.events.iter().any(kind));
    }
}

#[test]
fn the_facade_fails_where_the_provider_does() {
    // An event cut off at end of file.
    assert!(bench::decode_sse([b"data: {}\n".as_slice()]).is_err());
    // Data that is not JSON, and an error event.
    for stream in [
        b"data: nope\n\n".as_slice(),
        b"event: error\ndata: {}\n\n",
        b"data: {\"error\":{\"message\":\"no\"}}\n\n",
    ] {
        let decoded = bench::decode_sse([stream]).unwrap();
        assert!(bench::assemble(&decoded).is_err());
    }
    // Events after the marker are never read.
    let decoded = bench::decode_sse([[
        delta(json!({"content":"done"}), json!("stop")),
        b"data: [DONE]\n\ndata: nope\n\n".to_vec(),
    ]
    .concat()])
    .unwrap();
    assert_eq!(bench::assemble(&decoded).unwrap().response.text, "done");
}
