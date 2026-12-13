//! Calibration's fake Messages server (CT §12.2): an HTTP/1.1 server on
//! loopback that Claude Code, under the calibration profile, uses as
//! `ANTHROPIC_BASE_URL`.
//!
//! It answers each `POST /v1/messages` with the next scripted reply, a
//! server-sent event stream or an error status, and records each request's
//! path, JSON body and `anthropic-beta` labels, which is what calibration
//! compares. A request that doesn't carry exactly the dummy key
//! ([`CALIBRATION_API_KEY`] as `x-api-key`, and no `authorization`) gets a
//! 401 and is counted, never recorded; any other path gets a 404 and is
//! counted; anything unscripted, or past [`MAX_REQUESTS`], gets a 500. Only
//! the request line, the framing headers, the key's presence and the beta
//! labels are read; no header value is kept or logged, and every response
//! closes its connection.

use super::CALIBRATION_API_KEY;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// The most requests one calibration may make.
pub const MAX_REQUESTS: usize = 32;

/// The largest request body read.
const MAX_BODY_BYTES: usize = 40 * 1024 * 1024;

/// The largest request head read.
const MAX_HEAD_BYTES: usize = 64 * 1024;

/// One scripted reply.
#[derive(Clone, Debug)]
pub enum Reply {
    /// `200` and these events, then the end of the stream.
    Events(Vec<Value>),
    /// This status and JSON body.
    Status(u16, Value),
}

impl Reply {
    /// A complete response of one text block.
    pub fn text(model: &str, text: &str) -> Self {
        Self::Events(vec![
            json!({"type": "message_start", "message": {"id": "msg_calibration", "type": "message",
                "role": "assistant", "model": model, "content": [], "stop_reason": null,
                "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"output_tokens": 1}}),
            json!({"type": "message_stop"}),
        ])
    }

    /// An API error.
    pub fn error(status: u16, kind: &str, message: &str) -> Self {
        Self::Status(
            status,
            json!({"type": "error", "error": {"type": kind, "message": message}}),
        )
    }
}

/// One recorded request: no header but the beta labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// The request target, such as `/v1/messages?beta=true`.
    pub path: String,
    /// The body, `null` when it isn't readable JSON.
    pub body: Value,
    /// The `anthropic-beta` header's comma-separated labels.
    pub betas: Vec<String>,
}

#[derive(Debug, Default)]
struct Shared {
    script: VecDeque<Reply>,
    requests: Vec<Recorded>,
    /// Requests refused for their credential.
    rejected: usize,
    /// Requests to any other path.
    other: usize,
}

/// A running loopback server; dropping it stops it.
#[derive(Debug)]
pub struct Loopback {
    address: SocketAddr,
    shared: Arc<Mutex<Shared>>,
    task: JoinHandle<()>,
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl Loopback {
    pub async fn start() -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let task = tokio::spawn({
            let shared = Arc::clone(&shared);
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(stream, Arc::clone(&shared)));
                }
            }
        });
        Ok(Self {
            address,
            shared,
            task,
        })
    }

    /// Claude Code's `ANTHROPIC_BASE_URL`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Queues the reply to the next unanswered request.
    pub fn push(&self, reply: Reply) {
        lock(&self.shared).script.push_back(reply);
    }

    /// Forgets the requests so far and any unused reply.
    pub fn reset(&self) {
        let mut shared = lock(&self.shared);
        shared.script.clear();
        shared.requests.clear();
        shared.rejected = 0;
        shared.other = 0;
    }

    /// The requests so far.
    pub fn requests(&self) -> Vec<Recorded> {
        lock(&self.shared).requests.clone()
    }

    /// Requests refused for their credential.
    pub fn rejected(&self) -> usize {
        lock(&self.shared).rejected
    }

    /// Requests to a path other than `/v1/messages`.
    pub fn other(&self) -> usize {
        lock(&self.shared).other
    }

    /// Waits until at least `count` requests arrived, at most `limit`.
    pub async fn wait_for(&self, count: usize, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while lock(&self.shared).requests.len() < count {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }
}

/// A request's head as far as this server reads it.
struct Head {
    path: String,
    length: Option<usize>,
    chunked: bool,
    encoded: bool,
    /// Exactly the dummy key, and no other credential header.
    dummy_key: bool,
    betas: Vec<String>,
}

async fn serve(stream: TcpStream, shared: Arc<Mutex<Shared>>) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let Ok(head) = read_head(&mut reader).await else {
        return;
    };
    let Ok(body) = read_body(&mut reader, &head).await else {
        return;
    };
    let reply = {
        let mut shared = lock(&shared);
        if !head.path.starts_with("/v1/messages") {
            shared.other += 1;
            Reply::error(404, "not_found_error", "not served")
        } else if !head.dummy_key {
            shared.rejected += 1;
            Reply::error(
                401,
                "authentication_error",
                "calibration takes no credential",
            )
        } else {
            let parsed = body
                .as_deref()
                .and_then(|body| serde_json::from_slice::<Value>(body).ok())
                .unwrap_or(Value::Null);
            shared.requests.push(Recorded {
                path: head.path.clone(),
                body: parsed,
                betas: head.betas.clone(),
            });
            if shared.requests.len() > MAX_REQUESTS {
                None
            } else {
                shared.script.pop_front()
            }
            .unwrap_or_else(|| Reply::error(500, "api_error", "unscripted"))
        }
    };
    let _ = match reply {
        Reply::Status(status, body) => {
            let body = body.to_string();
            let head = format!(
                "HTTP/1.1 {status} Calibration\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            write_all(&mut write, &[head.as_bytes(), body.as_bytes()]).await
        }
        Reply::Events(events) => write_all(&mut write, &[EVENT_HEAD, &event_bytes(&events)]).await,
    };
    let _ = write.shutdown().await;
}

