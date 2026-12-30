#![cfg(all(feature = "client", feature = "server"))]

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
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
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
            .prefix("quip-journal-")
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

    fn create(&self, environment: Option<EnvironmentId>) -> CommandRequest {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: self.directory.path().to_str().unwrap().into(),
            name: "initial chat".into(),
            environment,
            tools: None,
        })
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

#[tokio::test]
async fn checkout_is_live_and_only_visible_on_the_bound_sessions_opted_in_poll() {
    async fn poll(client: &mut Client, chat: &Session, checkout: bool) -> Option<String> {
        let action = ClientAction::GetSessionActivity {
            session_id: chat.id,
            branch_id: chat.active_branch,
            after: None,
            checkout,
        };
        if !checkout {
            let value = serde_json::to_value(&action).unwrap();
            assert!(value["data"].get("checkout").is_none());
            assert!(matches!(
                serde_json::from_value::<ClientAction>(value).unwrap(),
                ClientAction::GetSessionActivity {
                    checkout: false,
                    ..
                }
            ));
        }
        let result = ask(client, action).await;
        let ServerResult::SessionActivity {
            session,
            checkout: label,
            ..
        } = &result
        else {
            panic!("unexpected reply {result:?}")
        };
        assert_eq!(session.id, chat.id);
        if !checkout {
            assert!(
                serde_json::to_value(&result).unwrap()["data"]
                    .get("checkout")
                    .is_none()
            );
        }
        label.clone()
    }

    let fixture = Fixture::new();
    let git = fixture.directory.path().join(".git");
    fs::create_dir_all(git.join("refs/heads")).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let tip = git.join("refs/heads/main");
    fs::write(&tip, "a".repeat(40)).unwrap();
    let (daemon, mut client) = fixture.start().await;
    let a = session(&execute(&mut client, &fixture.create(None)).await);
    let b = session(&execute(&mut client, &fixture.create(None)).await);
    assert!(poll(&mut client, &a, true).await.is_none());
    ask(&mut client, ClientAction::BindSession { session_id: a.id }).await;
    for (bytes, expected) in [
        ("a".repeat(40), Some("main • aaaaaaaa")),
        ("b".repeat(40), Some("main • bbbbbbbb")),
        (String::new(), None),
    ] {
        if bytes.is_empty() {
            fs::remove_file(git.join("HEAD")).unwrap();
        } else {
            fs::write(&tip, bytes).unwrap();
        }
        bounded(async {
            while poll(&mut client, &a, true).await.as_deref() != expected {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        assert!(poll(&mut client, &a, false).await.is_none());
        assert!(poll(&mut client, &b, true).await.is_none());
    }
    drop(client);
    daemon.stop().await;
}

async fn raw_reply(paths: &RuntimePaths, action: ClientAction) -> String {
    let mut stream = bounded(UnixStream::connect(paths.socket())).await.unwrap();
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action,
    };
    let mut bytes = serde_json::to_vec(&request).unwrap();
    bytes.push(b'\n');
    bounded(stream.write_all(&bytes)).await.unwrap();
    let mut reader = BufReader::new(stream).take(MAX_FRAME_BYTES as u64);
    let mut reply = Vec::new();
    bounded(reader.read_until(b'\n', &mut reply)).await.unwrap();
    assert_eq!(reply.last(), Some(&b'\n'));
    let response: ServerResponse = serde_json::from_slice(&reply).unwrap();
    assert_eq!(response.version, PROTOCOL_VERSION);
    assert_eq!(response.request_id, request.request_id);
    assert!(response.result.is_ok());
    String::from_utf8(reply).unwrap()
}

async fn execute(client: &mut Client, request: &CommandRequest) -> CommandOutcome {
    match ask(client, ClientAction::Execute(Box::new(request.clone()))).await {
        ServerResult::Command(outcome) => *outcome,
        other => panic!("expected command receipt, got {other:?}"),
    }
}

async fn conflict(client: &mut Client, command: CommandRequest) {
    let error = bounded(client.request(ClientAction::Execute(Box::new(command))))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        })
    ));
}

fn session(outcome: &CommandOutcome) -> Session {
    match &outcome.result {
        CommandResult::Session(session) => session.clone(),
        other => panic!("expected session receipt, got {other:?}"),
    }
}

fn run(outcome: &CommandOutcome) -> Run {
    match &outcome.result {
        CommandResult::Run(run) => run.clone(),
        other => panic!("expected run receipt, got {other:?}"),
    }
}

fn append(session: &Session, revision: Revision, text: &str) -> CommandRequest {
    CommandRequest::new(Command::AppendNode {
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: revision,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::User, text)),
        lease: None,
        consume_mail: None,
    })
}

async fn branch(client: &mut Client, branch_id: BranchId) -> Branch {
    match ask(client, ClientAction::GetBranch { branch_id }).await {
        ServerResult::Branch(branch) => branch,
        other => panic!("expected branch, got {other:?}"),
    }
}

async fn events(client: &mut Client, after: EventSequence) -> Vec<JournalEvent> {
    match ask(client, ClientAction::ReadEvents { after, limit: 100 }).await {
        ServerResult::Events(events) => events,
        other => panic!("expected events, got {other:?}"),
    }
}

async fn last_event(client: &mut Client) -> EventSequence {
    match ask(client, ClientAction::Status).await {
        ServerResult::Status {
            journal_version,
            last_event,
            ..
        } => {
            assert_eq!(journal_version, JOURNAL_VERSION);
            last_event
        }
        other => panic!("expected status, got {other:?}"),
    }
}

