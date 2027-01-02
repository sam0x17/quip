//! A scripted HTTP/1.1 server on `127.0.0.1:0`.
//!
//! A script is a list of [`Exchange`]s. Each request is matched against the
//! first unused exchange whose [`Matcher`] accepts it, so requests to
//! different paths may interleave while requests to one path are answered in
//! script order. Every connection carries one request and closes after its
//! reply. A request that matches no exchange, or that exceeds the [`Limits`],
//! is answered with an error status and recorded; [`FakeHttp::finish`] then
//! fails, so an extra or malformed request never passes silently.
//!
//! A fake of a stateful protocol, whose replies depend on what came before,
//! computes each reply with a [`Responder`] instead
//! ([`FakeHttp::respond_with`]).
//!
//! A reply's body pieces can be paced ([`Reply::with_schedule`]), and the
//! server records when each request arrived and when each piece of its reply
//! was written ([`ReplyTiming`], [`FakeHttp::timings`]), so a harness can
//! tell the time a fake backend spent from the time its client spent.

use crate::bounded::{DEFAULT, bounded_for};
use serde_json::Value;
use std::{
    fmt, io,
    net::SocketAddr,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, watch},
    task::JoinHandle,
};

/// How long a reset waits after its last write, so loopback delivers the
/// bytes before the abortive close discards anything still unsent.
const RESET_SETTLE: Duration = Duration::from_millis(10);

/// Request size limits; a larger request is refused and recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The request line and headers, including the blank line.
    pub max_header_bytes: usize,
    /// The decoded request body.
    pub max_body_bytes: usize,
}

impl Default for Limits {
    /// 32 KiB of headers and a 16 MiB body, above the 8 MiB image limit.
    fn default() -> Self {
        Self {
            max_header_bytes: 32 * 1024,
            max_body_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Which requests an exchange answers. Paths are compared without the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Matcher {
    /// Any request.
    Any,
    /// Any method on this path.
    Path(String),
    /// This method and path.
    Request {
        /// The method, compared exactly (`POST`).
        method: String,
        /// The path, without the query.
        path: String,
    },
}

impl Matcher {
    fn matches(&self, request: &CapturedRequest) -> bool {
        match self {
            Self::Any => true,
            Self::Path(path) => request.path() == path,
            Self::Request { method, path } => request.method == *method && request.path() == path,
        }
    }
}

impl fmt::Display for Matcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("any request"),
            Self::Path(path) => write!(f, "any method on {path}"),
            Self::Request { method, path } => write!(f, "{method} {path}"),
        }
    }
}

/// One scripted request and its reply.
#[derive(Clone, Debug)]
pub struct Exchange {
    /// Which request this exchange answers.
    pub matcher: Matcher,
    /// What the server sends back.
    pub reply: Reply,
}

impl Exchange {
    /// Answers the next request, whatever it is.
    pub fn any(reply: Reply) -> Self {
        Self {
            matcher: Matcher::Any,
            reply,
        }
    }

    /// Answers the next `POST` to `path`.
    pub fn post(path: &str, reply: Reply) -> Self {
        Self {
            matcher: Matcher::Request {
                method: "POST".into(),
                path: path.into(),
            },
            reply,
        }
    }

    /// Answers the next request to `path` with any method.
    pub fn path(path: &str, reply: Reply) -> Self {
        Self {
            matcher: Matcher::Path(path.into()),
            reply,
        }
    }
}

/// A reply body. Each piece is written and flushed separately, and with
/// chunked framing each piece is its own chunk.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    /// Server-sent events, one piece per event (`text/event-stream`).
    Sse(Vec<String>),
    /// One JSON document (`application/json`).
    Json(Value),
    /// One piece of bytes (`application/octet-stream`).
    Raw(Vec<u8>),
    /// Byte pieces with exact boundaries, for example a UTF-8 sequence split
    /// across chunks (`text/event-stream`).
    Chunks(Vec<Vec<u8>>),
}

impl Body {
    fn pieces(&self) -> Vec<Vec<u8>> {
        match self {
            Self::Sse(events) => events
                .iter()
                .map(|event| event.as_bytes().to_vec())
                .collect(),
            Self::Json(value) => vec![serde_json::to_vec(value).expect("JSON body")],
            Self::Raw(bytes) => vec![bytes.clone()],
            Self::Chunks(pieces) => pieces.clone(),
        }
    }

    fn content_type(&self) -> &'static str {
        match self {
            Self::Sse(_) | Self::Chunks(_) => "text/event-stream",
            Self::Json(_) => "application/json",
            Self::Raw(_) => "application/octet-stream",
        }
    }
}

/// How the body is delimited on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// A `Content-Length` header and the bytes.
    ContentLength,
    /// `Transfer-Encoding: chunked`, one chunk per body piece.
    Chunked,
}

