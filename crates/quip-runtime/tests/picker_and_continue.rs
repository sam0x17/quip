#![cfg(all(feature = "client", feature = "server"))]

//! `ListSessionCards` and `LatestSessionAt` against a running daemon
//! without inference: the picker's cards of many chats in one request, each
//! as `GetSessionCard` reads it (performance design R-P6), and the chat
//! `quip continue` opens, found in one request (R-P14).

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
    timeout(Duration::from_secs(30), future)
        .await
        .expect("local daemon operation must finish within thirty seconds")
}

struct Fixture {
    directory: TempDir,
    paths: RuntimePaths,
}

impl Fixture {
    fn new() -> Self {
        // A short explicit root also fits macOS's Unix socket path limit.
        let directory = tempfile::Builder::new()
            .prefix("quip-cards-")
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

    fn create(&self, parent_id: Option<SessionId>, name: &str) -> CommandRequest {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id,
            cwd: self.directory.path().to_str().unwrap().into(),
            name: name.into(),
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

async fn execute(client: &mut Client, command: Command) -> CommandResult {
    let request = CommandRequest::new(command);
    match ask(client, ClientAction::Execute(Box::new(request))).await {
        ServerResult::Command(outcome) => outcome.result,
        other => panic!("expected a command outcome, got {other:?}"),
    }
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

async fn append(client: &mut Client, id: SessionId, role: Role, text: &str) {
    let ServerResult::Session(session) =
        ask(client, ClientAction::GetSession { session_id: id }).await
    else {
        panic!("expected the chat");
    };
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
    execute(
        client,
        Command::AppendNode {
            session_id: id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(role, text)),
            lease: None,
            consume_mail: None,
        },
    )
    .await;
}

/// Starts a run in the chat and, with a reason, blocks it with that reason.
async fn run(client: &mut Client, session: &Session, reason: Option<String>) {
    let CommandResult::Run(run) = execute(
        client,
        Command::BeginRun {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected a run");
    };
    if let Some(reason) = reason {
        execute(
            client,
            Command::SetRunState {
                lease: run.lease(),
                state: RunState::Blocked,
                reason: Some(reason),
            },
        )
        .await;
    }
}

async fn one_card(client: &mut Client, session_id: SessionId) -> SessionCard {
    match ask(client, ClientAction::GetSessionCard { session_id }).await {
        ServerResult::SessionCard(card) => card,
        other => panic!("expected a card, got {other:?}"),
    }
}

async fn cards(client: &mut Client, ids: &[SessionId]) -> (Vec<SessionCardEntry>, Vec<SessionId>) {
    match ask(client, ClientAction::ListSessionCards { ids: ids.to_vec() }).await {
        ServerResult::SessionCards { cards, more } => (cards, more),
        other => panic!("expected cards, got {other:?}"),
    }
}

fn rejected(result: Result<ServerResult, RuntimeError>, code: ErrorCode) {
    assert!(
        matches!(&result, Err(RuntimeError::Remote(error)) if error.code == code),
        "expected {code:?}, got {result:?}"
    );
}

/// The picker's chats, read 100 at a time, are the cards it read one by one
/// before: a chat with a question and an answer, one with a running run, a
/// named chat without messages, a sub-agent's chat and a deleted chat. A
/// chat this journal does not hold is left out, and the others come in the
/// order asked.
#[tokio::test]
async fn cards_in_one_request_are_the_cards_read_one_by_one() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let mut ids = Vec::new();
    for index in 0..120 {
        let create = fixture.create(None, "");
        let session = chat(&mut client, ClientAction::Execute(Box::new(create))).await;
        append(
            &mut client,
            session.id,
            Role::User,
            &format!("Prompt {index}"),
        )
        .await;
        if index % 3 == 0 {
            append(&mut client, session.id, Role::Assistant, "An answer.").await;
        }
        if index % 40 == 1 {
            run(&mut client, &session, None).await;
        }
        ids.push(session.id);
    }
    let named = fixture.create(None, "Named but empty");
    let named = chat(&mut client, ClientAction::Execute(Box::new(named))).await;
    let child = fixture.create(Some(ids[0]), "A sub-agent's chat");
    let child = chat(&mut client, ClientAction::Execute(Box::new(child))).await;
    append(&mut client, child.id, Role::User, "Work on it.").await;
    let deleted = fixture.create(None, "");
    let deleted = chat(&mut client, ClientAction::Execute(Box::new(deleted))).await;
    append(&mut client, deleted.id, Role::User, "Deleted later.").await;
    let CommandResult::Session(deleted) = execute(
        &mut client,
        Command::ArchiveSession {
            session_id: deleted.id,
            expected_revision: deleted.metadata_revision,
        },
    )
    .await
    else {
        panic!("expected the deleted chat");
    };
    assert!(deleted.archived);
    let unknown = SessionId::new();
    ids.splice(50..50, [named.id, unknown, child.id, deleted.id]);

    let mut read = Vec::new();
    for batch in ids.chunks(MAX_SESSION_CARDS) {
        let (cards, more) = cards(&mut client, batch).await;
        assert!(more.is_empty(), "small cards fit one reply");
        read.extend(cards);
    }
    let expected: Vec<_> = ids.iter().copied().filter(|id| *id != unknown).collect();
    assert_eq!(
        read.iter()
            .map(|entry| entry.session_id)
            .collect::<Vec<_>>(),
        expected
    );
    for entry in &read {
        assert_eq!(entry.card, one_card(&mut client, entry.session_id).await);
    }
    let card = |id| {
        &read
            .iter()
            .find(|entry| entry.session_id == id)
            .unwrap()
            .card
    };
    assert_eq!(card(ids[0]).message_count, 2);
    assert_eq!(card(ids[0]).first_prompt.as_deref(), Some("Prompt 0"));
    assert!(card(ids[1]).active_run.is_some());
    assert_eq!(card(named.id).message_count, 0);
    assert_eq!(card(child.id).first_prompt.as_deref(), Some("Work on it."));
    assert_eq!(card(deleted.id).message_count, 1);
    daemon.stop().await;
}

/// Cards stop before their JSON passes a page's 2 MiB, the first one always
/// included, and name the chats left out, which the next request reads. Run
/// reasons have no bound of their own, so six blocked runs with 400 KB
/// reasons need two replies.
#[tokio::test]
async fn cards_past_a_page_of_json_are_named_for_the_next_request() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let mut ids = Vec::new();
    for index in 0..6 {
        let create = fixture.create(None, "");
        let session = chat(&mut client, ClientAction::Execute(Box::new(create))).await;
        append(&mut client, session.id, Role::User, "Run it.").await;
        let reason = format!("Blocked {index}: {}", "x".repeat(400_000));
        run(&mut client, &session, Some(reason)).await;
        ids.push(session.id);
    }
    let small = fixture.create(None, "Small");
    let small = chat(&mut client, ClientAction::Execute(Box::new(small))).await;
    ids.push(small.id);

    let (first, more) = cards(&mut client, &ids).await;
    assert_eq!(first.len(), 5, "five 400 KB cards fit in 2 MiB, six do not");
    assert!(serde_json::to_vec(&first).unwrap().len() <= MAX_PAGE_BYTES);
    assert_eq!(more, ids[5..]);
    let (rest, more) = cards(&mut client, &more).await;
    assert!(more.is_empty());
    let read: Vec<_> = first.into_iter().chain(rest).collect();
    assert_eq!(
        read.iter()
            .map(|entry| entry.session_id)
            .collect::<Vec<_>>(),
        ids
    );
    for entry in &read {
        assert_eq!(entry.card, one_card(&mut client, entry.session_id).await);
    }
    // One card always comes, even one that alone fills most of a page.
    let (alone, more) = cards(&mut client, &ids[5..6]).await;
    assert_eq!(alone.len(), 1);
    assert!(more.is_empty());
    daemon.stop().await;
}

/// A request names at most 100 chats, and none asks for nothing.
#[tokio::test]
async fn a_card_request_names_at_most_a_hundred_chats() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    assert_eq!(cards(&mut client, &[]).await, (Vec::new(), Vec::new()));
    let unknown: Vec<_> = (0..MAX_SESSION_CARDS).map(|_| SessionId::new()).collect();
    assert_eq!(cards(&mut client, &unknown).await, (Vec::new(), Vec::new()));
    let mut too_many = unknown;
    too_many.push(SessionId::new());
    rejected(
        bounded(client.request(ClientAction::ListSessionCards { ids: too_many })).await,
        ErrorCode::InvalidRequest,
    );
    daemon.stop().await;
}

/// The connection's journal answers: a connection bound to an ephemeral chat
/// reads that chat's card as `GetSessionCard` reads it, the journal's
/// summary alone, and an unbound connection, reading the durable journal,
/// leaves it out.
#[tokio::test]
async fn an_ephemeral_chat_is_carded_on_its_own_connection() {
    let fixture = Fixture::new();
    let (daemon, mut durable) = fixture.start().await;
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let session = chat(
        &mut owner,
        ClientAction::OpenEphemeral {
            request: Box::new(fixture.create(None, "")),
            environment: InlineEnvironment(String::new()),
        },
    )
    .await;
    append(&mut owner, session.id, Role::User, "Only in memory.").await;
    let (owned, more) = cards(&mut owner, &[session.id]).await;
    assert!(more.is_empty());
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].card, one_card(&mut owner, session.id).await);
    assert_eq!(
        owned[0].card.first_prompt.as_deref(),
        Some("Only in memory.")
    );
    let (unbound, _) = cards(&mut durable, &[session.id]).await;
    assert!(unbound.is_empty());
    daemon.stop().await;
}