#[tokio::test]
async fn reconnect_and_restart_replay_receipts_without_reverting_later_revisions() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let create = fixture.create(None);
    let created = execute(&mut client, &create).await;
    let initial = session(&created);
    let first_append = append(&initial, 0, "first line\nλ\u{2028}終\u{2029}");
    let first_appended = execute(&mut client, &first_append).await;

    // Appending context must not invalidate a metadata edit at revision zero.
    let rename = CommandRequest::new(Command::RenameSession {
        session_id: initial.id,
        expected_revision: 0,
        name: "renamed chat".into(),
    });
    let renamed = execute(&mut client, &rename).await;
    assert_eq!(session(&renamed).metadata_revision, 1);
    assert_eq!(
        branch(&mut client, initial.active_branch)
            .await
            .context_revision,
        1
    );

    // Renaming must likewise leave the independent context revision intact.
    let second_append = append(&initial, 1, "second message");
    let second_appended = execute(&mut client, &second_append).await;
    let final_rename = CommandRequest::new(Command::RenameSession {
        session_id: initial.id,
        expected_revision: 1,
        name: "latest title".into(),
    });
    let latest = execute(&mut client, &final_rename).await;
    let expected_session = session(&latest);
    assert_eq!(expected_session.name, "latest title");
    assert_eq!(expected_session.metadata_revision, 2);
    assert_eq!(
        branch(&mut client, initial.active_branch)
            .await
            .context_revision,
        2
    );

    let expected_events = events(&mut client, 0).await;
    let watermark = last_event(&mut client).await;
    assert_eq!(expected_events.last().unwrap().sequence, watermark);
    assert!(
        expected_events
            .windows(2)
            .all(|pair| pair[1].sequence == pair[0].sequence + 1)
    );
    drop(client);
    let mut client = bounded(Client::connect(&fixture.paths)).await.unwrap();
    for (request, receipt) in [
        (&create, &created),
        (&first_append, &first_appended),
        (&rename, &renamed),
        (&second_append, &second_appended),
    ] {
        assert_eq!(&execute(&mut client, request).await, receipt);
    }
    assert_eq!(last_event(&mut client).await, watermark);

    let mut conflicting_reuse = rename.clone();
    if let Command::RenameSession { name, .. } = &mut conflicting_reuse.command {
        *name = "different payload with the same command ID".into();
    }
    conflict(&mut client, conflicting_reuse).await;
    conflict(&mut client, append(&initial, 0, "stale append")).await;
    conflict(
        &mut client,
        CommandRequest::new(Command::RenameSession {
            session_id: initial.id,
            expected_revision: 0,
            name: "stale title".into(),
        }),
    )
    .await;
    assert_eq!(events(&mut client, 0).await, expected_events);
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start().await;
    assert_eq!(execute(&mut client, &rename).await, renamed);
    match ask(
        &mut client,
        ClientAction::GetSession {
            session_id: initial.id,
        },
    )
    .await
    {
        ServerResult::Session(actual) => assert_eq!(actual, expected_session),
        other => panic!("expected saved session, got {other:?}"),
    }
    let newest = match ask(
        &mut client,
        ClientAction::ReadBranch {
            branch_id: initial.active_branch,
            before: None,
            limit: 1,
            compact: false,
        },
    )
    .await
    {
        ServerResult::Nodes(nodes) => nodes,
        other => panic!("expected branch page, got {other:?}"),
    };
    let CommandResult::Node {
        node: expected_newest,
        ..
    } = second_appended.result
    else {
        panic!("append did not return its node");
    };
    assert_eq!(newest, [expected_newest]);
    let older = match ask(
        &mut client,
        ClientAction::ReadBranch {
            branch_id: initial.active_branch,
            before: Some(newest[0].id),
            limit: 1,
            compact: false,
        },
    )
    .await
    {
        ServerResult::Nodes(nodes) => nodes,
        other => panic!("expected older branch page, got {other:?}"),
    };
    let CommandResult::Node {
        node: expected_older,
        ..
    } = first_appended.result
    else {
        panic!("append did not return its node");
    };
    assert_eq!(older, [expected_older]);
    assert_eq!(
        older[0].payload,
        NodePayload::Message(Message::text(Role::User, "first line\nλ\u{2028}終\u{2029}"))
    );
    assert_eq!(
        newest[0].payload,
        NodePayload::Message(Message::text(Role::User, "second message"))
    );
    assert_eq!(newest[0].parent, Some(older[0].id));
    assert_eq!(events(&mut client, 0).await, expected_events);
    assert!(events(&mut client, watermark).await.is_empty());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn restart_recovers_started_tools_and_fences_the_previous_executor() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let initial = session(&execute(&mut client, &fixture.create(None)).await);
    let started_run = run(&execute(
        &mut client,
        &CommandRequest::new(Command::BeginRun {
            id: RunId::new(),
            session_id: initial.id,
            branch_id: initial.active_branch,
        }),
    )
    .await);
    let lease = started_run.lease();
    let started_id = ToolInvocationId::new();
    let prepared_id = ToolInvocationId::new();
    for (id, name, effect) in [
        (started_id, "synthetic_write", EffectKind::Mutating),
        (prepared_id, "synthetic_read", EffectKind::ReadOnly),
    ] {
        execute(
            &mut client,
            &CommandRequest::new(Command::PrepareTool {
                lease,
                id,
                call_id: id.to_string(),
                name: name.into(),
                arguments: serde_json::json!({"fixture": true}),
                effect,
            }),
        )
        .await;
    }
    // This journals dispatch only; no tool or operating-system process is launched.
    let start = CommandRequest::new(Command::StartTool {
        lease,
        id: started_id,
    });
    let started_receipt = execute(&mut client, &start).await;
    let before_restart = last_event(&mut client).await;
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start().await;
    let recovered = events(&mut client, before_restart).await;
    let recovered_run = recovered
        .iter()
        .find_map(|event| match &event.event {
            Event::RunChanged(run) if run.id == started_run.id => Some(run.clone()),
            _ => None,
        })
        .expect("restart must journal the recovered run");
    assert_eq!(recovered_run.state, RunState::Blocked);
    assert_eq!(
        recovered_run.reason.as_deref(),
        Some("tool_outcome_unknown")
    );
    assert!(recovered_run.epoch > lease.epoch);
    assert!(recovered.iter().any(|event| matches!(
        &event.event,
        Event::ToolChanged(tool) if tool.id == started_id
            && tool.state == ToolState::OutcomeUnknown && tool.outcome.is_none()
    )));
    assert!(!recovered.iter().any(|event| matches!(
        &event.event, Event::ToolChanged(tool) if tool.id == prepared_id
    )));
    let after_recovery = last_event(&mut client).await;
    assert_eq!(execute(&mut client, &start).await, started_receipt);
    assert_eq!(last_event(&mut client).await, after_recovery);

    let outcome = ToolOutcome {
        structured_content: serde_json::Value::Null,
        content: vec![ContentBlock::text("confirmed by fixture")],
        is_error: false,
    };
    conflict(
        &mut client,
        CommandRequest::new(Command::SettleTool {
            lease,
            id: started_id,
            outcome: outcome.clone(),
        }),
    )
    .await;
    conflict(
        &mut client,
        CommandRequest::new(Command::StartTool {
            lease,
            id: prepared_id,
        }),
    )
    .await;
    conflict(
        &mut client,
        CommandRequest::new(Command::ResumeRun {
            run_id: started_run.id,
            expected_epoch: recovered_run.epoch,
        }),
    )
    .await;
    assert_eq!(last_event(&mut client).await, after_recovery);

    execute(
        &mut client,
        &CommandRequest::new(Command::ReconcileTool {
            id: started_id,
            outcome,
        }),
    )
    .await;
    let resumed = run(&execute(
        &mut client,
        &CommandRequest::new(Command::ResumeRun {
            run_id: started_run.id,
            expected_epoch: recovered_run.epoch,
        }),
    )
    .await);
    assert_eq!(resumed.state, RunState::Running);
    assert!(resumed.epoch > recovered_run.epoch);
    let prepared_started = execute(
        &mut client,
        &CommandRequest::new(Command::StartTool {
            lease: resumed.lease(),
            id: prepared_id,
        }),
    )
    .await;
    assert!(
        matches!(prepared_started.result, CommandResult::Tool(tool) if tool.state == ToolState::Started)
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn unsupported_protocol_is_correlated_and_does_not_execute_the_command() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let create = fixture.create(None);
    let request_id = CommandId::new();
    let response = bounded(client.exchange(ClientRequest {
        version: PROTOCOL_VERSION + 1,
        request_id,
        action: ClientAction::Execute(Box::new(create.clone())),
    }))
    .await
    .unwrap();
    assert_eq!(response.version, PROTOCOL_VERSION);
    assert_eq!(response.request_id, request_id);
    assert_eq!(
        response.result.unwrap_err().code,
        ErrorCode::VersionMismatch
    );
    assert_eq!(last_event(&mut client).await, 0);
    match ask(&mut client, ClientAction::ListSessions { limit: 10 }).await {
        ServerResult::Sessions(sessions) => assert!(sessions.is_empty()),
        other => panic!("expected empty session list, got {other:?}"),
    }

    let request_id = CommandId::new();
    assert_ne!(request_id, create.id);
    let response = bounded(client.exchange(ClientRequest {
        version: PROTOCOL_VERSION,
        request_id,
        action: ClientAction::Execute(Box::new(create.clone())),
    }))
    .await
    .unwrap();
    assert_eq!(response.request_id, request_id);
    let ServerResult::Command(receipt) = response.result.unwrap() else {
        panic!("compatible request did not return a receipt");
    };
    assert_eq!(receipt.command_id, create.id);
    assert_eq!(execute(&mut client, &create).await, *receipt);
    drop(client);
    daemon.stop().await;
}