/// A failure injected into a reply. Byte counts are body (payload) bytes,
/// before chunk framing.
#[derive(Clone, Debug)]
pub enum WireFault {
    /// Send the status, headers and body, then keep the message incomplete
    /// until the client disconnects: no final chunk, or a `Content-Length`
    /// one byte longer than the body.
    HoldOpen,
    /// Wait for a [`Notify::notify_one`] after reading the request and before
    /// replying. [`FakeHttp::wait_for_request`] tells the test the request
    /// arrived.
    HoldBeforeReply(Arc<Notify>),
    /// Send the first `n` body bytes, then close normally (FIN) without
    /// completing the message.
    TruncateAfter(usize),
    /// Send the first `n` body bytes, then abort the connection (RST).
    ResetAfter(usize),
    /// Read the request, then close without sending anything.
    CloseBeforeHeaders,
    /// Wait this long before replying.
    Delay(Duration),
}

/// A scripted reply.
#[derive(Clone, Debug)]
pub struct Reply {
    status: u16,
    body: Body,
    framing: Framing,
    fault: Option<WireFault>,
    headers: Vec<(String, String)>,
    schedule: Vec<Duration>,
    tag: Option<u64>,
}

impl Reply {
    /// A reply with chunked framing for event bodies and a content length
    /// otherwise.
    pub fn new(status: u16, body: Body) -> Self {
        let framing = match body {
            Body::Sse(_) | Body::Chunks(_) => Framing::Chunked,
            Body::Json(_) | Body::Raw(_) => Framing::ContentLength,
        };
        Self {
            status,
            body,
            framing,
            fault: None,
            headers: Vec::new(),
            schedule: Vec::new(),
            tag: None,
        }
    }

    /// A `200` event stream.
    pub fn sse(events: Vec<String>) -> Self {
        Self::new(200, Body::Sse(events))
    }

    /// A JSON document with this status.
    pub fn json(status: u16, value: Value) -> Self {
        Self::new(status, Body::Json(value))
    }

    /// Replaces the framing.
    pub fn with_framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Injects a wire fault.
    pub fn with_fault(mut self, fault: WireFault) -> Self {
        self.fault = Some(fault);
        self
    }

    /// Adds a header. A `Content-Type` header replaces the body's default.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Paces the body: piece `i` is written no earlier than `offsets[i]`
    /// after the headers were written. Pieces beyond the schedule follow the
    /// previous piece at once, and an offset that has already passed does not
    /// wait. Offsets are deadlines from one start, so a long schedule does not
    /// drift with the time each write takes.
    pub fn with_schedule(mut self, offsets: Vec<Duration>) -> Self {
        self.schedule = offsets;
        self
    }

    /// Labels the reply. The label is copied to its [`ReplyTiming`], so a
    /// [`Responder`] can find the timing of a reply it computed.
    pub fn with_tag(mut self, tag: u64) -> Self {
        self.tag = Some(tag);
        self
    }

    /// The status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// The body.
    pub fn body(&self) -> &Body {
        &self.body
    }

    /// The whole body payload, without framing.
    pub fn body_bytes(&self) -> Vec<u8> {
        self.body.pieces().concat()
    }
}

/// A request as the server read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedRequest {
    /// The method (`POST`).
    pub method: String,
    /// The request target: the path and any query.
    pub target: String,
    /// Header names and values in arrival order, as sent.
    pub headers: Vec<(String, String)>,
    /// The decoded body.
    pub body: Vec<u8>,
}

impl CapturedRequest {
    /// The target without its query.
    pub fn path(&self) -> &str {
        self.target
            .split_once('?')
            .map_or(self.target.as_str(), |(path, _)| path)
    }

    /// The first header with this name, compared without case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The body as JSON; panics if it is not JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!("{} {} has no JSON body: {error}", self.method, self.target)
        })
    }

    /// A turn's Chat Completions payload, checking the request clock
    /// separately so exact history comparisons can span different seconds.
    /// Tokenizer-only requests and other protocols keep their raw JSON.
    pub fn chat_request(&self) -> Value {
        let mut body = self.json();
        if self.path() == "/v1/chat/completions" {
            check_request_clock(&mut body);
        }
        body
    }

    /// The body as text, with invalid UTF-8 replaced.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// When the server read one request and wrote its reply, on the monotonic
