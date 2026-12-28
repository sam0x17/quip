//! `ipc`: requests a TUI makes of a daemon, over its socket.
//!
//! The daemon is `quip_runtime::serve` on a copy of the fixture's state, in
//! this process on a runtime and thread of its own, with no model endpoint.
//! `poll_load` times the clients' rounds against it. `poll_load_daemon_cpu`
//! sends the same rounds to `quip-perf __daemon` in a process of its own and
//! reports the CPU time that process spent on them in place of wall time, so
//! criterion's "time" there is daemon CPU per round.
//!
//! `poll_load` and `attach_sequence_compact` model selected requests from
//! `quip-tui`'s `Worker::refresh` and `Worker::attach`. The historical
//! `attach_sequence` still requests ordinary nodes in wire order. With
//! no inference endpoint this daemon refuses `GetChatModels`, answers
//! `ListExtensionCommands` with an empty list without an executor, and has
//! no turn preview, so those round trips cost less than on a daemon with an
//! executor.

use super::{Case, Context, Throughput};
use crate::{
    Error,
    daemon::{self, DaemonProcess, JournalDaemon},
    fixtures::Fixture,
    metrics,
    synth::Profile,
};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_test_support::dirs::RuntimeDirs;
use quip_types::{
    BranchId, ClientAction, ConversationNode, ErrorCode, RunId, SESSION_TRANSFER_CHUNK_BYTES,
    ServerResult, SessionExportFormat, SessionId, SessionTransferAction, SessionTransferResult,
};
use std::{
    hint::black_box,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, task::JoinSet};

/// Clients that run at once.
const CONCURRENCY: [usize; 3] = [1, 4, 16];
/// The page size the TUI reads history in.
const PAGE: u32 = 100;

/// A daemon serving a copy of a fixture's state until dropped.
pub(super) struct Daemon {
    pub(super) paths: RuntimePaths,
    /// Stopped before the root it serves is removed.
    _daemon: JournalDaemon,
    _dirs: RuntimeDirs,
}

