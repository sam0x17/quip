#![cfg(all(feature = "client", feature = "server"))]

//! The session RPC's page reads against a running daemon without inference:
//! `ReadContext` pages a chat's model context as the executor projects it,
//! and `ReadSessionNodes` pages its nodes in the order they were appended.

use quip_agent::context::project_native;
use quip_runtime::{Client, RuntimeError, RuntimePaths, import_session, serve};
use quip_types::*;
use std::{
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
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
            .prefix("quip-pages-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path().join("state");
        let config = directory.path().join("config");
        let work = directory.path().join("work");
        for path in [&state, &config, &work] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let paths = RuntimePaths::new(state, config).unwrap();
        Self { directory, paths }
    }

    fn work(&self) -> PathBuf {
        self.directory.path().join("work")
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
            cwd: self.work().to_str().unwrap().into(),
            name: "paged".into(),
            environment: None,
            tools: None,
        })
    }

    async fn session(&self, client: &mut Client) -> Session {
        let CommandResult::Session(session) = execute(client, self.create()).await.result else {
            panic!("expected a session");
        };
        session
    }

    async fn import(&self, client: &mut Client, fixture: &str) -> Session {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/baseline")
            .join(format!("{fixture}.input.jsonl"));
        bounded(import_session(
            client,
            &self.paths,
            &source,
            Some(&self.work()),
        ))
        .await
        .unwrap()
        .session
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

fn rejected(result: Result<ServerResult, RuntimeError>, code: ErrorCode) {
    assert!(
        matches!(&result, Err(RuntimeError::Remote(error)) if error.code == code),
        "expected {code:?}, got {result:?}"
    );
}

async fn branch(client: &mut Client, branch_id: BranchId) -> Branch {
    match ask(client, ClientAction::GetBranch { branch_id }).await {
        ServerResult::Branch(branch) => branch,
        other => panic!("expected a branch, got {other:?}"),
    }
}

async fn session(client: &mut Client, session_id: SessionId) -> Session {
    match ask(client, ClientAction::GetSession { session_id }).await {
        ServerResult::Session(session) => session,
        other => panic!("expected a session, got {other:?}"),
    }
}

/// The active branch's path, oldest first.
async fn path(client: &mut Client, branch_id: BranchId) -> Vec<ConversationNode> {
    let mut nodes = Vec::new();
    loop {
        let before = nodes.last().map(|node: &ConversationNode| node.id);
        let ServerResult::Nodes(page) = ask(
            client,
            ClientAction::ReadBranch {
                branch_id,
                before,
                limit: 7,
                compact: false,
            },
        )
        .await
        else {
            panic!("expected branch history");
        };
        if page.is_empty() {
            break;
        }
        nodes.extend(page);
    }
    nodes.reverse();
    nodes
}

fn reading(session_id: SessionId, offset: u32, limit: u32) -> ClientAction {
    ClientAction::ReadContext {
        session_id,
        offset,
        limit,
    }
}

async fn context(
    client: &mut Client,
    session_id: SessionId,
    offset: u32,
    limit: u32,
) -> ContextPage {
    match ask(client, reading(session_id, offset, limit)).await {
        ServerResult::Context(page) => *page,
        other => panic!("expected a context page, got {other:?}"),
    }
}

/// Every message, read `limit` at a time.
async fn whole_context(client: &mut Client, session_id: SessionId, limit: u32) -> ContextPage {
    let mut whole = context(client, session_id, 0, limit).await;
    loop {
        let offset = u32::try_from(whole.messages.len()).unwrap();
        if offset >= whole.total {
            break;
        }
        let page = context(client, session_id, offset, limit).await;
        assert!(!page.messages.is_empty(), "a page before the end is empty");
        assert_eq!(
            (page.branch_id, page.context_revision, page.total),
            (whole.branch_id, whole.context_revision, whole.total)
        );
        whole.messages.extend(page.messages);
    }
    whole
}

async fn append(client: &mut Client, session: &Session, role: Role, text: &str) {
    let revision = branch(client, session.active_branch).await.context_revision;
    execute(
        client,
        CommandRequest::new(Command::AppendNode {
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(role, text)),
            lease: None,
            consume_mail: None,
        }),
    )
    .await;
}

