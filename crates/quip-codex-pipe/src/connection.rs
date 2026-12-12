//! One WebSocket connection to the daemon, with its router (CP §4.1, §13).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, value::RawValue};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{self, Message, protocol::WebSocketConfig};

use crate::MAX_FRAME_BYTES;
use crate::account::{AccountSummary, ProviderList};
use crate::error::{CloseReason, Error};
use crate::messages::{
    self, ConnectionEvent, Routed, ServerInfo, ThreadEvent, ThreadNotification, ThreadStarted,
    UnsubscribeStatus,
};
use crate::methods::{INITIALIZED, OPTED_OUT_NOTIFICATIONS, Request, ThreadStart, ToolCallAnswer};
use crate::rpc::{self, Inbound, RequestId, ThreadId, TurnId};
use crate::socket::{self, TrustedSocket};

/// The upgrade request's URI. Its path is [`UPGRADE_PATH`].
const UPGRADE_URI: &str = "ws://localhost/";

/// The response header in which the daemon advertises its inbound limit.
const MAX_FRAME_HEADER: &str = "x-codex-websocket-max-unfragmented-message-bytes";

/// The JSON-RPC code the client declines requests on its own threads with.
const DECLINED: i64 = -32601;

/// Events for threads whose start is still pending, held until the route
/// exists. Bounded: anything past it is dropped.
const EARLY_EVENTS: usize = 1024;

/// Connection-wide events held until they are read, whether or not
/// [`Connection::events`] has taken them. Bounded: while it is full, new
/// events are dropped.
pub const CONNECTION_EVENTS: usize = 256;

/// How to connect.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Quip's version, for `clientInfo`.
    pub client_version: String,
    /// The notifications to opt out of; [`OPTED_OUT_NOTIFICATIONS`] by
    /// default.
    pub opt_out: Vec<String>,
    /// How long the WebSocket upgrade and `initialize` may each take.
    pub handshake_timeout: Duration,
}

impl ConnectOptions {
    pub fn new(client_version: impl Into<String>) -> Self {
        Self {
            client_version: client_version.into(),
            opt_out: OPTED_OUT_NOTIFICATIONS
                .iter()
                .map(|method| (*method).to_owned())
                .collect(),
            handshake_timeout: Duration::from_secs(10),
        }
    }
}

/// A connection to the daemon, initialized as Quip.
///
/// Dropping it closes the connection. Its routes then get
/// [`ThreadEvent::Closed`].
pub struct Connection {
    shared: Arc<Shared>,
    info: ServerInfo,
    max_outbound: usize,
    events: Mutex<Option<ConnectionEvents>>,
    reader: JoinHandle<()>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("info", &self.info)
            .field("max_outbound", &self.max_outbound)
            .finish_non_exhaustive()
    }
}

/// A thread's events, in the order the daemon sent them.
///
/// It owns the thread. Dropping it releases the thread, as an abandoned
/// `thread/start` is released: the turn the router knows to be running is
/// interrupted and the thread unsubscribed, unless
/// [`Connection::thread_unsubscribe`] released it first or the connection is
/// gone. A tool call that still arrives for the thread is never answered
/// (CP §15.2); its turn is interrupted instead.
#[derive(Debug)]
pub struct ThreadEvents {
    thread_id: ThreadId,
    receiver: mpsc::UnboundedReceiver<ThreadEvent>,
    /// The connection, for the release on drop. Empty when the router
    /// releases the thread itself.
    shared: Weak<Shared>,
}

impl ThreadEvents {
    pub fn thread_id(&self) -> &ThreadId {
        &self.thread_id
    }

    /// The next event; `None` once the thread is released or the connection
    /// is gone, and every event has been read.
    pub async fn recv(&mut self) -> Option<ThreadEvent> {
        self.receiver.recv().await
    }

    pub fn try_recv(&mut self) -> Option<ThreadEvent> {
        self.receiver.try_recv().ok()
    }
}

impl Drop for ThreadEvents {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.release(&self.thread_id);
        }
    }
}

