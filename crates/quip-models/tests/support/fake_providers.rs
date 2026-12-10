//! Loopback fakes for the external providers' wire APIs (EP §11.1).
//!
//! [`FakeAnthropic`] is an in-process HTTP/1.1 server on `127.0.0.1:0`. Each
//! request takes the next scripted response from a queue: a status, headers,
//! an optional delay and a body, which is JSON, raw bytes, a server-sent
//! event stream (chunked, so a stream that is cut off mid-way is an
//! incomplete body rather than a clean end), or nothing at all (an idle
//! stream). Every request is captured with its method, target, headers and
//! body. A request with no scripted response gets a 500 that says so.
//!
//! Starting a fake turns on the test egress guard for the process, so a
//! client built through `quip_models::external::egress::guard` can reach
//! nothing but loopback addresses.

use quip_models::external::egress;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// Requests larger than this are refused, so a runaway client can't exhaust
/// the test's memory.
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// One captured request.
#[derive(Clone, Debug)]
pub struct CapturedRequest {
    pub method: String,
    /// The request target: the path and query.
    pub target: String,
    /// Header names in lower case, in arrival order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl CapturedRequest {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    pub fn query(&self) -> Option<&str> {
        self.target.split_once('?').map(|(_, query)| query)
    }

    /// The first header with this name, in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("the request body is JSON")
    }

    /// The whole request as text, for sentinel checks.
    pub fn text(&self) -> String {
        let mut text = format!("{} {}\n", self.method, self.target);
        for (name, value) in &self.headers {
            text.push_str(&format!("{name}: {value}\n"));
        }
        text.push_str(&String::from_utf8_lossy(&self.body));
        text
    }
}

/// One server-sent event frame and the pause before it is written.
#[derive(Clone, Debug)]
pub struct SseFrame {
    pub bytes: Vec<u8>,
    pub delay: Duration,
}

impl SseFrame {
    /// `event: <name>` with `data` as one JSON line.
    pub fn event(name: &str, data: Value) -> Self {
        Self {
            bytes: format!("event: {name}\ndata: {data}\n\n").into_bytes(),
            delay: Duration::ZERO,
        }
    }

    /// An SSE comment line, which a client must ignore.
    pub fn comment(text: &str) -> Self {
        Self {
            bytes: format!(": {text}\n\n").into_bytes(),
            delay: Duration::ZERO,
        }
    }

    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// The event name and parsed data, when this frame is an event.
    pub fn parsed(&self) -> Option<(String, Value)> {
        let text = std::str::from_utf8(&self.bytes).ok()?;
        let name = text.lines().find_map(|line| line.strip_prefix("event: "))?;
        let data = text.lines().find_map(|line| line.strip_prefix("data: "))?;
        Some((name.to_owned(), serde_json::from_str(data).ok()?))
    }
}

#[derive(Clone, Debug)]
pub enum Body {
    Json(Value),
    Raw(Vec<u8>),
    /// A complete event stream.
    Sse(Vec<SseFrame>),
    /// An event stream whose connection is dropped after the frames, without
    /// the final chunk.
    SseThenDisconnect(Vec<SseFrame>),
    /// Headers, then nothing until the client goes away.
    Idle,
}

/// A scripted response.
#[derive(Clone, Debug)]
pub struct Scripted {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    /// The pause before the status line.
    pub delay: Duration,
}

impl Scripted {
    pub fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Body::Json(value),
            delay: Duration::ZERO,
        }
    }

    pub fn sse(frames: Vec<SseFrame>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: Body::Sse(frames),
            delay: Duration::ZERO,
        }
    }

    pub fn raw(status: u16, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Body::Raw(bytes.into()),
            delay: Duration::ZERO,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Cuts the connection after the stream's frames.
    pub fn disconnected(mut self) -> Self {
        if let Body::Sse(frames) = self.body {
            self.body = Body::SseThenDisconnect(frames);
        }
        self
    }

    /// The SSE frames, for scenario checks.
    pub fn frames(&self) -> &[SseFrame] {
        match &self.body {
            Body::Sse(frames) | Body::SseThenDisconnect(frames) => frames,
            _ => &[],
        }
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<Scripted>,
    requests: Vec<CapturedRequest>,
}

/// The Anthropic Messages API fake.
pub struct FakeAnthropic {
    address: SocketAddr,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl FakeAnthropic {
    pub async fn start() -> Self {
        egress::deny_non_loopback();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    let _ = serve(stream, state).await;
                });
            }
        });
        Self {
            address,
            state,
            task,
        }
    }

    /// `http://127.0.0.1:<port>`, a base URL without a trailing slash.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn push(&self, response: Scripted) -> &Self {
        self.state.lock().unwrap().queue.push_back(response);
        self
    }

    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Scripted responses not yet served.
    pub fn remaining(&self) -> usize {
        self.state.lock().unwrap().queue.len()
    }
}

