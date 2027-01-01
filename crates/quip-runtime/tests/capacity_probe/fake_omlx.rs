//! An in-process fake of the pinned oMLX server's probe surface.
//!
//! `/health` reports this process as the server with the memory guard's
//! `engine_pool.final_ceiling`, `/api/status` the model's state and memory,
//! and `/v1/tokenize` a count from a scriptable function of the message
//! text. A chat request is charged `estimate = current + bytes per token x
//! prompt tokens`, as the guard estimates: above the limit it gets the guard's
//! `prefill_memory_exceeded` refusal with the fields of the 2026-12-08
//! attempt, and otherwise a stream of the prompt's markers and then the
//! numbers from 1 until the output limit. Recall can go wrong above a prompt
//! size, a stream can be cut off, and a response can end with the model
//! evicted.

use serde_json::{Value, json};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

pub const KEY: &str = "fake-omlx-probe-key";
pub const ALIAS: &str = "local-qwen4";
/// Prompt tokens of an image at oMLX's largest size, with its delimiters.
pub const IMAGE_TOKENS: u64 = 4_098;
pub const GIB: u64 = 1 << 30;

/// Prompt tokens for the given characters of message text and tool schemas.
pub type Tokens = Arc<dyn Fn(usize) -> u64 + Send + Sync>;

/// Deliver the same short reply in one or two text deltas. The first
/// delta also contains reasoning, so it produces two model events.
#[derive(Clone, Copy, Debug)]
pub enum TextDeltas {
    One,
    Two,
}

#[derive(Clone, Copy, Debug)]
pub enum GuardPoint {
    Load,
    Reply(usize),
    LastInventory,
}

#[derive(Clone, Copy, Debug)]
pub enum RowCase {
    Reply(u64, TextDeltas),
    Guard(Option<u64>),
    GuardOnce(GuardPoint, u8, Option<u64>),
    WrongProcess,
    ReplacedAlias,
    ExtraAlias,
    DuplicateAlias,
    ChangedDiscovery,
    ActiveAt(usize),
    QueuedAt(usize),
}

/// Starts after the row engine's warmup, before prompt sizing.
#[derive(Default, Debug)]
pub struct RowCheck {
    pub case: Option<RowCase>,
    pub chats: usize,
    pub token_counts: usize,
    pub inventory_at: Vec<usize>,
    pub status_reads: usize,
}

pub struct Script {
    /// Shape just the first reply in the given prompt size range.
    pub next_reply: Option<(std::ops::RangeInclusive<u64>, TextDeltas)>,
    pub tokens: Tokens,
    /// The server's memory with the model loaded, the guard's `current`.
    pub resident_bytes: u64,
    /// The guard's KV and attention estimate per prompt token.
    pub guard_bytes_per_token: u64,
    /// The guard's dynamic ceiling and the safety margin below it.
    pub ceiling_bytes: u64,
    pub margin_bytes: u64,
    /// What `/health` reports as `engine_pool.final_ceiling` instead of
    /// `ceiling_bytes`, as a later oMLX might.
    pub reported_ceiling: Option<Value>,
    /// Override just the nth health sample at this point. The next read
    /// sees the usual ceiling, even within the same status check.
    pub guard_once: Option<(GuardPoint, u8, Option<u64>)>,
    /// Above this many prompt tokens the first two markers come back
    /// swapped.
    pub recall_limit: Option<u64>,
    /// Cut the next stream off after its first chunk.
    pub disconnect: bool,
    /// Fail the next generation as an oMLX process under pressure would.
    pub pressure: bool,
    /// Unload the model after the next response.
    pub evict: bool,
    pub token_limit: u64,
    pub loaded: bool,
    pub token_counts: usize,
    pub chats: usize,
    /// The prompt tokens of each request the guard admitted.
    pub admitted: Vec<u64>,
    /// Nonzero only for the explicit row check. Each finished stream
    /// occupies a cache store until the single writer drains it.
    pub rows: u8,
    pub row_check: Option<RowCheck>,
    pub active: u8,
    pub peak_active: u8,
    pub storing: u8,
    pub arrived_during_burst_store: bool,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            next_reply: None,
            tokens: Arc::new(|chars| chars.div_ceil(4) as u64),
            resident_bytes: 30 * GIB,
            // 22 GiB per million tokens, the guard's own estimate on the
            // M5 Max.
            guard_bytes_per_token: 22 * GIB / 1_000_000,
            ceiling_bytes: 96 * GIB,
            margin_bytes: 3 * GIB,
            reported_ceiling: None,
            guard_once: None,
            recall_limit: None,
            disconnect: false,
            pressure: false,
            evict: false,
            token_limit: 1_048_576,
            loaded: false,
            token_counts: 0,
            chats: 0,
            admitted: Vec::new(),
            rows: 0,
            row_check: None,
            active: 0,
            peak_active: 0,
            storing: 0,
            arrived_during_burst_store: false,
        }
    }
}

