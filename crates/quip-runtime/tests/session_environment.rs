#![cfg(all(feature = "client", feature = "server"))]

//! Environment bindings over IPC: the requests that change a chat's snapshot
//! or directory are checked by the daemon before they reach the journal.

use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths, serve};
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

async fn append(client: &mut Client, chat: &Session, text: &str) {
    let branch = match bounded(client.request(ClientAction::GetBranch {
        branch_id: chat.active_branch,
    }))
    .await
    .unwrap()
    {
        ServerResult::Branch(branch) => branch,
        other => panic!("expected a branch, got {other:?}"),
    };
    execute(
        client,
        Command::AppendNode {
            session_id: chat.id,
            branch_id: chat.active_branch,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, text)),
            lease: None,
            consume_mail: None,
        },
    )
    .await
    .unwrap();
}

fn fork(chat: &Session, cwd: Option<String>, environment: Option<EnvironmentId>) -> CommandRequest {
    CommandRequest::new(Command::ForkSession {
        source_session_id: chat.id,
        expected_revision: chat.metadata_revision,
        expected_context_revision: 1,
        target: SessionForkTarget::ActiveLeaf,
        id: SessionId::new(),
        branch_id: BranchId::new(),
        cwd,
        environment,
    })
}

#[tokio::test]
async fn forks_into_a_chosen_directory_or_snapshot_are_checked_before_they_commit() {
    let fixture = Fixture::new();
    let root = fixture.cwd();
    let project = format!("{root}/project");
    fs::create_dir(&project).unwrap();
    let link = format!("{root}/link");
    std::os::unix::fs::symlink(&project, &link).unwrap();
    let file = format!("{root}/file");
    fs::write(&file, "not a directory").unwrap();
    // The daemon claims an empty state directory before snapshots are saved.
    let (_daemon, mut client) = fixture.start().await;
    let snapshots = EnvironmentStore::open(&fixture.paths.state).unwrap();
    let snapshot = snapshots
        .save([("QUIP_FORK_CHECK".into(), "1".into())])
        .unwrap();
    let directory = fixture.paths.state.join("environments");
    let loose = snapshots
        .save([("QUIP_FORK_CHECK".into(), "2".into())])
        .unwrap();
    fs::set_permissions(
        directory.join(format!("{loose}.json")),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let linked = EnvironmentId::new();
    std::os::unix::fs::symlink(
        directory.join(format!("{snapshot}.json")),
        directory.join(format!("{linked}.json")),
    )
    .unwrap();

    let chat = create(&mut client, &project).await;
    append(&mut client, &chat, "copy me").await;
    let before = last_event(&mut client).await;
    for (cwd, environment, problem) in [
        (Some(link.clone()), None, "working directory"),
        (
            Some(format!("{project}/missing")),
            None,
            "working directory",
        ),
        (Some(file.clone()), None, "working directory"),
        (Some("relative".to_owned()), None, "working directory"),
        (None, Some(EnvironmentId::new()), "environment snapshot"),
        (None, Some(loose), "environment snapshot"),
        (None, Some(linked), "environment snapshot"),
        (Some(project.clone()), Some(loose), "environment snapshot"),
    ] {
        let error = execute_request(&mut client, &fork(&chat, cwd, environment))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.message.contains(problem), "{}", error.message);
    }
    assert_eq!(last_event(&mut client).await, before);

    // An unchanged fork needs no checks.
    let plain = execute_request(&mut client, &fork(&chat, None, None))
        .await
        .unwrap();
    let CommandResult::Session(copy) = plain.result else {
        panic!("expected a session");
    };
    assert_eq!(
        (copy.cwd.as_str(), copy.environment),
        (project.as_str(), chat.environment)
    );

    let request = fork(&chat, Some(root.clone()), Some(snapshot));
    let outcome = execute_request(&mut client, &request).await.unwrap();
    let CommandResult::Session(copy) = &outcome.result else {
        panic!("expected a session");
    };
    assert_eq!(copy.cwd, root);
    assert_eq!(copy.environment, Some(snapshot));
    assert_eq!(copy.binding, None);

    // A committed fork returns its receipt even after its snapshot is gone.
    fs::remove_file(directory.join(format!("{snapshot}.json"))).unwrap();
    assert_eq!(
        execute_request(&mut client, &request).await.unwrap(),
        outcome
    );
}