/// Connection-wide events: account changes, rate limits, the daemon's
/// requests the client didn't hand to a thread, and the close. At most
/// [`CONNECTION_EVENTS`] wait to be read.
#[derive(Debug)]
pub struct ConnectionEvents {
    receiver: mpsc::Receiver<ConnectionEvent>,
}

impl ConnectionEvents {
    pub async fn recv(&mut self) -> Option<ConnectionEvent> {
        self.receiver.recv().await
    }

    pub fn try_recv(&mut self) -> Option<ConnectionEvent> {
        self.receiver.try_recv().ok()
    }
}

enum Outgoing {
    Frame(String),
    Close,
}

/// What a pending request gets back.
struct Reply {
    result: Box<RawValue>,
    route: Option<ThreadEvents>,
}

struct Pending {
    method: &'static str,
    /// The thread a `turn/start` starts its turn on.
    thread: Option<ThreadId>,
    /// `None` once the caller stopped waiting, and for the router's own
    /// requests.
    reply: Option<oneshot::Sender<Result<Reply, Error>>>,
}

/// A thread this connection started.
struct Thread {
    /// `None` once the thread is released.
    route: Option<mpsc::UnboundedSender<ThreadEvent>>,
    /// The turn running on it, as far as the router has seen.
    turn: Option<TurnId>,
}

struct Shared {
    state: Mutex<State>,
    outgoing: mpsc::UnboundedSender<Outgoing>,
}

struct State {
    next_id: i64,
    pending: HashMap<i64, Pending>,
    /// Every thread this connection started, kept while it lasts: a request
    /// for a released thread still has to be told from another client's.
    threads: HashMap<ThreadId, Thread>,
    starts_pending: usize,
    early: Vec<(ThreadId, ThreadEvent)>,
    events: mpsc::Sender<ConnectionEvent>,
    closed: Option<CloseReason>,
}

