#![cfg(all(feature = "client", feature = "server"))]

use quip_runtime::{
    Client, EnvironmentStore, RuntimeError, RuntimePaths, commit_import, export_session,
    import_session, missing_import_directory, render_session_file, serve, stage_import,
};
use quip_types::*;
use std::{
    ffi::OsString,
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

const SECRET: &str = "sk-live-QUIP-EXPORT-SECRET-1234567890";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(30), future)
        .await
        .expect("local daemon operation must finish within thirty seconds")
}

struct Fixture {
    directory: TempDir,
    paths: RuntimePaths,
}

struct Daemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<quip_runtime::Result<()>>>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

impl Daemon {
    async fn stop(mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        bounded(self.task.take().unwrap()).await.unwrap().unwrap();
    }
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip-transfer-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path().join("state");
        let config = directory.path().join("config");
        for path in [&state, &config, &directory.path().join("work")] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let paths = RuntimePaths::new(state, config).unwrap();
        Self { directory, paths }
    }

    fn work(&self) -> PathBuf {
        fs::canonicalize(self.directory.path().join("work")).unwrap()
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

    fn staged(&self) -> Vec<PathBuf> {
        fs::read_dir(self.paths.state.join("transfers"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    bounded(client.request(action)).await.unwrap()
}

async fn execute(client: &mut Client, command: Command) -> CommandResult {
    match ask(
        client,
        ClientAction::Execute(Box::new(CommandRequest::new(command))),
    )
    .await
    {
        ServerResult::Command(outcome) => outcome.result,
        other => panic!("unexpected {other:?}"),
    }
}

async fn session(client: &mut Client, session_id: SessionId) -> Session {
    match ask(client, ClientAction::GetSession { session_id }).await {
        ServerResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

async fn sessions(client: &mut Client) -> usize {
    match ask(client, ClientAction::ListSessions { limit: 100 }).await {
        ServerResult::Sessions(sessions) => sessions.len(),
        other => panic!("unexpected {other:?}"),
    }
}

/// Every node payload in a chat, oldest first.
async fn payloads(client: &mut Client, session_id: SessionId) -> Vec<NodePayload> {
    let ServerResult::SessionTree(page) = ask(
        client,
        ClientAction::ReadSessionTree {
            session_id,
            after: None,
            limit: 256,
        },
    )
    .await
    else {
        panic!("expected the session tree");
    };
    assert!(page.next.is_none());
    let mut payloads = Vec::new();
    for entry in page.entries.iter().rev() {
        let ServerResult::SessionNode(node) = ask(
            client,
            ClientAction::GetSessionNode {
                session_id,
                node_id: entry.id,
            },
        )
        .await
        else {
            panic!("expected a node");
        };
        payloads.push(node.payload);
    }
    payloads
}

/// A chat whose environment snapshot holds a credential-like value.
async fn chat_with_secret_environment(fixture: &Fixture, client: &mut Client) -> Session {
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save([
            (OsString::from("OPENAI_API_KEY"), OsString::from(SECRET)),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        ])
        .unwrap();
    let CommandResult::Session(chat) = execute(
        client,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: fixture.work().to_str().unwrap().into(),
            name: "Secret check".into(),
            environment: Some(environment),
            tools: None,
        },
    )
    .await
    else {
        panic!("expected a session");
    };
    for text in ["First <question>", "Second & final"] {
        let current = session(client, chat.id).await;
        let ServerResult::Branch(branch) = ask(
            client,
            ClientAction::GetBranch {
                branch_id: current.active_branch,
            },
        )
        .await
        else {
            panic!("expected a branch");
        };
        execute(
            client,
            Command::AppendNode {
                session_id: chat.id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, text)),
                lease: None,
                consume_mail: None,
            },
        )
        .await;
    }
    session(client, chat.id).await
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn exports_exclude_environment_snapshots_and_import_creates_a_new_bound_chat() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = chat_with_secret_environment(&fixture, &mut client).await;
    let source_environment = chat.environment.unwrap();
    let out = fixture.directory.path();

    let html = bounded(export_session(
        &mut client,
        chat.id,
        SessionExportFormat::Html,
        &out.join("chat.html"),
    ))
    .await
    .unwrap();
    let jsonl = bounded(export_session(
        &mut client,
        chat.id,
        SessionExportFormat::Jsonl,
        &out.join("chat.jsonl"),
    ))
    .await
    .unwrap();
    for exported in [&html, &jsonl] {
        let text = fs::read_to_string(&exported.path).unwrap();
        assert_eq!(text.len() as u64, exported.bytes);
        assert!(!text.contains(SECRET), "{}", exported.path.display());
        assert!(!text.contains("OPENAI_API_KEY"));
        assert!(!text.contains(&source_environment.to_string()));
        assert_eq!(mode(&exported.path), 0o600);
    }
    let page = fs::read_to_string(&html.path).unwrap();
    assert!(page.contains("First &lt;question&gt;"));
    assert!(page.contains("Second &amp; final"));
    assert!(fixture.staged().is_empty(), "{:?}", fixture.staged());

    let target = fixture.work().join("elsewhere");
    fs::create_dir(&target).unwrap();
    let receipt = bounded(import_session(
        &mut client,
        &fixture.paths,
        &jsonl.path,
        Some(&target),
    ))
    .await
    .unwrap();
    assert!(receipt.applied);
    assert_eq!(receipt.format, SessionImportFormat::Quip);
    assert_ne!(receipt.session.id, chat.id);
    assert_eq!(receipt.session.name, "Secret check");
    assert_eq!(receipt.session.cwd, target.to_str().unwrap());
    let environment = receipt.session.environment.unwrap();
    assert_ne!(environment, source_environment);
    assert!(
        fixture
            .paths
            .state
            .join(format!("environments/{environment}.json"))
            .exists()
    );

    let before = sessions(&mut client).await;
    let again = bounded(import_session(
        &mut client,
        &fixture.paths,
        &jsonl.path,
        None,
    ))
    .await
    .unwrap();
    assert!(!again.applied);
    assert_eq!(again.session.id, receipt.session.id);
    assert_eq!(sessions(&mut client).await, before);

    // An imported chat is history: running it needs a new user turn.
    let reply = bounded(
        client.request(ClientAction::Execute(Box::new(CommandRequest::new(
            Command::BeginRun {
                id: RunId::new(),
                session_id: receipt.session.id,
                branch_id: receipt.session.active_branch,
            },
        )))),
    )
    .await;
    assert!(
        matches!(&reply, Err(RuntimeError::Remote(error)) if error.message.contains("new user turn")),
        "{reply:?}"
    );

    let round_trip = bounded(export_session(
        &mut client,
        receipt.session.id,
        SessionExportFormat::Html,
        &out.join("copy.html"),
    ))
    .await
    .unwrap();
    assert!(
        fs::read_to_string(round_trip.path)
            .unwrap()
            .contains("Second &amp; final")
    );
    assert!(fixture.staged().is_empty());
    daemon.stop().await;
}

#[tokio::test]
async fn reimporting_a_deleted_chats_file_returns_it_still_deleted() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = chat_with_secret_environment(&fixture, &mut client).await;
    let file = fixture.directory.path().join("chat.jsonl");
    bounded(export_session(
        &mut client,
        chat.id,
        SessionExportFormat::Jsonl,
        &file,
    ))
    .await
    .unwrap();
    let work = fixture.work();
    let imported = bounded(import_session(
        &mut client,
        &fixture.paths,
        &file,
        Some(&work),
    ))
    .await
    .unwrap()
    .session;
    let CommandResult::Session(deleted) = execute(
        &mut client,
        Command::ArchiveSession {
            session_id: imported.id,
            expected_revision: imported.metadata_revision,
        },
    )
    .await
    else {
        panic!("expected the deleted chat");
    };
    assert!(deleted.archived);

    // The same bytes name the same chat, which stays deleted until restored.
    let again = bounded(import_session(
        &mut client,
        &fixture.paths,
        &file,
        Some(&work),
    ))
    .await
    .unwrap();
    assert!(!again.applied);
    assert_eq!(again.session.id, imported.id);
    assert!(again.session.archived);
    let bound = bounded(client.request(ClientAction::BindSession {
        session_id: imported.id,
    }))
    .await;
    assert!(
        matches!(&bound, Err(RuntimeError::Remote(error))
        if error.message == format!(
            "This chat was deleted. Restore it with quip session unarchive {}.",
            imported.id
        )),
        "{bound:?}"
    );
    assert!(fixture.staged().is_empty(), "{:?}", fixture.staged());
    daemon.stop().await;
}

#[tokio::test]
async fn legacy_sessions_import_once_and_invalid_files_create_nothing() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/baseline/branches-v3.input.jsonl");
    let receipt = bounded(import_session(
        &mut client,
        &fixture.paths,
        &legacy,
        Some(&fixture.work()),
    ))
    .await
    .unwrap();
    assert!(receipt.applied);
    assert_eq!(receipt.format, SessionImportFormat::LegacyV3);
    assert_eq!(receipt.session.cwd, fixture.work().to_str().unwrap());
    assert!(receipt.session.environment.is_some());
    // The file's system message becomes an inert marker, so the chat runs
    // under this machine's system prompt.
    let payloads = payloads(&mut client, receipt.session.id).await;
    assert!(
        payloads.contains(&NodePayload::ImportedMetadata(ImportedMetadata::Custom {
            kind: "imported system prompt (not used)".into(),
        }))
    );
    assert!(!payloads.iter().any(|payload| matches!(
        payload,
        NodePayload::SystemPatch(_)
            | NodePayload::Message(Message {
                role: Role::System,
                ..
            })
    )));
    assert!(!format!("{payloads:?}").contains("Base fixture instructions."));
    let again = bounded(import_session(&mut client, &fixture.paths, &legacy, None))
        .await
        .unwrap();
    assert!(!again.applied);
    assert_eq!(again.session.id, receipt.session.id);
    let exported = bounded(export_session(
        &mut client,
        receipt.session.id,
        SessionExportFormat::Jsonl,
        &fixture.directory.path().join("legacy.jsonl"),
    ))
    .await
    .unwrap();
    let text = fs::read_to_string(&exported.path).unwrap();
    // The export carries the import's revision record, the one record type
    // whose name ends so.
    assert!(text.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line).unwrap()["type"]
            .as_str()
            .is_some_and(|kind| kind.ends_with("_revision"))
    }));

    let before = sessions(&mut client).await;
    let bogus = fixture.directory.path().join("bogus.jsonl");
    for contents in [
        &b"{\"type\":\"session\",\"version\":2,\"id\":\"old\"}\n"[..],
        b"not json at all\n",
        b"{\"type\":\"quip_session\"}\n",
    ] {
        fs::write(&bogus, contents).unwrap();
        let failed = bounded(import_session(&mut client, &fixture.paths, &bogus, None)).await;
        assert!(failed.is_err(), "{contents:?}");
    }
    // A truncated native export is refused as a whole.
    let truncated = fixture.directory.path().join("truncated.jsonl");
    fs::write(&truncated, &text.as_bytes()[..text.len() / 2]).unwrap();
    let failed = bounded(import_session(
        &mut client,
        &fixture.paths,
        &truncated,
        None,
    ))
    .await;
    assert!(
        matches!(&failed, Err(RuntimeError::Remote(error)) if error.message.contains("truncated")),
        "{failed:?}"
    );
    assert_eq!(sessions(&mut client).await, before);
    daemon.stop().await;
    assert!(fixture.staged().is_empty());
}