impl Script {
    fn engine_pool(&mut self) -> Value {
        if let Some((point, nth, bytes)) = self.guard_once {
            let matches = match (point, &self.row_check) {
                (GuardPoint::Load, None) => true,
                (GuardPoint::Reply(n), Some(check)) => check.chats == n,
                (GuardPoint::LastInventory, Some(check)) => check.inventory_at.len() == 2,
                _ => false,
            };
            if matches {
                if nth == 1 {
                    self.guard_once = None;
                    return bytes.map_or_else(|| json!({}), |n| json!({"final_ceiling": n}));
                }
                self.guard_once = Some((point, nth - 1, bytes));
            }
        }
        let ceiling = self
            .reported_ceiling
            .clone()
            .unwrap_or_else(|| json!(self.ceiling_bytes));
        json!({"final_ceiling": ceiling})
    }
}

#[derive(Clone)]
pub struct FakeOmlx {
    pub address: SocketAddrV4,
    script: Arc<Mutex<Script>>,
}

impl FakeOmlx {
    pub async fn start(script: Script) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!("bound an IPv4 listener")
        };
        let server = Self {
            address,
            script: Arc::new(Mutex::new(script)),
        };
        let serving = server.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serving.clone().serve(stream));
            }
        });
        server
    }

    pub fn with<T>(&self, change: impl FnOnce(&mut Script) -> T) -> T {
        change(&mut self.script.lock().unwrap())
    }

    async fn serve(self, stream: TcpStream) {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let mut request = line.split_whitespace();
        let method = request.next().unwrap_or_default().to_owned();
        let path = request.next().unwrap_or_default().to_owned();
        let (mut length, mut authorized) = (0, false);
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.parse().unwrap();
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorized = value == format!("Bearer {KEY}");
                }
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let mut stream = stream.into_inner();
        let (status, content_type, response) = match (method.as_str(), path.as_str()) {
            ("GET", "/health") => {
                let health = json!({
                    "status": "healthy",
                    "pid": std::process::id(),
                    "engine_pool": self.with(Script::engine_pool),
                });
                ("200 OK", "application/json", health.to_string())
            }
            _ if !authorized => ("401 Unauthorized", "application/json", "{}".into()),
            ("GET", "/api/status") => {
                let status = self.with(|script| {
                    // Change only the status of the first measured reply.
                    let changed = script.row_check.as_ref().is_some_and(|check| {
                        check.chats == 1 && matches!(check.case, Some(RowCase::ChangedDiscovery))
                    });
                    let mut active = script.active;
                    let mut waiting = 0;
                    if let Some(check) = &mut script.row_check {
                        check.status_reads += 1;
                        match check.case {
                            Some(RowCase::ActiveAt(n)) if check.status_reads == n => active = 1,
                            Some(RowCase::QueuedAt(n)) if check.status_reads == n => waiting = 1,
                            _ => {}
                        }
                    }
                    json!({
                        "status": "ok", "version": quip_runtime::engine::omlx::OMLX_VERSION, "models_discovered": if changed { 2 } else { 1 },
                        "models_loaded": u8::from(script.loaded), "models_loading": 0,
                        "active_requests": active, "waiting_requests": waiting,
                        "model_memory_used": if script.loaded { script.resident_bytes } else { 0 },
                    })
                });
                ("200 OK", "application/json", status.to_string())
            }
            ("GET", "/v1/models") => {
                let data = self.with(|script| {
                    if let Some(check) = &mut script.row_check {
                        check.inventory_at.push(check.chats);
                        match check.case {
                            Some(RowCase::ReplacedAlias) => return json!([{"id": "other"}]),
                            Some(RowCase::ExtraAlias) if check.chats > 0 => {
                                return json!([{"id": ALIAS}, {"id": "other"}]);
                            }
                            Some(RowCase::DuplicateAlias) if check.chats > 0 => {
                                return json!([{"id": ALIAS}, {"id": ALIAS}]);
                            }
                            _ => {}
                        }
                    }
                    json!([{"id": ALIAS}])
                });
                (
                    "200 OK",
                    "application/json",
                    json!({"data": data}).to_string(),
                )
            }
            ("POST", "/v1/tokenize") => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let count = self.with(|script| {
                    script.token_counts += 1;
                    if let Some(check) = &mut script.row_check {
                        check.token_counts += 1;
                    }
                    prompt_tokens(script, &request)
                });
                let tokens = vec![0; count as usize];
                let limit = self.with(|script| script.token_limit);
                let reply = json!({"count": count, "max_model_len": limit, "tokens": tokens});
                ("200 OK", "application/json", reply.to_string())
            }
            ("POST", "/v1/chat/completions") => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                return self.chat(stream, &request).await;
            }
            _ => ("404 Not Found", "application/json", "{}".into()),
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            response.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn chat(&self, mut stream: TcpStream, request: &Value) {
        enum Reply {
            Refuse(&'static str, String),
            Stream { answer: String, cut: bool },
        }
        let reply = self.with(|script| {
            script.chats += 1;
            if let Some(check) = &mut script.row_check {
                check.chats += 1;
            }
            if std::mem::take(&mut script.pressure) {
                script.loaded = false;
                let error = json!({"error": {"message": "Request aborted before scheduling because process memory pressure requested this model to unload. Retry with a shorter context or after memory pressure drops."}});
                return Reply::Refuse("507 Insufficient Storage", error.to_string());
            }
            let prompt = prompt_tokens(script, request) + images(request) * IMAGE_TOKENS;
            let occupied=1+u64::from(script.active)+u64::from(script.storing);
            let estimated = script.resident_bytes + script.guard_bytes_per_token * prompt*occupied;
            let limit = script.ceiling_bytes - script.margin_bytes;
            if estimated > limit {
                return Reply::Refuse("400 Bad Request", guard_refusal(script, prompt, estimated, limit));
            }
            script.loaded = true;
            script.admitted.push(prompt);
            let reorder = script.recall_limit.is_some_and(|limit| prompt > limit);
            let shape = script.next_reply
                .take_if(|(tokens, _)| tokens.contains(&prompt))
                .map(|(_, shape)| shape);
            let answer = recall_stream(request, prompt, reorder, shape);
            if std::mem::take(&mut script.evict) {
                script.loaded = false;
            }
            Reply::Stream {
                answer,
                cut: std::mem::take(&mut script.disconnect),
            }
        });
        match reply {
            Reply::Refuse(status, body) => {
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            }
            Reply::Stream { answer, cut } => {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                            Connection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes()).await;
                let answer = if cut {
                    // The first chunk only, then the connection drops.
                    answer.split_inclusive("\n\n").next().unwrap().to_owned()
                } else {
                    answer
                };
                if self.with(|s| s.rows > 0) {
                    self.with(|s| {
                        s.active += 1;
                        s.peak_active = s.peak_active.max(s.active);
                        s.arrived_during_burst_store |=
                            s.peak_active == s.rows && s.storing >= s.rows;
                    });
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    let first = answer.split_inclusive("\n\n").next().unwrap();
                    let _ = stream.write_all(first.as_bytes()).await;
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    self.with(|s| {
                        s.active -= 1;
                        s.storing += 1;
                    });
                    let backend = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        backend.with(|s| s.storing -= 1);
                    });
                    let _ = stream.write_all(&answer.as_bytes()[first.len()..]).await;
                } else {
                    let _ = stream.write_all(answer.as_bytes()).await;
                }
            }
        }
        let _ = stream.shutdown().await;
    }
}