impl State {
    fn event(&self, event: ConnectionEvent) {
        let _ = self.events.try_send(event);
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl Connection {
    /// Verifies `codex_home`'s control socket for the current user, then
    /// connects and initializes.
    pub async fn connect(codex_home: &Path, options: ConnectOptions) -> Result<Self, Error> {
        let socket = socket::verify(codex_home)?;
        Self::connect_to(&socket, codex_home, options).await
    }

    /// Connects to a verified socket and initializes, then checks that the
    /// daemon serves `codex_home` (CP §3.5).
    pub async fn connect_to(
        socket: &TrustedSocket,
        codex_home: &Path,
        options: ConnectOptions,
    ) -> Result<Self, Error> {
        let stream = socket.connect().await?;
        let config = WebSocketConfig::default()
            .max_frame_size(Some(MAX_FRAME_BYTES))
            .max_message_size(Some(MAX_FRAME_BYTES));
        let upgrade =
            tokio_tungstenite::client_async_with_config(UPGRADE_URI, stream, Some(config));
        let (websocket, response) = tokio::time::timeout(options.handshake_timeout, upgrade)
            .await
            .map_err(|_| Error::Timeout("WebSocket upgrade"))?
            .map_err(|_| Error::Handshake)?;
        let max_outbound = response
            .headers()
            .get(MAX_FRAME_HEADER)
            .and_then(|value| value.to_str().ok()?.trim().parse::<usize>().ok())
            .map_or(MAX_FRAME_BYTES, |advertised| {
                advertised.min(MAX_FRAME_BYTES)
            });

        let (sink, stream) = websocket.split();
        Self::start(codex_home, options, max_outbound, |shared, outgoing| {
            tokio::spawn(write_loop(sink, outgoing, Arc::downgrade(&shared)));
            tokio::spawn(read_loop(stream, shared))
        })
        .await
    }

    /// Initializes over a private app-server's stdio (`codex app-server`
    /// with no `--listen`), which carries one JSON message per line: the
    /// transport calibration uses (CP §12.2). `codex_home` is the home the
    /// server was started with.
    pub async fn over_stdio<R, W>(
        reader: R,
        writer: W,
        codex_home: &Path,
        options: ConnectOptions,
    ) -> Result<Self, Error>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::start(codex_home, options, MAX_FRAME_BYTES, |shared, outgoing| {
            tokio::spawn(line_write_loop(writer, outgoing, Arc::downgrade(&shared)));
            tokio::spawn(line_read_loop(reader, shared))
        })
        .await
    }

    /// Starts the router on a transport `spawn` starts (its write loop, then
    /// its read loop, whose handle it returns), then initializes and checks
    /// that the server serves `codex_home` (CP §3.5).
    async fn start(
        codex_home: &Path,
        options: ConnectOptions,
        max_outbound: usize,
        spawn: impl FnOnce(Arc<Shared>, mpsc::UnboundedReceiver<Outgoing>) -> JoinHandle<()>,
    ) -> Result<Self, Error> {
        let (events_sender, events) = mpsc::channel(CONNECTION_EVENTS);
        let (outgoing, outgoing_receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                next_id: 1,
                pending: HashMap::new(),
                threads: HashMap::new(),
                starts_pending: 0,
                early: Vec::new(),
                events: events_sender,
                closed: None,
            }),
            outgoing,
        });
        let reader = spawn(Arc::clone(&shared), outgoing_receiver);
        let mut connection = Self {
            shared,
            info: ServerInfo {
                user_agent: String::new(),
                codex_home: codex_home.to_owned(),
                platform_family: String::new(),
                platform_os: String::new(),
            },
            max_outbound,
            events: Mutex::new(Some(ConnectionEvents { receiver: events })),
            reader,
        };

        let initialize = connection.call(Request::Initialize {
            version: options.client_version,
            opt_out: options.opt_out,
        });
        let reply = tokio::time::timeout(options.handshake_timeout, initialize)
            .await
            .map_err(|_| Error::Timeout("initialize request"))??;
        connection.info = serde_json::from_str(reply.result.get())
            .map_err(|error| Error::malformed("initialize", &error))?;
        let initialized = rpc::notification_frame(INITIALIZED)
            .map_err(|_| Error::Invalid("initialized doesn't serialize".into()))?;
        connection.send(initialized)?;

        let home = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        if home(&connection.info.codex_home) != home(codex_home) {
            return Err(Error::HomeMismatch);
        }
        Ok(connection)
    }

    /// `initialize`'s answer.
    pub fn info(&self) -> &ServerInfo {
        &self.info
    }

    /// The largest frame the client will send on this connection.
    pub fn max_outbound_frame(&self) -> usize {
        self.max_outbound
    }

    /// Why the connection closed, once it has.
    pub fn closed(&self) -> Option<CloseReason> {
        self.shared.lock().closed
    }

    /// The connection-wide events. The first call takes them. At most
    /// [`CONNECTION_EVENTS`] wait unread, from the start of the connection;
    /// new ones are dropped while that many wait.
    pub fn events(&self) -> Option<ConnectionEvents> {
        self.events
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }

    /// `account/read {refreshToken: false}`: the login's type and plan, or
    /// `None` without a login.
    pub async fn account(&self) -> Result<Option<AccountSummary>, Error> {
        let reply = self.call(Request::AccountRead).await?;
        AccountSummary::parse(&reply.result)
    }

    /// `modelProvider/list`.
    pub async fn model_providers(&self) -> Result<ProviderList, Error> {
        let reply = self.call(Request::ModelProviderList).await?;
        ProviderList::parse(&reply.result)
    }

    /// `thread/start`, with the thread's events routed from the moment the
    /// daemon answers. If the caller stops waiting first, or the answer
    /// names a thread but doesn't otherwise parse, the thread is released at
    /// once.
    pub async fn thread_start(
        &self,
        params: ThreadStart,
    ) -> Result<(ThreadStarted, ThreadEvents), Error> {
        let mut reply = self.call(Request::ThreadStart(Box::new(params))).await?;
        // Dropped on the error below, which releases the thread.
        let route = reply.route.take().ok_or(Error::Malformed {
            method: "thread/start",
            detail: "no thread id".into(),
        })?;
        let started = ThreadStarted::parse(&reply.result)?;
        Ok((started, route))
    }

    /// `thread/inject_items`: raw Responses items, appended to the thread's
    /// history. Refused before sending when the frame is over the limit.
    pub async fn inject_items(&self, thread_id: &ThreadId, items: Vec<Value>) -> Result<(), Error> {
        self.call(Request::InjectItems {
            thread_id: thread_id.clone(),
            items,
        })
        .await
        .map(drop)
    }

    /// `turn/start` with empty input. Returns the turn's id.
    ///
    /// If the caller stops waiting after the request went out, or the thread
    /// is released before the answer, the turn is interrupted as soon as the
    /// answer names it, so that nothing samples for nobody.
    pub async fn turn_start(&self, thread_id: &ThreadId) -> Result<TurnId, Error> {
        let reply = self
            .call(Request::TurnStart {
                thread_id: thread_id.clone(),
            })
            .await?;
        messages::turn_started(&reply.result)
    }

    /// `turn/interrupt`.
    pub async fn turn_interrupt(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
    ) -> Result<(), Error> {
        self.call(Request::TurnInterrupt {
            thread_id: thread_id.clone(),
            turn_id: turn_id.clone(),
        })
        .await
        .map(drop)
    }

    /// `thread/unsubscribe`. The thread's route closes first, so nothing more
    /// arrives on it, and the thread counts as released: dropping its
    /// [`ThreadEvents`] afterwards sends nothing.
    pub async fn thread_unsubscribe(
        &self,
        thread_id: &ThreadId,
    ) -> Result<UnsubscribeStatus, Error> {
        if let Some(thread) = self.shared.lock().threads.get_mut(thread_id) {
            thread.route = None;
            thread.turn = None;
        }
        let reply = self
            .call(Request::ThreadUnsubscribe {
                thread_id: thread_id.clone(),
            })
            .await?;
        messages::unsubscribed(&reply.result)
    }

    /// Answers an `item/tool/call` request.
    pub fn answer_tool_call(
        &self,
        request_id: &RequestId,
        answer: &ToolCallAnswer,
    ) -> Result<(), Error> {
        let frame = rpc::result_frame(request_id, answer)
            .map_err(|_| Error::Invalid("a tool answer doesn't serialize".into()))?;
        self.send(frame)
    }

    /// Closes the connection at once, as when the daemon stops answering
    /// (CP §8.2): [`Self::closed`] reports it from now on, every pending call
    /// fails, every route gets [`ThreadEvent::Closed`], and nothing more is
    /// sent but the close frame.
    pub fn close(&self) {
        self.shared.close(CloseReason::Dropped);
        let _ = self.shared.outgoing.send(Outgoing::Close);
    }

    fn send(&self, frame: String) -> Result<(), Error> {
        if let Some(reason) = self.shared.lock().closed {
            return Err(Error::Closed(reason));
        }
        if frame.len() > self.max_outbound {
            return Err(Error::FrameTooLarge {
                bytes: frame.len(),
                limit: self.max_outbound,
            });
        }
        self.shared
            .outgoing
            .send(Outgoing::Frame(frame))
            .map_err(|_| Error::Closed(CloseReason::Dropped))
    }

    async fn call(&self, request: Request) -> Result<Reply, Error> {
        let method = request.method();
        let thread = match &request {
            Request::TurnStart { thread_id } => Some(thread_id.clone()),
            _ => None,
        };
        let id = {
            let mut state = self.shared.lock();
            if let Some(reason) = state.closed {
                return Err(Error::Closed(reason));
            }
            let id = state.next_id;
            state.next_id += 1;
            id
        };
        let frame = request.frame(id)?;
        drop(request);
        if frame.len() > self.max_outbound {
            return Err(Error::FrameTooLarge {
                bytes: frame.len(),
                limit: self.max_outbound,
            });
        }
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.shared.lock();
            if let Some(reason) = state.closed {
                return Err(Error::Closed(reason));
            }
            state.pending.insert(
                id,
                Pending {
                    method,
                    thread,
                    reply: Some(sender),
                },
            );
            if method == "thread/start" {
                state.starts_pending += 1;
            }
        }
        let mut waiting = Waiting {
            shared: &self.shared,
            id,
            armed: true,
        };
        if self.shared.outgoing.send(Outgoing::Frame(frame)).is_err() {
            return Err(Error::Closed(CloseReason::Dropped));
        }
        let reply = receiver
            .await
            .unwrap_or(Err(Error::Closed(CloseReason::Dropped)));
        waiting.armed = false;
        reply
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.shared.outgoing.send(Outgoing::Close);
        self.reader.abort();
        self.shared.close(CloseReason::Dropped);
    }
}

