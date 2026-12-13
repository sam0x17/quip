#![cfg(all(feature = "client", feature = "server"))]

//! Environment bindings over IPC: the requests that change a chat's snapshot
//! or directory are checked by the daemon before they reach the journal, a
//! purge deletes only the snapshots no chat names, and a listing pages the
//! snapshot files and names the chats whose snapshot is gone.

use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths, serve};
use quip_types::*;
use std::{
    ffi::OsString,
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

async fn create(fixture: &Fixture, client: &mut Client, cwd: &str) -> Session {
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save([(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))])
        .unwrap();
    let outcome = execute(
        client,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.into(),
            name: "Chat".into(),
            environment: Some(environment),
            tools: None,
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
    let chat = create(&fixture, &mut client, &fixture.cwd()).await;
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

    let chat = create(&fixture, &mut client, &project).await;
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

async fn change(
    client: &mut Client,
    request: &CommandRequest,
) -> std::result::Result<CommandOutcome, ProtocolError> {
    match bounded(client.request(ClientAction::SessionEnvironment(Box::new(request.clone())))).await
    {
        Ok(ServerResult::Command(outcome)) => Ok(*outcome),
        Ok(other) => panic!("expected a command receipt, got {other:?}"),
        Err(RuntimeError::Remote(error)) => Err(error),
        Err(error) => panic!("request failed: {error}"),
    }
}

fn refresh(chat: &Session, environment: EnvironmentId, cwd: Option<String>) -> CommandRequest {
    CommandRequest::new(Command::RefreshSessionEnvironment {
        session_id: chat.id,
        expected_revision: chat.metadata_revision,
        environment,
        cwd,
        descendants: true,
    })
}

fn set_override(chat: &Session, cwd: Option<String>) -> CommandRequest {
    CommandRequest::new(Command::SetSessionCwdOverride {
        session_id: chat.id,
        expected_revision: chat.metadata_revision,
        cwd,
        descendants: true,
    })
}

fn bound(outcome: &CommandOutcome) -> (&Session, &[SessionId], bool) {
    match &outcome.result {
        CommandResult::EnvironmentBound {
            session,
            descendants,
            live_run,
        } => (session, descendants, *live_run),
        other => panic!("expected a binding receipt, got {other:?}"),
    }
}

#[tokio::test]
async fn a_refresh_or_override_is_checked_before_it_commits_and_values_stay_out_of_replies() {
    let fixture = Fixture::new();
    let root = fixture.cwd();
    let project = format!("{root}/project");
    let moved = format!("{root}/moved");
    for directory in [&project, &moved] {
        fs::create_dir(directory).unwrap();
    }
    let link = format!("{root}/link");
    std::os::unix::fs::symlink(&moved, &link).unwrap();
    let file = format!("{root}/file");
    fs::write(&file, "not a directory").unwrap();
    let (_daemon, mut client) = fixture.start().await;
    let snapshots = EnvironmentStore::open(&fixture.paths.state).unwrap();
    let directory = fixture.paths.state.join("environments");
    let path = |id: EnvironmentId| directory.join(format!("{id}.json"));
    let marker = "quip-binding-marker-5f0e";
    let save = |variables: &[(&str, &str)]| {
        snapshots
            .save(
                variables
                    .iter()
                    .map(|(name, value)| ((*name).into(), (*value).into()))
                    .collect::<Vec<(std::ffi::OsString, std::ffi::OsString)>>(),
            )
            .unwrap()
    };
    let loose = save(&[("QUIP_MARKER", marker)]);
    fs::set_permissions(path(loose), fs::Permissions::from_mode(0o644)).unwrap();
    let target = save(&[("QUIP_MARKER", marker)]);
    let linked = EnvironmentId::new();
    std::os::unix::fs::symlink(path(target), path(linked)).unwrap();
    let damaged = EnvironmentId::new();
    fs::write(path(damaged), format!("{{\"variables\":\"{marker}")).unwrap();
    fs::set_permissions(path(damaged), fs::Permissions::from_mode(0o600)).unwrap();
    let no_shell = save(&[
        ("SHELL", "/nonexistent/quip-shell"),
        ("QUIP_MARKER", marker),
    ]);
    let relative_shell = save(&[("SHELL", "sh")]);

    let chat = create(&fixture, &mut client, &project).await;
    let before = last_event(&mut client).await;
    let unusable = |environment, problem| ErrorDetail::EnvironmentUnavailable {
        session_id: chat.id,
        environment: Some(environment),
        problem,
    };
    let absent = EnvironmentId::new();
    for (environment, problem) in [
        (absent, EnvironmentProblem::Missing),
        (loose, EnvironmentProblem::Unreadable),
        (linked, EnvironmentProblem::Unreadable),
        (damaged, EnvironmentProblem::Invalid),
        (no_shell, EnvironmentProblem::InvalidShell),
        (relative_shell, EnvironmentProblem::InvalidShell),
    ] {
        let error = change(&mut client, &refresh(&chat, environment, None))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(error.detail, Some(unusable(environment, problem)));
        let reply = serde_json::to_string(&error).unwrap();
        assert!(!reply.contains(marker), "{reply}");
        assert!(!reply.contains("QUIP_MARKER"), "{reply}");
    }
    let usable = save(&[("QUIP_MARKER", marker)]);
    for cwd in [
        link.clone(),
        format!("{project}/missing"),
        file.clone(),
        "relative".to_owned(),
    ] {
        for request in [
            refresh(&chat, usable, Some(cwd.clone())),
            set_override(&chat, Some(cwd.clone())),
        ] {
            let error = change(&mut client, &request).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest);
            assert!(
                error.message.contains("working directory"),
                "{}",
                error.message
            );
        }
    }
    let error = change(
        &mut client,
        &CommandRequest::new(Command::RenameSession {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            name: "renamed".into(),
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(last_event(&mut client).await, before);

    // A snapshot without SHELL runs with /bin/sh, as one captured at creation does.
    let request = refresh(&chat, usable, None);
    let outcome = change(&mut client, &request).await.unwrap();
    let (session, descendants, live_run) = bound(&outcome);
    assert_eq!(session.environment, Some(usable));
    assert_eq!(session.environment_revision(), 2);
    assert_eq!(session.environment_source(), EnvironmentSource::Refreshed);
    assert!(descendants.is_empty());
    assert!(!live_run);
    let reply = serde_json::to_string(&outcome).unwrap();
    assert!(!reply.contains(marker), "{reply}");

    // A retry of the committed refresh gets its receipt even after the
    // snapshot is gone, without checking it again.
    fs::remove_file(path(usable)).unwrap();
    assert_eq!(change(&mut client, &request).await.unwrap(), outcome);

    let current = session.clone();
    let outcome = change(&mut client, &set_override(&current, Some(moved.clone())))
        .await
        .unwrap();
    let (session, _, _) = bound(&outcome);
    assert_eq!(session.cwd, project);
    assert_eq!(session.effective_cwd(), moved);
    let current = session.clone();
    let outcome = change(&mut client, &set_override(&current, None))
        .await
        .unwrap();
    assert_eq!(bound(&outcome).0.effective_cwd(), project);
}

#[tokio::test]
async fn a_new_chat_whose_snapshot_disappeared_is_refused_until_it_has_committed() {
    let fixture = Fixture::new();
    let (_daemon, mut client) = fixture.start().await;
    let store = EnvironmentStore::open(&fixture.paths.state).unwrap();
    let snapshot = |id: EnvironmentId| {
        fixture
            .paths
            .state
            .join("environments")
            .join(format!("{id}.json"))
    };
    let creation = |environment| {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: fixture.cwd(),
            name: "Chat".into(),
            environment: Some(environment),
            tools: None,
        })
    };
    let created = |request: &CommandRequest| match &request.command {
        Command::CreateSession { id, .. } => *id,
        _ => unreachable!(),
    };
    let before = last_event(&mut client).await;

    // Purged between capture and the command: only the file's metadata is
    // read, so the refusal is the same however the file got its state.
    let gone = store
        .save([(OsString::from("PATH"), OsString::from("/bin"))])
        .unwrap();
    fs::remove_file(snapshot(gone)).unwrap();
    let request = creation(gone);
    let error = execute_request(&mut client, &request).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(
        error.message,
        "the new chat's environment snapshot disappeared or is not a private file of this user; capture the environment again and retry"
    );
    assert_eq!(
        error.detail,
        Some(ErrorDetail::EnvironmentUnavailable {
            session_id: created(&request),
            environment: Some(gone),
            problem: EnvironmentProblem::Missing,
        })
    );
    let shared = store
        .save([(OsString::from("PATH"), OsString::from("/bin"))])
        .unwrap();
    fs::set_permissions(snapshot(shared), fs::Permissions::from_mode(0o644)).unwrap();
    let error = execute_request(&mut client, &creation(shared))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.detail,
            Some(ErrorDetail::EnvironmentUnavailable {
                problem: EnvironmentProblem::Unreadable,
                ..
            })
        ),
        "{error:?}"
    );
    assert_eq!(last_event(&mut client).await, before);

    // Once the chat exists, a retry gets its receipt even after a purge.
    let kept = store
        .save([(OsString::from("PATH"), OsString::from("/bin"))])
        .unwrap();
    let request = creation(kept);
    let first = execute_request(&mut client, &request).await.unwrap();
    fs::remove_file(snapshot(kept)).unwrap();
    assert_eq!(execute_request(&mut client, &request).await.unwrap(), first);
}