async fn latest(client: &mut Client, cwd: &str) -> Option<Session> {
    match ask(client, ClientAction::LatestSessionAt { cwd: cwd.into() }).await {
        ServerResult::SessionMatch(session) => session,
        other => panic!("expected a match, got {other:?}"),
    }
}

/// The daemon names the newest root chat in the directory, passing over
/// newer sub-agent, deleted and ephemeral chats there, and none for a
/// directory without one. A connection bound to an ephemeral chat cannot
/// ask, as for the other reads of persistent chats.
#[tokio::test]
async fn continue_finds_the_newest_root_chat_in_one_request() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let here = fixture.directory.path().to_str().unwrap().to_owned();
    let older = fixture.create(None, "older");
    let older = chat(&mut client, ClientAction::Execute(Box::new(older))).await;
    let target = fixture.create(None, "target");
    let target = chat(&mut client, ClientAction::Execute(Box::new(target))).await;
    let child = fixture.create(Some(older.id), "child");
    chat(&mut client, ClientAction::Execute(Box::new(child))).await;
    let deleted = fixture.create(None, "deleted");
    let deleted = chat(&mut client, ClientAction::Execute(Box::new(deleted))).await;
    execute(
        &mut client,
        Command::ArchiveSession {
            session_id: deleted.id,
            expected_revision: deleted.metadata_revision,
        },
    )
    .await;
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let private = chat(
        &mut owner,
        ClientAction::OpenEphemeral {
            request: Box::new(fixture.create(None, "private")),
            environment: InlineEnvironment(String::new()),
        },
    )
    .await;

    assert_eq!(
        latest(&mut client, &here).await.map(|chat| chat.id),
        Some(target.id)
    );
    assert_eq!(
        latest(&mut client, &format!("{here}/"))
            .await
            .map(|chat| chat.id),
        Some(target.id)
    );
    assert_eq!(latest(&mut client, "/").await, None);
    assert_ne!(private.id, target.id);
    rejected(
        bounded(owner.request(ClientAction::LatestSessionAt { cwd: here.clone() })).await,
        ErrorCode::InvalidRequest,
    );
    // A reply in the older chat makes it the newest.
    append(&mut client, older.id, Role::User, "Again.").await;
    assert_eq!(
        latest(&mut client, &here).await.map(|chat| chat.id),
        Some(older.id)
    );
    daemon.stop().await;
}
