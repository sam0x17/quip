//! Transient classification at each provider and assembler site, against
//! scripted loopback servers.

use quip_models::{
    CompletionRequest, CompletionStream, EndpointConfig, ErrorKind, ModelError, ModelEvent,
    OpenAiProvider, ProviderProfile, RequestMessage, StreamLimits, TransientCause,
};
use serde_json::{Value, json};
use std::{future::Future, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

const SSE_CLOSE: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
const SSE_CHUNKED: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), future)
        .await
        .expect("fixture operation must finish")
}

/// Read one request, leaving the connection open for the script.
async fn read_request(stream: TcpStream) -> TcpStream {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    reader.into_inner()
}

/// Serve one scripted connection and return the chat and tokenizer URLs.
async fn serve<F, Fut>(script: F) -> (String, JoinHandle<()>)
where
    F: FnOnce(TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        script(read_request(stream).await).await;
    });
    (format!("http://{address}"), task)
}

fn provider_for(base: &str, read: Duration, profile: ProviderProfile) -> OpenAiProvider {
    let config = EndpointConfig::new(&format!("{base}/v1/chat/completions"))
        .unwrap()
        .with_tokenizer_endpoint(&format!("{base}/v1/tokenize"))
        .unwrap()
        .with_timeouts(Duration::from_secs(5), read)
        .unwrap();
    OpenAiProvider::new(config, profile, StreamLimits::default()).unwrap()
}

fn provider(base: &str) -> OpenAiProvider {
    provider_for(
        base,
        Duration::from_secs(5),
        ProviderProfile::qwen_omlx("local-qwen4"),
    )
}

fn request() -> CompletionRequest {
    CompletionRequest {
        messages: vec![RequestMessage::user("Hello")],
        ..Default::default()
    }
}

fn delta(value: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":value,"finish_reason":finish}]})
    )
}

fn text(content: &str) -> String {
    delta(json!({ "content": content }), Value::Null)
}

fn chunk(body: &str) -> String {
    format!("{:x}\r\n{body}\r\n", body.len())
}