#[tokio::test]
async fn a_new_import_whose_snapshot_disappeared_is_refused_before_it_commits() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = chat_with_secret_environment(&fixture, &mut client).await;
    let native = fixture.directory.path().join("chat.jsonl");
    bounded(export_session(
        &mut client,
        chat.id,
        SessionExportFormat::Jsonl,
        &native,
    ))
    .await
    .unwrap();
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/baseline/branches-v3.input.jsonl");
    let work = fixture.work();
    let store = EnvironmentStore::open(&fixture.paths.state).unwrap();
    for source in [&native, &legacy] {
        let before = sessions(&mut client).await;
        let gone = store
            .save([(OsString::from("PATH"), OsString::from("/bin"))])
            .unwrap();
        fs::remove_file(
            fixture
                .paths
                .state
                .join(format!("environments/{gone}.json")),
        )
        .unwrap();
        let preview = bounded(stage_import(&mut client, source)).await.unwrap();
        assert_eq!(preview.existing, None);
        let refused = bounded(client.request(ClientAction::SessionTransfer(Box::new(
            SessionTransferAction::Commit {
                environment: Some(gone),
                cwd: Some(work.to_str().unwrap().into()),
            },
        ))))
        .await;
        assert!(
            matches!(&refused, Err(RuntimeError::Remote(error))
                if error.code == ErrorCode::InvalidRequest
                    && error.message == "the captured environment snapshot disappeared or is not a private file of this user; capture the environment again and retry"),
            "{refused:?}"
        );
        assert_eq!(sessions(&mut client).await, before);
        // The staged file stays, and a fresh capture commits it.
        let receipt = bounded(commit_import(
            &mut client,
            &fixture.paths,
            &preview,
            Some(&work),
        ))
        .await
        .unwrap();
        assert!(receipt.applied, "{}", source.display());
        assert_eq!(sessions(&mut client).await, before + 1);
    }
    daemon.stop().await;
    assert!(fixture.staged().is_empty());
}