impl Daemon {
    /// Starts on a copy of `fixture`'s state in a short `/tmp` root, which
    /// keeps the socket path within macOS's limit, and waits until it
    /// accepts a client.
    pub(super) fn start(fixture: &Fixture) -> Result<Self, Error> {
        let dirs = RuntimeDirs::new("micro");
        fixture.copy_state(&dirs.state)?;
        let paths = RuntimePaths::new(&dirs.state, &dirs.config)?;
        daemon::adopt(&paths)?;
        let daemon = JournalDaemon::start(paths.clone())?;
        Ok(Self {
            paths,
            _daemon: daemon,
            _dirs: dirs,
        })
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

/// One request and its reply, which must not be an error.
pub(super) async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    client.request(action).await.expect("daemon request")
}

/// A separate journal keeps the extra messages out of the historical
/// fixture and the other measurements. All setup is outside the timer.
fn near_limit(runtime: &Runtime) -> Result<(Daemon, BranchId, u64), Error> {
    use quip_types::{Command, CommandRequest, MAX_PAGE_BYTES, Message, NodeId, NodePayload, Role};

    const NODES: usize = 16;
    const MARGIN: usize = 1024;
    let dirs = RuntimeDirs::new("large-page");
    let paths = RuntimePaths::new(&dirs.state, &dirs.config)?;
    let daemon = Daemon {
        _daemon: JournalDaemon::start(paths.clone())?,
        paths,
        _dirs: dirs,
    };
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut client = daemon.connect(runtime)?;
    let page = runtime.block_on(async {
        let execute = |command| ClientAction::Execute(Box::new(CommandRequest::new(command)));
        client
            .request(execute(Command::CreateSession {
                id: session_id,
                branch_id,
                parent_id: None,
                cwd: daemon._dirs.cwd.to_string_lossy().into_owned(),
                name: "Large history page".into(),
                environment: None,
                tools: None,
            }))
            .await?;
        for _ in 0..NODES {
            let ServerResult::Branch(branch) = client
                .request(ClientAction::GetBranch { branch_id })
                .await?
            else {
                return Err(Error::Fixture("missing benchmark branch".into()));
            };
            let text = "x".repeat(MAX_PAGE_BYTES / NODES - MARGIN);
            client
                .request(execute(Command::AppendNode {
                    session_id,
                    branch_id,
                    expected_revision: branch.context_revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(Role::User, text)),
                    lease: None,
                    consume_mail: None,
                }))
                .await?;
        }
        Ok::<_, Error>(read_page(&mut client, branch_id, History::Raw).await)
    })?;
    let bytes = serde_json::to_vec(&page)?.len();
    if page.len() != NODES || !(MAX_PAGE_BYTES - NODES * MARGIN..=MAX_PAGE_BYTES).contains(&bytes) {
        return Err(Error::Fixture(format!(
            "large benchmark page has {} nodes and {bytes} bytes",
            page.len()
        )));
    }
    Ok((daemon, branch_id, bytes as u64))
}

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let fixture = context.fixture(Profile::Long)?;
    let target = fixture.manifest.target.clone();
    let daemon = Rc::new(Daemon::start(&fixture)?);
    let process = Rc::new(DaemonProcess::start(context.quip_perf()?, &fixture)?);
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
    let page = runtime.block_on(read_page(&mut client, branch, History::Raw));
    let bytes = serde_json::to_vec(&page)?.len() as u64;
    let (page_runtime, page_daemon) = (runtime.clone(), daemon.clone());
    cases.push(Case::new(
        "read_branch_page_2mib",
        Some(Throughput::Bytes(bytes)),
        move |iterations| {
            let mut client = page_daemon.clients(&page_runtime, 1).remove(0);
            super::timed_async(&page_runtime, iterations, async || {
                black_box(read_page(&mut client, branch, History::Raw).await);
            })
        },
    ));

    // Keep the earlier fixture and ID comparable with historical reports.
    let (large, large_branch, bytes) = near_limit(&runtime)?;
    let large_runtime = runtime.clone();
    cases.push(Case::new(
        "read_branch_near_page_limit",
        Some(Throughput::Bytes(bytes)),
        move |iterations| {
            let mut client = large
                .connect(&large_runtime)
                .expect("connect to the large page daemon");
            super::timed_async(&large_runtime, iterations, async || {
                black_box(read_page(&mut client, large_branch, History::Raw).await);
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

    // The same idle rounds, measured as the CPU time of a daemon in a
    // process of its own.
    let pid = process.id();
    if metrics::cpu_time(pid).is_none() {
        return Err(Error::Fixture(format!(
            "the CPU time of daemon process {pid} cannot be read"
        )));
    }
    for tuis in CONCURRENCY {
        let (runtime, process) = (runtime.clone(), process.clone());
        cases.push(Case::new(
            format!("poll_load_daemon_cpu/{tuis}_tuis"),
            Some(Throughput::Elements(tuis as u64)),
            move |iterations| {
                let mut clients: Vec<_> = (0..tuis)
                    .map(|_| {
                        runtime
                            .block_on(Client::connect(process.paths()))
                            .expect("connect to the daemon process")
                    })
                    .collect();
                let before = metrics::cpu_time(pid).expect("daemon CPU time");
                polls(
                    &runtime,
                    &mut clients,
                    iterations,
                    Poll::Idle,
                    session,
                    branch,
                );
                let after = metrics::cpu_time(pid).expect("daemon CPU time");
                after.saturating_sub(before)
            },
        ));
    }

    // Preserve the original request and decoding work under its old ID.
    for (name, history) in [
        ("attach_sequence", History::Raw),
        ("attach_sequence_compact", History::Tui),
    ] {
        let (runtime, daemon) = (runtime.clone(), daemon.clone());
        cases.push(Case::new(
            name,
            Some(Throughput::Elements(1)),
            move |iterations| {
                super::timed_async(&runtime, iterations, async || {
                    attach(&daemon.paths, session, history).await;
                })
            },
        ));
    }

    cases.push(frame_limit(runtime.clone()));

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

/// One transfer at the protocol limit. The string uses only unescaped
/// ASCII, leaving exactly two quotes and one newline on the wire.
fn frame_limit(runtime: Rc<Runtime>) -> Case {
    use quip_types::MAX_FRAME_BYTES;
    use tokio::{io::BufReader, net::UnixStream};

    Case::new(
        "frame_limit",
        Some(Throughput::Bytes(MAX_FRAME_BYTES as u64)),
        move |iterations| {
            let payload = "a".repeat(MAX_FRAME_BYTES - 3);
            let (mut writer, peer) = runtime
                .block_on(async { UnixStream::pair() })
                .expect("benchmark socket pair");
            let mut reader = BufReader::new(peer);
            super::timed_async(&runtime, iterations, async || {
                let value = quip_runtime::bench::transfer_frame(&mut writer, &mut reader, &payload)
                    .await
                    .expect("transfer one full frame");
                assert_eq!(value.len(), payload.len());
                black_box(value);
            })
        },
    )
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

#[derive(Clone, Copy)]
enum History {
    /// The original page and attach benchmarks keep nodes newest first.
    Raw,
    /// The TUI opts into compact replies and displays either shape oldest first.
    Tui,
}

impl History {
    fn decode(self, reply: ServerResult) -> Vec<ConversationNode> {
        match (self, reply) {
            (Self::Raw, ServerResult::Nodes(nodes)) => nodes,
            (Self::Tui, ServerResult::Nodes(mut nodes)) => {
                nodes.reverse();
                nodes
            }
            (Self::Tui, ServerResult::BranchPage(page)) => {
                page.into_chronological().expect("invalid history page")
            }
            (_, other) => panic!("ReadBranch answered {other:?}"),
        }
    }
}

/// The newest page, as requested and decoded by the selected client.
async fn read_page(
    client: &mut Client,
    branch_id: BranchId,
    history: History,
) -> Vec<ConversationNode> {
    let reply = ask(
        client,
        ClientAction::ReadBranch {
            branch_id,
            before: None,
            limit: PAGE,
            compact: matches!(history, History::Tui),
        },
    )
    .await;
    history.decode(reply)
}

/// Both cases time the same subset of `Worker::attach` on a new connection.
/// They omit project trust, tool summaries and background totals so only
/// the history request and its decoding differ.
async fn attach(paths: &RuntimePaths, session_id: SessionId, history: History) {
    let mut client = Client::connect(paths).await.expect("connect");
    let session = match ask(&mut client, ClientAction::BindSession { session_id }).await {
        ServerResult::BoundSession { session, .. } => session,
        other => panic!("BindSession answered {other:?}"),
    };
    let branch_id = session.active_branch;
    black_box(ask(&mut client, ClientAction::GetBranch { branch_id }).await);
    black_box(read_page(&mut client, branch_id, history).await);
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
                let mut after = None;
                for _ in 0..iterations {
                    let client = &mut client;
                    // Measure the steady-state metadata poll once the
                    // whole-chat count has established a cursor.
                    let activity = ClientAction::GetSessionActivity {
                        checkout: false,
                        session_id,
                        branch_id,
                        after,
                    };
                    let ServerResult::SessionActivity {
                        cursor,
                        recount: false,
                        ..
                    } = black_box(ask(client, activity).await)
                    else {
                        panic!("the fixture's usage changed during polling")
                    };
                    after = Some(cursor);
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
                    black_box(
                        ask(
                            client,
                            ClientAction::GetMailboxSummary {
                                gent_secrets: false,
                                session_id,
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

#[cfg(test)]
mod tests;