/// clock of the process that runs the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyTiming {
    /// The request's position in [`FakeHttp::requests`], from zero.
    pub request: usize,
    /// The reply's [`Reply::with_tag`] label.
    pub tag: Option<u64>,
    /// The reply's status code.
    pub status: u16,
    /// The first bytes of the request arrived.
    pub request_started: Instant,
    /// The whole request had been read.
    pub received: Instant,
    /// The decoded request body's length.
    pub request_body_bytes: usize,
    /// The status line and headers were written; `None` if the reply never
    /// started, after [`WireFault::CloseBeforeHeaders`] or a client that went
    /// away first.
    pub headers_sent: Option<Instant>,
    /// When each body piece had been written and flushed, in order. A piece
    /// that a fault cut off or a departed client never received is missing.
    pub pieces: Vec<Instant>,
    /// Body bytes written, before chunk framing.
    pub body_bytes_written: usize,
    /// The reply's last byte (the final chunk, or the last piece) had been
    /// written; `None` if the reply never completed.
    pub completed: Option<Instant>,
}

/// Computes the reply to one request. `Err` is a fixture failure: the server
/// records it, so [`FakeHttp::finish`] fails, and answers `400` with the
/// message. A panic is recorded the same way and answered with `500`.
pub type Responder = dyn Fn(&CapturedRequest) -> Result<Reply, String> + Send + Sync;

/// Where replies come from.
enum Source {
    /// Scripted exchanges; a used one becomes `None`.
    Script(Vec<Option<Exchange>>),
    /// A reply computed from each request.
    Responder(Arc<Responder>),
}

impl Source {
    /// The matchers of exchanges that were never used.
    fn unused(&self) -> Vec<String> {
        match self {
            Self::Script(script) => script
                .iter()
                .flatten()
                .map(|exchange| exchange.matcher.to_string())
                .collect(),
            Self::Responder(_) => Vec::new(),
        }
    }
}

/// How a request is answered, decided while the state is locked.
enum Answer {
    /// The matching exchange's reply, or `None` if nothing matched.
    Scripted(Option<Reply>),
    /// Computed after the lock is released.
    Computed(Arc<Responder>),
}

struct State {
    source: Source,
    requests: Vec<CapturedRequest>,
    problems: Vec<String>,
    connections: Vec<JoinHandle<()>>,
}

struct Shared {
    limits: Limits,
    state: Mutex<State>,
    /// Reply timings in the order their replies ended. A lock of its own, so
    /// a connection task dropped while the state is locked can still publish.
    timings: Mutex<Vec<ReplyTiming>>,
    /// The number of published reply timings.
    replies: watch::Sender<usize>,
    /// The number of captured requests.
    arrivals: watch::Sender<usize>,
    /// Connections that are receiving a request or sending a reply, as
    /// opposed to idle, held or finished ones.
    busy: watch::Sender<usize>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn timings(&self) -> MutexGuard<'_, Vec<ReplyTiming>> {
        self.timings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// A running scripted server. Dropping it stops the server.
pub struct FakeHttp {
    address: SocketAddr,
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl FakeHttp {
    /// Starts a server on an unused loopback port with default limits.
    pub async fn start(script: Vec<Exchange>) -> Self {
        Self::start_with_limits(script, Limits::default()).await
    }

    /// Starts a server on an unused loopback port.
    pub async fn start_with_limits(script: Vec<Exchange>, limits: Limits) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        Self::serve(
            listener,
            Source::Script(script.into_iter().map(Some).collect()),
            limits,
        )
    }

    /// Starts a server on a chosen address, for example the port of a
    /// [`refused_endpoint`]. Fails if another process took the port.
    pub async fn start_on(address: SocketAddr, script: Vec<Exchange>) -> io::Result<Self> {
        let listener = TcpListener::bind(address).await?;
        Ok(Self::serve(
            listener,
            Source::Script(script.into_iter().map(Some).collect()),
            Limits::default(),
        ))
    }

    /// Starts a server on an unused loopback port that answers every request
    /// with `responder`, for fakes of stateful protocols. [`Self::finish`]
    /// fails if the responder reported a problem or panicked.
    pub async fn respond_with(
        responder: impl Fn(&CapturedRequest) -> Result<Reply, String> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        Self::serve(
            listener,
            Source::Responder(Arc::new(responder)),
            Limits::default(),
        )
    }

    fn serve(listener: TcpListener, source: Source, limits: Limits) -> Self {
        let address = listener.local_addr().expect("listener address");
        let shared = Arc::new(Shared {
            limits,
            state: Mutex::new(State {
                source,
                requests: Vec::new(),
                problems: Vec::new(),
                connections: Vec::new(),
            }),
            timings: Mutex::new(Vec::new()),
            replies: watch::Sender::new(0),
            arrivals: watch::Sender::new(0),
            busy: watch::Sender::new(0),
        });
        let accept = tokio::spawn(accept(listener, shared.clone()));
        Self {
            address,
            shared,
            accept: Some(accept),
        }
    }

    /// The listening address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// `http://127.0.0.1:<port><path>`.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// Every request read so far, in arrival order.
    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.shared.state().requests.clone()
    }

