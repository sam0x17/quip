#![cfg(all(feature = "client", feature = "server"))]

//! `ReadBranchAfter` against a running daemon without inference: the nodes
//! after one a client already shows, from the durable journal and from an
//! ephemeral chat's own (performance design R-P3).

use quip_runtime::{Client, RuntimeError, RuntimePaths, serve};
use quip_types::*;
use std::{
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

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
            .prefix("quip-after-")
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

    fn create(&self) -> CommandRequest {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: self.directory.path().to_str().unwrap().into(),
            name: "followed".into(),
            environment: None,
            tools: None,
        })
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

async fn chat(client: &mut Client, action: ClientAction) -> Session {
    match ask(client, action).await {
        ServerResult::Command(outcome) => match outcome.result {
            CommandResult::Session(session) => session,
            other => panic!("expected a session, got {other:?}"),
        },
        other => panic!("expected a command outcome, got {other:?}"),
    }
}

async fn append(client: &mut Client, session: &Session, text: &str) -> ConversationNode {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    let request = CommandRequest::new(Command::AppendNode {
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: branch.context_revision,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::User, text)),
        lease: None,
        consume_mail: None,
    });
    match ask(client, ClientAction::Execute(Box::new(request))).await {
        ServerResult::Command(outcome) => match outcome.result {
            CommandResult::Node { node, .. } => node,
            other => panic!("expected a node, got {other:?}"),
        },
        other => panic!("expected a command outcome, got {other:?}"),
    }
}

fn after(session: &Session, node: &ConversationNode) -> ClientAction {
    ClientAction::ReadBranchAfter {
        branch_id: session.active_branch,
        after: node.id,
        limit: 100,
    }
}

async fn nodes_after(
    client: &mut Client,
    session: &Session,
    node: &ConversationNode,
) -> Vec<ConversationNode> {
    match ask(client, after(session, node)).await {
        ServerResult::Nodes(nodes) => nodes,
        other => panic!("expected nodes, got {other:?}"),
    }
}

fn rejected(result: Result<ServerResult, RuntimeError>, code: ErrorCode) {
    assert!(
        matches!(&result, Err(RuntimeError::Remote(error)) if error.code == code),
        "expected {code:?}, got {result:?}"
    );
}

#[tokio::test]
async fn a_durable_chat_answers_with_the_nodes_after_the_shown_one() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let session = chat(
        &mut client,
        ClientAction::Execute(Box::new(fixture.create())),
    )
    .await;
    let first = append(&mut client, &session, "first").await;
    assert!(nodes_after(&mut client, &session, &first).await.is_empty());
    let second = append(&mut client, &session, "second").await;
    let third = append(&mut client, &session, "third").await;
    assert_eq!(
        nodes_after(&mut client, &session, &first).await,
        [third, second]
    );
    // A node of another chat is not on this branch's path.
    let other = chat(
        &mut client,
        ClientAction::Execute(Box::new(fixture.create())),
    )
    .await;
    let foreign = append(&mut client, &other, "foreign").await;
    rejected(
        bounded(client.request(after(&session, &foreign))).await,
        ErrorCode::Conflict,
    );
    daemon.stop().await;
}

#[tokio::test]
async fn an_ephemeral_chat_is_read_from_its_own_journal() {
    let fixture = Fixture::new();
    let (daemon, mut durable) = fixture.start().await;
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let session = chat(
        &mut owner,
        ClientAction::OpenEphemeral {
            request: Box::new(fixture.create()),
            environment: InlineEnvironment(String::new()),
        },
    )
    .await;
    let first = append(&mut owner, &session, "first").await;
    let second = append(&mut owner, &session, "only in memory").await;
    assert_eq!(nodes_after(&mut owner, &session, &first).await, [second]);
    // An unbound connection reads the durable journal, which lacks the chat.
    rejected(
        bounded(durable.request(after(&session, &first))).await,
        ErrorCode::NotFound,
    );
    daemon.stop().await;
}

/// A terminal from before the request, which reads its chat's whole newest
/// page at every reply, is refused with a mismatch that names both versions,
/// as a terminal with the request is by a daemon from before it.
#[tokio::test]
async fn a_client_from_before_the_request_is_refused_with_a_mismatch() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let session = chat(
        &mut client,
        ClientAction::Execute(Box::new(fixture.create())),
    )
    .await;
    let previous = PROTOCOL_VERSION - 1;
    let request_id = CommandId::new();
    let response = bounded(client.exchange(ClientRequest {
        version: previous,
        request_id,
        action: ClientAction::ReadBranch {
            branch_id: session.active_branch,
            before: None,
            limit: 100,
            compact: false,
        },
    }))
    .await
    .unwrap();
    assert_eq!(response.request_id, request_id);
    let error = response.result.unwrap_err();
    assert_eq!(error.code, ErrorCode::VersionMismatch);
    assert_eq!(
        error.message,
        format!(
            "protocol {previous} is unsupported; daemon uses {PROTOCOL_VERSION}; upgrade client/daemon together"
        )
    );
    daemon.stop().await;
}

#[tokio::test]
async fn compact_and_ordinary_history_pages_share_cursors_and_exact_nodes() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let session = chat(
        &mut client,
        ClientAction::Execute(Box::new(fixture.create())),
    )
    .await;
    let first = append(&mut client, &session, "first").await;
    let second = append(&mut client, &session, "second").await;
    let third = append(&mut client, &session, "third").await;
    let fourth = append(&mut client, &session, "fourth").await;
    let read = |before, compact| ClientAction::ReadBranch {
        branch_id: session.active_branch,
        before,
        limit: 2,
        compact,
    };
    let ServerResult::Nodes(plain) = ask(&mut client, read(None, false)).await else {
        panic!("expected ordinary nodes for an older client");
    };
    let ServerResult::BranchPage(page) = ask(&mut client, read(None, true)).await else {
        panic!("expected compact history");
    };
    let mut recent = page.into_chronological().unwrap();
    recent.reverse();
    assert_eq!(recent, plain);
    assert_eq!(recent, [fourth, third]);
    let ServerResult::BranchPage(page) = ask(&mut client, read(Some(recent[1].id), true)).await
    else {
        panic!("expected a compact second page");
    };
    assert_eq!(page.into_chronological().unwrap(), [first, second]);
    daemon.stop().await;
}
