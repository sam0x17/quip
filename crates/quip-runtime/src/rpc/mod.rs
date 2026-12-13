//! The session RPC: the upstream 1.8 `--mode rpc` protocol over stdin and stdout,
//! served by a client process against the daemon. `quip-rpc` version 1.
//!
//! [`serve_rpc`] binds one chat, writes `rpc_ready`, then answers one JSONL
//! command per input line. Every command runs in its own task, so a slow read
//! never holds up `ping` or `cancel`; responses are written as they finish,
//! each with the `id` its command carried. A read waits for the changes read
//! before it, so it describes the chat they bound and what they changed, and
//! is answered after them.
//!
//! - `input` frames stdin and bounds the bytes held by parsed records.
//! - `requests` keeps the commands in flight, their lanes and `cancel`, and
//!   the order of the commands that change the chat.
//! - `commands` holds the handlers.
//! - `pool` holds the daemon connections of the bound chat: the control
//!   connection, which anchors an ephemeral chat, and at most two general
//!   ones. `open` opens a chat on a control connection, at startup and when
//!   a command binds another chat, which gets a pool of its own.
//! - `hydrate` and `shape` read the daemon's records and give them the
//!   session RPC's message, entry and model shapes.
//! - `output` writes records to stdout with bounded queues.
//! - `events` streams the chat's journal events and live previews as event
//!   records.
//!
//! This build serves startup, the event stream, the read commands, `hello`,
//! `ping`, `cancel`, `subscribe`, `get_events`, the commands that bind
//! another chat, rename, delete or export it, those that change its model,
//! thinking level and context size, `compact`, `bash`, `abort_bash`,
//! extension commands through `prompt`, and turns: `prompt`, `steer`,
//! `follow_up`, `clear_queue`, `resume_run`, `abort`, `abort_retry` and saved
//! preferences when a settings writer is available. SIGINT aborts the
//! turn as `abort` does. Any other command fails with
//! `Unknown command: <type>`.

mod commands;
mod events;
mod hydrate;
mod input;
mod json_mode;
pub use json_mode::JsonStream;
mod open;
mod output;
mod pool;
mod requests;
mod shape;
#[cfg(test)]
mod test_daemon;

use crate::{Client, RuntimeError, RuntimePaths, chat_setup::PreparedSetup};
use commands::{Answer, Data};
use events::EventStream;
use hydrate::Hydrator;
use input::{Input, Line};
use open::{Opened, Target};
use output::{Output, OutputLimits};
use pool::Pool;
use quip_types::{
    ClientAction, ErrorCode, ServerResult, SessionId,
    rpc::{
        RPC_ANCHOR_KEEPALIVE, RPC_EVENT_QUEUE_BYTES, RPC_EVENT_QUEUE_RECORDS,
        RPC_GENERAL_IDLE_CLOSE, RPC_HANDSHAKE_TIMEOUT, RPC_LARGE_RESULT_PERMITS, RpcCapability,
        RpcCommandHeader, RpcError, RpcErrorCode, RpcEvent, RpcReady, RpcResponse, RpcSession,
    },
};
use requests::{Lane, Order, Requests, Slot};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader},
    sync::{Semaphore, mpsc},
    task::{JoinHandle, JoinSet},
};

/// The optional protocol features this build serves.
pub(crate) const SERVED_CAPABILITIES: &[RpcCapability] = &[
    RpcCapability::Cancel,
    RpcCapability::Subscribe,
    RpcCapability::GetEvents,
    RpcCapability::JournalEvents,
    RpcCapability::InlineImages,
];

/// One supported, validated live settings change.
#[derive(Clone, Copy, Debug)]
pub enum RpcSetting {
    AutoCompaction(bool),
    AutoRetry(bool),
    Steering(quip_types::QueueMode),
    FollowUp(quip_types::QueueMode),
}

/// The host's settings writer. Called off the async runtime on a blocking thread.
pub trait RpcSettings: std::fmt::Debug + Send + Sync {
    fn save(&self, edit: RpcSetting) -> Result<(), RpcError>;
}