/// Protocol 4 added the chat model catalog, protocol 5 agent comms,
/// protocol 6 the turn phase of a turn held for its settings, protocol 7
/// environment bindings, protocol 8 per-chat MCP views, project trust and
/// resource reloads, protocol 9 the Claude and Codex effort choice and
/// provider rechecks, protocol 10 the transports' one-time notices in turn
/// previews, protocol 11 per-chat tool flags, and protocol 12 system
/// sections stored as blobs, reads of the nodes after a shown one
/// (`ReadBranchAfter`), the picker's cards in one request
/// (`ListSessionCards`) and the chat `quip continue` opens
/// (`LatestSessionAt`). Protocol 13 keeps an explicit local 1M window
/// distinct from automatic sizing. Protocol 14 introduces anonymous
/// chats owned by one connection. Protocol 15 adds stored queued text,
/// and protocol 16 adds timer waits in the journal.
/// A client of any earlier protocol
/// from 3 onward is refused with a mismatch, even for a
/// request every version knows, and a current client reads the catalog,
/// which is empty without an inference backend. The range and the message
/// follow `PROTOCOL_VERSION`; the one exact assertion below is the test's
/// only number to renumber at merge, and it fails if a second bump lands
/// before the push that carries this one.
#[tokio::test]
async fn the_current_protocol_serves_the_catalog_and_refuses_older_clients() {
    assert_eq!(PROTOCOL_VERSION, 17);
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    // Protocol 12 uses the same wire form for both choices, but understands
    // the maximum as automatic. Refuse the edit before looking up the chat.
    let context = |tokens| {
        ClientAction::SetChatModels(ChatModelUpdate {
            session_id: SessionId::new(),
            expected_revision: 0,
            change: ChatModelChange::Context(tokens),
        })
    };
    for version in 3..PROTOCOL_VERSION {
        for action in [
            ClientAction::Status,
            ClientAction::ListChatModels,
            context(None),
            context(Some(FULL_CONTEXT_TOKENS)),
        ] {
            let request_id = CommandId::new();
            let response = bounded(client.exchange(ClientRequest {
                version,
                request_id,
                action,
            }))
            .await
            .unwrap();
            assert_eq!(response.request_id, request_id);
            assert_eq!(response.version, PROTOCOL_VERSION);
            let error = response.result.unwrap_err();
            assert_eq!(error.code, ErrorCode::VersionMismatch);
            assert_eq!(
                error.message,
                format!(
                    "protocol {version} is unsupported; daemon uses {PROTOCOL_VERSION}; upgrade client/daemon together"
                )
            );
        }
    }
    assert_eq!(last_event(&mut client).await, 0);
    let catalog = ask(&mut client, ClientAction::ListChatModels).await;
    assert!(
        matches!(&catalog, ServerResult::ChatModelCatalog(catalog) if *catalog == ChatModelCatalog::default()),
        "{catalog:?}"
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn previous_clients_can_manage_lifecycle_but_cannot_read_new_journal_events() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let lifecycle = bounded(quip_runtime::lifecycle_status(&mut client))
        .await
        .unwrap();
    assert_eq!(lifecycle.identity.pid, std::process::id());
    let request_id = CommandId::new();
    let response = bounded(client.exchange(ClientRequest {
        version: LIFECYCLE_PROTOCOL_VERSION,
        request_id,
        action: ClientAction::ReadEvents {
            after: 0,
            limit: 10,
        },
    }))
    .await
    .unwrap();
    assert_eq!(response.version, LIFECYCLE_PROTOCOL_VERSION);
    assert_eq!(response.request_id, request_id);
    assert_eq!(
        response.result.unwrap_err().code,
        ErrorCode::VersionMismatch
    );
    assert_eq!(last_event(&mut client).await, 0);
    drop(client);
    daemon.stop().await;
}

/// A newer client's unknown request gets a correlated explanation and leaves
/// the connection usable, instead of a silently closed socket.
#[tokio::test]
async fn requests_with_unknown_actions_are_answered_with_their_request_id() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let stream = bounded(UnixStream::connect(fixture.paths.socket()))
        .await
        .unwrap();
    let mut stream = BufReader::new(stream);
    for (version, code) in [
        (PROTOCOL_VERSION, ErrorCode::InvalidRequest),
        (PROTOCOL_VERSION + 1, ErrorCode::VersionMismatch),
    ] {
        let request_id = CommandId::new();
        let frame = serde_json::json!({
            "version": version,
            "request_id": request_id,
            "action": {"type": "frobnicate_session", "data": {"session_id": SessionId::new()}},
        });
        let mut bytes = serde_json::to_vec(&frame).unwrap();
        bytes.push(b'\n');
        stream.get_mut().write_all(&bytes).await.unwrap();
        let mut line = Vec::new();
        bounded(stream.read_until(b'\n', &mut line)).await.unwrap();
        let response: ServerResponse = serde_json::from_slice(&line).unwrap();
        assert_eq!(response.request_id, request_id);
        assert_eq!(response.version, PROTOCOL_VERSION);
        let error = response.result.unwrap_err();
        assert_eq!(error.code, code, "{}", error.message);
        // Clients tell this refusal from a check the daemon made after
        // reading a request.
        assert!(quip_runtime::refused_unread(&error), "{}", error.message);
        if code == ErrorCode::InvalidRequest {
            assert!(
                error.message.contains("frobnicate_session"),
                "{}",
                error.message
            );
            assert!(error.message.contains("quip restart"), "{}", error.message);
        }
    }
    // The same connection still serves known requests.
    let request_id = CommandId::new();
    let mut bytes = serde_json::to_vec(&ClientRequest {
        version: PROTOCOL_VERSION,
        request_id,
        action: ClientAction::Status,
    })
    .unwrap();
    bytes.push(b'\n');
    stream.get_mut().write_all(&bytes).await.unwrap();
    let mut line = Vec::new();
    bounded(stream.read_until(b'\n', &mut line)).await.unwrap();
    let response: ServerResponse = serde_json::from_slice(&line).unwrap();
    assert_eq!(response.request_id, request_id);
    assert!(matches!(response.result, Ok(ServerResult::Status { .. })));
    drop(stream);
    assert_eq!(last_event(&mut client).await, 0);
    drop(client);
    daemon.stop().await;
}

