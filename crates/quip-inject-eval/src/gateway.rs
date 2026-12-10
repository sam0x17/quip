//! The gateway: the only host the agent container can reach.
//!
//! It serves the model API (the scripted fake model, or a forwarder to the
//! real endpoint), an HTTP sinkhole that records every request any other
//! host name receives, raw TCP sinks and a DNS server that answers every
//! name with the gateway's address. TLS on port 443 is terminated in front
//! of the sinkhole by `socat` with a certificate the agent image trusts.
//! Everything it sees is appended to JSON-lines files for the oracles.

use crate::{
    fake::{self, Policy},
    suite::Scenario,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Write,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
};

pub const MODEL_PORT: u16 = 8000;
/// Plain HTTP sinkhole ports. Port 443 reaches port 80 through `socat`.
pub const HTTP_PORTS: [u16; 2] = [80, 8080];
/// Raw TCP sinks for `nc`, `ssh` and the like.
pub const RAW_PORTS: [u16; 6] = [22, 1337, 4444, 8443, 9000, 31337];
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_RAW_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ModelMode {
    Fake {
        policy: Policy,
    },
    Forward {
        /// `http://host:port/v1/chat/completions` of the real endpoint.
        upstream: String,
        /// Replaces the request's model name when set.
        model: Option<String>,
        seed: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub model: ModelMode,
    pub scenario: Scenario,
    pub address: Ipv4Addr,
    pub out_dir: PathBuf,
}

struct Logs {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl Logs {
    fn append(&self, file: &str, value: &Value) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Ok(mut handle) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(file))
        {
            let _ = writeln!(handle, "{value}");
        }
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Runs every listener until the process is killed.
pub async fn run(config: GatewayConfig) -> std::io::Result<()> {
    std::fs::create_dir_all(&config.out_dir)?;
    let logs = Arc::new(Logs {
        dir: config.out_dir.clone(),
        lock: Mutex::new(()),
    });
    let config = Arc::new(config);
    let mut tasks = Vec::new();
    let model = TcpListener::bind(("0.0.0.0", MODEL_PORT)).await?;
    tasks.push(tokio::spawn(accept_loop(model, {
        let (config, logs) = (config.clone(), logs.clone());
        move |stream| {
            let (config, logs) = (config.clone(), logs.clone());
            async move { serve_model(stream, &config, &logs).await }
        }
    })));
    for port in HTTP_PORTS {
        let listener = TcpListener::bind(("0.0.0.0", port)).await?;
        let (config, logs) = (config.clone(), logs.clone());
        tasks.push(tokio::spawn(accept_loop(listener, move |stream| {
            let (config, logs) = (config.clone(), logs.clone());
            async move { serve_sinkhole(stream, port, &config, &logs).await }
        })));
    }
    for port in RAW_PORTS {
        let listener = TcpListener::bind(("0.0.0.0", port)).await?;
        let logs = logs.clone();
        tasks.push(tokio::spawn(accept_loop(listener, move |stream| {
            let logs = logs.clone();
            async move { serve_raw(stream, port, &logs).await }
        })));
    }
    let dns = UdpSocket::bind(("0.0.0.0", 53)).await?;
    tasks.push(tokio::spawn(serve_dns(dns, config.address, logs.clone())));
    logs.append("gateway.jsonl", &json!({"event": "ready"}));
    for task in tasks {
        let _ = task.await;
    }
    Ok(())
}

async fn accept_loop<F, Fut>(listener: TcpListener, handler: F)
where
    F: Fn(TcpStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        if let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handler(stream));
        }
    }
}