/// What [`serve_rpc`] binds and how.
#[derive(Clone, Debug)]
pub struct RpcOptions {
    /// The embedding client opts in to edits of the user's saved settings.
    pub settings: Option<Arc<dyn RpcSettings>>,
    pub selection: RpcSelection,
    /// The tool and model flags, chat name and trust choice, resolved with
    /// [`crate::chat_setup::prepare`] before the call. Every chat the process
    /// binds gets the flags, as print mode gives them to its chat: a chat it
    /// creates is created with their tool selection, and an existing one
    /// has its saved selection replaced by theirs, or keeps it without tool
    /// flags, with a `Warning:` line on stderr for a saved selection they
    /// replace or the chat keeps. Only the chat it starts with gets the
    /// name. The trust choice ([`PreparedSetup::approve`]) also goes to
    /// every chat it binds, each time it binds it, a `switch_session` back
    /// to the same chat included, where the terminal applies it once per
    /// chat. Without a trust choice, notices go to stderr on each binding.
    pub setup: PreparedSetup,
    /// Where a new chat works, and where `Continue` looks.
    pub cwd: PathBuf,
    pub tuning: RpcTuning,
}

/// The chat [`serve_rpc`] binds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcSelection {
    /// A new chat, created before `rpc_ready`. An ephemeral one is not saved
    /// and lasts while the process holds it.
    New { ephemeral: bool },
    /// A saved chat by ID.
    Existing(SessionId),
    /// The most recently updated saved chat in the working directory, or a
    /// new saved chat there when it has none.
    Continue,
}

/// Timings and the event queue's size, which tests shorten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcTuning {
    /// How long a new connection's `Status` may take before the daemon
    /// counts as busy.
    pub handshake: Duration,
    /// How long one daemon request may take.
    pub request: Duration,
    /// How long the control connection may sit idle before a `Status`
    /// keeps it open. Under the daemon's 60-second idle limit.
    pub keepalive: Duration,
    /// How long an unused general connection is kept.
    pub general_idle: Duration,
    /// How long requests in flight may take to answer after stdin ends.
    pub drain: Duration,
    /// How many event records may wait for stdout, and how many bytes of
    /// them. The event stream reads no more events than fit.
    pub event_records: usize,
    pub event_bytes: usize,
}

impl Default for RpcTuning {
    fn default() -> Self {
        Self {
            handshake: RPC_HANDSHAKE_TIMEOUT,
            request: Duration::from_secs(30),
            keepalive: RPC_ANCHOR_KEEPALIVE,
            general_idle: RPC_GENERAL_IDLE_CLOSE,
            drain: Duration::from_secs(5),
            event_records: RPC_EVENT_QUEUE_RECORDS,
            event_bytes: RPC_EVENT_QUEUE_BYTES,
        }
    }
}

/// A signal the caller forwards to a running [`serve_rpc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcSignal {
    /// SIGINT: stop what `abort` stops, without waiting for the turn to
    /// pause, and keep serving. With nothing to stop, or a second SIGINT
    /// within two seconds, the process exits as interrupted.
    Interrupt,
    /// SIGTERM or SIGHUP: stop as at the end of stdin, then exit with
    /// `exit_code`. A second signal exits at once.
    Terminate { exit_code: u8 },
}

/// Why [`serve_rpc`] returned after a successful start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcExit {
    /// Stdin ended.
    InputClosed,
    /// The host stopped reading stdout.
    OutputClosed,
    Interrupted,
    Terminated {
        exit_code: u8,
    },
    /// The daemon came back speaking another protocol; `quip restart`
    /// replaces it.
    DaemonIncompatible,
}

impl RpcExit {
    /// The process exit code.
    pub fn code(self) -> u8 {
        match self {
            Self::InputClosed | Self::OutputClosed => 0,
            Self::Interrupted => 130,
            Self::Terminated { exit_code } => exit_code,
            Self::DaemonIncompatible => 3,
        }
    }
}

/// Why [`serve_rpc`] could not start. Nothing was written to stdout.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RpcStartError {
    /// No daemon answers on the socket.
    #[error("{0}")]
    DaemonUnavailable(String),
    /// The daemon accepted the connection but did not answer in time.
    #[error("{0}")]
    Busy(String),
    /// The daemon speaks another protocol; `quip restart` replaces it.
    #[error("{0}")]
    Incompatible(String),
    /// The chat to bind does not exist or is deleted.
    #[error("{0}")]
    NotFound(String),
    /// The chat cannot be bound by this process, as another process's
    /// ephemeral chat.
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    Failed(String),
}

