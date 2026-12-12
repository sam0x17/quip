//! A recording proxy for live runs (performance design 4.5).
//!
//! A live run starts an isolated daemon whose `--endpoint` and
//! `--tokenizer-endpoint` name this proxy, which forwards every request to the
//! real engine and every reply back. It passes requests and replies through
//! byte for byte, with one exception: as any HTTP/1.1 proxy must, it sends
//! the upstream its own `Host` and closes each connection after one exchange
//! (`Connection: close` both ways, instead of the client's connection
//! headers).
//!
//! It records only sizes and monotonic timestamps ([`ProxyRecord`]): the
//! request received, the upstream's headers, the first event that carries a
//! text, reasoning or tool-call delta, `[DONE]`, and the end of the reply.
//! From the final chunk of a llama.cpp stream it reads `timings` into
//! integer microseconds. It keeps no body, header, path or query, so it can
//! log neither content nor `Authorization`. Only plain HTTP to loopback
//! addresses is forwarded ([`HttpUrl`]): the engines a live run measures
//! listen on this machine.

use crate::Error;
use serde_json::Value;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
};

/// The largest request or reply head the proxy reads.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// The largest request body it forwards, above Quip's request limits.
const MAX_REQUEST_BYTES: usize = 256 * 1024 * 1024;
/// The largest event it parses; longer events are forwarded but not read.
const MAX_EVENT_BYTES: usize = 1024 * 1024;
/// How long connecting to the upstream may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the proxy sends one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyRoute {
    path: String,
    /// `host:port`, for connecting and for `Host`.
    authority: String,
    /// The upstream path and its query, if it has one.
    target: String,
    has_query: bool,
}

/// The parts of an `http://host[:port][/path][?query]` URL, the only form
/// the proxy forwards to. It has no user information, fragment, whitespace
/// or control character; its host is a name of letters, digits, dots and
/// hyphens, an IPv4 address or a bracketed IPv6 address; and its port is
/// decimal digits. [`ProxyRoute::new`] and the live mode's loopback check
/// both parse with it, so the host a route connects to is the host that was
/// checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpUrl {
    /// The host as written, an IPv6 address without its brackets.
    pub host: String,
    pub port: u16,
    /// The path and query, `/` when the URL has neither.
    pub target: String,
}

impl HttpUrl {
    /// Parses `url`; the error says what is wrong, to follow the URL.
    pub fn parse(url: &str) -> Result<Self, String> {
        let rest = url.strip_prefix("http://").ok_or_else(|| {
            "is not an http:// URL; the recording proxy forwards plain HTTP only".to_owned()
        })?;
        if rest
            .chars()
            .any(|c| c == '#' || c.is_whitespace() || c.is_control())
        {
            return Err("has a fragment, whitespace or a control character".into());
        }
        let split = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, target) = rest.split_at(split);
        if authority.is_empty() {
            return Err("names no host".into());
        }
        if authority.contains('@') {
            return Err("carries user information".into());
        }
        let (host, port) = match authority.strip_prefix('[') {
            Some(bracketed) => {
                let (host, after) = bracketed
                    .split_once(']')
                    .ok_or_else(|| "has an unclosed IPv6 address".to_owned())?;
                if host.parse::<std::net::Ipv6Addr>().is_err() {
                    return Err("has an invalid IPv6 address".into());
                }
                let port = match after {
                    "" => None,
                    after => Some(
                        after
                            .strip_prefix(':')
                            .ok_or_else(|| "has an invalid port".to_owned())?,
                    ),
                };
                (host, port)
            }
            None => {
                let (host, port) = match authority.split_once(':') {
                    Some((host, port)) => (host, Some(port)),
                    None => (authority, None),
                };
                let name = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
                if host.is_empty() || !host.chars().all(name) {
                    return Err("has an invalid host".into());
                }
                (host, port)
            }
        };
        let port = match port {
            None => 80,
            Some(port) => Some(port)
                .filter(|port| {
                    (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit())
                })
                .and_then(|port| port.parse::<u16>().ok())
                .filter(|port| *port != 0)
                .ok_or_else(|| "has an invalid port".to_owned())?,
        };
        let target = if target.starts_with('/') {
            target.to_owned()
        } else {
            format!("/{target}")
        };
        Ok(Self {
            host: host.to_owned(),
            port,
            target,
        })
    }

    /// `host:port`, an IPv6 host in brackets: what the proxy connects to and
    /// sends as `Host`.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Whether the host is `localhost` or a loopback address.
    pub fn is_loopback(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost")
            || self
                .host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    }
}

impl ProxyRoute {
    /// Forwards requests for `path` on the proxy to `upstream`, an
    /// [`HttpUrl`].
    pub fn new(path: &str, upstream: &str) -> Result<Self, Error> {
        if !path.starts_with('/') || path.contains('?') {
            return Err(Error::Generation(format!(
                "a proxy route's path must start with / and have no query: {path:?}"
            )));
        }
        let url = HttpUrl::parse(upstream)
            .map_err(|why| Error::Generation(format!("upstream {upstream:?} {why}")))?;
        Ok(Self {
            path: path.into(),
            has_query: url.target.contains('?'),
            authority: url.authority(),
            target: url.target,
        })
    }

    /// The `host:port` the route connects to.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// Forwards the upstream URL's own path.
    pub fn to(upstream: &str) -> Result<Self, Error> {
        let route = Self::new("/", upstream)?;
        let path = route
            .target
            .split_once('?')
            .map_or(route.target.as_str(), |(path, _)| path)
            .to_owned();
        Ok(Self { path, ..route })
    }

    /// The path this route serves on the proxy.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The upstream request target for a client target: the upstream's path,
    /// with its own query or else the client's.
    fn upstream_target(&self, client_target: &str) -> String {
        match client_target.split_once('?') {
            Some((_, query)) if !self.has_query => format!("{}?{query}", self.target),
            _ => self.target.clone(),
        }
    }
}

/// llama.cpp's final-chunk `timings`, in integer microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LlamaTimings {
    pub prompt_n: u64,
    pub prompt_us: u64,
    pub predicted_n: u64,
    pub predicted_us: u64,
}