/// Marks a request abandoned when its caller stops waiting. The entry stays
/// until the answer arrives, so the router still knows what it answers.
struct Waiting<'a> {
    shared: &'a Shared,
    id: i64,
    armed: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(pending) = self.shared.lock().pending.get_mut(&self.id) {
            pending.reply = None;
        }
    }
}

type Sink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>,
    Message,
>;
type Stream =
    futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>>;

/// Sends the frames in order. A failed send closes the connection, so that
/// every later call fails at once with the reason.
async fn write_loop(
    mut sink: Sink,
    mut outgoing: mpsc::UnboundedReceiver<Outgoing>,
    shared: Weak<Shared>,
) {
    while let Some(Outgoing::Frame(frame)) = outgoing.recv().await {
        if let Err(error) = sink.send(Message::text(frame)).await {
            if let Some(shared) = shared.upgrade() {
                shared.close(close_reason(&error));
            }
            return;
        }
    }
    let _ = sink.close().await;
}

async fn read_loop(mut stream: Stream, shared: Arc<Shared>) {
    let reason = loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => shared.dispatch(text.as_str()),
            Some(Ok(Message::Close(_))) | None => break CloseReason::Closed,
            Some(Ok(_)) => {}
            Some(Err(error)) => break close_reason(&error),
        }
    };
    shared.close(reason);
    let _ = shared.outgoing.send(Outgoing::Close);
}