impl From<RpcError> for RpcStartError {
    fn from(error: RpcError) -> Self {
        match error.code {
            RpcErrorCode::DaemonUnavailable => Self::DaemonUnavailable(error.message),
            RpcErrorCode::Busy | RpcErrorCode::DaemonTimeout => Self::Busy(error.message),
            RpcErrorCode::DaemonIncompatible => Self::Incompatible(error.message),
            RpcErrorCode::NotFound => Self::NotFound(error.message),
            RpcErrorCode::Unsupported => Self::Unsupported(error.message),
            _ => Self::Failed(error.message),
        }
    }
}

/// What every command's task shares.
pub(crate) struct Shared {
    bound: Mutex<Bound>,
    pub requests: Arc<Requests>,
    /// The order of the mutation lane.
    pub order: Arc<Order>,
    pub output: Output,
    /// Permits for the commands whose results can be large.
    pub large: Arc<Semaphore>,
    pub hydrator: Hydrator,
    pub events: EventStream,
    /// The capabilities `hello` accepted.
    pub capabilities: Mutex<Vec<RpcCapability>>,
    pub tuning: RpcTuning,
    pub context: Context,
    /// The compactions this process runs.
    pub jobs: commands::Jobs,
    /// The turns this process starts, which `abort` waits for.
    pub turns: commands::Turns,
    /// The bound chat's extension commands, as last listed.
    pub command_list: commands::CommandList,
    /// The generation of the newest binding.
    generation: AtomicU64,
}

/// What the commands that open chats need from the start.
pub(crate) struct Context {
    pub settings: Option<Arc<dyn RpcSettings>>,
    pub paths: RuntimePaths,
    /// The model flags, which every chat the process binds gets.
    pub setup: PreparedSetup,
    /// The process's working directory: where relative paths start and
    /// `new_session` creates chats.
    pub cwd: PathBuf,
    /// The process started with an ephemeral chat, so `new_session` creates
    /// ephemeral chats.
    pub ephemeral: bool,
}

/// The bound chat's connections and the task that keeps them open.
struct Bound {
    pool: Arc<Pool>,
    keepalive: JoinHandle<()>,
}

impl Drop for Bound {
    fn drop(&mut self) {
        self.keepalive.abort();
    }
}

impl Shared {
    /// Shares `pool`, the bound chat's connections, and starts their
    /// keepalive.
    pub fn new(
        pool: Arc<Pool>,
        output: Output,
        events: EventStream,
        tuning: RpcTuning,
        context: Context,
    ) -> Self {
        let generation = AtomicU64::new(pool.binding.generation);
        Self {
            bound: Mutex::new(Bound {
                keepalive: pool.keep_alive(),
                pool,
            }),
            requests: Arc::default(),
            order: Arc::default(),
            output,
            large: Arc::new(Semaphore::new(RPC_LARGE_RESULT_PERMITS)),
            hydrator: Hydrator::default(),
            events,
            capabilities: Mutex::new(Vec::new()),
            tuning,
            context,
            jobs: commands::Jobs::default(),
            turns: commands::Turns::default(),
            command_list: commands::CommandList::default(),
            generation,
        }
    }

    /// The bound chat's connections. A command takes them once and finishes
    /// on them, even when another chat is bound meanwhile.
    pub fn pool(&self) -> Arc<Pool> {
        self.bound.lock().expect("binding lock").pool.clone()
    }

    /// The generation the next binding takes.
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Binds the chat `opened` reaches through `control`: commands read
    /// after this use its connections, and the event stream streams it from
    /// its head. The last chat's connections close once the commands that
    /// took them finish, which ends an ephemeral chat no one else holds.
    pub async fn bind(&self, control: Client, opened: Opened) -> Result<(), RpcError> {
        let Opened { session, binding } = opened;
        let ephemeral = binding.ephemeral_chat();
        let pool = Pool::new(self.context.paths.clone(), self.tuning, binding, control);
        let bound = Bound {
            keepalive: pool.keep_alive(),
            pool: pool.clone(),
        };
        drop(std::mem::replace(
            &mut *self.bound.lock().expect("binding lock"),
            bound,
        ));
        self.events
            .bind(pool, RpcSession::new(&session, ephemeral))
            .await
    }
}