    /// The timings of every reply that has ended, ordered by request. A reply
    /// ends when its last byte is written, when a fault cuts it off or holds
    /// it open after its body, or when its client goes away.
    pub fn timings(&self) -> Vec<ReplyTiming> {
        let mut timings = self.shared.timings().clone();
        timings.sort_by_key(|timing| timing.request);
        timings
    }

    /// Follow the number of complete requests captured, including those
    /// that arrived before subscribing. Updated before the reply is sent.
    pub fn arrivals(&self) -> watch::Receiver<usize> {
        self.shared.arrivals.subscribe()
    }

    /// Waits up to [`DEFAULT`] until `n` replies have ended, and returns
    /// their timings ordered by request.
    pub async fn wait_for_replies(&self, n: usize) -> Vec<ReplyTiming> {
        self.wait_for_replies_within(n, DEFAULT).await
    }

    /// [`Self::wait_for_replies`] with another bound.
    pub async fn wait_for_replies_within(&self, n: usize, timeout: Duration) -> Vec<ReplyTiming> {
        bounded_for(
            timeout,
            &format!("{n} HTTP replies"),
            self.wait_for_timings(|timings| timings.len() >= n),
        )
        .await
    }

    /// Waits until `condition` holds for the timings of the replies that
    /// have ended, and returns them ordered by request. It has no bound of
    /// its own: the caller wraps it in one, such as `tokio::time::timeout`.
    pub async fn wait_for_timings(
        &self,
        mut condition: impl FnMut(&[ReplyTiming]) -> bool,
    ) -> Vec<ReplyTiming> {
        let mut replies = self.shared.replies.subscribe();
        loop {
            replies.borrow_and_update();
            let timings = self.timings();
            if condition(&timings) {
                return timings;
            }
            replies
                .changed()
                .await
                .expect("the server outlives its handle");
        }
    }

    /// The fixture failures recorded so far: unexpected or malformed
    /// requests, and problems a [`Responder`] reported.
    pub fn problems(&self) -> Vec<String> {
        self.shared.state().problems.clone()
    }

    /// Waits up to [`DEFAULT`] until the `n`th request (counting from one)
    /// has been read, and returns it. The reply may not have been sent yet.
    pub async fn wait_for_request(&self, n: usize) -> CapturedRequest {
        self.wait_for_request_within(n, DEFAULT).await
    }

    /// [`Self::wait_for_request`] with another bound.
    pub async fn wait_for_request_within(&self, n: usize, timeout: Duration) -> CapturedRequest {
        assert!(n > 0, "requests are counted from one");
        let requests = self
            .wait_for(&format!("HTTP request {n}"), timeout, |requests| {
                requests.len() >= n
            })
            .await;
        requests[n - 1].clone()
    }

    /// Waits until `condition` holds for the requests read so far, and
    /// returns them. Panics with `what` after `timeout`.
    pub async fn wait_for(
        &self,
        what: &str,
        timeout: Duration,
        mut condition: impl FnMut(&[CapturedRequest]) -> bool,
    ) -> Vec<CapturedRequest> {
        let mut arrivals = self.shared.arrivals.subscribe();
        bounded_for(timeout, what, async {
            loop {
                arrivals.borrow_and_update();
                {
                    let state = self.shared.state();
                    if condition(&state.requests) {
                        return state.requests.clone();
                    }
                }
                arrivals
                    .changed()
                    .await
                    .expect("the server outlives its handle");
            }
        })
        .await
    }