/// The stdio transport's writes: each frame, then a newline.
async fn line_write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut outgoing: mpsc::UnboundedReceiver<Outgoing>,
    shared: Weak<Shared>,
) {
    while let Some(Outgoing::Frame(frame)) = outgoing.recv().await {
        let written = async {
            writer.write_all(frame.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await
        }
        .await;
        if let Err(error) = written {
            if let Some(shared) = shared.upgrade() {
                shared.close(CloseReason::Io(error.kind()));
            }
            return;
        }
    }
    let _ = writer.shutdown().await;
}

/// The stdio transport's reads: one message per line, at most
/// [`MAX_FRAME_BYTES`] each; a longer line closes the connection.
async fn line_read_loop<R: AsyncRead + Unpin>(reader: R, shared: Arc<Shared>) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let reason = loop {
        line.clear();
        let mut limited = (&mut reader).take(MAX_FRAME_BYTES as u64 + 1);
        match limited.read_until(b'\n', &mut line).await {
            Ok(0) => break CloseReason::Closed,
            Ok(_) if line.len() > MAX_FRAME_BYTES => break CloseReason::FrameTooLarge,
            Ok(_) => {
                if let Ok(text) = std::str::from_utf8(&line) {
                    let text = text.trim_end();
                    if !text.is_empty() {
                        shared.dispatch(text);
                    }
                }
            }
            Err(error) => break CloseReason::Io(error.kind()),
        }
    };
    shared.close(reason);
    let _ = shared.outgoing.send(Outgoing::Close);
}

fn close_reason(error: &tungstenite::Error) -> CloseReason {
    match error {
        tungstenite::Error::Capacity(_) => CloseReason::FrameTooLarge,
        tungstenite::Error::Io(error) => CloseReason::Io(error.kind()),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            CloseReason::Closed
        }
        _ => CloseReason::Protocol,
    }
}

impl Shared {
    fn dispatch(self: &Arc<Self>, text: &str) {
        match Inbound::parse(text) {
            Some(Inbound::Response { id, outcome }) => self.answer(id, outcome),
            Some(Inbound::Request { id, method, params }) => self.serve(id, &method, params),
            Some(Inbound::Notification { method, params }) => {
                match messages::notification(&method, params) {
                    Some(Routed::Thread(thread_id, note)) => self.route(thread_id, note),
                    Some(Routed::Connection(event)) => self.lock().event(event),
                    None => {}
                }
            }
            None => {}
        }
    }