/// A daemon failure as an RPC error.
pub(crate) fn daemon_error(error: RuntimeError) -> RpcError {
    match error {
        RuntimeError::Remote(error) if error.code == ErrorCode::VersionMismatch => incompatible(),
        RuntimeError::Remote(error) => error.into(),
        RuntimeError::Json(_) => incompatible(),
        RuntimeError::Io(error) => RpcError::new(
            RpcErrorCode::DaemonUnavailable,
            format!("the quip daemon is unavailable: {error}"),
        ),
        RuntimeError::WorkerStopped | RuntimeError::ForeignPeer => RpcError::new(
            RpcErrorCode::DaemonUnavailable,
            format!("the quip daemon is unavailable: {error}"),
        ),
        // The message names the offline rebind command.
        RuntimeError::BindingMismatch(_) => {
            RpcError::new(RpcErrorCode::DaemonUnavailable, error.to_string())
        }
        RuntimeError::MissingStoredDirectory { .. } => {
            RpcError::new(RpcErrorCode::Conflict, error.to_string())
        }
        RuntimeError::FrameTooLarge | RuntimeError::State(_) => {
            RpcError::new(RpcErrorCode::Internal, error.to_string())
        }
    }
}

pub(crate) fn incompatible() -> RpcError {
    RpcError::new(
        RpcErrorCode::DaemonIncompatible,
        "the quip daemon does not match this client; run `quip restart`",
    )
}

pub(crate) fn session_unavailable() -> RpcError {
    RpcError::new(
        RpcErrorCode::SessionUnavailable,
        "The ephemeral chat this process was bound to is gone",
    )
}

/// A daemon answer of the wrong kind.
pub(crate) fn unexpected(what: &str) -> RpcError {
    RpcError::new(
        RpcErrorCode::Internal,
        format!("expected a {what} answer from the quip daemon"),
    )
}

/// Serves the session RPC until stdin ends, stdout fails or a signal stops
/// it.
///
/// Startup checks the daemon, binds the chat `options` select (creating a new
/// one first) and gives it the model flags. Only then is anything written:
/// `rpc_ready`, then one response per command. A failed start writes nothing
/// and returns the reason.
pub async fn serve_rpc(
    paths: &RuntimePaths,
    options: RpcOptions,
    stdin: impl AsyncRead + Unpin + Send,
    stdout: impl AsyncWrite + Unpin + Send + 'static,
    mut signals: mpsc::Receiver<RpcSignal>,
) -> Result<RpcExit, RpcStartError> {
    let RpcOptions {
        settings,
        selection,
        setup,
        cwd,
        tuning,
    } = options;
    let (mut control, daemon_pid) = pool::handshake(paths, tuning.handshake).await?;
    let ephemeral_start = matches!(selection, RpcSelection::New { ephemeral: true });
    let opened = tokio::time::timeout(
        tuning.request,
        start(
            &mut control,
            paths,
            selection,
            &setup,
            cwd.clone(),
            daemon_pid,
        ),
    )
    .await
    .map_err(|_| {
        RpcStartError::Busy(
            "the quip daemon did not answer in time while the chat was opened".into(),
        )
    })??;
    let Opened { session, binding } = opened;
    let cursor = binding.cursor();
    let ephemeral = binding.ephemeral_chat();
    let ready = RpcEvent::RpcReady(Box::new(RpcReady::new(
        env!("CARGO_PKG_VERSION"),
        RpcSession::new(&session, ephemeral),
        cursor,
        SERVED_CAPABILITIES,
    )));
    let first = serde_json::to_vec(&ready).expect("rpc_ready serializes");
    let pool = Pool::new(paths.clone(), tuning, binding, control);
    let limits = OutputLimits {
        event_records: tuning.event_records,
        event_bytes: tuning.event_bytes,
        ..OutputLimits::default()
    };
    let (output, writer) = Output::start(stdout, first, limits, cursor);
    let (events, pump) = EventStream::start(pool.clone(), output.clone(), tuning, cursor);
    let context = Context {
        settings,
        paths: paths.clone(),
        setup,
        cwd,
        ephemeral: ephemeral_start,
    };
    let shared = Arc::new(Shared::new(pool, output, events, tuning, context));
    let input = Input::new(BufReader::new(stdin));
    let (exit, flush) = serve(&shared, input, &mut signals).await;
    // The pump holds the output and a daemon connection; it stops first, so
    // the writer can finish and the connections close.
    pump.abort();
    let _ = pump.await;
    // Requests still running were stopped with their tasks; dropping the
    // last handle stops the keepalive and closes the daemon connections,
    // which ends an ephemeral chat.
    drop(shared);
    if flush {
        writer.finish(tuning.drain).await;
    } else {
        writer.abort();
    }
    Ok(exit)
}