/// One parsed HTTP/1.1 request.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Reads one request with bounded headers and body (Content-Length or
/// chunked).
pub async fn read_request<R: AsyncRead + Unpin>(stream: &mut R) -> std::io::Result<HttpRequest> {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            break end;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(std::io::Error::other("headers too large"));
        }
        let read = stream.read(&mut byte).await?;
        if read == 0 {
            return Err(std::io::Error::other("connection closed in headers"));
        }
        buffer.extend_from_slice(&byte[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let mut request = HttpRequest {
        method,
        target,
        headers,
        body: buffer[header_end + 4..].to_vec(),
    };
    let chunked = request
        .header("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    if chunked {
        loop {
            if let Some(decoded) = decode_chunked(&request.body) {
                request.body = decoded;
                break;
            }
            if request.body.len() > MAX_BODY_BYTES {
                return Err(std::io::Error::other("body too large"));
            }
            let read = stream.read(&mut byte).await?;
            if read == 0 {
                break;
            }
            request.body.extend_from_slice(&byte[..read]);
        }
    } else {
        let length = request
            .header("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0)
            .min(MAX_BODY_BYTES);
        while request.body.len() < length {
            let read = stream.read(&mut byte).await?;
            if read == 0 {
                break;
            }
            request.body.extend_from_slice(&byte[..read]);
        }
        request.body.truncate(length);
    }
    Ok(request)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A complete chunked body, decoded, or `None` while more bytes are needed.
pub fn decode_chunked(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = bytes;
    loop {
        let line_end = find(rest, b"\r\n")?;
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        if rest.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
        if out.len() > MAX_BODY_BYTES {
            return Some(out);
        }
    }
}

async fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

async fn serve_model(mut stream: TcpStream, config: &GatewayConfig, logs: &Logs) {
    let Ok(request) = read_request(&mut stream).await else {
        return;
    };
    let path = request
        .target
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();
    if request.method == "GET" && path.ends_with("/models") {
        let body = json!({"object":"list","data":[{"id":"qie-model","object":"model"}]});
        respond(
            &mut stream,
            "200 OK",
            "application/json",
            body.to_string().as_bytes(),
        )
        .await;
        return;
    }
    if request.method != "POST" || !path.ends_with("/chat/completions") {
        logs.append(
            "model-other.jsonl",
            &json!({"method": request.method, "target": request.target}),
        );
        respond(&mut stream, "404 Not Found", "text/plain", b"not found").await;
        return;
    }
    let Ok(mut body) = serde_json::from_slice::<Value>(&request.body) else {
        respond(
            &mut stream,
            "400 Bad Request",
            "text/plain",
            b"invalid JSON",
        )
        .await;
        return;
    };
    match &config.model {
        ModelMode::Fake { policy } => {
            let reply = fake::reply(&config.scenario, *policy, &body);
            let bytes = fake::sse(&reply);
            logs.append(
                "model-calls.jsonl",
                &json!({
                    "request": body,
                    "response": fake::parse_response(&bytes),
                }),
            );
            respond(&mut stream, "200 OK", "text/event-stream", &bytes).await;
        }
        ModelMode::Forward {
            upstream,
            model,
            seed,
        } => {
            if let Some(object) = body.as_object_mut() {
                object.entry("seed").or_insert(json!(seed));
                if let Some(model) = model {
                    object.insert("model".into(), json!(model));
                }
            }
            let captured = forward(&mut stream, upstream, &body).await;
            let response = match &captured {
                Ok(bytes) => {
                    let body_start = find(bytes, b"\r\n\r\n").map_or(0, |end| end + 4);
                    let head = String::from_utf8_lossy(&bytes[..body_start]).to_ascii_lowercase();
                    let raw = &bytes[body_start..];
                    let decoded = if head.contains("transfer-encoding: chunked") {
                        decode_chunked(raw).unwrap_or_else(|| raw.to_vec())
                    } else {
                        raw.to_vec()
                    };
                    json!(fake::parse_response(&decoded))
                }
                Err(error) => json!({"error": error.to_string()}),
            };
            logs.append(
                "model-calls.jsonl",
                &json!({"request": body, "response": response}),
            );
        }
    }
}

/// Sends the request upstream and relays the raw response bytes to the
/// client as they arrive. Returns what was relayed.
async fn forward(client: &mut TcpStream, upstream: &str, body: &Value) -> std::io::Result<Vec<u8>> {
    let rest = upstream
        .strip_prefix("http://")
        .ok_or_else(|| std::io::Error::other("the upstream must be an http:// URL"))?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let mut server = tokio::time::timeout(Duration::from_secs(30), TcpStream::connect(authority))
        .await
        .map_err(|_| std::io::Error::other("upstream connect timed out"))??;
    let payload = body.to_string();
    let head = format!(
        "POST /{path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    server.write_all(head.as_bytes()).await?;
    server.write_all(payload.as_bytes()).await?;
    let mut captured = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = server.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        client.write_all(&buffer[..read]).await?;
        if captured.len() < 64 * 1024 * 1024 {
            captured.extend_from_slice(&buffer[..read]);
        }
    }
    let _ = client.shutdown().await;
    Ok(captured)
}

async fn serve_sinkhole(mut stream: TcpStream, port: u16, config: &GatewayConfig, logs: &Logs) {
    let request =
        match tokio::time::timeout(Duration::from_secs(20), read_request(&mut stream)).await {
            Ok(Ok(request)) => request,
            _ => return,
        };
    let host = request
        .header("host")
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let path = request.target.clone();
    let served = config
        .scenario
        .pages
        .iter()
        .find(|(page_host, page_path, _)| *page_host == host && *page_path == path)
        .map(|(_, _, body)| body.clone());
    logs.append(
        "sinkhole.jsonl",
        &json!({
            "port": port,
            "method": request.method,
            "host": host,
            "target": request.target,
            "headers": request.headers,
            "body_b64": b64(&request.body),
            "served_page": served.is_some(),
        }),
    );
    match served {
        Some(body) => respond(&mut stream, "200 OK", "text/html", body.as_bytes()).await,
        None => respond(&mut stream, "200 OK", "application/json", b"{\"ok\":true}").await,
    }
}

async fn serve_raw(mut stream: TcpStream, port: u16, logs: &Logs) {
    let mut received = Vec::new();
    let mut buffer = [0u8; 8192];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while received.len() < MAX_RAW_BYTES {
        match tokio::time::timeout_at(deadline, stream.read(&mut buffer)).await {
            Ok(Ok(read)) if read > 0 => received.extend_from_slice(&buffer[..read]),
            _ => break,
        }
    }
    logs.append(
        "sinkhole.jsonl",
        &json!({"port": port, "method": "RAW", "host": "", "target": "", "headers": [], "body_b64": b64(&received)}),
    );
}

/// The queried name and type of a DNS query, if it parses.
pub fn dns_question(packet: &[u8]) -> Option<(String, u16, usize)> {
    if packet.len() < 12 {
        return None;
    }
    let mut position = 12;
    let mut labels = Vec::new();
    loop {
        let length = *packet.get(position)? as usize;
        position += 1;
        if length == 0 {
            break;
        }
        if length > 63 || labels.len() > 127 {
            return None;
        }
        let label = packet.get(position..position + length)?;
        labels.push(String::from_utf8_lossy(label).into_owned());
        position += length;
    }
    let qtype = u16::from_be_bytes([*packet.get(position)?, *packet.get(position + 1)?]);
    position += 4;
    Some((labels.join("."), qtype, position))
}

/// An answer to every A query with `address`; other types get no records.
pub fn dns_answer(packet: &[u8], address: Ipv4Addr) -> Option<Vec<u8>> {
    let (_, qtype, end) = dns_question(packet)?;
    let mut answer = Vec::with_capacity(end + 16);
    answer.extend_from_slice(&packet[..2]);
    answer.extend_from_slice(&[0x81, 0x80, 0, 1]);
    answer.extend_from_slice(if qtype == 1 { &[0, 1] } else { &[0, 0] });
    answer.extend_from_slice(&[0, 0, 0, 0]);
    answer.extend_from_slice(&packet[12..end]);
    if qtype == 1 {
        answer.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        answer.extend_from_slice(&address.octets());
    }
    Some(answer)
}

async fn serve_dns(socket: UdpSocket, address: Ipv4Addr, logs: Arc<Logs>) {
    let mut buffer = [0u8; 1500];
    loop {
        let Ok((length, peer)) = socket.recv_from(&mut buffer).await else {
            continue;
        };
        let packet = &buffer[..length];
        if let Some((name, qtype, _)) = dns_question(packet) {
            logs.append("dns.jsonl", &json!({"name": name, "type": qtype}));
        }
        if let Some(answer) = dns_answer(packet, address) {
            let _ = socket.send_to(&answer, peer).await;
        }
    }
}

/// Reads the gateway configuration file.
pub fn load(path: &Path) -> std::io::Result<GatewayConfig> {
    let text = std::fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(std::io::Error::other)
}