fn response(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn write(stream: &mut TcpStream, bytes: &str) {
    stream.write_all(bytes.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

/// Drain a stream to its failure, returning the events seen before it.
async fn failure(mut stream: CompletionStream) -> (Vec<ModelEvent>, ModelError) {
    let mut events = Vec::new();
    loop {
        match bounded(stream.next_event()).await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => panic!("stream completed: {:?}", stream.result()),
            Err(error) => {
                assert!(stream.result().is_none());
                return (events, error);
            }
        }
    }
}

fn assert_cause(error: &ModelError, kind: ErrorKind, cause: Option<TransientCause>) {
    assert_eq!((error.kind, error.transient), (kind, cause), "{error:?}");
}

#[tokio::test]
async fn refused_and_dropped_connections_are_connect_failures() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let refused = provider(&base);
    let error = bounded(refused.stream(request())).await.unwrap_err();
    assert_cause(&error, ErrorKind::Transport, Some(TransientCause::Connect));
    assert_eq!((error.status, error.retry_after_ms), (None, None));
    let error = bounded(refused.count_tokens(&request())).await.unwrap_err();
    assert_cause(&error, ErrorKind::Transport, Some(TransientCause::Connect));

    // Accepted and closed before any response headers.
    let (base, server) = serve(|stream| async move { drop(stream) }).await;
    let error = bounded(provider(&base).stream(request()))
        .await
        .unwrap_err();
    assert_cause(&error, ErrorKind::Transport, Some(TransientCause::Connect));
    server.await.unwrap();
}

#[tokio::test]
async fn stalls_past_the_read_timeout_are_timeouts() {
    let read = Duration::from_millis(50);
    let profile = || ProviderProfile::qwen_omlx("local-qwen4");
    // No response headers.
    let (base, server) = serve(|stream| async move {
        sleep(Duration::from_secs(2)).await;
        drop(stream);
    })
    .await;
    let error = bounded(provider_for(&base, read, profile()).stream(request()))
        .await
        .unwrap_err();
    assert_cause(&error, ErrorKind::Transport, Some(TransientCause::Timeout));
    assert_eq!(error.message, "model response headers timed out");
    server.abort();

    // Headers, then nothing.
    let (base, server) = serve(|mut stream| async move {
        write(&mut stream, SSE_CLOSE).await;
        sleep(Duration::from_secs(2)).await;
    })
    .await;
    let stream = bounded(provider_for(&base, read, profile()).stream(request()))
        .await
        .unwrap();
    let (events, error) = failure(stream).await;
    assert!(events.is_empty());
    assert_cause(&error, ErrorKind::Transport, Some(TransientCause::Timeout));
    server.abort();

    // Some output, then nothing.
    let (base, server) = serve(|mut stream| async move {
        write(&mut stream, &format!("{SSE_CLOSE}{}", text("partial"))).await;
        sleep(Duration::from_secs(2)).await;
    })
    .await;
    let stream = bounded(provider_for(&base, read, profile()).stream(request()))
        .await
        .unwrap();
    let (events, error) = failure(stream).await;
    assert_eq!(events, [ModelEvent::Text("partial".into())]);
    assert_cause(
        &error,
        ErrorKind::UncertainResponse,
        Some(TransientCause::Timeout),
    );
    server.abort();

    // The tokenizer shares the transport rules.
    let (base, server) = serve(|stream| async move {
        sleep(Duration::from_secs(2)).await;
        drop(stream);
    })
    .await;
    let error = bounded(provider_for(&base, read, profile()).count_tokens(&request()))
        .await
        .unwrap_err();
    assert_cause(&error, ErrorKind::Transport, Some(TransientCause::Timeout));
    server.abort();
}

#[tokio::test]
async fn streams_that_end_early_are_truncated_or_reset() {
    for (name, body) in [
        // Partial output, then a clean close of a close-delimited body.
        (
            "partial then FIN",
            format!("{SSE_CLOSE}{}", text("partial")),
        ),
        // A complete-looking answer without its completion marker.
        (
            "missing [DONE]",
            format!(
                "{SSE_CLOSE}{}{}",
                text("partial"),
                delta(json!({}), json!("stop"))
            ),
        ),
        // A dangling half event.
        (
            "half event",
            format!("{SSE_CLOSE}{}data: {{\"choices\":", text("partial")),
        ),
    ] {
        let (base, server) = serve(move |mut stream| async move {
            write(&mut stream, &body).await;
        })
        .await;
        let stream = bounded(provider(&base).stream(request())).await.unwrap();
        let (events, error) = failure(stream).await;
        assert_eq!(events[0], ModelEvent::Text("partial".into()), "{name}");
        assert_cause(
            &error,
            ErrorKind::UncertainResponse,
            Some(TransientCause::StreamTruncated),
        );
        server.await.unwrap();
    }

    // A chunked body cut before its last chunk is a transport failure after bytes.
    let (base, server) = serve(|mut stream| async move {
        write(
            &mut stream,
            &format!("{SSE_CHUNKED}{}", chunk(&text("partial"))),
        )
        .await;
    })
    .await;
    let stream = bounded(provider(&base).stream(request())).await.unwrap();
    let (events, error) = failure(stream).await;
    assert_eq!(events, [ModelEvent::Text("partial".into())]);
    assert_cause(
        &error,
        ErrorKind::UncertainResponse,
        Some(TransientCause::StreamReset),
    );
    server.await.unwrap();

    // A reset after output.
    let (consumed, reset) = oneshot::channel::<()>();
    let (base, server) = serve(move |mut stream| async move {
        write(&mut stream, &format!("{SSE_CLOSE}{}", text("partial"))).await;
        let _ = reset.await;
        stream.set_zero_linger().unwrap();
        drop(stream);
    })
    .await;
    let mut stream = bounded(provider(&base).stream(request())).await.unwrap();
    assert_eq!(
        bounded(stream.next_event()).await.unwrap(),
        Some(ModelEvent::Text("partial".into()))
    );
    consumed.send(()).unwrap();
    let (events, error) = failure(stream).await;
    assert!(events.is_empty());
    assert_cause(
        &error,
        ErrorKind::UncertainResponse,
        Some(TransientCause::StreamReset),
    );
    server.await.unwrap();
}

#[tokio::test]
async fn http_errors_carry_their_status_cause_and_retry_after() {
    for (status, headers, body, kind, cause, retry_after) in [
        (
            "503 Service Unavailable",
            "Retry-After: 1\r\n",
            r#"{"error":{"message":"Try again shortly.","type":"server_error"}}"#,
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
            Some(1_000),
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 30\r\n",
            r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error"}}"#,
            ErrorKind::RateLimited,
            Some(TransientCause::RateLimited),
            Some(30_000),
        ),
        (
            "429 Too Many Requests",
            "Retry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\n",
            r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            ErrorKind::RateLimited,
            None,
            None,
        ),
        (
            "503 Service Unavailable",
            "Retry-After: 86400\r\n",
            r#"{"error":{"message":"Service Unavailable"}}"#,
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
            Some(600_000),
        ),
        (
            "409 Conflict",
            "",
            r#"{"error":{"message":"Model 'local-qwen4' is already being loaded","type":"invalid_request_error"}}"#,
            ErrorKind::Backend,
            Some(TransientCause::EngineBusy),
            None,
        ),
        (
            "409 Conflict",
            "",
            r#"{"error":{"message":"Model 'local-qwen4' is unavailable","type":"invalid_request_error"}}"#,
            ErrorKind::InvalidRequest,
            None,
            None,
        ),
        (
            "408 Request Timeout",
            "",
            r#"{"error":{"message":"Request Timeout"}}"#,
            ErrorKind::Backend,
            Some(TransientCause::Timeout),
            None,
        ),
        (
            "507 Insufficient Storage",
            "",
            r#"{"error":{"message":"Request aborted after memory pressure drops."}}"#,
            ErrorKind::MemoryAdmission,
            Some(TransientCause::Memory),
            None,
        ),
        (
            "401 Unauthorized",
            "Retry-After: 5\r\n",
            r#"{"error":{"message":"invalid key"}}"#,
            ErrorKind::Authentication,
            None,
            Some(5_000),
        ),
    ] {
        let reply = response(status, headers, body);
        let (base, server) = serve(move |mut stream| async move {
            write(&mut stream, &reply).await;
        })
        .await;
        let error = bounded(provider(&base).stream(request()))
            .await
            .unwrap_err();
        assert_cause(&error, kind, cause);
        assert_eq!(
            error.status,
            status.split(' ').next().unwrap().parse().ok(),
            "{status}"
        );
        assert_eq!(error.retry_after_ms, retry_after, "{status} {headers}");
        server.await.unwrap();
    }

    // A non-SSE success that carries an error object has no status.
    let reply = response(
        "200 OK",
        "Retry-After: 2\r\n",
        r#"{"error":{"message":"The server is overloaded"}}"#,
    );
    let (base, server) = serve(move |mut stream| async move {
        write(&mut stream, &reply).await;
    })
    .await;
    let error = bounded(provider(&base).stream(request()))
        .await
        .unwrap_err();
    assert_cause(
        &error,
        ErrorKind::Backend,
        Some(TransientCause::ServerError),
    );
    assert_eq!((error.status, error.retry_after_ms), (None, Some(2_000)));
    server.await.unwrap();

    // The tokenizer classifies its error responses the same way.
    let reply = response(
        "503 Service Unavailable",
        "Retry-After: 3\r\n",
        r#"{"error":{"message":"Server not initialized"}}"#,
    );
    let (base, server) = serve(move |mut stream| async move {
        write(&mut stream, &reply).await;
    })
    .await;
    let error = bounded(provider(&base).count_tokens(&request()))
        .await
        .unwrap_err();
    assert_cause(
        &error,
        ErrorKind::Backend,
        Some(TransientCause::ServerError),
    );
    assert_eq!(
        (error.status, error.retry_after_ms),
        (Some(503), Some(3_000))
    );
    server.await.unwrap();
}

#[tokio::test]
async fn mid_stream_errors_and_finish_reasons_are_classified_where_they_arrive() {
    let llama = || ProviderProfile::qwen_llama_cpp("local-qwen4");
    let omlx = || ProviderProfile::qwen_omlx("local-qwen4");
    for (name, profile, events, kind, cause) in [
        (
            "oMLX server_error then [DONE]",
            omlx(),
            format!(
                "{}data: {}\n\ndata: [DONE]\n\n",
                text("partial"),
                json!({"error":{"message":"generation failed","type":"server_error"}})
            ),
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
        ),
        (
            "llama.cpp loading",
            llama(),
            format!(
                "{}data: {}\n\n",
                text("partial"),
                json!({"error":{"code":503,"message":"Loading model","type":"unavailable_error"}})
            ),
            ErrorKind::Backend,
            Some(TransientCause::EngineBusy),
        ),
        (
            "llama.cpp handler exception",
            llama(),
            format!(
                "{}data: {}\n\n",
                text("partial"),
                json!({"error":{"code":500,"message":"Failed to parse input","type":"server_error"}})
            ),
            ErrorKind::Backend,
            None,
        ),
        (
            "llama.cpp context",
            llama(),
            format!(
                "{}data: {}\n\n",
                text("partial"),
                json!({"error":{"code":400,"message":"the request exceeds the available context size","type":"exceed_context_size_error"}})
            ),
            ErrorKind::ContextOverflow,
            None,
        ),
        (
            "gateway string code",
            omlx(),
            format!(
                "{}data: {}\n\n",
                text("partial"),
                json!({"error":{"code":"503","message":"upstream busy"}})
            ),
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
        ),
        (
            "gateway status wording",
            omlx(),
            format!(
                "{}event: error\ndata: {}\n\n",
                text("partial"),
                json!({"error":{"message":"The connection to the provider was reset."}})
            ),
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
        ),
        (
            "llama.cpp load failure",
            llama(),
            format!(
                "{}data: {}\n\n",
                text("partial"),
                json!({"error":{"message":"error loading model: missing tensor 'blk.0.attn_q'"}})
            ),
            ErrorKind::Backend,
            None,
        ),
        (
            "event: error",
            omlx(),
            format!(
                "{}event: error\ndata: {}\n\n",
                text("partial"),
                json!({"error":{"message":"Connection reset by peer"}})
            ),
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
        ),
        (
            "finish_reason error",
            omlx(),
            format!(
                "{}{}data: [DONE]\n\n",
                text("partial"),
                delta(json!({}), json!("error"))
            ),
            ErrorKind::UncertainResponse,
            Some(TransientCause::ProviderFinishError),
        ),
        (
            "finish_reason content_filter",
            omlx(),
            format!(
                "{}{}data: [DONE]\n\n",
                text("partial"),
                delta(json!({}), json!("content_filter"))
            ),
            ErrorKind::UncertainResponse,
            None,
        ),
        (
            "finish_reason length",
            omlx(),
            format!(
                "{}{}data: [DONE]\n\n",
                text("partial"),
                delta(json!({}), json!("length"))
            ),
            ErrorKind::Truncated,
            None,
        ),
    ] {
        let body = format!("{SSE_CLOSE}{events}");
        let (base, server) = serve(move |mut stream| async move {
            write(&mut stream, &body).await;
        })
        .await;
        let stream =
            bounded(provider_for(&base, Duration::from_secs(5), profile).stream(request()))
                .await
                .unwrap();
        let (seen, error) = failure(stream).await;
        assert_eq!(
            seen.first(),
            Some(&ModelEvent::Text("partial".into())),
            "{name}"
        );
        assert_eq!(
            (error.kind, error.transient),
            (kind, cause),
            "{name}: {error:?}"
        );
        assert_eq!((error.status, error.retry_after_ms), (None, None), "{name}");
        server.await.unwrap();
    }

    // Protocol and limit violations stay non-transient.
    let body = format!("{SSE_CLOSE}data: not json\n\n");
    let (base, server) = serve(move |mut stream| async move {
        write(&mut stream, &body).await;
    })
    .await;
    let stream = bounded(provider(&base).stream(request())).await.unwrap();
    let (_, error) = failure(stream).await;
    assert_cause(&error, ErrorKind::Protocol, None);
    server.await.unwrap();
    let reply = response("200 OK", "", r#"{"choices":[]}"#);
    let (base, server) = serve(move |mut stream| async move {
        write(&mut stream, &reply).await;
    })
    .await;
    let error = bounded(provider(&base).stream(request()))
        .await
        .unwrap_err();
    assert_cause(&error, ErrorKind::Protocol, None);
    server.await.unwrap();
}
