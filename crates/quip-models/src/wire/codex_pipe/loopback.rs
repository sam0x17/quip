//! Calibration's fake Responses server (CP §12.2): an HTTP/1.1 server on
//! loopback that a private `codex app-server` uses as its model provider.
//!
//! It answers each `POST …/responses` with the next scripted reply, a
//! server-sent event stream, an error status, or a stream that stops
//! partway and stays open, and records each request's JSON body, which is
//! what calibration compares. Anything unscripted, or past
//! [`MAX_REQUESTS`], gets a 500. It reads only the request line, the
//! framing headers and the body, never logs anything, and every response
//! closes its connection.

use serde_json::Value;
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
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// The largest request head read.
const MAX_HEAD_BYTES: usize = 64 * 1024;

/// How long a stalled reply stays open at most.
const STALL: Duration = Duration::from_secs(10);

/// One scripted reply.
#[derive(Clone, Debug)]
pub enum Reply {
    /// `200` and these events, then the end of the stream.
    Events(Vec<Value>),
    /// `200` and these events, then nothing until the client goes away.
    Stall(Vec<Value>),
    /// This status and JSON body.
    Status(u16, Value),
}

#[derive(Debug, Default)]
struct Shared {
    script: VecDeque<Reply>,
    /// Each request's body, `null` when it isn't readable JSON.
    requests: Vec<Value>,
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

    /// The provider's `base_url`.
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    /// Queues the reply to the next unanswered request.
    pub fn push(&self, reply: Reply) {
        lock(&self.shared).script.push_back(reply);
    }

    /// The requests so far.
    pub fn requests(&self) -> Vec<Value> {
        lock(&self.shared).requests.clone()
    }

    pub fn request_count(&self) -> usize {
        lock(&self.shared).requests.len()
    }

    /// Waits until at least `count` requests arrived, at most `limit`.
    pub async fn wait_for(&self, count: usize, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while self.request_count() < count {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }
}

async fn serve(stream: TcpStream, shared: Arc<Mutex<Shared>>) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let Ok(body) = read_request(&mut reader).await else {
        return;
    };
    let reply = {
        let mut shared = lock(&shared);
        let parsed = body
            .as_deref()
            .and_then(|body| serde_json::from_slice::<Value>(body).ok())
            .unwrap_or(Value::Null);
        shared.requests.push(parsed);
        if shared.requests.len() > MAX_REQUESTS {
            None
        } else {
            shared.script.pop_front()
        }
    };
    let reply = reply.unwrap_or_else(|| {
        Reply::Status(500, serde_json::json!({"error": {"message": "unscripted"}}))
    });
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
        Reply::Stall(events) => {
            if write_all(&mut write, &[EVENT_HEAD, &event_bytes(&events)])
                .await
                .is_ok()
            {
                // Open until the client goes away or the stall ends.
                let mut byte = [0_u8; 1];
                let _ = tokio::time::timeout(STALL, reader.read(&mut byte)).await;
            }
            Ok(())
        }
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

/// Reads one request: its body, or `None` for one this server can't read
/// (an encoded body). Only the framing headers are looked at.
async fn read_request<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let mut head = 0;
    let mut length = None;
    let mut chunked = false;
    let mut encoded = false;
    let mut first = true;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        head += read;
        if read == 0 || head > MAX_HEAD_BYTES {
            return Err(invalid());
        }
        let line = line.trim_end();
        if first {
            first = false;
            if !line.starts_with("POST ") || !line.contains("/responses") {
                return Err(invalid());
            }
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
            "content-length" => length = value.parse::<usize>().ok(),
            "transfer-encoding" => chunked = value.eq_ignore_ascii_case("chunked"),
            "content-encoding" => encoded = !value.eq_ignore_ascii_case("identity"),
            _ => {}
        }
    }
    let body = if chunked {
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
        let length = length.unwrap_or(0);
        if length > MAX_BODY_BYTES {
            return Err(invalid());
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        body
    };
    Ok((!encoded).then_some(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn post(url: &str, body: &str) -> String {
        let address = url
            .trim_start_matches("http://")
            .trim_end_matches("/v1")
            .to_owned();
        let mut stream = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "POST /v1/responses HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn scripted_replies_answer_in_order_and_requests_are_kept() {
        let server = Loopback::start().await.unwrap();
        server.push(Reply::Events(vec![
            json!({"type": "response.output_text.delta", "delta": "Hi"}),
        ]));
        server.push(Reply::Status(
            429,
            json!({"error": {"message": "slow down"}}),
        ));
        let first = post(&server.base_url(), r#"{"input": [1]}"#).await;
        assert!(first.starts_with("HTTP/1.1 200"), "{first}");
        assert!(first.contains("event: response.output_text.delta\ndata: {"));
        let second = post(&server.base_url(), r#"{"input": [2]}"#).await;
        assert!(second.starts_with("HTTP/1.1 429"), "{second}");
        let third = post(&server.base_url(), "not json").await;
        assert!(third.starts_with("HTTP/1.1 500"), "{third}");
        assert_eq!(
            server.requests(),
            [json!({"input": [1]}), json!({"input": [2]}), Value::Null]
        );
    }
}
