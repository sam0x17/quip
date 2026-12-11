//! The session RPC: Pi 1.8's `--mode rpc` protocol over stdin and stdout,
//! served by a client process against the daemon. `quip-rpc` version 1.
//!
//! [`serve_rpc`] binds one chat, writes `rpc_ready`, then answers one JSONL
//! command per input line. Every command runs in its own task, so a slow read
//! never holds up `ping` or `cancel`; responses are written as they finish,
//! each with the `id` its command carried.
//!
//! - `input` frames stdin and bounds the bytes held by parsed records.
//! - `requests` keeps the commands in flight, their lanes and `cancel`.
//! - `commands` holds the handlers.
//! - `pool` holds the daemon connections: the control connection, which
//!   anchors an ephemeral chat, and at most two general ones.
//! - `hydrate` and `shape` read the daemon's records and give them the
//!   session RPC's message, entry and model shapes.
//! - `output` writes records to stdout with bounded queues.
//! - `events` streams the chat's journal events and live previews as event
//!   records.
//!
//! This build serves startup, the event stream, the read commands, `hello`,
//! `ping`, `cancel`, `subscribe` and `get_events`. Any other command fails
//! with `Unknown command: <type>`.

mod commands;
mod events;
mod hydrate;
mod input;
mod output;
mod pool;
mod requests;
mod shape;
#[cfg(test)]
mod test_daemon;

use crate::{
    Client, EnvironmentStore, RuntimeError, RuntimePaths, SessionCreation,
    chat_setup::{self, PreparedSetup},
    turn,
};
use commands::Data;
use events::EventStream;
use hydrate::Hydrator;
use input::{Input, Line};
use output::{Output, OutputLimits};
use pool::{Binding, Pool};
use quip_types::{
    ClientAction, CommandResult, ErrorCode, EventSequence, ServerResult, Session, SessionId,
    rpc::{
        RPC_ANCHOR_KEEPALIVE, RPC_EVENT_QUEUE_BYTES, RPC_EVENT_QUEUE_RECORDS,
        RPC_GENERAL_IDLE_CLOSE, RPC_HANDSHAKE_TIMEOUT, RPC_LARGE_RESULT_PERMITS, RpcCapability,
        RpcCommandHeader, RpcError, RpcErrorCode, RpcEvent, RpcReady, RpcResponse, RpcSession,
    },
};
use requests::{Lane, Requests};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader},
    sync::{Semaphore, mpsc},
    task::JoinSet,
};

/// The optional protocol features this build serves.
pub(crate) const SERVED_CAPABILITIES: &[RpcCapability] = &[
    RpcCapability::Cancel,
    RpcCapability::Subscribe,
    RpcCapability::GetEvents,
    RpcCapability::JournalEvents,
    RpcCapability::InlineImages,
];

/// What [`serve_rpc`] binds and how.
#[derive(Clone, Debug)]
pub struct RpcOptions {
    pub selection: RpcSelection,
    /// The model flags and chat name, resolved with [`chat_setup::prepare`]
    /// before the call. The chat the process binds gets them, as print mode
    /// gives them to its chat.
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
    /// The most recently updated saved chat in the working directory.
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
    /// SIGINT. This build has no turn to abort, so it detaches.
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
    pub pool: Arc<Pool>,
    pub requests: Arc<Requests>,
    pub output: Output,
    /// Permits for the commands whose results can be large.
    pub large: Arc<Semaphore>,
    pub hydrator: Hydrator,
    pub events: EventStream,
    /// The capabilities `hello` accepted.
    pub capabilities: Mutex<Vec<RpcCapability>>,
    pub tuning: RpcTuning,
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
        selection,
        setup,
        cwd,
        tuning,
    } = options;
    let (mut control, daemon_pid) = pool::handshake(paths, tuning.handshake).await?;
    let started = tokio::time::timeout(
        tuning.request,
        start(&mut control, paths, selection, &setup, cwd, daemon_pid),
    )
    .await
    .map_err(|_| {
        RpcStartError::Busy(
            "the quip daemon did not answer in time while the chat was opened".into(),
        )
    })??;
    let Started {
        session,
        binding,
        cursor,
    } = started;
    let ephemeral = binding.ephemeral_chat();
    let ready = RpcEvent::RpcReady(Box::new(RpcReady::new(
        env!("CARGO_PKG_VERSION"),
        RpcSession::new(&session, ephemeral),
        cursor,
        SERVED_CAPABILITIES,
    )));
    let first = serde_json::to_vec(&ready).expect("rpc_ready serializes");
    let pool = Pool::new(paths.clone(), tuning, binding, control);
    let keepalive = pool.keep_alive();
    let limits = OutputLimits {
        event_records: tuning.event_records,
        event_bytes: tuning.event_bytes,
        ..OutputLimits::default()
    };
    let (output, writer) = Output::start(stdout, first, limits, cursor);
    let (events, pump) = EventStream::start(pool.clone(), output.clone(), tuning, cursor);
    let shared = Arc::new(Shared {
        pool,
        requests: Arc::default(),
        output,
        large: Arc::new(Semaphore::new(RPC_LARGE_RESULT_PERMITS)),
        hydrator: Hydrator::default(),
        events,
        capabilities: Mutex::new(Vec::new()),
        tuning,
    });
    let input = Input::new(BufReader::new(stdin));
    let (exit, flush) = serve(&shared, input, &mut signals).await;
    // The pump holds the output and a daemon connection; it stops first, so
    // the writer can finish and the connections close.
    pump.abort();
    let _ = pump.await;
    keepalive.abort();
    // Requests still running were stopped with their tasks; dropping the
    // last handle closes the daemon connections, which ends an ephemeral
    // chat.
    drop(shared);
    if flush {
        writer.finish(tuning.drain).await;
    } else {
        writer.abort();
    }
    Ok(exit)
}

