//! `ipc`: requests a TUI makes of a daemon, over its socket.
//!
//! The daemon is `quip_runtime::serve` on a copy of the fixture's state, in
//! this process on a runtime and thread of its own, with no model endpoint.
//! Its CPU time is therefore not separable here: `poll_load` reports the
//! clients' rounds, and daemon CPU waits for the out-of-process daemon of
//! the `tui` group.

use super::{Case, Context, Throughput, current_thread};
use crate::{Error, fixtures::Fixture, synth::Profile};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_test_support::dirs::RuntimeDirs;
use quip_types::{
    BranchId, ClientAction, ConversationNode, SESSION_TRANSFER_CHUNK_BYTES, ServerResult,
    SessionExportFormat, SessionId, SessionTransferAction, SessionTransferResult,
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
/// How many nodes and bytes of history a TUI keeps in its window.
const WINDOW_NODES: usize = 200;
const WINDOW_BYTES: usize = 2 * 1024 * 1024;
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

    // Idle TUIs refreshing their chat at once: each round is one poll of
    // every TUI.
    for tuis in CONCURRENCY {
        let (runtime, daemon) = (runtime.clone(), daemon.clone());
        cases.push(Case::new(
            format!("poll_load/{tuis}_tuis"),
            Some(Throughput::Elements(tuis as u64)),
            move |iterations| {
                let mut clients = daemon.clients(&runtime, tuis);
                polls(&runtime, &mut clients, iterations, session, branch)
            },
        ));
    }

    // A TUI attaching on a new connection: bind, read the chat and fill its
    // window with history.
    let (attach_runtime, attach_daemon) = (runtime.clone(), daemon.clone());
    cases.push(Case::new(
        "attach_sequence",
        Some(Throughput::Elements(1)),
        move |iterations| {
            super::timed_async(&attach_runtime, iterations, async || {
                let mut client = Client::connect(&attach_daemon.paths)
                    .await
                    .expect("connect");
                attach(&mut client, session, branch).await;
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

/// What a TUI asks while it attaches to a chat.
pub(super) async fn attach(client: &mut Client, session_id: SessionId, branch_id: BranchId) {
    black_box(ask(client, ClientAction::BindSession { session_id }).await);
    black_box(ask(client, ClientAction::GetSession { session_id }).await);
    black_box(ask(client, ClientAction::GetBranch { branch_id }).await);
    let (mut nodes, mut bytes, mut before) = (0, 0, None);
    while nodes < WINDOW_NODES && bytes < WINDOW_BYTES {
        let page = read_page(client, branch_id, before).await;
        let Some(last) = page.last() else {
            break;
        };
        before = Some(last.id);
        nodes += page.len();
        bytes += page
            .iter()
            .map(|node| serde_json::to_vec(node).map_or(0, |bytes| bytes.len()))
            .sum::<usize>();
        black_box(page);
    }
    black_box(ask(client, ClientAction::GetActiveRun { session_id }).await);
    black_box(
        ask(
            client,
            ClientAction::GetQueuedInputs {
                session_id,
                branch_id,
            },
        )
        .await,
    );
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

/// `iterations` idle refresh rounds by every client at once: the chat, its
/// active run and its queued input, as an idle TUI polls them.
fn polls(
    runtime: &Runtime,
    clients: &mut Vec<Client>,
    iterations: u64,
    session_id: SessionId,
    branch_id: BranchId,
) -> Duration {
    runtime.block_on(async {
        let start = Instant::now();
        let mut tasks = JoinSet::new();
        for mut client in clients.drain(..) {
            tasks.spawn(async move {
                for _ in 0..iterations {
                    black_box(ask(&mut client, ClientAction::GetSession { session_id }).await);
                    black_box(ask(&mut client, ClientAction::GetActiveRun { session_id }).await);
                    black_box(
                        ask(
                            &mut client,
                            ClientAction::GetQueuedInputs {
                                session_id,
                                branch_id,
                            },
                        )
                        .await,
                    );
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
