#![cfg(all(feature = "client", feature = "server"))]

//! `WaitEvents` against a running daemon without inference: commit wakes,
//! per-chat filtering, heads under concurrent commits, hang-ups, shutdown and
//! ephemeral journals. Preview wakes are in `turn_execution/live.rs`.

use quip_runtime::{Client, RuntimeError, RuntimePaths, serve};
use quip_types::*;
use std::{
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

/// A wake must come well before a long wait's deadline.
const WAKE: Duration = Duration::from_secs(2);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), future)
        .await
        .expect("local daemon operation must finish within ten seconds")
}

struct Fixture {
    directory: TempDir,
    paths: RuntimePaths,
}

impl Fixture {
    fn new() -> Self {
        // A short explicit root also fits macOS's Unix socket path limit.
        let directory = tempfile::Builder::new()
            .prefix("quip-wait-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path().join("state");
        let config = directory.path().join("config");
        for path in [&state, &config] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let paths = RuntimePaths::new(state, config).unwrap();
        Self { directory, paths }
    }

    async fn start(&self) -> (Daemon, Client) {
        let (shutdown, receiver) = oneshot::channel();
        let task = tokio::spawn(serve(self.paths.clone(), async {
            let _ = receiver.await;
        }));
        let mut daemon = Daemon {
            shutdown: Some(shutdown),
            task: Some(task),
        };
        let client = bounded(async {
            loop {
                match Client::connect(&self.paths).await {
                    Ok(client) => break client,
                    Err(RuntimeError::Io(error))
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) => {}
                    Err(error) => panic!("cannot connect to test daemon: {error}"),
                }
                if daemon.task.as_ref().unwrap().is_finished() {
                    let result = daemon.task.take().unwrap().await;
                    panic!("test daemon exited before accepting clients: {result:?}");
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        (daemon, client)
    }

    async fn connect(&self) -> Client {
        bounded(Client::connect(&self.paths)).await.unwrap()
    }

    fn create(&self) -> CommandRequest {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: self.directory.path().to_str().unwrap().into(),
            name: "waited on".into(),
            environment: None,
            tools: None,
        })
    }

    async fn session(&self, client: &mut Client) -> SessionId {
        let CommandResult::Session(session) = execute(client, self.create()).await.result else {
            panic!("expected a session");
        };
        session.id
    }
}

struct Daemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<quip_runtime::Result<()>>>,
}

impl Daemon {
    async fn stop(mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        bounded(self.task.take().unwrap()).await.unwrap().unwrap();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    bounded(client.request(action)).await.unwrap()
}

async fn execute(client: &mut Client, request: CommandRequest) -> CommandOutcome {
    match ask(client, ClientAction::Execute(Box::new(request))).await {
        ServerResult::Command(outcome) => *outcome,
        other => panic!("expected a command outcome, got {other:?}"),
    }
}

async fn rename(client: &mut Client, session_id: SessionId, name: &str) -> CommandOutcome {
    let ServerResult::Session(session) = ask(client, ClientAction::GetSession { session_id }).await
    else {
        panic!("expected a session");
    };
    execute(
        client,
        CommandRequest::new(Command::RenameSession {
            session_id,
            expected_revision: session.metadata_revision,
            name: name.into(),
        }),
    )
    .await
}

fn waiting(session_id: SessionId, after: EventSequence, limit: u32) -> ClientAction {
    ClientAction::WaitEvents {
        session_id,
        after,
        limit,
        preview: None,
        wait_ms: MAX_EVENT_WAIT_MS,
    }
}

async fn wait(client: &mut Client, action: ClientAction) -> EventWait {
    match ask(client, action).await {
        ServerResult::EventWait(wait) => *wait,
        other => panic!("expected an event wait, got {other:?}"),
    }
}

async fn heads(client: &mut Client, session_id: SessionId) -> EventWait {
    wait(client, waiting(session_id, 0, 0)).await
}

fn rejected(result: Result<ServerResult, RuntimeError>, code: ErrorCode) {
    assert!(
        matches!(&result, Err(RuntimeError::Remote(error)) if error.code == code),
        "expected {code:?}, got {result:?}"
    );
}

#[tokio::test]
async fn a_commit_from_another_connection_wakes_a_long_poll_well_before_its_deadline() {
    let fixture = Fixture::new();
    let (daemon, mut writer) = fixture.start().await;
    let id = fixture.session(&mut writer).await;
    let head = heads(&mut writer, id).await.session_head;
    let mut waiter = fixture.connect().await;
    let task = tokio::spawn(async move {
        let started = Instant::now();
        // A daemon without inference has no previews to watch; the wait
        // still answers on commits.
        let action = ClientAction::WaitEvents {
            session_id: id,
            after: head,
            limit: 100,
            preview: Some(PreviewWatch {
                run_id: RunId::new(),
                after: None,
            }),
            wait_ms: MAX_EVENT_WAIT_MS,
        };
        let woken = wait(&mut waiter, action).await;
        (woken, started.elapsed(), waiter)
    });
    sleep(Duration::from_millis(200)).await;
    let renamed = rename(&mut writer, id, "woken").await;
    let (woken, elapsed, mut waiter) = bounded(task).await.unwrap();
    assert!(elapsed < WAKE + Duration::from_millis(200), "{elapsed:?}");
    assert_eq!(
        woken
            .events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![renamed.last_event]
    );
    assert!(matches!(
        &woken.events[0].event,
        Event::SessionRenamed { name, .. } if name == "woken"
    ));
    assert_eq!(
        (woken.head, woken.session_head),
        (renamed.last_event, renamed.last_event)
    );
    assert!(!woken.timed_out && woken.preview.is_none());

    // The same connection serves ordinary requests after a wait.
    rejected(
        bounded(waiter.request(waiting(SessionId::new(), 0, 1))).await,
        ErrorCode::NotFound,
    );
    rejected(
        bounded(waiter.request(waiting(id, 0, MAX_QUERY_ITEMS + 1))).await,
        ErrorCode::InvalidRequest,
    );
    drop((waiter, writer));
    daemon.stop().await;
}

#[tokio::test]
async fn pages_follow_one_chat_with_consistent_heads_under_concurrent_commits() {
    const RENAMES: usize = 30;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let watched = fixture.session(&mut client).await;
    let other = fixture.session(&mut client).await;
    let start = heads(&mut client, watched).await.head;
    let mut writers = Vec::new();
    for id in [watched, other] {
        let mut writer = fixture.connect().await;
        writers.push(tokio::spawn(async move {
            for index in 0..RENAMES {
                rename(&mut writer, id, &format!("rename {index}")).await;
            }
        }));
    }
    let mut cursor = start;
    let mut seen = Vec::new();
    let mut pages = 0;
    bounded(async {
        while seen.len() < RENAMES {
            // Short pages make the reader page through concurrent commits.
            let page = wait(&mut client, waiting(watched, cursor, 4)).await;
            pages += 1;
            assert!(page.events.len() <= 4);
            assert!(page.session_head <= page.head);
            let mut previous = cursor;
            for event in &page.events {
                assert_eq!(event.session_id, watched);
                assert!(event.sequence > previous);
                assert!(event.sequence <= page.session_head);
                previous = event.sequence;
                seen.push(event.sequence);
            }
            // Once a page reaches the chat's head, nothing else of the chat
            // lies before the journal's head.
            cursor = if previous >= page.session_head {
                page.head
            } else {
                previous
            };
        }
    })
    .await;
    for writer in writers {
        bounded(writer).await.unwrap();
    }
    assert!(pages > 1);
    let ServerResult::Events(all) = ask(
        &mut client,
        ClientAction::ReadEvents {
            after: start,
            limit: 1000,
        },
    )
    .await
    else {
        panic!("expected events");
    };
    let expected = all
        .iter()
        .filter(|event| event.session_id == watched)
        .map(|event| event.sequence)
        .collect::<Vec<_>>();
    assert_eq!(seen, expected);
    assert!(all.iter().any(|event| event.session_id == other));
    let last = heads(&mut client, watched).await;
    assert_eq!(last.session_head, *expected.last().unwrap());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_client_that_hangs_up_ends_its_wait() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let id = fixture.session(&mut client).await;
    let head = heads(&mut client, id).await.session_head;
    let mut stream = bounded(UnixStream::connect(fixture.paths.socket()))
        .await
        .unwrap();
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: waiting(id, head, 100),
    };
    let mut frame = serde_json::to_vec(&request).unwrap();
    frame.push(b'\n');
    bounded(stream.write_all(&frame)).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    // Closing our side ends the wait at once: the daemon closes the
    // connection without an answer instead of holding it for 25 s.
    bounded(stream.shutdown()).await.unwrap();
    let mut rest = Vec::new();
    timeout(WAKE, stream.read_to_end(&mut rest))
        .await
        .expect("the daemon must close a hung-up wait promptly")
        .unwrap();
    assert!(rest.is_empty());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_long_poll_ends_when_the_daemon_stops() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let id = fixture.session(&mut client).await;
    let head = heads(&mut client, id).await.session_head;
    let mut waiter = fixture.connect().await;
    let task = tokio::spawn(async move { waiter.request(waiting(id, head, 100)).await });
    sleep(Duration::from_millis(100)).await;
    let stopping = Instant::now();
    daemon.stop().await;
    assert!(stopping.elapsed() < WAKE, "{:?}", stopping.elapsed());
    assert!(bounded(task).await.unwrap().is_err());
}

#[tokio::test]
async fn an_ephemeral_chat_wakes_waits_from_its_own_journal() {
    let fixture = Fixture::new();
    let (daemon, mut durable) = fixture.start().await;
    // Give the durable journal a head the ephemeral one does not share.
    let persistent = fixture.session(&mut durable).await;
    rename(&mut durable, persistent, "persistent").await;
    let durable_head = heads(&mut durable, persistent).await.head;
    let open = ClientAction::OpenEphemeral {
        request: Box::new(fixture.create()),
        environment: InlineEnvironment(String::new()),
    };
    let mut owner = fixture.connect().await;
    let CommandResult::Session(session) = (match ask(&mut owner, open.clone()).await {
        ServerResult::Command(outcome) => outcome.result,
        other => panic!("expected the ephemeral chat, got {other:?}"),
    }) else {
        panic!("expected a session");
    };
    let id = session.id;
    // A second connection binds by replaying the identical request.
    let mut writer = fixture.connect().await;
    ask(&mut writer, open).await;
    let head = heads(&mut owner, id).await;
    assert_eq!((head.head, head.session_head), (2, 2));
    // An unbound connection cannot see the chat in the durable journal.
    rejected(
        bounded(durable.request(waiting(id, 0, 1))).await,
        ErrorCode::NotFound,
    );

    let task = tokio::spawn(async move {
        let started = Instant::now();
        let woken = wait(&mut owner, waiting(id, 2, 100)).await;
        (woken, started.elapsed(), owner)
    });
    sleep(Duration::from_millis(200)).await;
    let renamed = rename(&mut writer, id, "ephemeral rename").await;
    assert_eq!(renamed.last_event, 3);
    let (woken, elapsed, owner) = bounded(task).await.unwrap();
    assert!(elapsed < WAKE + Duration::from_millis(200), "{elapsed:?}");
    assert_eq!(woken.events.len(), 1);
    assert_eq!(woken.events[0].sequence, 3);
    assert_eq!(woken.events[0].session_id, id);
    assert_eq!((woken.head, woken.session_head), (3, 3));
    assert_eq!(heads(&mut durable, persistent).await.head, durable_head);
    drop((owner, writer, durable));
    daemon.stop().await;
}