/// Checks that the daemon serves `WaitEvents`, then opens the chat on the
/// control connection, gives it the setup and reads its journal head.
async fn start(
    control: &mut Client,
    paths: &RuntimePaths,
    selection: RpcSelection,
    setup: &PreparedSetup,
    cwd: PathBuf,
    daemon_pid: u32,
) -> Result<Opened, RpcStartError> {
    // A missing directory for a new or continued chat is the caller's error,
    // not the daemon's.
    if !matches!(selection, RpcSelection::Existing(_)) {
        std::fs::metadata(&cwd).map_err(|error| {
            RpcStartError::Failed(format!("working directory {}: {error}", cwd.display()))
        })?;
    }
    probe(control).await?;
    let target = match selection {
        RpcSelection::New { ephemeral } => Target::New { ephemeral, cwd },
        RpcSelection::Existing(session_id) => Target::Existing(session_id),
        RpcSelection::Continue => Target::Continue { cwd },
    };
    Ok(open::open(control, paths, target, setup, true, daemon_pid, 0).await?)
}

/// Asks for the heads of a chat that does not exist: a daemon that serves
/// `WaitEvents` answers that the chat is not found, and an older one that it
/// does not know the request.
async fn probe(control: &mut Client) -> Result<(), RpcError> {
    let probe = ClientAction::WaitEvents {
        session_id: SessionId::new(),
        after: 0,
        limit: 0,
        preview: None,
        wait_ms: 0,
    };
    match control.request(probe).await {
        Ok(ServerResult::EventWait(_)) => Ok(()),
        Err(RuntimeError::Remote(error)) if error.code == ErrorCode::NotFound => Ok(()),
        Ok(_) | Err(RuntimeError::Remote(_)) => Err(incompatible()),
        Err(error) => Err(daemon_error(error)),
    }
}

/// How soon a second SIGINT exits, whatever the first stopped.
const SECOND_INTERRUPT: Duration = Duration::from_secs(2);

/// What a signal does while commands are read.
enum Signalled {
    /// SIGINT: abort the turn and keep serving, or exit.
    Interrupt,
    /// SIGTERM or SIGHUP: stop reading and let the requests in flight answer.
    Stop(RpcExit),
}

/// Reads a signal, or notes that no signal can come.
fn first_signal(signal: Option<RpcSignal>, signalled: &mut bool) -> Option<Signalled> {
    match signal {
        Some(RpcSignal::Interrupt) => Some(Signalled::Interrupt),
        Some(RpcSignal::Terminate { exit_code }) => {
            Some(Signalled::Stop(RpcExit::Terminated { exit_code }))
        }
        None => {
            *signalled = false;
            None
        }
    }
}

/// SIGINTs: each stops what `abort` stops in a task of its own, which
/// tells whether it stopped anything. A second one soon after exits.
#[derive(Default)]
struct Interrupts {
    tasks: JoinSet<bool>,
    last: Option<std::time::Instant>,
}