async fn purge(
    client: &mut Client,
    grace_ms: u64,
    dry_run: bool,
) -> std::result::Result<PurgeReport, ProtocolError> {
    match bounded(
        client.request(ClientAction::Environments(EnvironmentAction::Purge {
            grace_ms,
            dry_run,
        })),
    )
    .await
    {
        Ok(ServerResult::EnvironmentPurge(report)) => Ok(report),
        Ok(other) => panic!("expected a purge report, got {other:?}"),
        Err(RuntimeError::Remote(error)) => Err(error),
        Err(error) => panic!("request failed: {error}"),
    }
}

#[tokio::test]
async fn a_purge_deletes_only_old_snapshots_that_no_chat_names() {
    let fixture = Fixture::new();
    let (_daemon, mut client) = fixture.start().await;
    let store = EnvironmentStore::open(&fixture.paths.state).unwrap();
    let directory = fixture.paths.state.join("environments");
    let snapshot = |id: EnvironmentId| directory.join(format!("{id}.json"));
    let age = |id: EnvironmentId| {
        fs::File::options()
            .write(true)
            .open(snapshot(id))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600))
            .unwrap();
    };
    let save = || {
        store
            .save([(OsString::from("PATH"), OsString::from("/bin"))])
            .unwrap()
    };
    let cwd = fixture.cwd();
    let live = create(&fixture, &mut client, &cwd).await;
    let deleted = create(&fixture, &mut client, &cwd).await;
    execute(
        &mut client,
        Command::ArchiveSession {
            session_id: deleted.id,
            expected_revision: deleted.metadata_revision,
        },
    )
    .await
    .unwrap();
    // A refresh leaves the chat's previous snapshot named by no chat.
    let refreshed = create(&fixture, &mut client, &cwd).await;
    let previous = refreshed.environment.unwrap();
    let current = save();
    change(&mut client, &refresh(&refreshed, current, None))
        .await
        .unwrap();
    // Captured and never named, as after a declined import or a lost reply.
    let stray = save();
    let fresh = save();
    let named = [live, deleted]
        .iter()
        .map(|chat| chat.environment.unwrap())
        .chain([current])
        .collect::<Vec<_>>();
    for id in named.iter().copied().chain([previous, stray]) {
        age(id);
    }
    let before = last_event(&mut client).await;

    // Less than five minutes of grace is refused before anything is read.
    let error = purge(&mut client, MIN_PURGE_GRACE_MS - 1, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(
        error.message,
        "a purge keeps snapshots modified within the last 5 minutes at least"
    );

    let mut stale = vec![previous, stray];
    stale.sort();
    let expected = |dry_run| PurgeReport {
        dry_run,
        deleted: stale.clone(),
        temporaries_removed: 0,
        kept_referenced: 3,
        kept_recent: 1,
        skipped: 0,
        failed: 0,
    };
    assert_eq!(
        purge(&mut client, DEFAULT_PURGE_GRACE_MS, true)
            .await
            .unwrap(),
        expected(true)
    );
    assert!(snapshot(previous).exists() && snapshot(stray).exists());
    assert_eq!(
        purge(&mut client, DEFAULT_PURGE_GRACE_MS, false)
            .await
            .unwrap(),
        expected(false)
    );
    for id in &stale {
        assert!(!snapshot(*id).exists());
    }
    for id in named.iter().chain([&fresh]) {
        assert!(snapshot(*id).exists());
    }
    // A purge writes nothing to the journal.
    assert_eq!(last_event(&mut client).await, before);

    // A connection bound to an ephemeral chat reaches the same store.
    let open =
        EnvironmentStore::create_session(&fixture.paths.state, fixture.directory.path(), true)
            .unwrap();
    let mut ephemeral = Client::connect(&fixture.paths).await.unwrap();
    bounded(ephemeral.request(open)).await.unwrap();
    assert_eq!(
        purge(&mut ephemeral, DEFAULT_PURGE_GRACE_MS, false)
            .await
            .unwrap(),
        PurgeReport {
            deleted: Vec::new(),
            ..expected(false)
        }
    );
}