const EVENT_HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n";

fn event_bytes(events: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for event in events {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        out.extend_from_slice(format!("event: {kind}\ndata: {event}\n\n").as_bytes());
    }
    out
}

async fn write_all(write: &mut tokio::net::tcp::OwnedWriteHalf, parts: &[&[u8]]) -> io::Result<()> {
    for part in parts {
        write.write_all(part).await?;
    }
    write.flush().await
}

async fn read_head<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> io::Result<Head> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let mut size = 0;
    let mut head = Head {
        path: String::new(),
        length: None,
        chunked: false,
        encoded: false,
        dummy_key: false,
        betas: Vec::new(),
    };
    let mut keys = 0;
    let mut other_credential = false;
    let mut first = true;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        size += read;
        if read == 0 || size > MAX_HEAD_BYTES {
            return Err(invalid());
        }
        let line = line.trim_end();
        if first {
            first = false;
            let mut words = line.split(' ');
            if words.next() != Some("POST") {
                return Err(invalid());
            }
            head.path = words.next().unwrap_or_default().chars().take(256).collect();
            continue;
        }
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => head.length = value.parse::<usize>().ok(),
            "transfer-encoding" => head.chunked = value.eq_ignore_ascii_case("chunked"),
            "content-encoding" => head.encoded = !value.eq_ignore_ascii_case("identity"),
            "x-api-key" => {
                keys += 1;
                other_credential |= value != CALIBRATION_API_KEY;
            }
            "authorization" | "proxy-authorization" | "cookie" => other_credential = true,
            "anthropic-beta" => head.betas.extend(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|beta| !beta.is_empty() && beta.len() <= 96)
                    .map(str::to_owned),
            ),
            _ => {}
        }
    }
    head.dummy_key = keys == 1 && !other_credential;
    Ok(head)
}

/// The body, or `None` for one this server can't read (an encoded body).
async fn read_body<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    head: &Head,
) -> io::Result<Option<Vec<u8>>> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let body = if head.chunked {
        let mut body = Vec::new();
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).await?;
            let size = usize::from_str_radix(size.trim().split(';').next().unwrap_or(""), 16)
                .map_err(|_| invalid())?;
            if size == 0 {
                let mut end = String::new();
                reader.read_line(&mut end).await?;
                break;
            }
            if body.len() + size > MAX_BODY_BYTES {
                return Err(invalid());
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..]).await?;
            let mut crlf = [0_u8; 2];
            reader.read_exact(&mut crlf).await?;
        }
        body
    } else {
        let length = head.length.unwrap_or(0);
        if length > MAX_BODY_BYTES {
            return Err(invalid());
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        body
    };
    Ok((!head.encoded).then_some(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn post(base: &str, path: &str, headers: &str, body: &str) -> String {
        let address = base.trim_start_matches("http://").to_owned();
        let mut stream = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        out
    }

    fn key() -> String {
        format!("x-api-key: {CALIBRATION_API_KEY}\r\nanthropic-beta: a-1, b-2\r\n")
    }

    #[tokio::test]
    async fn scripted_replies_answer_in_order_and_requests_are_kept() {
        let server = Loopback::start().await.unwrap();
        server.push(Reply::text("claude-opus-5-5", "ok"));
        server.push(Reply::error(400, "invalid_request_error", "no"));
        let first = post(
            &server.base_url(),
            "/v1/messages?beta=true",
            &key(),
            r#"{"n": 1}"#,
        )
        .await;
        assert!(first.starts_with("HTTP/1.1 200"), "{first}");
        assert!(first.contains("event: message_start\ndata: {"));
        assert!(first.contains("event: message_stop\n"));
        let second = post(&server.base_url(), "/v1/messages", &key(), r#"{"n": 2}"#).await;
        assert!(second.starts_with("HTTP/1.1 400"), "{second}");
        let third = post(&server.base_url(), "/v1/messages", &key(), "not json").await;
        assert!(third.starts_with("HTTP/1.1 500"), "{third}");
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].path, "/v1/messages?beta=true");
        assert_eq!(requests[0].body, json!({"n": 1}));
        assert_eq!(requests[0].betas, ["a-1", "b-2"]);
        assert_eq!(requests[2].body, Value::Null);
        assert!(server.wait_for(3, Duration::from_millis(10)).await);
    }

    /// Any credential but exactly the dummy key is refused and never
    /// recorded; so is another path.
    #[tokio::test]
    async fn only_the_dummy_key_is_served() {
        let server = Loopback::start().await.unwrap();
        server.push(Reply::text("m", "ok"));
        for headers in [
            String::new(),
            "x-api-key: sk-ant-SENTINEL\r\n".to_owned(),
            format!("{}authorization: Bearer SENTINEL\r\n", key()),
            format!("{}x-api-key: {CALIBRATION_API_KEY}\r\n", key()),
        ] {
            let reply = post(&server.base_url(), "/v1/messages", &headers, "{}").await;
            assert!(reply.starts_with("HTTP/1.1 401"), "{reply}");
        }
        let other = post(&server.base_url(), "/api/oauth/usage", &key(), "{}").await;
        assert!(other.starts_with("HTTP/1.1 404"), "{other}");
        assert_eq!(server.rejected(), 4);
        assert_eq!(server.other(), 1);
        assert!(server.requests().is_empty());
        let served = post(&server.base_url(), "/v1/messages", &key(), "{}").await;
        assert!(served.starts_with("HTTP/1.1 200"), "{served}");
        assert!(!format!("{:?}", server.requests()).contains("SENTINEL"));
        server.reset();
        assert_eq!((server.rejected(), server.other()), (0, 0));
    }
}