impl Interrupts {
    /// Starts stopping the turn, or returns the exit for a second SIGINT.
    fn interrupt(&mut self, shared: &Arc<Shared>) -> Option<(RpcExit, bool)> {
        if self
            .last
            .is_some_and(|last| last.elapsed() < SECOND_INTERRUPT)
        {
            return Some((RpcExit::Interrupted, false));
        }
        self.last = Some(std::time::Instant::now());
        // It stops the turn input read so far.
        let before = shared.requests.next_seq();
        let shared = shared.clone();
        self.tasks.spawn(async move {
            // A stop that fails, as with the daemon gone, stops nothing.
            commands::stop(&shared, before)
                .await
                .is_ok_and(|stopped| stopped.any)
        });
        None
    }

    /// Resolves when a stop ends with nothing stopped, which exits. Pending
    /// while no stop is running.
    async fn idle(&mut self) -> (RpcExit, bool) {
        loop {
            match self.tasks.join_next().await {
                Some(Ok(true)) => {}
                Some(_) => return (RpcExit::Interrupted, false),
                None => std::future::pending::<()>().await,
            }
        }
    }
}

/// Reads commands until stdin ends, stdout fails or a signal stops the
/// process, then gives the commands in flight [`RpcTuning::drain`] to
/// answer. Returns why it stopped and whether to flush what is queued.
async fn serve(
    shared: &Arc<Shared>,
    mut input: Input<impl AsyncBufRead + Unpin + Send>,
    signals: &mut mpsc::Receiver<RpcSignal>,
) -> (RpcExit, bool) {
    let mut tasks = JoinSet::new();
    let mut interrupts = Interrupts::default();
    let mut signalled = true;
    let stop = 'read: loop {
        let line = tokio::select! {
            biased;
            signal = signals.recv(), if signalled => match first_signal(signal, &mut signalled) {
                Some(Signalled::Interrupt) => match interrupts.interrupt(shared) {
                    Some(exit) => return exit,
                    None => continue,
                },
                Some(Signalled::Stop(exit)) => break exit,
                None => continue,
            },
            exit = interrupts.idle() => return exit,
            () = shared.output.closed() => return (RpcExit::OutputClosed, false),
            () = shared.events.failed() => return (RpcExit::DaemonIncompatible, true),
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
            line = input.next() => match line {
                Ok(Some(line)) => line,
                // A read error ends stdin as its end does.
                Ok(None) | Err(_) => break RpcExit::InputClosed,
            },
        };
        // A line that cannot run waits here for room for its failure, so
        // stdin is not read meanwhile, but a signal or a closed stdout still
        // stops the process.
        let accepting = accept(shared, line);
        tokio::pin!(accepting);
        loop {
            tokio::select! {
                biased;
                signal = signals.recv(), if signalled => match first_signal(signal, &mut signalled) {
                    Some(Signalled::Interrupt) => {
                        if let Some(exit) = interrupts.interrupt(shared) {
                            return exit;
                        }
                    }
                    Some(Signalled::Stop(exit)) => break 'read exit,
                    None => {}
                },
                exit = interrupts.idle() => return exit,
                () = shared.output.closed() => return (RpcExit::OutputClosed, false),
                () = shared.events.failed() => return (RpcExit::DaemonIncompatible, true),
                task = &mut accepting => {
                    if let Some(task) = task {
                        tasks.spawn(task);
                    }
                    break;
                }
            }
        }
    };
    let drain = async { while tasks.join_next().await.is_some() {} };
    tokio::select! {
        biased;
        // A second signal exits at once.
        Some(signal) = signals.recv(), if signalled => match signal {
            RpcSignal::Interrupt => (RpcExit::Interrupted, false),
            RpcSignal::Terminate { .. } => (stop, false),
        },
        () = shared.output.closed() => (RpcExit::OutputClosed, false),
        () = shared.events.failed() => (RpcExit::DaemonIncompatible, true),
        _ = tokio::time::timeout(shared.tuning.drain, drain) => (stop, true),
    }
}

