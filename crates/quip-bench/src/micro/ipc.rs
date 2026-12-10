//! `ipc`: requests a TUI makes of a daemon, over its socket.
//!
//! The daemon is `quip_runtime::serve` on a copy of the fixture's state, in
//! this process on a runtime and thread of its own, with no model endpoint.
//! Its CPU time is therefore not separable here: `poll_load` reports the
//! clients' rounds, and daemon CPU waits for the out-of-process daemon of
//! the `tui` group.
//!
//! `poll_load` and `attach_sequence` send the requests `quip-tui`'s network
//! worker sends (`Worker::refresh` and `Worker::attach`), in its order. With
//! no inference endpoint this daemon refuses `GetChatModels`, answers
//! `ListExtensionCommands` with an empty list without an executor, and has
//! no turn preview, so those round trips cost less than on a daemon with an
//! executor.

use super::{Case, Context, Throughput, current_thread};
use crate::{Error, fixtures::Fixture, synth::Profile};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_test_support::dirs::RuntimeDirs;
use quip_types::{
    BranchId, ClientAction, ConversationNode, ErrorCode, RunId, SESSION_TRANSFER_CHUNK_BYTES,
    ServerResult, SessionExportFormat, SessionId, SessionTransferAction, SessionTransferResult,
};
use std::{
    fs,
    hint::black_box,
    io::ErrorKind,
    rc::Rc,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::oneshot, task::JoinSet};

/// Clients that run at once.
const CONCURRENCY: [usize; 3] = [1, 4, 16];
/// The page size the TUI reads history in.
const PAGE: u32 = 100;

/// A daemon serving a copy of a fixture's state until dropped.
pub(super) struct Daemon {
    pub(super) paths: RuntimePaths,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<quip_runtime::Result<()>>>,
    /// The temporary root, removed after the daemon stops; a daemon that
    /// only binds it has none.
    _dirs: Option<RuntimeDirs>,
}