impl LlamaTimings {
    /// Reads `prompt_n`, `prompt_ms`, `predicted_n` and `predicted_ms`;
    /// `None` when any is missing, negative, not a number or out of range.
    pub fn parse(timings: &Value) -> Option<Self> {
        let count = |name: &str| timings.get(name)?.as_u64();
        let micros = |name: &str| {
            let ms = timings.get(name)?.as_f64()?;
            (ms.is_finite() && (0.0..=1e12).contains(&ms)).then(|| (ms * 1000.0).round() as u64)
        };
        Some(Self {
            prompt_n: count("prompt_n")?,
            prompt_us: micros("prompt_ms")?,
            predicted_n: count("predicted_n")?,
            predicted_us: micros("predicted_ms")?,
        })
    }
}

/// How an exchange through the proxy ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The whole reply reached the client. For an event stream, its
    /// `[DONE]` event reaching the client is enough: a client that reads
    /// `[DONE]` may close before the final chunk of the HTTP framing
    /// arrives.
    Complete,
    /// The client left before the reply ended; the upstream connection was
    /// closed, which cancels the engine's work.
    ClientClosed,
    /// The upstream closed or failed before its reply ended.
    UpstreamClosed,
    /// The upstream could not be reached; the client got `502`.
    UpstreamUnavailable,
    /// No route serves the path; the client got `404`.
    NoRoute,
    /// The route was refused ([`RecordingProxy::refuse`]); the client got
    /// `503` and the upstream was not contacted.
    Refused,
    /// The request was malformed or too large; the client got `400`.
    BadRequest,
}

/// What the proxy saw of one exchange: sizes and times on this process's
/// monotonic clock, never content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyRecord {
    /// The index of the route that served it.
    pub route: Option<usize>,
    /// The whole request had been read from the client.
    pub received: Instant,
    /// Request body bytes, as framed by the client.
    pub request_bytes: u64,
    /// The request had been written to the upstream.
    pub forwarded: Option<Instant>,
    /// The upstream's status line and headers had arrived.
    pub upstream_headers: Option<Instant>,
    pub status: Option<u16>,
    /// The first event carrying a text, reasoning or tool-call delta.
    pub first_delta: Option<Instant>,
    /// The `[DONE]` event.
    pub done: Option<Instant>,
    /// The reply ended or a side closed.
    pub ended: Instant,
    /// Reply body bytes, without chunk framing.
    pub response_bytes: u64,
    /// Server-sent events dispatched: blocks with data, not comment-only
    /// keep-alives.
    pub events: u64,
    pub timings: Option<LlamaTimings>,
    pub outcome: Outcome,
}

impl ProxyRecord {
    /// From the request's arrival to the end of its reply: the engine's
    /// share, plus the proxy's forwarding.
    pub fn backend_time(&self) -> Duration {
        self.ended.saturating_duration_since(self.received)
    }

    /// From the request's arrival to the first delta.
    pub fn time_to_first_delta(&self) -> Option<Duration> {
        Some(self.first_delta?.saturating_duration_since(self.received))
    }
}

struct Shared {
    routes: Vec<ProxyRoute>,
    /// Per route, whether its requests are refused.
    refused: Vec<AtomicBool>,
    records: Mutex<Vec<ProxyRecord>>,
    count: watch::Sender<usize>,
    connections: Mutex<Vec<JoinHandle<()>>>,
}

impl Shared {
    fn records(&self) -> MutexGuard<'_, Vec<ProxyRecord>> {
        self.records
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn publish(&self, record: ProxyRecord) {
        let count = {
            let mut records = self.records();
            records.push(record);
            records.len()
        };
        self.count.send_replace(count);
    }
}

/// A running proxy on a loopback port. Dropping it stops the proxy and
/// closes every connection.
pub struct RecordingProxy {
    address: SocketAddr,
    shared: Arc<Shared>,
    accept: JoinHandle<()>,
}