#[tokio::test]
async fn context_pages_match_the_projection_of_compacted_and_branched_chats() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    for name in ["compactions-v3", "branches-v3", "fork-source-v3"] {
        let imported = fixture.import(&mut client, name).await;
        let current = session(&mut client, imported.id).await;
        let active = branch(&mut client, current.active_branch).await;
        let nodes = path(&mut client, active.id).await;
        let expected = project_native(&nodes).unwrap();
        if name == "compactions-v3" {
            // The chat's newest checkpoint and edits shape what is read.
            assert!(expected.checkpoint_summary.is_some());
            assert!(
                nodes
                    .iter()
                    .any(|node| matches!(node.payload, NodePayload::ContextEdit { .. }))
            );
        }
        assert!(!expected.messages.is_empty(), "{name}");

        let count = context(&mut client, imported.id, 0, 0).await;
        assert_eq!(count.branch_id, active.id, "{name}");
        assert_eq!(count.context_revision, active.context_revision, "{name}");
        assert_eq!(count.total as usize, expected.messages.len(), "{name}");
        assert!(count.messages.is_empty(), "{name}");

        let whole = whole_context(&mut client, imported.id, 3).await;
        assert_eq!(
            whole
                .messages
                .iter()
                .map(|message| message.message.clone())
                .collect::<Vec<_>>(),
            expected.messages,
            "{name}"
        );
        assert_eq!(
            whole
                .messages
                .iter()
                .map(|message| message.node_id)
                .collect::<Vec<_>>(),
            expected.message_source_ids().collect::<Vec<_>>(),
            "{name}"
        );
        for message in &whole.messages {
            let node = nodes
                .iter()
                .find(|node| node.id == message.node_id)
                .unwrap();
            assert_eq!(message.created_at, node.created_at, "{name}");
        }
        // One page holds the same messages as many.
        assert_eq!(whole, context(&mut client, imported.id, 0, 1000).await);
        let past = context(&mut client, imported.id, count.total, 10).await;
        assert!(past.messages.is_empty());
        assert_eq!(past.total, count.total);
    }
    daemon.stop().await;
}

#[tokio::test]
async fn context_pages_stop_at_the_byte_limit_and_continue_from_the_next_offset() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = fixture.session(&mut client).await;
    let empty = context(&mut client, chat.id, 0, 10).await;
    assert_eq!((empty.total, empty.messages.len()), (0, 0));

    // Each message is under a record's 1 MiB; three exceed a 2 MiB page.
    let texts: Vec<String> = (0..4)
        .map(|index| format!("{index}{}", "x".repeat(800 * 1024)))
        .collect();
    for (index, text) in texts.iter().enumerate() {
        let role = if index % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        append(&mut client, &chat, role, text).await;
    }
    let first = context(&mut client, chat.id, 0, 10).await;
    assert_eq!(first.total, 4);
    assert_eq!(first.messages.len(), 2);
    let rest = context(&mut client, chat.id, 2, 10).await;
    assert_eq!(rest.messages.len(), 2);
    let read: Vec<_> = first
        .messages
        .iter()
        .chain(&rest.messages)
        .map(|message| match message.message.content.as_slice() {
            [ContentBlock::Text { text, .. }] => text.clone(),
            other => panic!("expected one text block, got {other:?}"),
        })
        .collect();
    assert_eq!(read, texts);
    // A page always holds at least one message, whatever its size.
    let single = context(&mut client, chat.id, 1, 1).await;
    assert_eq!(single.messages.len(), 1);
    assert_eq!(single.messages[0].message.role, Role::Assistant);
    daemon.stop().await;
}

#[tokio::test]
async fn context_reads_check_their_limit_and_chat() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = fixture.session(&mut client).await;
    rejected(
        bounded(client.request(reading(chat.id, 0, MAX_QUERY_ITEMS + 1))).await,
        ErrorCode::InvalidRequest,
    );
    rejected(
        bounded(client.request(reading(SessionId::new(), 0, 10))).await,
        ErrorCode::NotFound,
    );
    // The connection is still usable after a refused read.
    append(&mut client, &chat, Role::User, "still here").await;
    assert_eq!(context(&mut client, chat.id, 0, 10).await.total, 1);
    daemon.stop().await;
}

#[tokio::test]
async fn an_ephemeral_chats_context_is_read_from_its_own_journal() {
    let fixture = Fixture::new();
    let (daemon, mut durable) = fixture.start().await;
    let mut owner = fixture.connect().await;
    let open = ClientAction::OpenEphemeral {
        request: Box::new(fixture.create()),
        environment: InlineEnvironment(String::new()),
    };
    let CommandResult::Session(chat) = (match ask(&mut owner, open).await {
        ServerResult::Command(outcome) => outcome.result,
        other => panic!("expected the ephemeral chat, got {other:?}"),
    }) else {
        panic!("expected a session");
    };
    append(&mut owner, &chat, Role::User, "only in memory").await;
    let page = context(&mut owner, chat.id, 0, 10).await;
    assert_eq!(page.total, 1);
    assert_eq!(
        page.messages[0].message,
        Message::text(Role::User, "only in memory")
    );
    // An unbound connection reads the durable journal, which lacks the chat.
    rejected(
        bounded(durable.request(reading(chat.id, 0, 10))).await,
        ErrorCode::NotFound,
    );
    daemon.stop().await;
}