/// A daemon older than the client closes the connection without replying.
#[tokio::test]
async fn a_daemon_that_hangs_up_without_a_reply_suggests_a_restart() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.paths.socket()).unwrap();
    let responder = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut frame = Vec::new();
        stream.read_until(b'\n', &mut frame).await.unwrap();
    });
    let mut client = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let error = bounded(client.request(ClientAction::Status))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("quip restart"), "{error}");
    bounded(responder).await.unwrap();
}

#[tokio::test]
async fn client_rejects_incompatible_or_uncorrelated_replies() {
    for wrong_version in [false, true] {
        let fixture = Fixture::new();
        let listener = UnixListener::bind(fixture.paths.socket()).unwrap();
        let responder = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut frame = Vec::new();
            stream.read_until(b'\n', &mut frame).await.unwrap();
            let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
            let response = ServerResponse {
                version: if wrong_version {
                    PROTOCOL_VERSION + 1
                } else {
                    PROTOCOL_VERSION
                },
                request_id: if wrong_version {
                    request.request_id
                } else {
                    CommandId::new()
                },
                result: Ok(ServerResult::Status {
                    journal_version: JOURNAL_VERSION,
                    last_event: 0,
                    daemon_pid: std::process::id(),
                }),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        });
        let mut client = bounded(Client::connect(&fixture.paths)).await.unwrap();
        let error = bounded(client.request(ClientAction::Status))
            .await
            .unwrap_err();
        assert!(matches!(error, RuntimeError::State(_)));
        bounded(responder).await.unwrap();
    }
}