    /// Waits for every exchange to be used and every reply to be sent, stops
    /// the server, and returns the requests. Panics if an exchange was never
    /// used, a request was unexpected or exceeded the limits, or a
    /// [`Responder`] reported a problem or panicked.
    pub async fn finish(self) -> Vec<CapturedRequest> {
        self.try_finish()
            .await
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// [`Self::finish`], returning the failure instead of panicking.
    pub async fn try_finish(self) -> Result<Vec<CapturedRequest>, String> {
        self.try_finish_within(DEFAULT).await
    }

    /// [`Self::try_finish`], also returning the timings of every reply that
    /// ended, ordered by request.
    pub async fn try_finish_timed(
        self,
    ) -> Result<(Vec<CapturedRequest>, Vec<ReplyTiming>), String> {
        self.try_finish_timed_within(DEFAULT).await
    }

    /// [`Self::try_finish_timed`] with another bound on the wait for unused
    /// exchanges and unsent replies.
    pub async fn try_finish_timed_within(
        self,
        timeout: Duration,
    ) -> Result<(Vec<CapturedRequest>, Vec<ReplyTiming>), String> {
        let shared = self.shared.clone();
        let requests = self.try_finish_within(timeout).await?;
        let mut timings = shared.timings().clone();
        timings.sort_by_key(|timing| timing.request);
        Ok((requests, timings))
    }

    /// [`Self::try_finish`] with another bound on the wait for unused
    /// exchanges and unsent replies.
    pub async fn try_finish_within(
        mut self,
        timeout: Duration,
    ) -> Result<Vec<CapturedRequest>, String> {
        let mut arrivals = self.shared.arrivals.subscribe();
        let mut busy = self.shared.busy.subscribe();
        let settled = tokio::time::timeout(timeout, async {
            loop {
                arrivals.borrow_and_update();
                let idle = *busy.borrow_and_update() == 0;
                if idle && self.shared.state().source.unused().is_empty() {
                    return;
                }
                tokio::select! {
                    _ = arrivals.changed() => {}
                    _ = busy.changed() => {}
                }
            }
        })
        .await
        .is_ok();
        if let Some(accept) = self.accept.take() {
            accept.abort();
            let _ = accept.await;
        }
        let mut state = self.shared.state();
        for connection in state.connections.drain(..) {
            connection.abort();
        }
        let mut problems = std::mem::take(&mut state.problems);
        let unused = state.source.unused();
        if !unused.is_empty() {
            problems.push(format!(
                "{} scripted exchange(s) were never requested: {}",
                unused.len(),
                unused.join(", ")
            ));
        } else if !settled {
            problems.push(format!(
                "a request was still being received or answered after {timeout:?}"
            ));
        }
        if problems.is_empty() {
            Ok(std::mem::take(&mut state.requests))
        } else {
            let received: Vec<String> = state
                .requests
                .iter()
                .map(|request| format!("{} {}", request.method, request.target))
                .collect();
            Err(format!(
                "fake HTTP server on {} failed: {}; requests received: [{}]",
                self.address,
                problems.join("; "),
                received.join(", ")
            ))
        }
    }
}

impl Drop for FakeHttp {
    fn drop(&mut self) {
        if let Some(accept) = &self.accept {
            accept.abort();
        }
        for connection in &self.shared.state().connections {
            connection.abort();
        }
    }
}

/// Returns `http://127.0.0.1:<port>/v1/chat/completions` for a port that was
/// just bound and released, so connecting to it is refused until something
/// binds it. Nothing reserves the port: another process may take it before a
/// test starts a server there with [`FakeHttp::start_on`], which then fails.
pub fn refused_endpoint() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let address = listener.local_addr().expect("listener address");
    drop(listener);
    format!("http://{address}/v1/chat/completions")
}

/// The socket address of an `http://host:port/...` URL with a literal IP
/// address.
pub fn url_address(url: &str) -> SocketAddr {
    let authority = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("{url:?} is not an http:// URL"));
    authority
        .parse()
        .unwrap_or_else(|error| panic!("{url:?} has no literal socket address: {error}"))
}