impl Drop for FakeAnthropic {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serves requests on one connection until it closes or a response ends it.
async fn serve(stream: TcpStream, state: Arc<Mutex<State>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    loop {
        let Some(request) = read_request(&mut reader).await? else {
            return Ok(());
        };
        let response = {
            let mut state = state.lock().unwrap();
            state.requests.push(request);
            state.queue.pop_front()
        };
        let response = response.unwrap_or_else(|| {
            Scripted::json(
                500,
                json!({"type": "error", "error": {"type": "api_error", "message": "the fake has no scripted response"}}),
            )
        });
        if !write_response(reader.get_mut(), response).await? {
            return Ok(());
        }
    }
}

async fn read_request(
    reader: &mut BufReader<TcpStream>,
) -> std::io::Result<Option<CapturedRequest>> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut length = 0usize;
    let mut chunked = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_owned();
        if name == "content-length" {
            length = value.parse().unwrap_or(0);
        }
        if name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
        headers.push((name, value));
    }
    let body = if chunked {
        read_chunked(reader).await?
    } else {
        if length > MAX_REQUEST_BYTES {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        body
    };
    Ok(Some(CapturedRequest {
        method,
        target,
        headers,
        body,
    }))
}

async fn read_chunked(reader: &mut BufReader<TcpStream>) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        reader.read_line(&mut line).await?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
        if size == 0 {
            line.clear();
            reader.read_line(&mut line).await?;
            return Ok(body);
        }
        if body.len() + size > MAX_REQUEST_BYTES {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..]).await?;
        line.clear();
        reader.read_line(&mut line).await?;
    }
}

/// Writes one response. Returns whether the connection may serve another.
async fn write_response(stream: &mut TcpStream, response: Scripted) -> std::io::Result<bool> {
    tokio::time::sleep(response.delay).await;
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason(response.status)
    );
    let names: Vec<String> = response
        .headers
        .iter()
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    let has = |name: &str| names.iter().any(|header| header == name);
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !has("request-id") {
        head.push_str("request-id: req_fake\r\n");
    }
    match response.body {
        Body::Json(value) => {
            if !has("content-type") {
                head.push_str("content-type: application/json\r\n");
            }
            write_fixed(stream, head, value.to_string().as_bytes()).await?;
            Ok(true)
        }
        Body::Raw(bytes) => {
            write_fixed(stream, head, &bytes).await?;
            Ok(true)
        }
        Body::Sse(frames) => {
            write_stream(stream, head, has("content-type"), frames).await?;
            stream.write_all(b"0\r\n\r\n").await?;
            stream.flush().await?;
            Ok(true)
        }
        Body::SseThenDisconnect(frames) => {
            write_stream(stream, head, has("content-type"), frames).await?;
            stream.shutdown().await?;
            Ok(false)
        }
        Body::Idle => {
            if !has("content-type") {
                head.push_str("content-type: text/event-stream\r\n");
            }
            head.push_str("transfer-encoding: chunked\r\n\r\n");
            stream.write_all(head.as_bytes()).await?;
            stream.flush().await?;
            // Wait for the client to give up; it sends nothing more.
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte).await;
            Ok(false)
        }
    }
}