/// A client from before the MCP controls fails at its first request, before
/// it can bind a chat, instead of later on a reply it cannot read.
#[tokio::test]
async fn the_previous_protocol_is_refused_before_binding() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = session(&execute(&mut client, &fixture.create(None)).await);
    let stream = bounded(UnixStream::connect(fixture.paths.socket()))
        .await
        .unwrap();
    let mut stream = BufReader::new(stream);
    let previous = PROTOCOL_VERSION - 1;
    for action in [
        ClientAction::BindSession {
            session_id: chat.id,
        },
        ClientAction::GetSessionResources {
            session_id: chat.id,
        },
    ] {
        let request_id = CommandId::new();
        let mut bytes = serde_json::to_vec(&ClientRequest {
            version: previous,
            request_id,
            action,
        })
        .unwrap();
        bytes.push(b'\n');
        stream.get_mut().write_all(&bytes).await.unwrap();
        let mut line = Vec::new();
        bounded(stream.read_until(b'\n', &mut line)).await.unwrap();
        let response: ServerResponse = serde_json::from_slice(&line).unwrap();
        assert_eq!(response.request_id, request_id);
        assert_eq!(response.version, PROTOCOL_VERSION);
        let error = response.result.unwrap_err();
        assert_eq!(error.code, ErrorCode::VersionMismatch);
        assert!(
            error.message.contains(&format!(
                "protocol {previous} is unsupported; daemon uses {PROTOCOL_VERSION}"
            )),
            "{}",
            error.message
        );
    }
    drop(stream);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_journal_only_daemon_lists_no_mcp_servers_and_says_why() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = session(&execute(&mut client, &fixture.create(None)).await);
    let before = last_event(&mut client).await;
    let mcp =
        |session_id, action| ClientAction::Mcp(Box::new(McpSessionRequest { session_id, action }));
    let expected = McpSessionView {
        session_id: chat.id,
        settings_path: fixture
            .paths
            .config
            .join("settings.toml")
            .display()
            .to_string(),
        notices: Vec::new(),
        restriction: Some(
            "This daemon has no inference endpoint, so it runs no MCP servers.".into(),
        ),
        servers: Vec::new(),
    };
    for action in [
        McpSessionAction::View {
            connect: true,
            keepalive: true,
        },
        McpSessionAction::Reconnect {
            server: McpServerRef::Lightpanda,
            expected_attempt: None,
        },
        McpSessionAction::Sync {
            server: McpServerRef::Configured("notes".into()),
        },
    ] {
        let ServerResult::McpSession(view) = ask(&mut client, mcp(chat.id, action)).await else {
            panic!("expected an MCP view");
        };
        assert_eq!(*view, expected);
    }
    let error = bounded(client.request(mcp(
        SessionId::new(),
        McpSessionAction::View {
            connect: false,
            keepalive: false,
        },
    )))
    .await
    .unwrap_err();
    assert!(
        matches!(
            &error,
            RuntimeError::Remote(ProtocolError {
                code: ErrorCode::NotFound,
                ..
            })
        ),
        "{error:?}"
    );
    assert_eq!(last_event(&mut client).await, before);

    // A deleted chat is refused as when binding it.
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: chat.id,
        expected_revision: chat.metadata_revision,
    });
    assert!(session(&execute(&mut client, &archive).await).archived);
    let error = bounded(client.request(mcp(
        chat.id,
        McpSessionAction::View {
            connect: true,
            keepalive: true,
        },
    )))
    .await
    .unwrap_err();
    let RuntimeError::Remote(error) = error else {
        panic!("expected a protocol error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(
        error.message,
        format!(
            "This chat was deleted. Restore it with quip session unarchive {}.",
            chat.id
        )
    );
    drop(client);
    daemon.stop().await;
}

/// Checks that `result` is the daemon's refusal with `code` and `text`.
fn refused_with(result: Result<ServerResult, RuntimeError>, code: ErrorCode, text: &str) {
    assert!(
        matches!(
            &result,
            Err(RuntimeError::Remote(ProtocolError { code: actual, message, .. }))
                if *actual == code && message == text
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_journal_only_daemon_serves_project_trust_and_saves_choices() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = session(&execute(&mut client, &fixture.create(None)).await);
    let child = session(
        &execute(
            &mut client,
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: Some(chat.id),
                cwd: chat.cwd.clone(),
                name: "child".into(),
                environment: None,
                tools: None,
            }),
        )
        .await,
    );
    let before = last_event(&mut client).await;
    let read = |session_id| ClientAction::GetProjectTrust { session_id };
    let choose = |view: &ProjectTrustView, choice| {
        ClientAction::SetProjectTrust(Box::new(ProjectTrustUpdate {
            session_id: view.session_id,
            choice,
            root: view.root.clone(),
            expected_manifest_digest: view.manifest_digest.clone(),
        }))
    };
    let view = |result| match result {
        ServerResult::ProjectTrust(view) => *view,
        other => panic!("expected project trust, got {other:?}"),
    };

    // Reading a chat's trust writes nothing.
    let first = view(ask(&mut client, read(chat.id)).await);
    let root = fs::canonicalize(fixture.directory.path()).unwrap();
    assert_eq!(first.root, root.to_str().unwrap());
    assert!(first.resources.is_empty());
    assert_eq!(first.prompt, None);
    assert_eq!(first.saved, None);
    assert!(!fixture.paths.state.join("trust").exists());

    // A choice for a folder other than the chat's is stale; a current one
    // is saved.
    let mut elsewhere = first.clone();
    elsewhere.root = "/".into();
    refused_with(
        bounded(client.request(choose(&elsewhere, ProjectTrustChoice::Trust))).await,
        ErrorCode::Conflict,
        "project resources changed; review them again",
    );
    assert!(!fixture.paths.state.join("trust/projects.json").exists());
    let saved = |view: &ProjectTrustView| {
        view.saved
            .as_ref()
            .is_some_and(|saved| saved.trusted && saved.path == view.root)
    };
    let trusted = view(ask(&mut client, choose(&first, ProjectTrustChoice::Trust)).await);
    assert!(saved(&trusted));
    assert!(fixture.paths.state.join("trust/projects.json").exists());

    // A child agent's chat follows its root chat and cannot choose.
    let follows = view(ask(&mut client, read(child.id)).await);
    assert_eq!(follows.child_of, Some(chat.id));
    assert!(saved(&follows));
    refused_with(
        bounded(client.request(choose(&follows, ProjectTrustChoice::Untrust))).await,
        ErrorCode::InvalidRequest,
        "Child agents use the root chat's project trust.",
    );

    // Unknown chats are not found.
    let unknown = SessionId::new();
    for action in [
        read(unknown),
        choose(
            &ProjectTrustView {
                session_id: unknown,
                ..first.clone()
            },
            ProjectTrustChoice::Untrust,
        ),
    ] {
        let error = bounded(client.request(action)).await.unwrap_err();
        assert!(
            matches!(
                &error,
                RuntimeError::Remote(ProtocolError {
                    code: ErrorCode::NotFound,
                    ..
                })
            ),
            "{error:?}"
        );
    }
    // Trust is not journaled.
    assert_eq!(last_event(&mut client).await, before);

    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start().await;
    assert!(saved(&view(ask(&mut client, read(chat.id)).await)));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn environment_values_survive_restart_without_entering_journal_or_ipc() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let key = "SYNTHETIC_PRIVATE_TOKEN";
    let value = "fixture-secret-never-in-journal-8a5e2b";
    let variables = vec![(OsString::from(key), OsString::from(value))];
    let environment = EnvironmentStore::open(&fixture.paths.state).unwrap();
    let id = environment.save(variables.clone()).unwrap();
    let create = fixture.create(Some(id));
    let created = execute(&mut client, &create).await;
    let initial = session(&created);
    execute(&mut client, &append(&initial, 0, "public test message")).await;

    for action in [
        ClientAction::Execute(Box::new(create)),
        ClientAction::Status,
        ClientAction::GetSession {
            session_id: initial.id,
        },
        ClientAction::ListSessions { limit: 10 },
        ClientAction::ReadBranch {
            branch_id: initial.active_branch,
            before: None,
            limit: 10,
            compact: false,
        },
        ClientAction::ReadEvents {
            after: 0,
            limit: 100,
        },
    ] {
        // Inspect actual wire bytes, including unknown fields a typed client might discard.
        let serialized = raw_reply(&fixture.paths, action).await;
        assert!(!serialized.contains(key));
        assert!(!serialized.contains(value));
    }
    let receipt = serde_json::to_string(&created).unwrap();
    assert!(receipt.contains(&id.to_string()));
    assert!(!receipt.contains(key));
    assert!(!receipt.contains(value));

    // Check persisted database and any live WAL, not just the query projection.
    let database = fixture.paths.database();
    let metadata = fs::metadata(&database).unwrap();
    assert!(metadata.is_file() && metadata.len() > 0);
    let database_name = database.file_name().unwrap().to_str().unwrap();
    let mut scanned_files = 0;
    for entry in fs::read_dir(&fixture.paths.state).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(database_name)
        {
            scanned_files += 1;
            let bytes = fs::read(entry.path()).unwrap();
            for marker in [key, value] {
                assert!(
                    !bytes
                        .windows(marker.len())
                        .any(|window| window == marker.as_bytes())
                );
            }
        }
    }
    assert!(scanned_files > 0);
    drop(client);
    daemon.stop().await;
    drop(environment);

    let (daemon, mut client) = fixture.start().await;
    let ServerResult::Session(restored) = ask(
        &mut client,
        ClientAction::GetSession {
            session_id: initial.id,
        },
    )
    .await
    else {
        panic!("session disappeared on restart");
    };
    assert_eq!(restored.environment, Some(id));
    assert_eq!(
        EnvironmentStore::open(&fixture.paths.state)
            .unwrap()
            .load(id)
            .unwrap(),
        variables
    );
    let serialized = raw_reply(
        &fixture.paths,
        ClientAction::ReadEvents {
            after: 0,
            limit: 100,
        },
    )
    .await;
    assert!(!serialized.contains(key));
    assert!(!serialized.contains(value));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn deleted_chats_leave_listings_refuse_binding_and_can_be_restored() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let kept = session(&execute(&mut client, &fixture.create(None)).await);
    let chat = session(&execute(&mut client, &fixture.create(None)).await);
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: chat.id,
        expected_revision: chat.metadata_revision,
    });
    let deleted = session(&execute(&mut client, &archive).await);
    assert!(deleted.archived);
    // Retrying the same command ID replays the receipt.
    assert_eq!(session(&execute(&mut client, &archive).await), deleted);

    let page = |archived: bool| {
        if archived {
            ClientAction::ListArchivedSessions {
                before: None,
                limit: 10,
            }
        } else {
            ClientAction::ListSessionPage {
                before: None,
                limit: 10,
            }
        }
    };
    let ids = |result: ServerResult| match result {
        ServerResult::Sessions(sessions) => sessions
            .into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        other => panic!("expected sessions, got {other:?}"),
    };
    assert_eq!(ids(ask(&mut client, page(false)).await), vec![kept.id]);
    assert_eq!(ids(ask(&mut client, page(true)).await), vec![chat.id]);

    let error = bounded(client.request(ClientAction::BindSession {
        session_id: chat.id,
    }))
    .await
    .unwrap_err();
    let RuntimeError::Remote(error) = error else {
        panic!("expected a protocol error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(
        error.message,
        format!(
            "This chat was deleted. Restore it with quip session unarchive {}.",
            chat.id
        )
    );
    conflict(
        &mut client,
        CommandRequest::new(Command::RenameSession {
            session_id: chat.id,
            expected_revision: deleted.metadata_revision,
            name: "renamed".into(),
        }),
    )
    .await;

    let restored = session(
        &execute(
            &mut client,
            &CommandRequest::new(Command::UnarchiveSession {
                session_id: chat.id,
                expected_revision: deleted.metadata_revision,
            }),
        )
        .await,
    );
    assert!(!restored.archived);
    assert!(ids(ask(&mut client, page(true)).await).is_empty());
    assert!(matches!(
        ask(&mut client, ClientAction::BindSession { session_id: chat.id }).await,
        ServerResult::BoundSession { session, ephemeral: false } if session.id == chat.id
    ));
    daemon.stop().await;
}