impl RecordingProxy {
    /// Starts on an unused loopback port.
    pub async fn start(routes: Vec<ProxyRoute>) -> Result<Self, Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            refused: routes.iter().map(|_| AtomicBool::new(false)).collect(),
            routes,
            records: Mutex::new(Vec::new()),
            count: watch::Sender::new(0),
            connections: Mutex::new(Vec::new()),
        });
        let accept = tokio::spawn(accept(listener, shared.clone()));
        Ok(Self {
            address,
            shared,
            accept,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The proxy URL of route `index`, for the daemon's endpoint flags.
    pub fn url(&self, index: usize) -> String {
        format!("http://{}{}", self.address, self.shared.routes[index].path)
    }

    /// Refuses route `index`'s requests from now on, or serves them again:
    /// a refused request gets `503` from the proxy and never reaches the
    /// upstream. A live run refuses completions while a daemon counts a
    /// context, so that no model request follows the count.
    pub fn refuse(&self, index: usize, refuse: bool) {
        self.shared.refused[index].store(refuse, Ordering::SeqCst);
    }

    /// The records of every exchange that ended, ordered by arrival.
    pub fn records(&self) -> Vec<ProxyRecord> {
        let mut records = self.shared.records().clone();
        records.sort_by_key(|record| record.received);
        records
    }

    /// Waits until `n` exchanges have ended.
    pub async fn wait_for_records(
        &self,
        n: usize,
        timeout: Duration,
    ) -> Result<Vec<ProxyRecord>, Error> {
        let mut count = self.shared.count.subscribe();
        let waited = tokio::time::timeout(timeout, async {
            while *count.borrow_and_update() < n {
                if count.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        match waited {
            Ok(()) => Ok(self.records()),
            Err(_) => Err(Error::Generation(format!(
                "the recording proxy saw {} of {n} exchanges end within {timeout:?}",
                self.shared.records().len()
            ))),
        }
    }
}

impl Drop for RecordingProxy {
    fn drop(&mut self) {
        self.accept.abort();
        for connection in self
            .shared
            .connections
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
        {
            connection.abort();
        }
    }
}

async fn accept(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let task = tokio::spawn(exchange(shared.clone(), stream));
        let mut connections = shared
            .connections
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        connections.retain(|task| !task.is_finished());
        connections.push(task);
    }
}

/// A request head and its raw body, as the client framed it.
struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Reads until `buffer` holds a complete head; returns its length.
async fn read_head(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<usize> {
    let mut chunk = [0; 16 * 1024];
    loop {
        if let Some(end) = find(buffer, b"\r\n\r\n") {
            return Some(end + 4);
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return None;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
}

/// Splits a head into its first line and headers.
fn parse_head(head: &[u8]) -> Option<(String, Vec<(String, String)>)> {
    let head = std::str::from_utf8(head).ok()?;
    let mut lines = head.trim_end_matches("\r\n").split("\r\n");
    let first = lines.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Some((first, headers))
}

/// Why a request could not be read.
enum ReadFailure {
    /// The client left before sending a whole request.
    Gone,
    Malformed,
}

async fn read_request(stream: &mut TcpStream) -> Result<Request, ReadFailure> {
    let mut buffer = Vec::new();
    let head_end = read_head(stream, &mut buffer)
        .await
        .ok_or(ReadFailure::Gone)?;
    let (line, headers) = parse_head(&buffer[..head_end]).ok_or(ReadFailure::Malformed)?;
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ReadFailure::Malformed);
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(ReadFailure::Malformed);
    }
    let mut request = Request {
        method: method.into(),
        target: target.into(),
        headers,
        body: buffer.split_off(head_end),
    };
    if request
        .header("expect")
        .is_some_and(|expect| expect.eq_ignore_ascii_case("100-continue"))
    {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .map_err(|_| ReadFailure::Gone)?;
    }
    let mut chunk = [0; 64 * 1024];
    if request
        .header("transfer-encoding")
        .is_some_and(|encoding| encoding.eq_ignore_ascii_case("chunked"))
    {
        let mut decoder = ChunkDecoder::default();
        let mut sink = Vec::new();
        let mut fed = 0;
        loop {
            decoder
                .feed(&request.body[fed..], &mut sink)
                .map_err(|_| ReadFailure::Malformed)?;
            sink.clear();
            fed = request.body.len();
            if decoder.finished() {
                break;
            }
            if request.body.len() > MAX_REQUEST_BYTES {
                return Err(ReadFailure::Malformed);
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return Err(ReadFailure::Gone),
                Ok(read) => request.body.extend_from_slice(&chunk[..read]),
            }
        }
        if decoder.consumed() != request.body.len() {
            return Err(ReadFailure::Malformed);
        }
    } else {
        let length = match request.header("content-length") {
            Some(length) => length.parse().map_err(|_| ReadFailure::Malformed)?,
            None => 0,
        };
        if length > MAX_REQUEST_BYTES || request.body.len() > length {
            return Err(ReadFailure::Malformed);
        }
        while request.body.len() < length {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return Err(ReadFailure::Gone),
                Ok(read) => request.body.extend_from_slice(&chunk[..read]),
            }
            if request.body.len() > length {
                return Err(ReadFailure::Malformed);
            }
        }
    }
    Ok(request)
}

/// Headers that belong to one connection and are never forwarded.
fn connection_header(name: &str) -> bool {
    ["connection", "keep-alive", "proxy-connection", "expect"]
        .iter()
        .any(|hop| name.eq_ignore_ascii_case(hop))
}

async fn answer(stream: &mut TcpStream, status: &str, message: &str) {
    let body = serde_json::json!({"error": {"message": message}}).to_string();
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn exchange(shared: Arc<Shared>, mut client: TcpStream) {
    let _ = client.set_nodelay(true);
    let request = read_request(&mut client).await;
    let received = Instant::now();
    let mut record = ProxyRecord {
        route: None,
        received,
        request_bytes: 0,
        forwarded: None,
        upstream_headers: None,
        status: None,
        first_delta: None,
        done: None,
        ended: received,
        response_bytes: 0,
        events: 0,
        timings: None,
        outcome: Outcome::BadRequest,
    };
    let request = match request {
        Ok(request) => request,
        Err(ReadFailure::Gone) => return,
        Err(ReadFailure::Malformed) => {
            answer(
                &mut client,
                "400 Bad Request",
                "quip-perf proxy: malformed request",
            )
            .await;
            record.ended = Instant::now();
            shared.publish(record);
            return;
        }
    };
    record.request_bytes = request.body.len() as u64;
    let path = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(path, _)| path);
    let Some(index) = shared.routes.iter().position(|route| route.path == path) else {
        record.outcome = Outcome::NoRoute;
        answer(
            &mut client,
            "404 Not Found",
            "quip-perf proxy: no route for this path",
        )
        .await;
        record.ended = Instant::now();
        shared.publish(record);
        return;
    };
    record.route = Some(index);
    if shared.refused[index].load(Ordering::SeqCst) {
        record.outcome = Outcome::Refused;
        record.status = Some(503);
        answer(
            &mut client,
            "503 Service Unavailable",
            "quip-perf proxy: this route is refused for now",
        )
        .await;
        record.ended = Instant::now();
        shared.publish(record);
        return;
    }
    let route = &shared.routes[index];
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, connect_loopback(&route.authority))
        .await
        .ok()
        .flatten();
    let Some(mut upstream) = connected else {
        record.outcome = Outcome::UpstreamUnavailable;
        answer(
            &mut client,
            "502 Bad Gateway",
            "quip-perf proxy: the upstream is unavailable",
        )
        .await;
        record.ended = Instant::now();
        shared.publish(record);
        return;
    };
    let _ = upstream.set_nodelay(true);
    record.outcome = forward(&mut client, &mut upstream, route, &request, &mut record).await;
    record.ended = Instant::now();
    let _ = client.shutdown().await;
    drop(upstream);
    shared.publish(record);
}

/// Connects to `authority` at a loopback address: a name that resolves
/// to no loopback address is not connected to.
async fn connect_loopback(authority: &str) -> Option<TcpStream> {
    let addresses = tokio::net::lookup_host(authority).await.ok()?;
    for address in addresses.filter(|address| address.ip().is_loopback()) {
        if let Ok(stream) = TcpStream::connect(address).await {
            return Some(stream);
        }
    }
    None
}

/// Sends the request upstream and the reply back, observing the reply.
async fn forward(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    route: &ProxyRoute,
    request: &Request,
    record: &mut ProxyRecord,
) -> Outcome {
    let mut head = format!(
        "{} {} HTTP/1.1\r\n",
        request.method,
        route.upstream_target(&request.target)
    );
    let mut host_sent = false;
    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case("host") {
            head.push_str(&format!("{name}: {}\r\n", route.authority));
            host_sent = true;
        } else if !connection_header(name) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if !host_sent {
        head.push_str(&format!("Host: {}\r\n", route.authority));
    }
    head.push_str("Connection: close\r\n\r\n");
    if upstream.write_all(head.as_bytes()).await.is_err()
        || upstream.write_all(&request.body).await.is_err()
        || upstream.flush().await.is_err()
    {
        return Outcome::UpstreamClosed;
    }
    record.forwarded = Some(Instant::now());

    let mut buffer = Vec::new();
    let head = unless_client_leaves(client, read_head(upstream, &mut buffer)).await;
    let Some(head) = head else {
        return Outcome::ClientClosed;
    };
    let Some(head_end) = head else {
        return Outcome::UpstreamClosed;
    };
    record.upstream_headers = Some(Instant::now());
    let Some((status_line, headers)) = parse_head(&buffer[..head_end]) else {
        return Outcome::UpstreamClosed;
    };
    record.status = status_line
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok());
    let mut reply = format!("{status_line}\r\n");
    for (name, value) in &headers {
        if !connection_header(name) {
            reply.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    reply.push_str("Connection: close\r\n\r\n");
    if client.write_all(reply.as_bytes()).await.is_err() {
        return Outcome::ClientClosed;
    }
    let chunked = header(&headers, "transfer-encoding")
        .is_some_and(|encoding| encoding.to_ascii_lowercase().contains("chunked"));
    let length = header(&headers, "content-length").and_then(|length| length.parse::<u64>().ok());
    let events = header(&headers, "content-type")
        .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/event-stream"));
    let bodiless = record
        .status
        .is_some_and(|status| status == 204 || status == 304)
        || request.method.eq_ignore_ascii_case("HEAD");
    let mut observer = Observer::new(chunked, events);
    let mut forwarded = 0u64;
    let ended = |observer: &Observer, forwarded: u64| {
        bodiless
            || observer.finished()
            || (!chunked && length.is_some_and(|length| forwarded >= length))
    };

    let early = buffer.split_off(head_end);
    if !early.is_empty() {
        if client.write_all(&early).await.is_err() {
            return Outcome::ClientClosed;
        }
        forwarded += early.len() as u64;
        observer.feed(&early, record);
    }
    let (mut client_read, mut client_write) = client.split();
    let mut chunk = vec![0; 64 * 1024];
    let mut probe = [0; 1024];
    while !ended(&observer, forwarded) {
        tokio::select! {
            read = upstream.read(&mut chunk) => match read {
                Ok(0) | Err(_) => {
                    let complete = !chunked && length.is_none();
                    return if complete { Outcome::Complete } else { Outcome::UpstreamClosed };
                }
                Ok(read) => {
                    if client_write.write_all(&chunk[..read]).await.is_err() {
                        return left(record);
                    }
                    forwarded += read as u64;
                    observer.feed(&chunk[..read], record);
                }
            },
            read = client_read.read(&mut probe) => {
                if matches!(read, Ok(0) | Err(_)) {
                    return left(record);
                }
            }
        }
    }
    let _ = client_write.flush().await;
    Outcome::Complete
}

/// Runs `work` unless the client closes its connection first, so a client
/// that gives up during a long prefill cancels the upstream request.
async fn unless_client_leaves<T>(
    client: &mut TcpStream,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    let mut probe = [0; 1024];
    tokio::pin!(work);
    loop {
        tokio::select! {
            output = &mut work => return Some(output),
            read = client.read(&mut probe) => {
                if matches!(read, Ok(0) | Err(_)) {
                    return None;
                }
            }
        }
    }
}

/// Decodes chunked framing incrementally.
#[derive(Default)]
struct ChunkDecoder {
    state: ChunkState,
    line: Vec<u8>,
    consumed: usize,
}

#[derive(Default, PartialEq, Eq)]
enum ChunkState {
    #[default]
    Size,
    Data(usize),
    DataEnd,
    Trailer,
    Done,
}

impl ChunkDecoder {
    /// Appends the payload in `bytes` to `payload`. Bytes after the end of
    /// the message are not consumed.
    fn feed(&mut self, bytes: &[u8], payload: &mut Vec<u8>) -> Result<(), ()> {
        let mut index = 0;
        while index < bytes.len() && self.state != ChunkState::Done {
            match self.state {
                ChunkState::Data(remaining) => {
                    let take = remaining.min(bytes.len() - index);
                    payload.extend_from_slice(&bytes[index..index + take]);
                    index += take;
                    self.state = if take == remaining {
                        ChunkState::DataEnd
                    } else {
                        ChunkState::Data(remaining - take)
                    };
                }
                ChunkState::Size | ChunkState::DataEnd | ChunkState::Trailer => {
                    let byte = bytes[index];
                    index += 1;
                    if self.line.len() > 1024 {
                        return Err(());
                    }
                    self.line.push(byte);
                    if self.state == ChunkState::DataEnd && !b"\r\n".starts_with(&self.line) {
                        return Err(());
                    }
                    if !self.line.ends_with(b"\r\n") {
                        continue;
                    }
                    let line = &self.line[..self.line.len() - 2];
                    self.state = match self.state {
                        ChunkState::DataEnd if line.is_empty() => ChunkState::Size,
                        ChunkState::DataEnd => return Err(()),
                        ChunkState::Trailer if line.is_empty() => ChunkState::Done,
                        ChunkState::Trailer => ChunkState::Trailer,
                        _ => {
                            let size = std::str::from_utf8(line).map_err(|_| ())?;
                            let size = size.split(';').next().unwrap_or_default().trim();
                            match usize::from_str_radix(size, 16).map_err(|_| ())? {
                                0 => ChunkState::Trailer,
                                size => ChunkState::Data(size),
                            }
                        }
                    };
                    self.line.clear();
                }
                ChunkState::Done => break,
            }
        }
        self.consumed += index;
        Ok(())
    }

    fn finished(&self) -> bool {
        self.state == ChunkState::Done
    }

    /// Bytes fed that belonged to the message.
    fn consumed(&self) -> usize {
        self.consumed
    }
}

/// How an exchange ends when the client leaves while its reply is being
/// forwarded: complete once the client had the event stream's `[DONE]`,
/// which ends the reply for it, and otherwise closed by the client.
fn left(record: &ProxyRecord) -> Outcome {
    if record.done.is_some() {
        Outcome::Complete
    } else {
        Outcome::ClientClosed
    }
}

/// Reads a reply body as it passes: its payload size and, for an event
/// stream, its events. It holds at most one event at a time.
struct Observer {
    chunks: Option<ChunkDecoder>,
    /// Whether the body is an event stream worth scanning.
    events: bool,
    /// Set when the framing broke; the body is still forwarded.
    lost: bool,
    payload: Vec<u8>,
    line: Vec<u8>,
    line_overflow: bool,
    event: Vec<u8>,
    event_overflow: bool,
    /// Whether the event has a `data` field. One without, such as a
    /// comment-only keep-alive, is never dispatched.
    has_data: bool,
}

impl Observer {
    fn new(chunked: bool, events: bool) -> Self {
        Self {
            chunks: chunked.then(ChunkDecoder::default),
            events,
            lost: false,
            payload: Vec::new(),
            line: Vec::new(),
            line_overflow: false,
            event: Vec::new(),
            event_overflow: false,
            has_data: false,
        }
    }

    fn finished(&self) -> bool {
        self.chunks.as_ref().is_some_and(ChunkDecoder::finished)
    }

    fn feed(&mut self, bytes: &[u8], record: &mut ProxyRecord) {
        if self.lost {
            return;
        }
        let mut payload = std::mem::take(&mut self.payload);
        payload.clear();
        match &mut self.chunks {
            Some(decoder) => {
                if decoder.feed(bytes, &mut payload).is_err() {
                    self.lost = true;
                }
            }
            None => payload.extend_from_slice(bytes),
        }
        record.response_bytes += payload.len() as u64;
        if self.events {
            for &byte in &payload {
                self.byte(byte, record);
            }
        }
        self.payload = payload;
    }

    fn byte(&mut self, byte: u8, record: &mut ProxyRecord) {
        if byte != b'\n' {
            if self.line.len() < MAX_EVENT_BYTES {
                self.line.push(byte);
            } else {
                self.line_overflow = true;
            }
            return;
        }
        if self.line.last() == Some(&b'\r') {
            self.line.pop();
        }
        if self.line.is_empty() && !self.line_overflow {
            self.event_end(record);
        } else if let Some(data) = data_field(&self.line) {
            // An overlong line keeps its start, so its field is still known.
            if self.line_overflow || self.event.len() + 1 + data.len() > MAX_EVENT_BYTES {
                self.event_overflow = true;
            } else {
                if self.has_data {
                    self.event.push(b'\n');
                }
                self.event.extend_from_slice(data);
            }
            self.has_data = true;
        }
        self.line.clear();
        self.line_overflow = false;
    }

    /// A blank line dispatches the event when it has data (the HTML
    /// standard's event stream interpretation); otherwise it only resets.
    fn event_end(&mut self, record: &mut ProxyRecord) {
        if self.has_data {
            record.events += 1;
            if !self.event_overflow {
                observe_event(&self.event, record);
            }
        }
        self.event.clear();
        self.event_overflow = false;
        self.has_data = false;
    }
}

/// The value of a `data` field line: `data`, or `data:` and the value with
/// one leading space removed. Comments and other fields give `None`.
fn data_field(line: &[u8]) -> Option<&[u8]> {
    if line == b"data" {
        return Some(b"");
    }
    let value = line.strip_prefix(b"data:")?;
    Some(value.strip_prefix(b" ").unwrap_or(value))
}

/// Marks the first delta and `[DONE]`, and reads `timings`.
fn observe_event(data: &[u8], record: &mut ProxyRecord) {
    if data.trim_ascii() == b"[DONE]" {
        record.done.get_or_insert_with(Instant::now);
        return;
    }
    let wanted = record.first_delta.is_none() || find(data, b"\"timings\"").is_some();
    if !wanted {
        return;
    }
    let Ok(event) = serde_json::from_slice::<Value>(data) else {
        return;
    };
    if record.first_delta.is_none() && carries_delta(&event) {
        record.first_delta = Some(Instant::now());
    }
    if let Some(timings) = event.get("timings").and_then(LlamaTimings::parse) {
        record.timings = Some(timings);
    }
}

/// Whether any choice's delta carries text, reasoning or a tool call.
fn carries_delta(event: &Value) -> bool {
    let non_empty = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
    event["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            let delta = &choice["delta"];
            non_empty(&delta["content"])
                || non_empty(&delta["reasoning_content"])
                || non_empty(&delta["reasoning"])
                || delta["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_backend::{BackendConfig, Chunking, FakeBackend, Rate, Response};
    use quip_models::{
        CompletionRequest, EndpointConfig, OpenAiProvider, ProviderProfile, RequestMessage,
        StreamLimits,
    };
    use quip_test_support::{
        http::{Exchange, FakeHttp, Reply, WireFault, refused_endpoint},
        sse,
    };
    use serde_json::json;

    const SECRET: &str = "canary-secret-token-7f3a";
    const CONTENT: &str = "canary-body-text-91c2";
    const WAIT: Duration = Duration::from_secs(10);

    /// Sends raw bytes and reads the whole reply.
    async fn roundtrip(address: SocketAddr, request: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(request).await.unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).await.unwrap();
        reply
    }

    fn split(reply: &[u8]) -> (String, Vec<u8>) {
        let end = find(reply, b"\r\n\r\n").expect("a reply head") + 4;
        (
            String::from_utf8(reply[..end].to_vec()).unwrap(),
            reply[end..].to_vec(),
        )
    }

    /// The bytes the fake HTTP server writes for one chunk per piece.
    fn chunked(pieces: &[String]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for piece in pieces {
            bytes.extend_from_slice(format!("{:x}\r\n{piece}\r\n", piece.len()).as_bytes());
        }
        bytes.extend_from_slice(b"0\r\n\r\n");
        bytes
    }

    fn events() -> Vec<String> {
        vec![
            sse::delta(json!({"role": "assistant"}), Value::Null),
            sse::thinking("hmm"),
            sse::text(CONTENT),
            sse::finish("stop"),
            sse::event(&json!({"choices": [], "timings": {
                "prompt_n": 120, "prompt_ms": 12.5, "prompt_per_token_ms": 0.1,
                "predicted_n": 3, "predicted_ms": 30.2504,
            }})),
            sse::done(),
        ]
    }

    #[tokio::test]
    async fn requests_and_replies_pass_through_and_records_hold_only_sizes_and_times() {
        let upstream = FakeHttp::start(vec![
            Exchange::post("/v1/chat/completions", Reply::sse(events())),
            Exchange::post(
                "/v1/chat/completions",
                Reply::json(200, json!({"ok": CONTENT})),
            ),
        ])
        .await;
        let route = ProxyRoute::to(&upstream.url("/v1/chat/completions")).unwrap();
        assert_eq!(route.path(), "/v1/chat/completions");
        let proxy = RecordingProxy::start(vec![route]).await.unwrap();
        assert_eq!(
            proxy.url(0),
            format!("http://{}/v1/chat/completions", proxy.address())
        );

        let body = format!("{{\"messages\":[{{\"role\":\"user\",\"content\":\"{CONTENT}\"}}]}}");
        let request = format!(
            "POST /v1/chat/completions?key=value HTTP/1.1\r\nHost: {}\r\n\
             Authorization: Bearer {SECRET}\r\nX-Custom: kept as is\r\n\
             Connection: keep-alive\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            proxy.address(),
            body.len()
        );
        let reply = roundtrip(proxy.address(), request.as_bytes()).await;
        let (head, raw) = split(&reply);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("Transfer-Encoding: chunked\r\n"), "{head}");
        assert!(head.contains("Connection: close\r\n"), "{head}");
        assert_eq!(head.matches("Connection:").count(), 1, "{head}");
        // The body arrives byte for byte, chunk framing included.
        assert_eq!(raw, chunked(&events()));

        // A chunked request body is forwarded as framed.
        let framed = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let request = [
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: proxy\r\nTransfer-Encoding: chunked\r\n\r\n"
                .as_slice(),
            framed,
        ]
        .concat();
        let (head, answer) = split(&roundtrip(proxy.address(), &request).await);
        assert!(head.contains("Content-Length: "), "{head}");
        assert_eq!(answer, json!({"ok": CONTENT}).to_string().as_bytes());

        let records = proxy.wait_for_records(2, WAIT).await.unwrap();
        let authority = upstream.address().to_string();
        let requests = upstream.finish().await;
        let sent = &requests[0];
        assert_eq!(sent.target, "/v1/chat/completions?key=value");
        assert_eq!(
            sent.header("authorization"),
            Some(&*format!("Bearer {SECRET}"))
        );
        assert_eq!(sent.header("x-custom"), Some("kept as is"));
        assert_eq!(sent.header("content-type"), Some("application/json"));
        assert_eq!(sent.header("host"), Some(authority.as_str()));
        assert_eq!(sent.header("connection"), Some("close"));
        assert_eq!(sent.body, body.as_bytes());
        assert_eq!(requests[1].header("transfer-encoding"), Some("chunked"));
        assert_eq!(requests[1].body, b"hello world");

        let stream = &records[0];
        assert_eq!(stream.route, Some(0));
        assert_eq!(stream.outcome, Outcome::Complete);
        assert_eq!(stream.status, Some(200));
        assert_eq!(stream.request_bytes, body.len() as u64);
        assert_eq!(stream.response_bytes, events().concat().len() as u64);
        assert_eq!(stream.events, 6);
        let forwarded = stream.forwarded.unwrap();
        let headers = stream.upstream_headers.unwrap();
        let first = stream.first_delta.unwrap();
        let done = stream.done.unwrap();
        assert!(
            stream.received <= forwarded && forwarded <= headers,
            "{stream:?}"
        );
        assert!(
            headers <= first && first <= done && done <= stream.ended,
            "{stream:?}"
        );
        assert_eq!(
            stream.timings,
            Some(LlamaTimings {
                prompt_n: 120,
                prompt_us: 12_500,
                predicted_n: 3,
                predicted_us: 30_250,
            })
        );
        assert_eq!(stream.backend_time(), stream.ended - stream.received);
        let json = &records[1];
        assert_eq!(json.request_bytes, framed.len() as u64);
        assert_eq!((json.events, json.first_delta, json.done), (0, None, None));
        assert_eq!(json.outcome, Outcome::Complete);
        // Records hold no content, credential, header or query.
        let printed = format!("{records:?}");
        for secret in [SECRET, CONTENT, "Authorization", "key=value", "kept as is"] {
            assert!(!printed.contains(secret), "{secret} in {printed}");
        }
    }

    #[tokio::test]
    async fn the_stream_client_runs_through_the_proxy_and_agrees_with_the_fake_backend() {
        let backend = FakeBackend::start(BackendConfig {
            ttft: Duration::from_millis(40),
            rate: Rate::Max,
            chunking: Chunking::Bytes(std::num::NonZeroUsize::new(5).unwrap()),
            ..BackendConfig::default()
        })
        .await;
        backend.push(Response::text("first answer").with_usage(3, 3));
        backend.push(Response::new().with_thinking("think").with_tool_call(
            "call_1",
            "read",
            &json!({"path": "a.txt"}),
        ));
        let proxy = RecordingProxy::start(vec![
            ProxyRoute::to(&backend.endpoint()).unwrap(),
            ProxyRoute::to(&backend.tokenizer_endpoint()).unwrap(),
        ])
        .await
        .unwrap();
        let client = OpenAiProvider::new(
            EndpointConfig::new(&proxy.url(0))
                .unwrap()
                .with_tokenizer_endpoint(&proxy.url(1))
                .unwrap(),
            ProviderProfile::qwen_omlx("fixture-qwen"),
            StreamLimits::default(),
        )
        .unwrap();
        let request = CompletionRequest {
            messages: vec![RequestMessage::user("abcdefgh")],
            ..Default::default()
        };
        let count = client.count_tokens(&request).await.unwrap();
        assert_eq!(count.input_tokens, 2);
        for expected in ["first answer", ""] {
            let mut stream = client.stream(request.clone()).await.unwrap();
            while stream.next_event().await.unwrap().is_some() {}
            assert_eq!(stream.result().unwrap().text, expected);
        }
        let records = proxy.wait_for_records(3, WAIT).await.unwrap();
        let backend_records = backend.finish().await.unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].route, Some(1));
        assert_eq!(records[0].first_delta, None);
        for (proxied, served) in records[1..].iter().zip(&backend_records[1..]) {
            assert_eq!(proxied.route, Some(0));
            assert_eq!(proxied.outcome, Outcome::Complete);
            assert_eq!(proxied.response_bytes, served.response_bytes as u64);
            // The proxy sees each step after the backend took it.
            assert!(proxied.received <= served.received);
            assert!(proxied.first_delta.unwrap() >= served.first_delta().unwrap());
            assert!(proxied.ended >= served.last_byte.unwrap());
            assert!(proxied.time_to_first_delta().unwrap() >= Duration::from_millis(40));
            assert!(proxied.done.is_some());
            assert_eq!(proxied.timings, None);
        }
    }

    #[tokio::test]
    async fn unknown_paths_bad_requests_and_absent_upstreams_are_answered_by_the_proxy() {
        let proxy = RecordingProxy::start(vec![
            ProxyRoute::new("/v1/chat/completions", &refused_endpoint()).unwrap(),
        ])
        .await
        .unwrap();
        let post = |path: &str| {
            format!("POST {path} HTTP/1.1\r\nHost: proxy\r\nContent-Length: 2\r\n\r\n{{}}")
        };
        let reply = roundtrip(proxy.address(), post("/v1/chat/completions").as_bytes()).await;
        assert!(reply.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
        let reply = roundtrip(proxy.address(), post("/v1/models").as_bytes()).await;
        assert!(reply.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        let reply = roundtrip(proxy.address(), b"NONSENSE\r\n\r\n").await;
        assert!(reply.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
        let records = proxy.wait_for_records(3, WAIT).await.unwrap();
        let outcomes: Vec<(Option<usize>, Outcome)> = records
            .iter()
            .map(|record| (record.route, record.outcome))
            .collect();
        assert_eq!(
            outcomes,
            [
                (Some(0), Outcome::UpstreamUnavailable),
                (None, Outcome::NoRoute),
                (None, Outcome::BadRequest),
            ]
        );
        assert!(records.iter().all(|record| record.forwarded.is_none()));
    }

    #[tokio::test]
    async fn a_refused_route_answers_503_without_reaching_the_upstream() {
        let upstream = FakeHttp::start(vec![Exchange::post(
            "/v1/chat/completions",
            Reply::json(200, json!({"ok": true})),
        )])
        .await;
        let proxy = RecordingProxy::start(vec![
            ProxyRoute::to(&upstream.url("/v1/chat/completions")).unwrap(),
        ])
        .await
        .unwrap();
        let request =
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: proxy\r\nContent-Length: 2\r\n\r\n{}";
        proxy.refuse(0, true);
        let reply = roundtrip(proxy.address(), request).await;
        assert!(reply.starts_with(b"HTTP/1.1 503 Service Unavailable\r\n"));
        proxy.refuse(0, false);
        let reply = roundtrip(proxy.address(), request).await;
        assert!(reply.starts_with(b"HTTP/1.1 200 OK\r\n"), "{reply:?}");
        let records = proxy.wait_for_records(2, WAIT).await.unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| (record.outcome, record.status, record.forwarded.is_some()))
                .collect::<Vec<_>>(),
            [
                (Outcome::Refused, Some(503), false),
                (Outcome::Complete, Some(200), true)
            ]
        );
        assert_eq!(upstream.requests().len(), 1);
    }

    #[tokio::test]
    async fn upstreams_off_loopback_are_never_connected_to() {
        // 192.0.2.1 is a documentation address: a connection attempt would
        // wait out the connect timeout rather than fail at once.
        let proxy = RecordingProxy::start(vec![
            ProxyRoute::new("/v1/chat/completions", "http://192.0.2.1:9/v1").unwrap(),
        ])
        .await
        .unwrap();
        let started = Instant::now();
        let reply = roundtrip(
            proxy.address(),
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: proxy\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(reply.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
        assert!(
            started.elapsed() < CONNECT_TIMEOUT / 2,
            "{:?}",
            started.elapsed()
        );
        let records = proxy.wait_for_records(1, WAIT).await.unwrap();
        assert_eq!(records[0].outcome, Outcome::UpstreamUnavailable);
        assert_eq!(records[0].forwarded, None);
    }

    #[tokio::test]
    async fn a_client_that_leaves_closes_the_upstream_request() {
        let events: Vec<String> = (0..8).map(|n| sse::text(&format!("t{n}"))).collect();
        let schedule = (0..8).map(|n| Duration::from_millis(100 * n)).collect();
        let upstream = FakeHttp::start(vec![Exchange::post(
            "/v1/chat/completions",
            Reply::sse(events).with_schedule(schedule),
        )])
        .await;
        let proxy = RecordingProxy::start(vec![
            ProxyRoute::to(&upstream.url("/v1/chat/completions")).unwrap(),
        ])
        .await
        .unwrap();
        let mut stream = TcpStream::connect(proxy.address()).await.unwrap();
        stream
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nHost: proxy\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        let mut first = [0; 256];
        assert!(stream.read(&mut first).await.unwrap() > 0);
        drop(stream);
        let records = proxy.wait_for_records(1, WAIT).await.unwrap();
        assert_eq!(records[0].outcome, Outcome::ClientClosed);
        // The upstream's write failed once the proxy closed its side.
        let timing = &upstream.wait_for_replies(1).await[0];
        assert_eq!(timing.completed, None);
        assert!(timing.pieces.len() < 8);
        upstream.finish().await;
    }

    #[tokio::test]
    async fn a_client_that_leaves_after_done_completes_the_exchange() {
        // The upstream sends `[DONE]` and then holds the message open, so the
        // final chunk never comes; the client leaves once it has `[DONE]`,
        // as a model client may.
        let upstream = FakeHttp::start(vec![Exchange::post(
            "/v1/chat/completions",
            Reply::sse(vec![sse::text("hi"), sse::done()]).with_fault(WireFault::HoldOpen),
        )])
        .await;
        let proxy = RecordingProxy::start(vec![
            ProxyRoute::to(&upstream.url("/v1/chat/completions")).unwrap(),
        ])
        .await
        .unwrap();
        let mut stream = TcpStream::connect(proxy.address()).await.unwrap();
        stream
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nHost: proxy\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        let mut reply = Vec::new();
        let mut piece = [0; 1024];
        while find(&reply, b"[DONE]").is_none() {
            let read = stream.read(&mut piece).await.unwrap();
            assert!(read > 0, "{:?}", String::from_utf8_lossy(&reply));
            reply.extend_from_slice(&piece[..read]);
        }
        drop(stream);
        let records = proxy.wait_for_records(1, WAIT).await.unwrap();
        assert_eq!(records[0].outcome, Outcome::Complete);
        assert!(records[0].done.is_some());
        upstream.finish().await;
    }

    #[test]
    fn timings_parse_into_microseconds_and_malformed_ones_are_ignored() {
        let parse = |value: Value| LlamaTimings::parse(&value);
        assert_eq!(
            parse(json!({"prompt_n": 7, "prompt_ms": 0.0004, "predicted_n": 0, "predicted_ms": 1})),
            Some(LlamaTimings {
                prompt_n: 7,
                prompt_us: 0,
                predicted_n: 0,
                predicted_us: 1_000,
            })
        );
        for malformed in [
            json!({"prompt_n": 7, "prompt_ms": 1.0, "predicted_n": 2}),
            json!({"prompt_n": "7", "prompt_ms": 1.0, "predicted_n": 2, "predicted_ms": 1.0}),
            json!({"prompt_n": -1, "prompt_ms": 1.0, "predicted_n": 2, "predicted_ms": 1.0}),
            json!({"prompt_n": 7, "prompt_ms": -0.5, "predicted_n": 2, "predicted_ms": 1.0}),
            json!({"prompt_n": 7, "prompt_ms": 1e300, "predicted_n": 2, "predicted_ms": 1.0}),
            json!({"prompt_n": 1.5, "prompt_ms": 1.0, "predicted_n": 2, "predicted_ms": 1.0}),
            json!([1, 2, 3]),
            json!(null),
        ] {
            assert_eq!(parse(malformed.clone()), None, "{malformed}");
        }
        // An event whose timings are malformed is still counted, and leaves
        // none recorded.
        let mut observer = Observer::new(false, true);
        let mut record = empty_record();
        let stream = "data: {\"choices\":[],\"timings\":{\"prompt_n\":\"x\"}}\r\n\r\n: keep-alive\n\ndata: {not json\n\n";
        for byte in stream.as_bytes().chunks(3) {
            observer.feed(byte, &mut record);
        }
        // The keep-alive comment is not an event.
        assert_eq!((record.events, record.timings), (2, None));
        assert_eq!(record.response_bytes, stream.len() as u64);
    }

    /// A record before any of its reply was observed.
    fn empty_record() -> ProxyRecord {
        let now = Instant::now();
        ProxyRecord {
            route: Some(0),
            received: now,
            request_bytes: 0,
            forwarded: None,
            upstream_headers: None,
            status: Some(200),
            first_delta: None,
            done: None,
            ended: now,
            response_bytes: 0,
            events: 0,
            timings: None,
            outcome: Outcome::Complete,
        }
    }

    #[test]
    fn only_blocks_with_data_are_events() {
        let mut observer = Observer::new(false, true);
        let mut record = empty_record();
        let long = "x".repeat(MAX_EVENT_BYTES + 10);
        let stream = [
            // Not dispatched: comments, fields without data, a stray blank
            // line, a field named like data, and an overlong comment.
            ": keep-alive\n\n".to_owned(),
            "event: ping\nid: 7\nretry: 100\n\n".to_owned(),
            "\n".to_owned(),
            "datum: 1\ndata x\n\n".to_owned(),
            format!(":{long}\n\n"),
            // Dispatched: empty data, a bare data field, a comment beside
            // data, an overlong data line, and two data lines that join.
            "data:\n\n".to_owned(),
            "data\n\n".to_owned(),
            ": note\ndata: [DONE]\n\n".to_owned(),
            format!("data: {long}\n\n"),
            "data: {\"choices\":[{\"delta\":\ndata: {\"content\":\"hi\"}}]}\n\n".to_owned(),
            // Unterminated at the end of the body: never dispatched.
            "data: [DONE]\n".to_owned(),
        ]
        .concat();
        for piece in stream.as_bytes().chunks(4096) {
            observer.feed(piece, &mut record);
        }
        assert_eq!(record.events, 5);
        assert!(record.done.is_some());
        assert!(record.first_delta.is_some());
    }

    #[test]
    fn routes_parse_upstream_urls() {
        let route = ProxyRoute::new("/v1/tokenize", "http://127.0.0.1:8000/tokenize?x=1").unwrap();
        assert_eq!(route.authority, "127.0.0.1:8000");
        assert_eq!(route.upstream_target("/v1/tokenize?y=2"), "/tokenize?x=1");
        let route = ProxyRoute::to("http://localhost/v1/chat/completions").unwrap();
        assert_eq!(route.authority, "localhost:80");
        assert_eq!(route.path(), "/v1/chat/completions");
        assert_eq!(
            route.upstream_target("/v1/chat/completions?y=2"),
            "/v1/chat/completions?y=2"
        );
        let route = ProxyRoute::to("http://[::1]:9000").unwrap();
        assert_eq!(
            (route.authority.as_str(), route.path()),
            ("[::1]:9000", "/")
        );
        assert_eq!(
            ProxyRoute::to("http://[::1]/v1").unwrap().authority,
            "[::1]:80"
        );
        for invalid in [
            "https://127.0.0.1:8000/v1",
            "http://user:pw@host/v1",
            "http:///v1",
            // A fragment, whitespace or a stray character never ends the
            // host part way: the route connects to the host as written.
            "http://127.0.0.1#.example.invalid:80/v1",
            "http://127.0.0.1/v1#top",
            "http://127.0.0.1\t.example/v1",
            "http://127.0.0.1 /v1",
            "http://127.0.0.1%2e.example/v1",
            "http://127.0.0.1:+80/v1",
            "http://127.0.0.1:65536/v1",
            "http://127.0.0.1:1:2/v1",
            "http://[::1/v1",
            "http://[nonsense]:80/v1",
            "http://[::1]80/v1",
        ] {
            assert!(ProxyRoute::to(invalid).is_err(), "{invalid}");
        }
        let url = HttpUrl::parse("http://[::1]:8080?x=1").unwrap();
        assert_eq!(
            (url.host.as_str(), url.port, url.target.as_str()),
            ("::1", 8080, "/?x=1")
        );
        assert!(url.is_loopback());
        assert_eq!(url.authority(), "[::1]:8080");
        assert!(HttpUrl::parse("http://LOCALHOST/").unwrap().is_loopback());
        assert!(HttpUrl::parse("http://127.9.9.9/").unwrap().is_loopback());
        assert!(!HttpUrl::parse("http://192.0.2.1/").unwrap().is_loopback());
        assert!(
            !HttpUrl::parse("http://localhost.example/")
                .unwrap()
                .is_loopback()
        );
        assert!(ProxyRoute::new("v1", "http://127.0.0.1:1/").is_err());
    }

    #[test]
    fn chunk_decoding_stops_at_the_end_of_the_message() {
        let mut decoder = ChunkDecoder::default();
        let mut payload = Vec::new();
        let message = b"3\r\nabc\r\n2;x=y\r\nde\r\n0\r\nTrailer: 1\r\n\r\nNEXT";
        for piece in message.chunks(2) {
            decoder.feed(piece, &mut payload).unwrap();
        }
        assert!(decoder.finished());
        assert_eq!(payload, b"abcde");
        assert_eq!(decoder.consumed(), message.len() - 4);
        let mut broken = ChunkDecoder::default();
        assert!(broken.feed(b"zz\r\n", &mut payload).is_err());
        let mut unterminated = ChunkDecoder::default();
        assert!(unterminated.feed(b"1\r\nab", &mut payload).is_err());
    }
}
