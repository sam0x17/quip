//! Loopback fakes for the external providers' wire APIs (EP §11.1).
//!
//! [`FakeAnthropic`] and [`FakeResponses`] are in-process HTTP/1.1 servers on
//! `127.0.0.1:0`, the same [`FakeServer`] with each API's base URL and
//! error shape. Each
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
    ops::Deref,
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

struct State {
    queue: VecDeque<Scripted>,
    requests: Vec<CapturedRequest>,
    /// The answer to a request with no scripted response.
    fallback: Value,
}

/// A scripted loopback server.
pub struct FakeServer {
    address: SocketAddr,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl FakeServer {
    /// A server whose unscripted requests get a 500 with `fallback`.
    pub async fn start(fallback: Value) -> Self {
        egress::deny_non_loopback();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State {
            queue: VecDeque::new(),
            requests: Vec::new(),
            fallback,
        }));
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

    /// `http://127.0.0.1:<port>`, without a trailing slash.
    pub fn origin(&self) -> String {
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

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The Anthropic Messages API fake.
pub struct FakeAnthropic(FakeServer);

impl FakeAnthropic {
    pub async fn start() -> Self {
        Self(
            FakeServer::start(json!({"type": "error", "error": {
                "type": "api_error", "message": "the fake has no scripted response"}}))
            .await,
        )
    }

    /// `http://127.0.0.1:<port>`, a base URL without a trailing slash.
    pub fn base_url(&self) -> String {
        self.0.origin()
    }
}

impl Deref for FakeAnthropic {
    type Target = FakeServer;

    fn deref(&self) -> &FakeServer {
        &self.0
    }
}

/// The OpenAI Responses API fake. Its base URL ends in `/v1`, as a Codex
/// provider's does, so requests arrive at `/v1/responses`.
pub struct FakeResponses(FakeServer);

impl FakeResponses {
    pub async fn start() -> Self {
        Self(
            FakeServer::start(json!({"error": {"type": "server_error", "code": null,
                "message": "the fake has no scripted response", "param": null}}))
            .await,
        )
    }

    /// `http://127.0.0.1:<port>/v1`.
    pub fn base_url(&self) -> String {
        format!("{}/v1", self.0.origin())
    }
}

impl Deref for FakeResponses {
    type Target = FakeServer;

    fn deref(&self) -> &FakeServer {
        &self.0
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
            let fallback = state.fallback.clone();
            state
                .queue
                .pop_front()
                .unwrap_or_else(|| Scripted::json(500, fallback))
        };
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
        503 => "Service Unavailable",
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

    /// Text that ends with `stop_reason`, such as `max_tokens`.
    pub fn stopped(model: &str, text: &str, stop_reason: &str) -> Scripted {
        let mut frames = vec![message_start(model)];
        frames.extend(text_block(0, text));
        frames.extend(finish(stop_reason, 5));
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

    fn tool_block(index: u64, id: &str, name: &str, input: Value) -> Vec<SseFrame> {
        let input = input.to_string();
        let middle = input.len() / 2;
        let middle = (middle..input.len())
            .find(|index| input.is_char_boundary(*index))
            .unwrap_or(input.len());
        let mut frames = vec![SseFrame::event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index,
                   "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        )];
        for part in [&input[..middle], &input[middle..]] {
            frames.push(SseFrame::event(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": index,
                       "delta": {"type": "input_json_delta", "partial_json": part}}),
            ));
        }
        frames.push(SseFrame::event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
        frames
    }

    /// One tool call, streamed as partial JSON.
    pub fn tool_use(model: &str, id: &str, name: &str, input: Value) -> Scripted {
        let mut frames = vec![message_start(model)];
        frames.extend(tool_block(0, id, name, input));
        frames.extend(finish("tool_use", 7));
        Scripted::sse(frames)
    }

    /// A visible reply followed by a tool call in the same message.
    pub fn text_then_tool_use(model: &str, id: &str, name: &str, input: Value) -> Scripted {
        let mut frames = vec![message_start(model)];
        frames.extend(text_block(0, "Checking."));
        frames.extend(tool_block(1, id, name, input));
        frames.extend(finish("tool_use", 9));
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

/// Scripted OpenAI Responses answers, shaped like the API's.
pub mod responses {
    use super::{Scripted, SseFrame};
    use serde_json::{Value, json};

    fn event(data: Value) -> SseFrame {
        let name = data["type"].as_str().unwrap_or("message").to_owned();
        SseFrame::event(&name, data)
    }

    /// `response.created`.
    pub fn created(model: &str) -> SseFrame {
        event(json!({"type": "response.created", "response": {
            "id": "resp_fake", "object": "response", "status": "in_progress", "model": model}}))
    }

    /// `response.completed` with usage.
    pub fn completed(model: &str, input: u64, cached: u64, output: u64) -> SseFrame {
        event(json!({"type": "response.completed", "response": {
            "id": "resp_fake", "object": "response", "status": "completed", "model": model,
            "usage": {"input_tokens": input, "input_tokens_details": {"cached_tokens": cached},
                      "output_tokens": output, "output_tokens_details": {"reasoning_tokens": 0},
                      "total_tokens": input + output}}}))
    }

    /// A message item streamed word by word, at `index`.
    pub fn message(index: u64, text: &str) -> Vec<SseFrame> {
        message_in_phase(index, text, None)
    }

    /// [`message`] with the `phase` gpt-5.5 marks its messages with, such
    /// as `commentary` for a preamble.
    pub fn message_in_phase(index: u64, text: &str, phase: Option<&str>) -> Vec<SseFrame> {
        let item = |status: &str, content: Value| {
            let mut item = json!({"type": "message", "id": "msg_fake", "role": "assistant",
                                  "status": status, "content": content});
            if let Some(phase) = phase {
                item["phase"] = json!(phase);
            }
            item
        };
        let mut frames = vec![event(json!({"type": "response.output_item.added",
            "output_index": index, "item": item("in_progress", json!([]))}))];
        for piece in text.split_inclusive(' ') {
            frames.push(event(
                json!({"type": "response.output_text.delta", "item_id": "msg_fake",
                "output_index": index, "content_index": 0, "delta": piece}),
            ));
        }
        frames.push(event(
            json!({"type": "response.output_item.done", "output_index": index,
            "item": item("completed",
                         json!([{"type": "output_text", "text": text, "annotations": []}]))}),
        ));
        frames
    }

    /// A reasoning item with one summary part and its encrypted content, at
    /// `index`.
    pub fn reasoning(index: u64, id: &str, summary: &str, encrypted: &str) -> Vec<SseFrame> {
        vec![
            event(
                json!({"type": "response.output_item.added", "output_index": index,
                "item": {"type": "reasoning", "id": id, "summary": []}}),
            ),
            event(
                json!({"type": "response.reasoning_summary_part.added", "item_id": id,
                "output_index": index, "summary_index": 0,
                "part": {"type": "summary_text", "text": ""}}),
            ),
            event(
                json!({"type": "response.reasoning_summary_text.delta", "item_id": id,
                "output_index": index, "summary_index": 0, "delta": summary}),
            ),
            event(
                json!({"type": "response.output_item.done", "output_index": index,
                "item": {"type": "reasoning", "id": id,
                         "summary": [{"type": "summary_text", "text": summary}],
                         "encrypted_content": encrypted}}),
            ),
        ]
    }

    /// A function call whose arguments stream in two halves, at `index`.
    pub fn function_call(index: u64, call_id: &str, name: &str, arguments: Value) -> Vec<SseFrame> {
        let arguments = arguments.to_string();
        let middle = (arguments.len() / 2..arguments.len())
            .find(|at| arguments.is_char_boundary(*at))
            .unwrap_or(arguments.len());
        let mut frames = vec![event(json!({"type": "response.output_item.added",
            "output_index": index, "item": {"type": "function_call", "id": "fc_fake",
            "call_id": call_id, "name": name, "arguments": "", "status": "in_progress"}}))];
        for part in [&arguments[..middle], &arguments[middle..]] {
            frames.push(event(
                json!({"type": "response.function_call_arguments.delta",
                "item_id": "fc_fake", "output_index": index, "delta": part}),
            ));
        }
        frames.push(event(
            json!({"type": "response.output_item.done", "output_index": index,
            "item": {"type": "function_call", "id": "fc_fake", "call_id": call_id,
                     "name": name, "arguments": arguments, "status": "completed"}}),
        ));
        frames
    }

    /// A text-only answer.
    pub fn text(model: &str, text: &str) -> Scripted {
        let mut frames = vec![created(model)];
        frames.extend(message(0, text));
        frames.push(completed(model, 12, 0, 5));
        Scripted::sse(frames)
    }

    /// Reasoning with encrypted content, then text.
    pub fn reasoning_then_text(
        model: &str,
        summary: &str,
        encrypted: &str,
        text: &str,
    ) -> Scripted {
        let mut frames = vec![created(model)];
        frames.extend(reasoning(0, "rs_fake", summary, encrypted));
        frames.extend(message(1, text));
        frames.push(completed(model, 40, 0, 9));
        Scripted::sse(frames)
    }

    /// A tool round as gpt-5.5 streams it: reasoning, a `commentary`
    /// preamble, then a function call.
    pub fn reasoning_preamble_call(
        model: &str,
        encrypted: &str,
        preamble: &str,
        call_id: &str,
        arguments: Value,
    ) -> Scripted {
        let mut frames = vec![created(model)];
        frames.extend(reasoning(0, "rs_fake", "Planning the read.", encrypted));
        frames.extend(message_in_phase(1, preamble, Some("commentary")));
        frames.extend(function_call(2, call_id, "read", arguments));
        frames.push(completed(model, 40, 0, 12));
        Scripted::sse(frames)
    }

    /// A visible commentary item followed by a function call.
    pub fn text_then_function_call(
        model: &str,
        call_id: &str,
        name: &str,
        arguments: Value,
    ) -> Scripted {
        let mut frames = vec![created(model)];
        frames.extend(message_in_phase(0, "Checking.", Some("commentary")));
        frames.extend(function_call(1, call_id, name, arguments));
        frames.push(completed(model, 30, 0, 9));
        Scripted::sse(frames)
    }

    /// One function call.
    pub fn function_call_answer(
        model: &str,
        call_id: &str,
        name: &str,
        arguments: Value,
    ) -> Scripted {
        let mut frames = vec![created(model)];
        frames.extend(function_call(0, call_id, name, arguments));
        frames.push(completed(model, 30, 0, 7));
        Scripted::sse(frames)
    }

    /// A JSON error response, as the API sends for 4xx and 5xx statuses.
    pub fn error(status: u16, kind: &str, code: Option<&str>, message: &str) -> Scripted {
        Scripted::json(
            status,
            json!({"error": {"type": kind, "code": code, "message": message, "param": null}}),
        )
    }

    /// `response.failed` with this error, after `response.created`.
    pub fn failed(model: &str, code: &str, message: &str) -> Scripted {
        Scripted::sse(vec![
            created(model),
            event(
                json!({"type": "response.failed", "response": {"id": "resp_fake",
                "status": "failed", "error": {"code": code, "message": message}}}),
            ),
        ])
    }

    /// `response.incomplete` for `reason`, after some text.
    pub fn incomplete(model: &str, text: &str, reason: &str) -> Scripted {
        let mut frames = vec![created(model)];
        frames.extend(message(0, text));
        frames.push(event(json!({"type": "response.incomplete", "response": {
            "id": "resp_fake", "status": "incomplete", "model": model,
            "incomplete_details": {"reason": reason},
            "usage": {"input_tokens": 20, "output_tokens": 64}}})));
        Scripted::sse(frames)
    }
}