async fn accept(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let connection = tokio::spawn(connection(shared.clone(), stream));
                let mut state = shared.state();
                state.connections.retain(|task| !task.is_finished());
                state.connections.push(connection);
            }
            Err(error) => {
                shared
                    .state()
                    .problems
                    .push(format!("accept failed: {error}"));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

/// Counts a connection as busy while it receives a request or sends a reply.
struct Busy {
    shared: Arc<Shared>,
    counted: bool,
}

impl Busy {
    fn start(&mut self) {
        if !self.counted {
            self.counted = true;
            self.shared.busy.send_modify(|busy| *busy += 1);
        }
    }

    fn pause(&mut self) {
        if self.counted {
            self.counted = false;
            self.shared.busy.send_modify(|busy| *busy -= 1);
        }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.pause();
    }
}

/// A reply's timing, published when the reply ends or its task is dropped,
/// whichever comes first.
struct TimingRecord {
    shared: Arc<Shared>,
    timing: Option<ReplyTiming>,
}

impl TimingRecord {
    fn update(&mut self, change: impl FnOnce(&mut ReplyTiming)) {
        if let Some(timing) = &mut self.timing {
            change(timing);
        }
    }

    fn publish(&mut self) {
        if let Some(timing) = self.timing.take() {
            let count = {
                let mut timings = self.shared.timings();
                timings.push(timing);
                timings.len()
            };
            self.shared.replies.send_replace(count);
        }
    }
}

impl Drop for TimingRecord {
    fn drop(&mut self) {
        self.publish();
    }
}

struct Refusal {
    status: u16,
    problem: String,
}

async fn connection(shared: Arc<Shared>, mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let mut busy = Busy {
        shared: shared.clone(),
        counted: false,
    };
    let mut started = None;
    let request = match read_request(&mut stream, &shared.limits, &mut || {
        started.get_or_insert_with(Instant::now);
        busy.start();
    })
    .await
    {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(refusal) => {
            shared.state().problems.push(refusal.problem.clone());
            let reply = Reply::json(
                refusal.status,
                serde_json::json!({"error": {"message": refusal.problem}}),
            );
            let mut timing = TimingRecord {
                shared: shared.clone(),
                timing: None,
            };
            send(&mut stream, reply, &mut busy, &mut timing).await;
            return;
        }
    };
    let received = Instant::now();
    let (answer, index) = {
        let mut state = shared.state();
        let answer = match &mut state.source {
            Source::Script(script) => Answer::Scripted(
                script
                    .iter_mut()
                    .find(|slot| {
                        slot.as_ref()
                            .is_some_and(|exchange| exchange.matcher.matches(&request))
                    })
                    .and_then(Option::take)
                    .map(|exchange| exchange.reply),
            ),
            Source::Responder(responder) => Answer::Computed(responder.clone()),
        };
        if matches!(answer, Answer::Scripted(None)) {
            state.problems.push(format!(
                "no scripted reply for {} {}",
                request.method, request.target
            ));
        }
        state.requests.push(request.clone());
        let count = state.requests.len();
        shared.arrivals.send_replace(count);
        (answer, count - 1)
    };
    let reply = match answer {
        Answer::Scripted(Some(reply)) => reply,
        Answer::Scripted(None) => Reply::json(
            500,
            serde_json::json!({"error": {"message": format!(
                "quip-test-support has no scripted reply for {} {}",
                request.method, request.target
            )}}),
        ),
        Answer::Computed(responder) => compute(&shared, &*responder, &request),
    };
    let mut timing = TimingRecord {
        shared: shared.clone(),
        timing: Some(ReplyTiming {
            request: index,
            tag: reply.tag,
            status: reply.status,
            request_started: started.unwrap_or(received),
            received,
            request_body_bytes: request.body.len(),
            headers_sent: None,
            pieces: Vec::new(),
            body_bytes_written: 0,
            completed: None,
        }),
    };
    send(&mut stream, reply, &mut busy, &mut timing).await;
}

/// Runs a responder, recording a reported problem or a panic.
fn compute(shared: &Shared, responder: &Responder, request: &CapturedRequest) -> Reply {
    let (status, problem) = match catch_unwind(AssertUnwindSafe(|| responder(request))) {
        Ok(Ok(reply)) => return reply,
        Ok(Err(problem)) => (400, problem),
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
                .unwrap_or_default();
            (500, format!("the responder panicked: {message}"))
        }
    };
    let problem = format!("{} {}: {problem}", request.method, request.target);
    shared.state().problems.push(problem.clone());
    Reply::json(status, serde_json::json!({"error": {"message": problem}}))
}

/// Receive one request under the default time and size limits. For fixtures
/// that need the connection to send a custom reply or watch for disconnect.
/// Panics on malformed or incomplete input. Each connection carries one request.
pub async fn receive(stream: &mut TcpStream) -> CapturedRequest {
    bounded_for(DEFAULT, "a complete HTTP request", async {
        read_request(stream, &Limits::default(), &mut || {})
            .await
            .unwrap_or_else(|error| panic!("{}", error.problem))
            .expect("client closed before sending one complete HTTP request")
    })
    .await
}

