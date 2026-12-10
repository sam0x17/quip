#![cfg(all(feature = "client", feature = "server"))]

//! Environment bindings over IPC: the requests that change a chat's snapshot
//! or directory are checked by the daemon before they reach the journal.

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
    timeout(Duration::from_secs(5), future)
        .await
        .expect("local daemon operation must finish within five seconds")
}

struct Fixture {
    directory: TempDir,
    paths: RuntimePaths,
}

impl Fixture {
    fn new() -> Self {
        // A short explicit root also fits macOS's Unix socket path limit.
        let directory = tempfile::Builder::new()
            .prefix("quip-env-")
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

    /// The canonical form of the fixture directory, as clients send it.
    fn cwd(&self) -> String {
        fs::canonicalize(self.directory.path())
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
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

async fn execute(
    client: &mut Client,
    command: Command,
) -> std::result::Result<CommandOutcome, ProtocolError> {
    execute_request(client, &CommandRequest::new(command)).await
}

async fn execute_request(
    client: &mut Client,
    request: &CommandRequest,
) -> std::result::Result<CommandOutcome, ProtocolError> {
    match bounded(client.request(ClientAction::Execute(Box::new(request.clone())))).await {
        Ok(ServerResult::Command(outcome)) => Ok(*outcome),
        Ok(other) => panic!("expected a command receipt, got {other:?}"),
        Err(RuntimeError::Remote(error)) => Err(error),
        Err(error) => panic!("request failed: {error}"),
    }
}

async fn create(client: &mut Client, cwd: &str) -> Session {
    let outcome = execute(
        client,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.into(),
            name: "Chat".into(),
            environment: Some(EnvironmentId::new()),
        },
    )
    .await
    .unwrap();
    match outcome.result {
        CommandResult::Session(session) => session,
        other => panic!("expected a session, got {other:?}"),
    }
}

async fn last_event(client: &mut Client) -> EventSequence {
    match bounded(client.request(ClientAction::Status)).await.unwrap() {
        ServerResult::Status { last_event, .. } => last_event,
        other => panic!("expected status, got {other:?}"),
    }
}

#[tokio::test]
async fn plain_journal_commands_cannot_change_a_binding() {
    let fixture = Fixture::new();
    let (_daemon, mut client) = fixture.start().await;
    let chat = create(&mut client, &fixture.cwd()).await;
    let before = last_event(&mut client).await;
    for command in [
        Command::RefreshSessionEnvironment {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            environment: EnvironmentId::new(),
            cwd: None,
            descendants: true,
        },
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            cwd: Some("/".into()),
            descendants: true,
        },
    ] {
        let error = execute(&mut client, command).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(
            error.message.contains("session environment request"),
            "{}",
            error.message
        );
    }
    assert_eq!(last_event(&mut client).await, before);
}