    fn answer(self: &Arc<Self>, id: RequestId, outcome: Result<Option<&RawValue>, rpc::WireError>) {
        let RequestId::Integer(id) = id else {
            return;
        };
        let mut state = self.lock();
        let Some(pending) = state.pending.remove(&id) else {
            return;
        };
        let result = match outcome {
            Ok(result) => Ok(result.map_or_else(
                || RawValue::from_string("null".into()).expect("null is JSON"),
                RawValue::to_owned,
            )),
            Err(error) => Err(Error::rpc(pending.method, error.code, &error.message)),
        };
        match pending.method {
            "thread/start" => {
                state.starts_pending -= 1;
                self.thread_started(&mut state, pending.reply, result);
                if state.starts_pending == 0 {
                    state.early.clear();
                }
            }
            "turn/start" => self.turn_started(&mut state, pending.thread, pending.reply, result),
            _ => {
                if let Some(reply) = pending.reply {
                    let _ = reply.send(result.map(|result| Reply {
                        result,
                        route: None,
                    }));
                }
            }
        }
    }

    /// `thread/start`'s answer: the thread's route, handed to the caller, or
    /// released at once when nobody waits for it.
    fn thread_started(
        self: &Arc<Self>,
        state: &mut State,
        reply: Option<oneshot::Sender<Result<Reply, Error>>>,
        result: Result<Box<RawValue>, Error>,
    ) {
        let thread_id = result.as_deref().ok().and_then(ThreadStarted::thread_id);
        let Some(thread_id) = thread_id else {
            if let Some(reply) = reply {
                let _ = reply.send(result.map(|result| Reply {
                    result,
                    route: None,
                }));
            }
            return;
        };
        let (sender, receiver) = mpsc::unbounded_channel();
        for (event_thread, event) in std::mem::take(&mut state.early) {
            if event_thread == thread_id {
                let _ = sender.send(event);
            } else if state.starts_pending > 0 {
                state.early.push((event_thread, event));
            }
        }
        state.threads.insert(
            thread_id.clone(),
            Thread {
                route: Some(sender),
                turn: None,
            },
        );
        let Some(reply) = reply else {
            self.release_locked(state, &thread_id);
            return;
        };
        let route = ThreadEvents {
            thread_id: thread_id.clone(),
            receiver,
            shared: Arc::downgrade(self),
        };
        let result = result.map(|result| Reply {
            result,
            route: Some(route),
        });
        if let Err(Ok(mut lost)) = reply.send(result) {
            // The caller went away between the two locks. The route's own
            // release would take the lock this holds, so it releases here.
            if let Some(route) = lost.route.as_mut() {
                route.shared = Weak::new();
            }
            drop(lost);
            self.release_locked(state, &thread_id);
        }
    }

    /// `turn/start`'s answer. A turn whose caller stopped waiting, or whose
    /// thread is released, is interrupted: nobody would read it or stop it.
    fn turn_started(
        &self,
        state: &mut State,
        thread: Option<ThreadId>,
        reply: Option<oneshot::Sender<Result<Reply, Error>>>,
        result: Result<Box<RawValue>, Error>,
    ) {
        let turn = match (thread, &result) {
            (Some(thread_id), Ok(result)) => messages::turn_started(result)
                .ok()
                .map(|turn_id| (thread_id, turn_id)),
            _ => None,
        };
        let delivered = reply.is_some_and(|reply| {
            reply
                .send(result.map(|result| Reply {
                    result,
                    route: None,
                }))
                .is_ok()
        });
        let Some((thread_id, turn_id)) = turn else {
            return;
        };
        let listened = match state.threads.get_mut(&thread_id) {
            Some(thread) if thread.route.is_some() => {
                thread.turn = Some(turn_id.clone());
                true
            }
            _ => false,
        };
        if !delivered || !listened {
            self.fire(state, Request::TurnInterrupt { thread_id, turn_id });
        }
    }