async fn read_more(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    on_data: &mut impl FnMut(),
) -> bool {
    let mut chunk = [0; 16 * 1024];
    match stream.read(&mut chunk).await {
        Ok(0) | Err(_) => false,
        Ok(read) => {
            on_data();
            buffer.extend_from_slice(&chunk[..read]);
            true
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn refusal(status: u16, problem: String) -> Refusal {
    Refusal { status, problem }
}

/// Reads one request. `Ok(None)` means the client closed or failed before
/// sending a whole request, which is not a fixture failure: clients cancel.
async fn read_request(
    stream: &mut TcpStream,
    limits: &Limits,
    on_data: &mut impl FnMut(),
) -> Result<Option<CapturedRequest>, Refusal> {
    let too_large = || {
        refusal(
            431,
            format!("request headers exceed {} bytes", limits.max_header_bytes),
        )
    };
    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > limits.max_header_bytes {
            return Err(too_large());
        }
        if !read_more(stream, &mut buffer, on_data).await {
            return Ok(None);
        }
    };
    if head_end > limits.max_header_bytes {
        return Err(too_large());
    }
    let head = std::str::from_utf8(&buffer[..head_end - 4])
        .map_err(|_| refusal(400, "request headers are not UTF-8".into()))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(refusal(
            400,
            format!("malformed request line {request_line:?}"),
        ));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(refusal(400, format!("unsupported version {version:?}")));
    }
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(refusal(400, format!("malformed header line {line:?}")));
        };
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    let mut request = CapturedRequest {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
        body: Vec::new(),
    };
    let mut rest = buffer[head_end..].to_vec();
    let too_long = || {
        refusal(
            413,
            format!(
                "{method} {target} body exceeds {} bytes",
                limits.max_body_bytes
            ),
        )
    };
    if let Some(length) = request.header("content-length") {
        let length: usize = length
            .parse()
            .map_err(|_| refusal(400, format!("invalid content length {length:?}")))?;
        if length > limits.max_body_bytes {
            return Err(too_long());
        }
        while rest.len() < length {
            if !read_more(stream, &mut rest, on_data).await {
                return Ok(None);
            }
        }
        rest.truncate(length);
        request.body = rest;
    } else if request
        .header("transfer-encoding")
        .is_some_and(|encoding| encoding.eq_ignore_ascii_case("chunked"))
    {
        loop {
            let line_end = loop {
                if let Some(position) = find(&rest, b"\r\n") {
                    break position;
                }
                if rest.len() > 64 {
                    return Err(refusal(400, "malformed chunk size line".into()));
                }
                if !read_more(stream, &mut rest, on_data).await {
                    return Ok(None);
                }
            };
            let size_text = std::str::from_utf8(&rest[..line_end]).unwrap_or_default();
            let size_text = size_text.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| refusal(400, format!("invalid chunk size {size_text:?}")))?;
            if request.body.len().saturating_add(size) > limits.max_body_bytes {
                return Err(too_long());
            }
            let needed = line_end + 2 + size + 2;
            while rest.len() < needed {
                if !read_more(stream, &mut rest, on_data).await {
                    return Ok(None);
                }
            }
            request
                .body
                .extend_from_slice(&rest[line_end + 2..line_end + 2 + size]);
            rest.drain(..needed);
            if size == 0 {
                break;
            }
        }
    }
    Ok(Some(request))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Fixture",
    }
}

async fn send(stream: &mut TcpStream, reply: Reply, busy: &mut Busy, timing: &mut TimingRecord) {
    let Reply {
        status,
        body,
        framing,
        fault,
        headers,
        schedule,
        tag: _,
    } = reply;
    match &fault {
        Some(WireFault::Delay(delay)) => tokio::time::sleep(*delay).await,
        Some(WireFault::HoldBeforeReply(release)) => {
            busy.pause();
            release.notified().await;
            busy.start();
        }
        Some(WireFault::CloseBeforeHeaders) => {
            let _ = stream.shutdown().await;
            return;
        }
        _ => {}
    }
    let pieces = body.pieces();
    let total: usize = pieces.iter().map(Vec::len).sum();
    let hold_open = matches!(fault, Some(WireFault::HoldOpen));
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        head.push_str(&format!("Content-Type: {}\r\n", body.content_type()));
    }
    for (name, value) in &headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    match framing {
        Framing::ContentLength => {
            head.push_str(&format!(
                "Content-Length: {}\r\n",
                total + usize::from(hold_open)
            ));
        }
        Framing::Chunked => head.push_str("Transfer-Encoding: chunked\r\n"),
    }
    head.push_str("Connection: close\r\n\r\n");
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let start = Instant::now();
    timing.update(|timing| timing.headers_sent = Some(start));
    let mut remaining = match fault {
        Some(WireFault::TruncateAfter(limit) | WireFault::ResetAfter(limit)) => limit,
        _ => usize::MAX,
    };
    for (index, piece) in pieces.iter().enumerate() {
        let data = &piece[..piece.len().min(remaining)];
        remaining -= data.len();
        if data.is_empty() {
            continue;
        }
        if let Some(offset) = schedule.get(index) {
            tokio::time::sleep_until((start + *offset).into()).await;
        }
        let framed = match framing {
            Framing::ContentLength => data.to_vec(),
            Framing::Chunked => {
                [format!("{:x}\r\n", data.len()).as_bytes(), data, b"\r\n"].concat()
            }
        };
        if stream.write_all(&framed).await.is_err() || stream.flush().await.is_err() {
            return;
        }
        let written = Instant::now();
        timing.update(|timing| {
            timing.pieces.push(written);
            timing.body_bytes_written += data.len();
        });
        tokio::task::yield_now().await;
    }
    match fault {
        Some(WireFault::TruncateAfter(_)) => {
            timing.publish();
            let _ = stream.shutdown().await;
        }
        Some(WireFault::ResetAfter(_)) => {
            timing.publish();
            tokio::time::sleep(RESET_SETTLE).await;
            let _ = stream.set_zero_linger();
        }
        Some(WireFault::HoldOpen) => {
            timing.publish();
            busy.pause();
            let mut byte = [0; 1024];
            while matches!(stream.read(&mut byte).await, Ok(read) if read > 0) {}
        }
        _ => {
            if framing == Framing::Chunked && stream.write_all(b"0\r\n\r\n").await.is_err() {
                return;
            }
            let completed = Instant::now();
            timing.update(|timing| timing.completed = Some(completed));
            timing.publish();
            let _ = stream.shutdown().await;
        }
    }
}