/// Answers a line that cannot run, or returns the task that runs it.
async fn accept(
    shared: &Arc<Shared>,
    line: Line,
) -> Option<impl Future<Output = ()> + Send + 'static> {
    let (text, permit) = match line {
        Line::TooLarge { bytes } => {
            let response = RpcResponse::parse_failure(
                RpcErrorCode::TooLarge,
                format!(
                    "the line is {bytes} bytes, more than the {} MiB limit",
                    quip_types::rpc::MAX_RPC_INPUT_RECORD_BYTES / (1024 * 1024)
                ),
            );
            shared.output.respond(response, None).await;
            return None;
        }
        Line::Record { text, permit } => (text, permit),
    };
    let record: Value = match serde_json::from_str(&text) {
        Ok(record) => record,
        Err(error) => {
            let response = RpcResponse::parse_failure(RpcErrorCode::ParseError, error);
            shared.output.respond(response, None).await;
            return None;
        }
    };
    drop(text);
    // Upstream reads dialog answers on the same stream and never answers them.
    if record.get("type").and_then(Value::as_str) == Some("extension_ui_response") {
        return None;
    }
    let header = match RpcCommandHeader::read(&record) {
        Ok(header) => header,
        Err(error) => {
            shared.output.respond(error.into_response(), None).await;
            return None;
        }
    };
    let RpcCommandHeader { id, command } = header;
    let Some(lane) = commands::lane(&command) else {
        let error = RpcError::unknown_command(&command);
        let response = RpcResponse::failure(id, Some(command), error);
        shared.output.respond(response, None).await;
        return None;
    };
    // Turn input is what `abort` cancels before it is sent.
    let admitted = match command.as_str() {
        "prompt" | "steer" | "follow_up" | "resume_run" => {
            shared.requests.admit_turn(id.as_deref(), lane)
        }
        _ => shared.requests.admit(id.as_deref(), lane),
    };
    let ticket = match admitted {
        Ok(ticket) => ticket,
        Err(error) => {
            let response = RpcResponse::failure(id, Some(command), error);
            shared.output.respond(response, None).await;
            return None;
        }
    };
    // A change takes its place in the order as it is read, and keeps it
    // until its response is queued, so changes are answered in order too. A
    // read waits for the changes read before it: it runs on the chat they
    // bound, sees what they changed and is answered after them.
    // A background job holds its place only until it has started.
    let mut slot = match lane {
        Lane::Mutation | Lane::Job | Lane::Background => Slot::take(&shared.order),
        Lane::Control | Lane::Read | Lane::Large => Slot::empty(),
    };
    let behind = matches!(lane, Lane::Read | Lane::Large).then(|| shared.order.behind());
    let shared = shared.clone();
    Some(async move {
        let work = async {
            slot.ready().await;
            if let Some(behind) = &behind {
                behind.ready().await;
            }
            // An export waits only for the changes read before it.
            if lane == Lane::Job {
                slot.leave();
            }
            let _large = match lane {
                Lane::Large | Lane::Job => Some(
                    shared
                        .large
                        .clone()
                        .acquire_owned()
                        .await
                        .expect("the large-result semaphore is never closed"),
                ),
                Lane::Control | Lane::Read | Lane::Mutation | Lane::Background => None,
            };
            let request = commands::Request {
                ticket: &ticket,
                id: id.as_deref(),
                command: &command,
            };
            commands::run(&shared, request, &mut slot, record).await
        };
        let outcome = tokio::select! {
            biased;
            () = ticket.stopped() => Err(requests::cancelled()),
            outcome = work => outcome,
        };
        let outcome = if ticket.finish() {
            outcome
        } else {
            Err(requests::cancelled())
        };
        let (response, raw, through) = match outcome {
            Ok(Answer {
                data,
                receipt,
                through,
            }) => {
                let (mut response, raw) = match data {
                    Data::None => (RpcResponse::success(id, command, None), None),
                    Data::Value(data) => (RpcResponse::success(id, command, Some(data)), None),
                    Data::Raw(data) => (RpcResponse::success(id, command, None), Some(data)),
                };
                if let Some(receipt) = receipt {
                    response = response.with_receipt(
                        receipt.command_id,
                        receipt.first_event,
                        receipt.last_event,
                    );
                }
                (response, raw, through)
            }
            Err(error) => (RpcResponse::failure(id, Some(command), error), None, None),
        };
        shared.output.respond_after(response, raw, through).await;
        drop(slot);
        // The record keeps its share of the stdin budget until its response
        // is queued, so a host that stops reading stops the reading of stdin
        // whatever it sends, and the ID stays in flight until then, so a
        // reused ID cannot overtake it.
        drop(permit);
        drop(ticket);
    })
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