/// Wait for the daemon to discard staged files after a connection closes.
async fn no_staged_files(fixture: &Fixture) {
    bounded(async {
        while !fixture.staged().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn staged_imports_wait_for_a_directory_and_report_missing_files() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let missing = fixture.directory.path().join("absent.jsonl");
    let failed = bounded(stage_import(&mut client, &missing)).await;
    assert!(
        matches!(&failed, Err(error) if error.to_string() == format!("File not found: {}", missing.display())),
        "{failed:?}"
    );

    // The session fixture records a directory that does not exist here. The
    // verified file stays staged until the client commits or disconnects.
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/baseline/branches-v3.input.jsonl");
    let before = sessions(&mut client).await;
    let mut staging = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let preview = bounded(stage_import(&mut staging, &legacy)).await.unwrap();
    assert_eq!(preview.format, SessionImportFormat::LegacyV3);
    assert_eq!(
        missing_import_directory(&preview),
        Some("/synthetic/projects/Caf\u{e9} \u{65e5}\u{672c}\u{8a9e}")
    );
    assert!(!fixture.staged().is_empty());
    drop(staging);
    no_staged_files(&fixture).await;
    assert_eq!(sessions(&mut client).await, before);

    let preview = bounded(stage_import(&mut client, &legacy)).await.unwrap();
    let receipt = bounded(commit_import(
        &mut client,
        &fixture.paths,
        &preview,
        Some(&fixture.work()),
    ))
    .await
    .unwrap();
    assert!(receipt.applied);
    assert_eq!(receipt.session.cwd, fixture.work().to_str().unwrap());

    // A repeated file names its chat and needs no directory.
    let preview = bounded(stage_import(&mut client, &legacy)).await.unwrap();
    assert_eq!(preview.existing, Some(receipt.session.id));
    assert_eq!(missing_import_directory(&preview), None);
    let again = bounded(commit_import(&mut client, &fixture.paths, &preview, None))
        .await
        .unwrap();
    assert!(!again.applied);
    assert_eq!(again.session.id, receipt.session.id);
    no_staged_files(&fixture).await;
    daemon.stop().await;
}

#[tokio::test]
async fn ephemeral_chats_cannot_be_exported() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let action =
        EnvironmentStore::create_session(&fixture.paths.state, &fixture.work(), true).unwrap();
    let ServerResult::Command(outcome) = ask(&mut client, action).await else {
        panic!("expected an ephemeral chat");
    };
    let CommandResult::Session(chat) = outcome.result else {
        panic!("expected a session");
    };
    let mut other = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let failed = bounded(export_session(
        &mut other,
        chat.id,
        SessionExportFormat::Html,
        &fixture.directory.path().join("ephemeral.html"),
    ))
    .await;
    assert!(
        matches!(&failed, Err(RuntimeError::Remote(error)) if error.message.contains("ephemeral")),
        "{failed:?}"
    );
    assert!(!fixture.directory.path().join("ephemeral.html").exists());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn offline_render_names_the_recorded_session() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = chat_with_secret_environment(&fixture, &mut client).await;
    let jsonl = bounded(export_session(
        &mut client,
        chat.id,
        SessionExportFormat::Jsonl,
        &fixture.directory.path().join("chat.jsonl"),
    ))
    .await
    .unwrap();
    daemon.stop().await;
    let output = fixture.directory.path().join("offline.html");
    let exported = render_session_file(&jsonl.path, &output).unwrap();
    assert_eq!(exported.path, output);
    let page = fs::read_to_string(&output).unwrap();
    assert!(page.contains(&format!("<h1>Session: {}</h1>", chat.id)));
    assert!(page.contains("Updated:"));
    assert!(page.contains("Second &amp; final"));
    assert!(!page.contains(SECRET));
}

#[test]
fn offline_render_accepts_quip_exports_and_legacy_sessions() {
    let directory = tempfile::tempdir().unwrap();
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/baseline/branches-v3.input.jsonl");
    let output = directory.path().join("legacy.html");
    let exported = render_session_file(&legacy, &output).unwrap();
    assert_eq!(exported.path, output);
    let page = fs::read_to_string(&exported.path).unwrap();
    assert!(page.starts_with("<!DOCTYPE html>"));
    assert!(page.contains("FIXTURE-RECEIPT-17"));
    assert!(page.contains("<h1>Session: fixture-branches-v3</h1>"));
    assert!(!page.contains("Updated:"));
    assert!(page.contains("Base fixture instructions."));
    assert!(page.contains("id=\"other-branches\""));
    assert!(!page.contains("<script"));

    let bogus = directory.path().join("bogus.jsonl");
    fs::write(&bogus, b"{}\n").unwrap();
    let failed = render_session_file(&bogus, &directory.path().join("bogus.html"));
    assert!(failed.is_err());
    assert!(!directory.path().join("bogus.html").exists());
    let leftovers: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().ends_with(".part"))
        .collect();
    assert!(leftovers.is_empty());
}