/// Text prompt tokens of a chat or tokenize request, by the script's count
/// of its message text and tool schemas. Images are counted apart.
fn prompt_tokens(script: &Script, request: &Value) -> u64 {
    let mut chars = 0;
    for message in request["messages"].as_array().into_iter().flatten() {
        match &message["content"] {
            Value::String(text) => chars += text.len(),
            Value::Array(parts) => {
                for part in parts {
                    if part["type"] == "text" {
                        chars += part["text"].as_str().unwrap_or("").len();
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(tools) = request.get("tools") {
        chars += tools.to_string().len();
    }
    (script.tokens)(chars)
}

fn images(request: &Value) -> u64 {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "image_url")
        .count() as u64
}

fn gib(bytes: u64) -> String {
    format!("{:.2}", bytes as f64 / GIB as f64)
}

/// oMLX 0.8.5's refusal body, as recorded for the 2026-12-08 attempt.
fn guard_refusal(script: &Script, prompt: u64, estimated: u64, limit: u64) -> String {
    let message = format!(
        "oMLX prefill memory guard rejected this prompt: Prefill would require ~{} GB peak \
         (current {} GB + KV+SDPA {} GB) but the prefill limit is {} GB (dynamic ceiling {} GB \
         - safety margin {} GB).",
        gib(estimated),
        gib(script.resident_bytes),
        gib(script.guard_bytes_per_token * prompt),
        gib(limit),
        gib(script.ceiling_bytes),
        gib(script.margin_bytes),
    );
    json!({
        "error": {
            "message": message,
            "type": "invalid_request_error",
            "param": null,
            "code": "prefill_memory_exceeded",
            "omlx_code": "prefill_memory_exceeded",
            "estimated_bytes": estimated,
            "limit_bytes": limit,
        },
        "type": "error",
    })
    .to_string()
}

/// The four codes after `Marker A: ` to `Marker D: ` in the request.
fn markers(request: &Value) -> Vec<String> {
    let text = request["messages"].to_string();
    ['A', 'B', 'C', 'D']
        .iter()
        .filter_map(|label| {
            let prefix = format!("Marker {label}: ");
            let start = text.find(&prefix)? + prefix.len();
            text.get(start..start + 9).map(str::to_owned)
        })
        .collect()
}

fn recall_stream(request: &Value, prompt: u64, reorder: bool, shape: Option<TextDeltas>) -> String {
    let mut markers = markers(request);
    if reorder {
        markers.swap(0, 1);
    }
    let limit = request["max_tokens"].as_u64().unwrap();
    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    };
    let mut text = format!("{}\n", markers.join(" "));
    if matches!(shape, Some(TextDeltas::One)) {
        text.push_str("1\n");
    }
    let mut first = json!({"role": "assistant", "content": text});
    if shape.is_some() {
        first["reasoning_content"] = json!("Checking the markers.");
    }
    let mut stream = chunk(first, Value::Null);
    if matches!(shape, Some(TextDeltas::Two)) {
        stream.push_str(&chunk(json!({"content": "1\n"}), Value::Null));
    }
    let bounded = request["messages"]
        .to_string()
        .contains("Stop after the fourth code.");
    if bounded {
        assert_eq!(limit, 32_768);
        assert!(request["ignore_eos"].is_null());
    }
    let short = bounded || shape.is_some();
    let generated = if short { 26 } else { limit };
    for number in 1..if short { 1 } else { limit } {
        stream.push_str(&chunk(
            json!({"content": format!("{number}\n")}),
            Value::Null,
        ));
    }
    let finish = if short { "stop" } else { "length" };
    stream.push_str(&chunk(json!({}), json!(finish)));
    stream.push_str(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": generated}})
    ));
    stream
}