    /// The daemon's requests (CP §15.2). Only a request that names one of
    /// this connection's threads is ever answered. Codex sends some requests
    /// to every connection, its token refresh among them, and takes the first
    /// answer from any of them, so an answer to anything else could beat the
    /// client that owns it; Codex times those out itself.
    fn serve(&self, id: RequestId, method: &str, params: Option<&RawValue>) {
        let label = || method.chars().take(80).collect::<String>();
        let (thread_id, turn_id) = messages::request_scope(params);
        let mut state = self.lock();
        let Some((thread_id, thread)) = thread_id
            .and_then(|thread_id| state.threads.get_mut(&thread_id).map(|t| (thread_id, t)))
        else {
            state.event(ConnectionEvent::Unanswered { method: label() });
            return;
        };
        if let Some(route) = &thread.route {
            if method != "item/tool/call" {
                if let Ok(frame) =
                    rpc::error_frame(&id, DECLINED, "Quip does not serve this request")
                {
                    let _ = self.outgoing.send(Outgoing::Frame(frame));
                }
                state.event(ConnectionEvent::Declined { method: label() });
                return;
            }
            if let Some((_, call)) = params.and_then(|params| messages::tool_call(id, params)) {
                if route.send(ThreadEvent::ToolCall(call)).is_ok() {
                    return;
                }
                thread.route = None;
            }
        }
        // Nobody can take it. Any answer, an error included, makes Codex hand
        // the model a result and sample again; an interrupt resolves the
        // request as a turn change, after which Codex sends nothing more.
        let interrupted = turn_id.is_some();
        if let Some(turn_id) = turn_id {
            self.fire(&mut state, Request::TurnInterrupt { thread_id, turn_id });
        }
        state.event(ConnectionEvent::Abandoned {
            method: label(),
            interrupted,
        });
    }

    fn route(&self, thread_id: ThreadId, note: ThreadNotification) {
        let mut state = self.lock();
        if let Some(thread) = state.threads.get_mut(&thread_id) {
            let Some(route) = &thread.route else {
                return;
            };
            match &note {
                ThreadNotification::TurnStarted { turn_id } => thread.turn = Some(turn_id.clone()),
                ThreadNotification::TurnCompleted { turn_id, .. }
                    if thread.turn.as_ref() == Some(turn_id) =>
                {
                    thread.turn = None;
                }
                _ => {}
            }
            if route.send(ThreadEvent::Notification(note)).is_err() {
                thread.route = None;
            }
            return;
        }
        if state.starts_pending > 0 && state.early.len() < EARLY_EVENTS {
            state
                .early
                .push((thread_id, ThreadEvent::Notification(note)));
        }
    }

    /// Releases a thread whose [`ThreadEvents`] was dropped.
    fn release(&self, thread_id: &ThreadId) {
        let mut state = self.lock();
        self.release_locked(&mut state, thread_id);
    }

    /// CP §14.1's release without waiting: interrupt the open turn, then
    /// unsubscribe. Nothing once the thread is released or the connection
    /// closed.
    fn release_locked(&self, state: &mut State, thread_id: &ThreadId) {
        if state.closed.is_some() {
            return;
        }
        let Some(thread) = state.threads.get_mut(thread_id) else {
            return;
        };
        if thread.route.take().is_none() {
            return;
        }
        if let Some(turn_id) = thread.turn.take() {
            self.fire(
                state,
                Request::TurnInterrupt {
                    thread_id: thread_id.clone(),
                    turn_id,
                },
            );
        }
        self.fire(
            state,
            Request::ThreadUnsubscribe {
                thread_id: thread_id.clone(),
            },
        );
    }

    /// Sends one of the router's own requests. Its answer is dropped.
    fn fire(&self, state: &mut State, request: Request) {
        if state.closed.is_some() {
            return;
        }
        let id = state.next_id;
        state.next_id += 1;
        let Ok(frame) = request.frame(id) else {
            return;
        };
        state.pending.insert(
            id,
            Pending {
                method: request.method(),
                thread: None,
                reply: None,
            },
        );
        let _ = self.outgoing.send(Outgoing::Frame(frame));
    }