async fn write_fixed(stream: &mut TcpStream, mut head: String, body: &[u8]) -> std::io::Result<()> {
    head.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn write_stream(
    stream: &mut TcpStream,
    mut head: String,
    content_type_set: bool,
    frames: Vec<SseFrame>,
) -> std::io::Result<()> {
    if !content_type_set {
        head.push_str("content-type: text/event-stream\r\n");
    }
    head.push_str("transfer-encoding: chunked\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;
    for frame in frames {
        tokio::time::sleep(frame.delay).await;
        stream
            .write_all(format!("{:x}\r\n", frame.bytes.len()).as_bytes())
            .await?;
        stream.write_all(&frame.bytes).await?;
        stream.write_all(b"\r\n").await?;
        stream.flush().await?;
    }
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        529 => "Overloaded",
        _ => "Status",
    }
}

/// Scripted Anthropic Messages responses, shaped like the API's.
pub mod anthropic {
    use super::{Scripted, SseFrame};
    use serde_json::{Value, json};

    fn message_start(model: &str) -> SseFrame {
        SseFrame::event(
            "message_start",
            json!({"type": "message_start", "message": {
                "id": "msg_fake", "type": "message", "role": "assistant", "model": model,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 12, "output_tokens": 1,
                          "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}}),
        )
    }

    fn finish(stop_reason: &str, output_tokens: u64) -> [SseFrame; 2] {
        [
            SseFrame::event(
                "message_delta",
                json!({"type": "message_delta",
                       "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                       "usage": {"output_tokens": output_tokens}}),
            ),
            SseFrame::event("message_stop", json!({"type": "message_stop"})),
        ]
    }

    fn text_block(index: u64, text: &str) -> Vec<SseFrame> {
        let mut frames = vec![SseFrame::event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index,
                   "content_block": {"type": "text", "text": ""}}),
        )];
        for piece in text.split_inclusive(' ') {
            frames.push(SseFrame::event(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": index,
                       "delta": {"type": "text_delta", "text": piece}}),
            ));
        }
        frames.push(SseFrame::event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
        frames
    }

    /// A text-only answer.
    pub fn text(model: &str, text: &str) -> Scripted {
        let mut frames = vec![
            message_start(model),
            SseFrame::event("ping", json!({"type": "ping"})),
        ];
        frames.extend(text_block(0, text));
        frames.extend(finish("end_turn", 5));
        Scripted::sse(frames)
    }

    /// Thinking with a signature, then text.
    pub fn thinking(model: &str, thinking: &str, signature: &str, text: &str) -> Scripted {
        let mut frames = vec![
            message_start(model),
            SseFrame::event(
                "content_block_start",
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            ),
            SseFrame::event(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "thinking_delta", "thinking": thinking}}),
            ),
            SseFrame::event(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "signature_delta", "signature": signature}}),
            ),
            SseFrame::event(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
        ];
        frames.extend(text_block(1, text));
        frames.extend(finish("end_turn", 9));
        Scripted::sse(frames)
    }

    /// One tool call, streamed as partial JSON.
    pub fn tool_use(model: &str, id: &str, name: &str, input: Value) -> Scripted {
        let input = input.to_string();
        let middle = input.len() / 2;
        let middle = (middle..input.len())
            .find(|index| input.is_char_boundary(*index))
            .unwrap_or(input.len());
        let mut frames = vec![
            message_start(model),
            SseFrame::event(
                "content_block_start",
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
            ),
        ];
        for part in [&input[..middle], &input[middle..]] {
            frames.push(SseFrame::event(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "input_json_delta", "partial_json": part}}),
            ));
        }
        frames.push(SseFrame::event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ));
        frames.extend(finish("tool_use", 7));
        Scripted::sse(frames)
    }

    /// A JSON error response, as the API sends for 4xx and 5xx statuses.
    pub fn error(status: u16, kind: &str, message: &str) -> Scripted {
        Scripted::json(
            status,
            json!({"type": "error", "error": {"type": kind, "message": message},
                   "request_id": "req_fake"}),
        )
    }

    /// A 429 with `retry-after`.
    pub fn rate_limited(retry_after_seconds: u64) -> Scripted {
        error(
            429,
            "rate_limit_error",
            "Number of request tokens has exceeded your rate limit.",
        )
        .header("retry-after", &retry_after_seconds.to_string())
    }

    /// Text, then an `error` event (the stream fails after output began).
    pub fn overloaded_after_text(model: &str, text: &str) -> Scripted {
        let mut frames = vec![message_start(model)];
        frames.extend(text_block(0, text));
        frames.push(SseFrame::event(
            "error",
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        ));
        Scripted::sse(frames)
    }

    /// A stream that sends only pings and never finishes.
    pub fn ping_only(count: usize) -> Scripted {
        Scripted::sse(
            (0..count)
                .map(|_| SseFrame::event("ping", json!({"type": "ping"})))
                .collect(),
        )
        .disconnected()
    }
}