fn tool_flags(tools: &[&str]) -> ToolFlags {
    ToolFlags {
        tools: Some(tools.iter().map(|tool| (*tool).to_owned()).collect()),
        ..ToolFlags::default()
    }
}

fn set_tools(
    session_id: SessionId,
    expected_revision: Revision,
    flags: ToolFlags,
) -> CommandRequest {
    CommandRequest::new(Command::SetChatTools {
        session_id,
        expected_revision,
        flags,
    })
}

fn tools_record(outcome: &CommandOutcome) -> ToolFlagRecord {
    match &outcome.result {
        CommandResult::ChatTools(record) => record.clone(),
        other => panic!("expected a tool flag record, got {other:?}"),
    }
}

/// A journal-only daemon saves a chat's tool flags, with the creating
/// command or later under the record's revision, replays a repeated command
/// and refuses a stale one. A temporary chat's flags change only on the
/// connection bound to it.
#[tokio::test]
async fn a_chats_tool_flags_are_saved_through_the_journal() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let mut create = fixture.create(None);
    if let Command::CreateSession { tools, .. } = &mut create.command {
        *tools = Some(tool_flags(&["read"]));
    }
    let chat = session(&execute(&mut client, &create).await);
    let after = last_event(&mut client).await;
    let change = set_tools(chat.id, 0, tool_flags(&["read", "grep"]));
    let receipt = execute(&mut client, &change).await;
    let saved = tools_record(&receipt);
    assert_eq!(
        saved,
        ToolFlagRecord {
            revision: 1,
            flags: tool_flags(&["read", "grep"]),
        }
    );
    assert_eq!(execute(&mut client, &change).await, receipt);
    let changes = events(&mut client, after).await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].session_id, chat.id);
    assert_eq!(
        changes[0].event,
        Event::ChatToolsChanged {
            record: saved.clone(),
        }
    );
    conflict(&mut client, set_tools(chat.id, 0, ToolFlags::default())).await;

    let request = CommandRequest::new(Command::CreateSession {
        id: SessionId::new(),
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: fixture.directory.path().to_str().unwrap().into(),
        name: String::new(),
        environment: None,
        tools: Some(ToolFlags {
            no_tools: Some(NoTools::All),
            ..ToolFlags::default()
        }),
    });
    let temporary = match ask(
        &mut client,
        ClientAction::OpenEphemeral {
            request: Box::new(request),
            environment: InlineEnvironment(String::new()),
        },
    )
    .await
    {
        ServerResult::Command(outcome) => session(&outcome),
        other => panic!("expected a temporary chat, got {other:?}"),
    };
    let mut other = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let error = bounded(other.request(ClientAction::Execute(Box::new(set_tools(
        temporary.id,
        0,
        ToolFlags::default(),
    )))))
    .await
    .unwrap_err();
    let RuntimeError::Remote(error) = error else {
        panic!("expected a protocol error, got {error:?}");
    };
    assert_eq!(
        error.message,
        "bind the ephemeral session before sending commands"
    );
    let mut create = fixture.create(None);
    if let Command::CreateSession { id, .. } = &mut create.command {
        *id = temporary.id;
    }
    conflict(&mut other, create).await;
    // A durable fork must not claim the ID of an idle private chat.
    // This check happens before the journal even inspects the source.
    conflict(
        &mut other,
        CommandRequest::new(Command::ForkSession {
            source_session_id: chat.id,
            expected_revision: chat.metadata_revision,
            expected_context_revision: 0,
            target: SessionForkTarget::ActiveLeaf,
            id: temporary.id,
            branch_id: BranchId::new(),
            cwd: None,
            environment: None,
        }),
    )
    .await;
    // On its own connection the temporary chat's journal saved the flags
    // it was created with, at revision 0.
    let cleared = tools_record(
        &execute(
            &mut client,
            &set_tools(temporary.id, 0, ToolFlags::default()),
        )
        .await,
    );
    assert_eq!(cleared.revision, 1);
    // The durable chat is not on this connection's journal.
    let error = bounded(client.request(ClientAction::Execute(Box::new(set_tools(
        chat.id,
        1,
        ToolFlags::default(),
    )))))
    .await
    .unwrap_err();
    assert!(
        matches!(&error, RuntimeError::Remote(error) if error.code == ErrorCode::NotFound),
        "{error:?}"
    );
    drop((client, other));
    daemon.stop().await;
}