struct Started {
    session: Session,
    binding: Binding,
    cursor: EventSequence,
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
) -> Result<Started, RpcStartError> {
    // A missing directory for a new or continued chat is the caller's error,
    // not the daemon's.
    if !matches!(selection, RpcSelection::Existing(_)) {
        std::fs::metadata(&cwd).map_err(|error| {
            RpcStartError::Failed(format!("working directory {}: {error}", cwd.display()))
        })?;
    }
    probe(control).await?;
    let (session, open) = match selection {
        RpcSelection::New { ephemeral } => {
            let open = EnvironmentStore::create_session_with(
                &paths.state,
                &cwd,
                ephemeral,
                SessionCreation {
                    id: None,
                    name: setup.name.clone().unwrap_or_default(),
                },
            )
            .map_err(|error| RpcStartError::Failed(error.to_string()))?;
            let ServerResult::Command(outcome) =
                control.request(open.clone()).await.map_err(daemon_error)?
            else {
                return Err(unexpected("chat creation").into());
            };
            let CommandResult::Session(session) = outcome.result else {
                return Err(unexpected("chat creation").into());
            };
            let created = session.clone();
            (session, ephemeral.then_some((open, created)))
        }
        RpcSelection::Existing(session_id) => {
            let (session, ephemeral) = turn::bind_session(control, session_id)
                .await
                .map_err(daemon_error)?;
            if ephemeral {
                return Err(RpcStartError::Unsupported(format!(
                    "chat {session_id} is another process's ephemeral chat, which only that process can use"
                )));
            }
            (session, None)
        }
        // Pi's `--continue` starts a new session in a directory without
        // one; this start fails instead, as print mode's does.
        RpcSelection::Continue => {
            let session = turn::newest_chat(control, &cwd)
                .await
                .map_err(daemon_error)?
                .ok_or_else(|| {
                    RpcStartError::NotFound(
                        "no previous chat exists for this working directory".into(),
                    )
                })?;
            (session, None)
        }
    };
    let session_id = session.id;
    chat_setup::apply(control, session_id, setup, true)
        .await
        .map_err(daemon_error)?;
    let ServerResult::Session(session) = control
        .request(ClientAction::GetSession { session_id })
        .await
        .map_err(daemon_error)?
    else {
        return Err(unexpected("chat").into());
    };
    let cursor = session_head(control, session_id).await?;
    let binding = match open {
        Some((open, created)) => Binding::ephemeral(&created, open, daemon_pid, cursor),
        None => Binding::saved(session_id, daemon_pid, cursor),
    };
    Ok(Started {
        session,
        binding,
        cursor,
    })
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

async fn session_head(
    control: &mut Client,
    session_id: SessionId,
) -> Result<EventSequence, RpcError> {
    let heads = ClientAction::WaitEvents {
        session_id,
        after: 0,
        limit: 0,
        preview: None,
        wait_ms: 0,
    };
    match control.request(heads).await.map_err(daemon_error)? {
        ServerResult::EventWait(wait) => Ok(wait.session_head),
        _ => Err(incompatible()),
    }
}

/// What the first signal does.
enum Signalled {
    /// SIGINT: exit at once.
    Exit(RpcExit),
    /// SIGTERM or SIGHUP: stop reading and let the requests in flight answer.
    Stop(RpcExit),
}

/// Reads the first signal, or notes that no signal can come.
fn first_signal(signal: Option<RpcSignal>, signalled: &mut bool) -> Option<Signalled> {
    match signal {
        Some(RpcSignal::Interrupt) => Some(Signalled::Exit(RpcExit::Interrupted)),
        Some(RpcSignal::Terminate { exit_code }) => {
            Some(Signalled::Stop(RpcExit::Terminated { exit_code }))
        }
        None => {
            *signalled = false;
            None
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
    let mut signalled = true;
    let stop = 'read: loop {
        let line = tokio::select! {
            biased;
            signal = signals.recv(), if signalled => match first_signal(signal, &mut signalled) {
                Some(Signalled::Exit(exit)) => return (exit, false),
                Some(Signalled::Stop(exit)) => break exit,
                None => continue,
            },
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
                    Some(Signalled::Exit(exit)) => return (exit, false),
                    Some(Signalled::Stop(exit)) => break 'read exit,
                    None => {}
                },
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
    // Pi reads dialog answers on the same stream and never answers them.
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
    let ticket = match shared.requests.admit(id.as_deref(), lane) {
        Ok(ticket) => ticket,
        Err(error) => {
            let response = RpcResponse::failure(id, Some(command), error);
            shared.output.respond(response, None).await;
            return None;
        }
    };
    let shared = shared.clone();
    Some(async move {
        let work = async {
            let _large = match lane {
                Lane::Large => Some(
                    shared
                        .large
                        .clone()
                        .acquire_owned()
                        .await
                        .expect("the large-result semaphore is never closed"),
                ),
                Lane::Control | Lane::Read => None,
            };
            commands::run(&shared, &command, record).await
        };
        let outcome = tokio::select! {
            biased;
            () = ticket.cancelled() => Err(requests::cancelled()),
            outcome = work => outcome,
        };
        let outcome = if ticket.finish() {
            outcome
        } else {
            Err(requests::cancelled())
        };
        let (response, raw) = match outcome {
            Ok(Data::None) => (RpcResponse::success(id, command, None), None),
            Ok(Data::Value(data)) => (RpcResponse::success(id, command, Some(data)), None),
            Ok(Data::Raw(data)) => (RpcResponse::success(id, command, None), Some(data)),
            Err(error) => (RpcResponse::failure(id, Some(command), error), None),
        };
        shared.output.respond(response, raw).await;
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