async fn nodes(
    client: &mut Client,
    session_id: SessionId,
    after: Option<NodeId>,
    limit: u32,
) -> Vec<ConversationNode> {
    match ask(
        client,
        ClientAction::ReadSessionNodes {
            session_id,
            after,
            limit,
        },
    )
    .await
    {
        ServerResult::SessionNodes(nodes) => nodes,
        other => panic!("expected session nodes, got {other:?}"),
    }
}

#[tokio::test]
async fn session_node_pages_read_every_branch_in_append_order() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = fixture.import(&mut client, "branches-v3").await;
    let mut read: Vec<ConversationNode> = Vec::new();
    loop {
        let after = read.last().map(|node| node.id);
        let page = nodes(&mut client, chat.id, after, 3).await;
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= 3);
        read.extend(page);
    }
    // The tree lists the same nodes newest first.
    let ServerResult::SessionTree(tree) = ask(
        &mut client,
        ClientAction::ReadSessionTree {
            session_id: chat.id,
            after: None,
            limit: 1000,
        },
    )
    .await
    else {
        panic!("expected the session tree");
    };
    assert!(tree.next.is_none());
    assert_eq!(
        read.iter().map(|node| node.id).collect::<Vec<_>>(),
        tree.entries
            .iter()
            .rev()
            .map(|entry| entry.id)
            .collect::<Vec<_>>()
    );
    let branches: std::collections::HashSet<_> = read.iter().map(|node| node.branch_id).collect();
    assert!(branches.len() > 1, "the fixture has several branches");
    for node in &read {
        let ServerResult::SessionNode(stored) = ask(
            &mut client,
            ClientAction::GetSessionNode {
                session_id: chat.id,
                node_id: node.id,
            },
        )
        .await
        else {
            panic!("expected a node");
        };
        assert_eq!(*stored, *node);
    }
    // Neither another chat's node nor an unknown one is found in this chat,
    // so the session RPC can answer "Entry not found".
    let other = fixture.session(&mut client).await;
    for cursor in [read[0].id, NodeId::new()] {
        rejected(
            bounded(client.request(ClientAction::ReadSessionNodes {
                session_id: other.id,
                after: Some(cursor),
                limit: 10,
            }))
            .await,
            ErrorCode::NotFound,
        );
    }
    rejected(
        bounded(client.request(ClientAction::ReadSessionNodes {
            session_id: SessionId::new(),
            after: None,
            limit: 10,
        }))
        .await,
        ErrorCode::NotFound,
    );
    daemon.stop().await;
}

#[tokio::test]
async fn an_ephemeral_chats_nodes_are_read_from_its_own_journal() {
    let fixture = Fixture::new();
    let (daemon, mut durable) = fixture.start().await;
    let mut owner = fixture.connect().await;
    let open = ClientAction::OpenEphemeral {
        request: Box::new(fixture.create()),
        environment: InlineEnvironment(String::new()),
    };
    let CommandResult::Session(chat) = (match ask(&mut owner, open).await {
        ServerResult::Command(outcome) => outcome.result,
        other => panic!("expected the ephemeral chat, got {other:?}"),
    }) else {
        panic!("expected a session");
    };
    append(&mut owner, &chat, Role::User, "first").await;
    append(&mut owner, &chat, Role::Assistant, "second").await;
    let read = nodes(&mut owner, chat.id, None, 10).await;
    assert_eq!(
        read.iter()
            .map(|node| node.payload.clone())
            .collect::<Vec<_>>(),
        [
            NodePayload::Message(Message::text(Role::User, "first")),
            NodePayload::Message(Message::text(Role::Assistant, "second")),
        ]
    );
    assert_eq!(
        nodes(&mut owner, chat.id, Some(read[0].id), 10).await,
        read[1..]
    );
    rejected(
        bounded(durable.request(ClientAction::ReadSessionNodes {
            session_id: chat.id,
            after: None,
            limit: 10,
        }))
        .await,
        ErrorCode::NotFound,
    );
    daemon.stop().await;
}