async fn chat_tools(client: &mut Client, session_id: SessionId) -> ChatToolsState {
    match ask(client, ClientAction::GetChatTools { session_id }).await {
        ServerResult::ChatTools(state) => {
            assert_eq!(state.session_id, session_id);
            state
        }
        other => panic!("expected a chat's tool state, got {other:?}"),
    }
}

async fn refusal(client: &mut Client, action: ClientAction) -> ProtocolError {
    match bounded(client.request(action)).await {
        Err(RuntimeError::Remote(error)) => error,
        other => panic!("expected a protocol error, got {other:?}"),
    }
}

#[tokio::test]
async fn observer_settings_survive_restart_and_are_local_to_one_saved_parent() {
    async fn read(client: &mut Client, session_id: SessionId) -> ObserverSettings {
        match ask(client, ClientAction::GetObserverSettings { session_id }).await {
            ServerResult::ObserverSettings(settings) => settings,
            other => panic!("expected observer settings, got {other:?}"),
        }
    }

    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let root = session(&execute(&mut client, &fixture.create(None)).await);
    let off = ObserverSettings {
        enabled: false,
        context_percent: 10,
    };
    assert_eq!(read(&mut client, root.id).await, off);
    let enable = |session_id, context_percent| ClientAction::SetObserverSettings {
        session_id,
        settings: ObserverSettings {
            enabled: true,
            context_percent,
        },
    };
    let watermark = last_event(&mut client).await;
    let on = ObserverSettings {
        enabled: true,
        context_percent: 50,
    };
    let response = ask(&mut client, enable(root.id, 50)).await;
    assert!(matches!(response, ServerResult::ObserverSettings(value) if value == on));
    for percent in [0, 51, u8::MAX] {
        let error = refusal(&mut client, enable(root.id, percent)).await;
        assert_eq!(error.code, ErrorCode::InvalidRequest);
    }
    assert_eq!(last_event(&mut client).await, watermark);
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start().await;
    assert_eq!(read(&mut client, root.id).await, on);
    let mut forged = append(&root, 0, "");
    if let Command::AppendNode { payload, .. } = &mut forged.command {
        *payload = NodePayload::CustomMessage {
            kind: OBSERVER_KIND.into(),
            display: true,
            content: vec![ContentBlock::text("Observer for memory: Example.")],
        };
    }
    let error = refusal(&mut client, ClientAction::Execute(Box::new(forged))).await;
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    execute(&mut client, &append(&root, 0, "first")).await;
    let copy = SessionId::new();
    let fork = CommandRequest::new(Command::ForkSession {
        source_session_id: root.id,
        expected_revision: root.metadata_revision,
        expected_context_revision: 1,
        target: SessionForkTarget::ActiveLeaf,
        id: copy,
        branch_id: BranchId::new(),
        cwd: None,
        environment: None,
    });
    execute(&mut client, &fork).await;
    assert_eq!(read(&mut client, copy).await, off);
    let mut create = fixture.create(None);
    if let Command::CreateSession { parent_id, .. } = &mut create.command {
        *parent_id = Some(root.id);
    }
    let child = session(&execute(&mut client, &create).await);
    for action in [
        ClientAction::GetObserverSettings {
            session_id: child.id,
        },
        enable(child.id, 10),
    ] {
        let error = refusal(&mut client, action).await;
        assert_eq!(error.code, ErrorCode::InvalidRequest);
    }
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: root.id,
        expected_revision: root.metadata_revision,
    });
    execute(&mut client, &archive).await;
    let error = refusal(&mut client, enable(root.id, 1)).await;
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(read(&mut client, root.id).await, on);

    let temporary = ClientAction::OpenEphemeral {
        request: Box::new(fixture.create(None)),
        environment: InlineEnvironment(String::new()),
    };
    let ServerResult::Command(opened) = ask(&mut client, temporary).await else {
        panic!("expected a temporary chat");
    };
    let error = refusal(&mut client, enable(session(&opened).id, 10)).await;
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("persistent chat"));
    drop(client);
    daemon.stop().await;
}