    fn close(&self, reason: CloseReason) {
        let mut state = self.lock();
        if state.closed.is_some() {
            return;
        }
        state.closed = Some(reason);
        for (_, pending) in state.pending.drain() {
            if let Some(reply) = pending.reply {
                let _ = reply.send(Err(Error::Closed(reason)));
            }
        }
        for thread in state.threads.values_mut() {
            if let Some(route) = thread.route.take() {
                let _ = route.send(ThreadEvent::Closed(reason));
            }
            thread.turn = None;
        }
        state.early.clear();
        state.starts_pending = 0;
        state.event(ConnectionEvent::Closed(reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UPGRADE_PATH;
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[test]
    fn the_websocket_library_cant_log_frames() {
        // tokio-tungstenite logs frames, payload included, at trace level.
        assert!(log::STATIC_MAX_LEVEL <= log::LevelFilter::Debug);
    }

    /// A private app-server over stdio speaks one JSON message per line:
    /// `initialize` and its answer, `initialized`, then requests; a line
    /// over the frame limit closes the connection.
    #[tokio::test]
    async fn a_private_server_over_stdio_takes_one_message_per_line() {
        let home = tempfile::tempdir().unwrap();
        let (client_read, mut server_write) = tokio::io::duplex(1 << 16);
        let (server_read, client_write) = tokio::io::duplex(1 << 16);
        let served = home.path().to_owned();
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let initialize: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(initialize["method"], "initialize");
            assert!(initialize.get("jsonrpc").is_none());
            let reply = serde_json::json!({"id": initialize["id"], "result": {
                "userAgent": "codex_cli_rs/0.176.0 (Test; arm64) dumb",
                "codexHome": served, "platformFamily": "unix", "platformOs": "macos"}});
            server_write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            let initialized: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(initialized["method"], "initialized");
            // An oversized line ends the connection.
            let long = vec![b'x'; MAX_FRAME_BYTES + 2];
            server_write.write_all(&long).await.unwrap();
            server_write.write_all(b"\n").await.unwrap();
            (lines, server_write)
        });
        let connection = Connection::over_stdio(
            client_read,
            client_write,
            home.path(),
            ConnectOptions::new("0.1.0-test"),
        )
        .await
        .unwrap();
        assert_eq!(
            connection.info().codex_version().unwrap().to_string(),
            "0.176.0"
        );
        let _server = server.await.unwrap();
        for _ in 0..100 {
            if connection.closed().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(connection.closed(), Some(CloseReason::FrameTooLarge));
    }

    #[tokio::test]
    async fn a_failed_write_closes_the_connection() {
        let (client, peer) = tokio::net::UnixStream::pair().unwrap();
        let websocket =
            tokio_tungstenite::WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (sink, _stream) = websocket.split();
        let (events, mut connection_events) = mpsc::channel(CONNECTION_EVENTS);
        let (outgoing, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                next_id: 1,
                pending: HashMap::new(),
                threads: HashMap::new(),
                starts_pending: 0,
                early: Vec::new(),
                events,
                closed: None,
            }),
            outgoing,
        });
        drop(peer);
        let writer = tokio::spawn(write_loop(sink, receiver, Arc::downgrade(&shared)));
        shared.outgoing.send(Outgoing::Frame("{}".into())).unwrap();
        writer.await.unwrap();
        let reason = shared.lock().closed;
        assert!(matches!(reason, Some(CloseReason::Io(_))), "{reason:?}");
        assert_eq!(
            connection_events.try_recv().ok(),
            Some(ConnectionEvent::Closed(reason.unwrap()))
        );
    }

    #[test]
    fn the_upgrade_uri_has_only_the_root_path() {
        let uri: tungstenite::http::Uri = UPGRADE_URI.parse().unwrap();
        assert_eq!(uri.path(), UPGRADE_PATH);
        assert_eq!(uri.path(), "/");
        assert!(uri.query().is_none());
    }

    #[test]
    fn notifications_kept_are_not_opted_out() {
        let options = ConnectOptions::new("1");
        assert_eq!(options.opt_out.len(), OPTED_OUT_NOTIFICATIONS.len());
        for kept in [
            "turn/started",
            "turn/completed",
            "rawResponseItem/completed",
            "rawResponse/completed",
            "error",
            "thread/closed",
            "account/updated",
            "account/rateLimits/updated",
            "mcpServer/startupStatus/updated",
            "serverRequest/resolved",
        ] {
            assert!(
                !options.opt_out.iter().any(|method| method == kept),
                "{kept}"
            );
        }
    }
}