impl Daemon {
    /// Starts on a copy of `fixture`'s state in a short `/tmp` root, which
    /// keeps the socket path within macOS's limit, and waits until it
    /// accepts a client. A daemon binds only an empty state directory, so a
    /// first daemon binds it and stops, its files other than the binding and
    /// lock make way, and the fixture's state moves in.
    pub(super) fn start(fixture: &Fixture) -> Result<Self, Error> {
        let dirs = RuntimeDirs::new("micro");
        let paths = RuntimePaths::new(&dirs.state, &dirs.config)?;
        drop(Self::serve(paths.clone(), None)?);
        let staged = fixture.copy_state(&dirs.path().join("fixture"))?;
        for entry in fs::read_dir(&dirs.state)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "binding.json" || name == "daemon.lock" {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        for entry in fs::read_dir(&staged)? {
            let entry = entry?;
            fs::rename(entry.path(), dirs.state.join(entry.file_name()))?;
        }
        Self::serve(paths, Some(dirs))
    }

    fn serve(paths: RuntimePaths, dirs: Option<RuntimeDirs>) -> Result<Self, Error> {
        let (shutdown, stop) = oneshot::channel();
        let serving = paths.clone();
        let thread = std::thread::Builder::new()
            .name("quip-micro-daemon".into())
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()?
                    .block_on(quip_runtime::serve(serving, async {
                        let _ = stop.await;
                    }))
            })?;
        let mut daemon = Self {
            paths,
            shutdown: Some(shutdown),
            thread: Some(thread),
            _dirs: dirs,
        };
        let runtime = current_thread()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match runtime.block_on(Client::connect(&daemon.paths)) {
                Ok(_) => return Ok(daemon),
                Err(RuntimeError::Io(error))
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) && Instant::now() < deadline =>
                {
                    if daemon.thread.as_ref().is_some_and(JoinHandle::is_finished) {
                        let result = daemon.thread.take().expect("checked").join();
                        return Err(Error::Fixture(format!(
                            "the benchmark daemon stopped before it accepted a client: {result:?}"
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(super) fn connect(&self, runtime: &Runtime) -> Result<Client, Error> {
        Ok(runtime.block_on(Client::connect(&self.paths))?)
    }

    /// `count` new connections, for one run.
    pub(super) fn clients(&self, runtime: &Runtime, count: usize) -> Vec<Client> {
        (0..count)
            .map(|_| {
                self.connect(runtime)
                    .expect("connect to the benchmark daemon")
            })
            .collect()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One request and its reply, which must not be an error.
pub(super) async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    client.request(action).await.expect("daemon request")
}

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let fixture = context.fixture(Profile::Long)?;
    let target = fixture.manifest.target.clone();
    let daemon = Rc::new(Daemon::start(&fixture)?);
    drop(fixture);
    let runtime = Rc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()?,
    );
    let (session, branch) = (target.session_id, target.branch_id);
    let mut cases = Vec::new();
    // Every run connects its clients before its timing starts: the daemon
    // closes a connection idle for a minute and serves at most 64.

    type Action = fn(SessionId) -> ClientAction;
    let actions: [(&str, Action); 2] = [
        ("display_profile", |_| ClientAction::GetDisplayProfile),
        ("get_session", |session_id| ClientAction::GetSession {
            session_id,
        }),
    ];
    for (name, action) in actions {
        for concurrency in CONCURRENCY {
            let (runtime, daemon) = (runtime.clone(), daemon.clone());
            cases.push(Case::new(
                format!("rtt/{name}/{concurrency}"),
                Some(Throughput::Elements(1)),
                move |iterations| {
                    let mut clients = daemon.clients(&runtime, concurrency);
                    shared(&runtime, &mut clients, iterations, move |_| action(session))
                },
            ));
        }
    }

    // The newest page of history, as an attach reads it first.
    let mut client = daemon.connect(&runtime)?;
    let page = runtime.block_on(read_page(&mut client, branch, None));
    let bytes = serde_json::to_vec(&page)?.len() as u64;
    let (page_runtime, page_daemon) = (runtime.clone(), daemon.clone());
    cases.push(Case::new(
        "read_branch_page_2mib",
        Some(Throughput::Bytes(bytes)),
        move |iterations| {
            let mut client = page_daemon.clients(&page_runtime, 1).remove(0);
            super::timed_async(&page_runtime, iterations, async || {
                black_box(read_page(&mut client, branch, None).await);
            })
        },
    ));

    // TUIs refreshing their chat at once: each round is one 250 ms tick of
    // every TUI, idle or while a turn or queued input is open.
    for (suffix, poll) in [("", Poll::Idle), ("_working", Poll::Working)] {
        for tuis in CONCURRENCY {
            let (runtime, daemon) = (runtime.clone(), daemon.clone());
            cases.push(Case::new(
                format!("poll_load/{tuis}_tuis{suffix}"),
                Some(Throughput::Elements(tuis as u64)),
                move |iterations| {
                    let mut clients = daemon.clients(&runtime, tuis);
                    polls(&runtime, &mut clients, iterations, poll, session, branch)
                },
            ));
        }
    }

    // A TUI attaching to the chat on a new connection.
    let (attach_runtime, attach_daemon) = (runtime.clone(), daemon.clone());
    cases.push(Case::new(
        "attach_sequence",
        Some(Throughput::Elements(1)),
        move |iterations| {
            super::timed_async(&attach_runtime, iterations, async || {
                attach(&attach_daemon.paths, session).await;
            })
        },
    ));

    // An export staged on the run's connection and read back in the largest
    // chunks a transfer allows.
    let length = runtime.block_on(export(&mut client, session));
    let chunk = length.min(SESSION_TRANSFER_CHUNK_BYTES as u64);
    cases.push(Case::new(
        "transfer_chunk_1mib",
        Some(Throughput::Bytes(chunk)),
        move |iterations| {
            let mut client = daemon.clients(&runtime, 1).remove(0);
            runtime.block_on(export(&mut client, session));
            let mut offset = 0;
            super::timed_async(&runtime, iterations, async || {
                if offset + chunk > length {
                    offset = 0;
                }
                let read = SessionTransferAction::Read {
                    offset,
                    length: chunk as u32,
                };
                offset += chunk;
                black_box(ask(&mut client, ClientAction::SessionTransfer(Box::new(read))).await);
            })
        },
    ));
    Ok(cases)
}

/// Stages `session` for export on `client`'s connection and returns its
/// length.
async fn export(client: &mut Client, session_id: SessionId) -> u64 {
    let exported = ask(
        client,
        ClientAction::SessionTransfer(Box::new(SessionTransferAction::Export {
            session_id,
            format: SessionExportFormat::Jsonl,
        })),
    )
    .await;
    match exported {
        ServerResult::SessionTransfer(result) => match *result {
            SessionTransferResult::Exported { length, .. } => length,
            other => panic!("export answered {other:?}"),
        },
        other => panic!("export answered {other:?}"),
    }
}

/// The `PAGE` nodes before `before`, newest first.
async fn read_page(
    client: &mut Client,
    branch_id: BranchId,
    before: Option<quip_types::NodeId>,
) -> Vec<ConversationNode> {
    match ask(
        client,
        ClientAction::ReadBranch {
            branch_id,
            before,
            limit: PAGE,
        },
    )
    .await
    {
        ServerResult::Nodes(nodes) => nodes,
        other => panic!("ReadBranch answered {other:?}"),
    }
}

/// What `quip-tui`'s `Worker::attach` asks, in its order, on a new
/// connection: the bound chat's branch and newest page of history, its
/// active run, chat models and resources, then its queued input while the
/// extension commands are listed on a second connection, and a child chat's
/// own agent.
pub(super) async fn attach(paths: &RuntimePaths, session_id: SessionId) {
    let mut client = Client::connect(paths).await.expect("connect");
    let session = match ask(&mut client, ClientAction::BindSession { session_id }).await {
        ServerResult::BoundSession { session, .. } => session,
        other => panic!("BindSession answered {other:?}"),
    };
    let branch_id = session.active_branch;
    black_box(ask(&mut client, ClientAction::GetBranch { branch_id }).await);
    black_box(read_page(&mut client, branch_id, None).await);
    black_box(ask(&mut client, ClientAction::GetActiveRun { session_id }).await);
    chat_models(&mut client, session_id).await;
    let resources = ClientAction::GetSessionResources { session_id };
    black_box(ask(&mut client, resources).await);
    // The worker spawns the listing on a connection of its own and goes on.
    let listing = async {
        let mut client = Client::connect(paths).await.expect("connect");
        let action = ClientAction::ListExtensionCommands {
            session_id,
            reload: false,
        };
        black_box(ask(&mut client, action).await);
    };
    let rest = async {
        let queued = ClientAction::GetQueuedInputs {
            session_id,
            branch_id,
        };
        black_box(ask(&mut client, queued).await);
        if session.parent_id.is_some() {
            let agent_id = session.id;
            black_box(ask(&mut client, ClientAction::GetAgent { agent_id }).await);
        }
    };
    tokio::join!(listing, rest);
}

/// `GetChatModels`, which a daemon with no inference endpoint, as here,
/// refuses after the same round trip.
async fn chat_models(client: &mut Client, session_id: SessionId) {
    match client
        .request(ClientAction::GetChatModels { session_id })
        .await
    {
        Ok(ServerResult::ChatModels(state)) => {
            black_box(state);
        }
        Err(RuntimeError::Remote(error)) if error.code == ErrorCode::InvalidRequest => {
            black_box(error);
        }
        other => panic!("GetChatModels answered {other:?}"),
    }
}

/// `iterations` requests shared among `clients`, which run at once.
fn shared(
    runtime: &Runtime,
    clients: &mut Vec<Client>,
    iterations: u64,
    action: impl Fn(usize) -> ClientAction + Send + Sync + 'static,
) -> Duration {
    let action = Arc::new(action);
    let count = clients.len() as u64;
    runtime.block_on(async {
        let start = Instant::now();
        let mut tasks = JoinSet::new();
        for (index, mut client) in clients.drain(..).enumerate() {
            let share = iterations / count + u64::from((index as u64) < iterations % count);
            let action = action.clone();
            tasks.spawn(async move {
                for _ in 0..share {
                    black_box(ask(&mut client, action(index)).await);
                }
                client
            });
        }
        while let Some(client) = tasks.join_next().await {
            clients.push(client.expect("a client task"));
        }
        start.elapsed()
    })
}

/// Which of `Worker::refresh`'s rounds a TUI makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Poll {
    /// No turn and no queued input: the chat, its branch, its active run and
    /// its mail.
    Idle,
    /// With a turn running, also the queued input and the turn's preview.
    /// No turn runs here, so the run and the preview come back empty.
    Working,
}

/// `iterations` refresh rounds by every client at once, each the requests
/// one tick of `Worker::refresh` sends, in its order. The goal, agent and
/// chat model cards, refreshed every eighth tick, are left out.
fn polls(
    runtime: &Runtime,
    clients: &mut Vec<Client>,
    iterations: u64,
    poll: Poll,
    session_id: SessionId,
    branch_id: BranchId,
) -> Duration {
    // A run the daemon has no preview of.
    let run_id = RunId::new();
    runtime.block_on(async {
        let start = Instant::now();
        let mut tasks = JoinSet::new();
        for mut client in clients.drain(..) {
            tasks.spawn(async move {
                for _ in 0..iterations {
                    let client = &mut client;
                    black_box(ask(client, ClientAction::GetSession { session_id }).await);
                    black_box(ask(client, ClientAction::GetBranch { branch_id }).await);
                    black_box(ask(client, ClientAction::GetActiveRun { session_id }).await);
                    if poll == Poll::Working {
                        let queued = ClientAction::GetQueuedInputs {
                            session_id,
                            branch_id,
                        };
                        black_box(ask(client, queued).await);
                        let preview = ClientAction::GetTurnPreview {
                            run_id,
                            after: None,
                        };
                        black_box(ask(client, preview).await);
                    }
                    black_box(ask(client, ClientAction::GetMailboxSummary { session_id }).await);
                }
                client
            });
        }
        while let Some(client) = tasks.join_next().await {
            clients.push(client.expect("a client task"));
        }
        start.elapsed()
    })
}

#[cfg(test)]
mod tests;