/// A journal-only daemon reads a chat's saved selection with the revision a
/// change expects and the selections of the ancestors that cap it, from the
/// journal the connection is bound to. A deleted chat is read but not
/// changed.
#[tokio::test]
async fn a_chats_tool_selection_is_read_from_the_journal_it_lives_in() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let mut create = fixture.create(None);
    if let Command::CreateSession { tools, .. } = &mut create.command {
        *tools = Some(tool_flags(&["read", "bash"]));
    }
    let root = session(&execute(&mut client, &create).await);
    let mut create = fixture.create(None);
    if let Command::CreateSession { parent_id, .. } = &mut create.command {
        *parent_id = Some(root.id);
    }
    let child = session(&execute(&mut client, &create).await);

    assert_eq!(
        chat_tools(&mut client, child.id).await,
        ChatToolsState {
            session_id: child.id,
            record: ToolFlagRecord::default(),
            ancestors: vec![Some(tool_flags(&["read", "bash"]))],
        }
    );
    let excluded = ToolFlags {
        exclude: vec!["bash".into()],
        ..ToolFlags::default()
    };
    let saved =
        tools_record(&execute(&mut client, &set_tools(child.id, 0, excluded.clone())).await);
    let state = chat_tools(&mut client, child.id).await;
    assert_eq!(state.record, saved);
    assert_eq!(state.record.flags, excluded);
    assert_eq!(state.record.revision, 1);
    assert_eq!(
        chat_tools(&mut client, root.id).await,
        ChatToolsState {
            session_id: root.id,
            record: ToolFlagRecord {
                revision: 0,
                flags: tool_flags(&["read", "bash"]),
            },
            ancestors: Vec::new(),
        }
    );
    let error = refusal(
        &mut client,
        ClientAction::GetChatTools {
            session_id: SessionId::new(),
        },
    )
    .await;
    assert_eq!(error.code, ErrorCode::NotFound);

    // A temporary chat's selection is in its memory journal, which only the
    // connection bound to it reads.
    let mut temporary_create = fixture.create(None);
    if let Command::CreateSession { tools, .. } = &mut temporary_create.command {
        *tools = Some(ToolFlags {
            no_tools: Some(NoTools::All),
            ..ToolFlags::default()
        });
    }
    let mut bound = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let temporary = match ask(
        &mut bound,
        ClientAction::OpenEphemeral {
            request: Box::new(temporary_create),
            environment: InlineEnvironment(String::new()),
        },
    )
    .await
    {
        ServerResult::Command(outcome) => session(&outcome),
        other => panic!("expected a temporary chat, got {other:?}"),
    };
    let state = chat_tools(&mut bound, temporary.id).await;
    assert_eq!(state.record.flags.no_tools, Some(NoTools::All));
    assert_eq!(state.record.revision, 0);
    assert!(state.ancestors.is_empty());
    let cleared = tools_record(
        &execute(
            &mut bound,
            &set_tools(temporary.id, 0, ToolFlags::default()),
        )
        .await,
    );
    assert_eq!(chat_tools(&mut bound, temporary.id).await.record, cleared);
    for (connection, other) in [(&mut client, temporary.id), (&mut bound, root.id)] {
        let error = refusal(connection, ClientAction::GetChatTools { session_id: other }).await;
        assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
    }

    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: root.id,
        expected_revision: root.metadata_revision,
    });
    assert!(session(&execute(&mut client, &archive).await).archived);
    let state = chat_tools(&mut client, child.id).await;
    assert_eq!(state.record, saved);
    let error = refusal(
        &mut client,
        ClientAction::Execute(Box::new(set_tools(child.id, 1, ToolFlags::default()))),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.message, "invalid operation: chat is archived");
    assert_eq!(chat_tools(&mut client, child.id).await.record, saved);
    drop((client, bound));
    daemon.stop().await;
}

#[tokio::test]
async fn a_large_queued_template_recovers_both_texts_across_restart_and_lost_take_reply() {
    use quip_runtime::prompt::UserPrompt;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = session(&execute(&mut client, &fixture.create(None)).await);
    let session_id = chat.id;
    let branch_id = chat.active_branch;
    let lease = run(&execute(
        &mut client,
        &CommandRequest::new(Command::BeginRun {
            id: RunId::new(),
            session_id,
            branch_id,
        }),
    )
    .await)
    .lease();
    let text = format!("/review {}", "λ".repeat((1 << 20) - 4));
    let expanded = "\u{0001}".repeat(2 * 1024 * 1024);
    assert_eq!(text.len(), expanded.len());
    let prompt = UserPrompt::from(text.as_str());
    let (input, uploads) = prompt
        .prepare_queued(QueuedInputKind::FollowUp, Some(&expanded))
        .unwrap();
    assert_eq!(uploads.len(), 2);
    for upload in &uploads {
        upload
            .check(&ask(&mut client, upload.action()).await)
            .unwrap();
    }
    let id = input.id;
    let queue = CommandRequest::new(Command::QueueInput {
        session_id,
        branch_id,
        lease,
        input,
    });
    assert!(serde_json::to_vec(&queue).unwrap().len() < 4096);
    let queued = execute(&mut client, &queue).await;
    assert_eq!(queued.result, CommandResult::QueuedInput(id));
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start().await;
    assert_eq!(execute(&mut client, &queue).await, queued);
    let take = |max_bytes| {
        CommandRequest::new(Command::TakeQueuedInput {
            session_id,
            branch_id,
            id,
            max_bytes,
        })
    };
    assert!(
        client
            .request(ClientAction::Execute(Box::new(take(text.len() - 1))))
            .await
            .is_err()
    );
    let request = take(text.len());
    let first = execute(&mut client, &request).await;
    let CommandResult::TakenInputs(items) = &first.result else {
        unreachable!()
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text.complete(), Some(text.as_str()));
    assert_eq!(
        items[0].expanded.as_ref().and_then(QueuedBody::complete),
        Some(expanded.as_str())
    );
    drop(client);
    let mut again = Client::connect(&fixture.paths).await.unwrap();
    assert!(execute(&mut again, &request).await == first);
    drop(again);
    daemon.stop().await;
}