/// Check and remove only the generated suffix on the final input to the
/// model. Any timestamp duplicated in history still fails snapshot tests.
pub fn check_request_clock(body: &mut Value) {
    fn strip(value: &mut Value) -> bool {
        let Some(text) = value.as_str() else {
            return false;
        };
        let Some((message, stamp)) = text.rsplit_once("[Quip current time ") else {
            return false;
        };
        let stamp = stamp
            .strip_suffix("\n[Quip] Reply in visible text before tools. Answer the user directly or state how you are addressing the review.")
            .unwrap_or(stamp);
        let stamp = if let Some((clock, reply)) =
            stamp.split_once("\n[Quip] The user spoke while you were working. ")
        {
            assert!(reply.starts_with("Before any tool call or progress update, "));
            assert!(reply.ends_with("unless cancelled or replaced."));
            assert!(reply.len() < 360 && !reply.contains('\n'));
            clock
        } else {
            stamp
        };
        let stamp = if let Some((stamp, notes)) = stamp.split_once("\nQuip chat memory file: ") {
            let (path, description) = notes.split_once('\n').unwrap();
            assert!(path.starts_with('/') && path.ends_with("/MEMORY.md"));
            assert!(description.starts_with("[Quip] Use this path for this chat."));
            stamp
        } else {
            stamp
        };
        let stamp = if let Some((clock, jobs)) =
            stamp.split_once("\n[Quip background jobs in this chat: ")
        {
            assert!(
                jobs.ends_with("Agent capacity and wake timers are separate.]"),
                "{jobs}"
            );
            assert!(jobs.len() <= 160 && !jobs.contains('\n'), "{jobs}");
            clock
        } else {
            stamp
        };
        let stamp = if let Some((clock, recovery)) =
            stamp.split_once("\n[Quip] This run since compaction (")
        {
            assert!(recovery.starts_with("confirmed edit/write changes to MEMORY.md="));
            assert!(recovery.ends_with("Continue unfinished work."));
            assert!(
                recovery.len() <= 420 && !recovery.contains('\n'),
                "{recovery}"
            );
            clock
        } else {
            stamp
        };
        let stamp = if let Some((clock, advisory)) =
            stamp.split_once("\n[Quip] Shared checkout advisory write lock held by your child agents or their jobs (")
        {
            let (writers, guidance) = advisory.split_once("). ").unwrap();
            assert!(writers.split(", ").all(|id| id.parse::<quip_types::AgentId>().is_ok()));
            let tail = guidance.strip_prefix(
                "Work can continue now. Coordinate overlapping edits or use a separate worktree. You decide whether to write here."
            ).unwrap();
            assert!(tail.is_empty() || tail.starts_with('\n'));
            std::borrow::Cow::Owned(format!("{clock}{tail}"))
        } else {
            std::borrow::Cow::Borrowed(stamp)
        };
        let stamp = stamp.as_ref();
        let stamp = if let Some((clock, hint)) = stamp.split_once('\n') {
            assert!(
                hint.starts_with("[Quip capacity. ") && hint.ends_with(']'),
                "{hint}"
            );
            assert!(hint.len() <= 160 && !hint.contains('\n'), "{hint}");
            clock
        } else {
            stamp
        };
        let digits = stamp
            .chars()
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect::<String>();
        let (wall, offset) = digits.rsplit_once(' ').unwrap();
        assert!(matches!(offset, "+00:00]" | "-00:00]"), "{stamp}");
        assert!(
            matches!(
                wall,
                "0000-00-00 00:00:00" | "0000-00-00 00:00:00 AM" | "0000-00-00 00:00:00 PM"
            ),
            "{stamp}"
        );
        *value = Value::String(if message.is_empty() {
            String::new()
        } else {
            message.strip_suffix("\n\n").unwrap().to_owned()
        });
        true
    }
    // The wire encoder can place images after the corresponding tool
    // output, or reorder parallel replies to match the call order.
    for message in body["messages"].as_array_mut().unwrap().iter_mut().rev() {
        if !matches!(message["role"].as_str(), Some("user" | "tool")) {
            break;
        }
        let content = &mut message["content"];
        if let Some(parts) = content.as_array_mut() {
            for i in (0..parts.len()).rev() {
                if parts[i]["type"] == "text" && strip(&mut parts[i]["text"]) {
                    if i > 0 && parts[i]["text"] == "" {
                        parts.remove(i);
                    }
                    return;
                }
            }
        } else if strip(content) {
            return;
        }
    }
    panic!("missing clock on model request");
}