async fn list(
    client: &mut Client,
    after: Option<EnvironmentId>,
    limit: u16,
) -> std::result::Result<EnvironmentPage, ProtocolError> {
    match bounded(
        client.request(ClientAction::Environments(EnvironmentAction::List {
            after,
            limit,
        })),
    )
    .await
    {
        Ok(ServerResult::EnvironmentList(page)) => Ok(page),
        Ok(other) => panic!("expected a snapshot page, got {other:?}"),
        Err(RuntimeError::Remote(error)) => Err(error),
        Err(error) => panic!("request failed: {error}"),
    }
}

#[tokio::test]
async fn a_listing_pages_the_snapshots_by_id_and_names_the_chats_whose_snapshot_is_gone() {
    let fixture = Fixture::new();
    let (_daemon, mut client) = fixture.start().await;
    let store = EnvironmentStore::open(&fixture.paths.state).unwrap();
    let directory = fixture.paths.state.join("environments");
    let snapshot = |id: EnvironmentId| directory.join(format!("{id}.json"));
    let marker = format!("listing-marker-{}", SessionId::new());
    let cwd = fixture.cwd();
    let live = create(&fixture, &mut client, &cwd).await;
    let gone = create(&fixture, &mut client, &cwd).await;
    fs::remove_file(snapshot(gone.environment.unwrap())).unwrap();
    let deleted = create(&fixture, &mut client, &cwd).await;
    execute(
        &mut client,
        Command::ArchiveSession {
            session_id: deleted.id,
            expected_revision: deleted.metadata_revision,
        },
    )
    .await
    .unwrap();
    // A refresh leaves the previous snapshot named by no chat; the new one
    // holds a value that no reply may carry.
    let refreshed = create(&fixture, &mut client, &cwd).await;
    let previous = refreshed.environment.unwrap();
    let current = store
        .save([(OsString::from("LISTING_SECRET"), OsString::from(&marker))])
        .unwrap();
    change(&mut client, &refresh(&refreshed, current, None))
        .await
        .unwrap();
    let before = last_event(&mut client).await;

    for limit in [0, MAX_ENVIRONMENT_PAGE + 1] {
        let error = list(&mut client, None, limit).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(
            error.message,
            "a snapshot page lists between 1 and 500 snapshots"
        );
    }
    let mut ids = [
        live.environment.unwrap(),
        gone.environment.unwrap(),
        deleted.environment.unwrap(),
        previous,
        current,
    ];
    ids.sort();
    let whole = list(&mut client, None, MAX_ENVIRONMENT_PAGE).await.unwrap();
    assert_eq!(whole.next, None);
    assert_eq!(
        whole.missing,
        [SnapshotHolder {
            session_id: gone.id,
            environment: gone.environment.unwrap(),
        }]
    );
    let listed: Vec<_> = whole.items.iter().map(|item| item.id).collect();
    let files: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| *id != gone.environment.unwrap())
        .collect();
    assert_eq!(listed, files);
    let item = |id: EnvironmentId| whole.items.iter().find(|item| item.id == id).unwrap();
    let counts = |id| {
        let item = item(id);
        (item.sessions, item.root_sessions, item.archived_sessions)
    };
    assert_eq!(counts(live.environment.unwrap()), (1, 1, 0));
    assert_eq!(counts(deleted.environment.unwrap()), (0, 0, 1));
    assert_eq!(counts(previous), (0, 0, 0));
    assert_eq!(counts(current), (1, 1, 0));
    let metadata = fs::metadata(snapshot(current)).unwrap();
    assert_eq!(item(current).bytes, metadata.len());
    let modified = metadata
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert_eq!(item(current).modified_at, modified);

    // Pages of two cover the same snapshots, each after the last.
    let mut paged = Vec::new();
    let mut missing = Vec::new();
    let mut after = None;
    loop {
        let page = list(&mut client, after, 2).await.unwrap();
        assert!(page.items.len() + page.missing.len() <= 2);
        paged.extend(page.items.iter().map(|item| item.id));
        missing.extend(page.missing);
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(paged, files);
    assert_eq!(missing, whole.missing);
    // A listing writes nothing to the journal and opens no snapshot.
    assert_eq!(last_event(&mut client).await, before);
    let reply = serde_json::to_string(&whole).unwrap();
    assert!(!reply.contains(&marker) && !reply.contains("LISTING_SECRET"));

    // A connection bound to an ephemeral chat lists the same store.
    let open =
        EnvironmentStore::create_session(&fixture.paths.state, fixture.directory.path(), true)
            .unwrap();
    let mut ephemeral = Client::connect(&fixture.paths).await.unwrap();
    bounded(ephemeral.request(open)).await.unwrap();
    assert_eq!(
        list(&mut ephemeral, None, MAX_ENVIRONMENT_PAGE)
            .await
            .unwrap(),
        whole
    );
}
