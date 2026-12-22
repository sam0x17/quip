#![cfg(all(feature = "client", feature = "server"))]

use quip_runtime::{
    Client, RuntimeError, RuntimePaths, ServeOptions, StateGuard, abort_shutdown, commit_shutdown,
    lifecycle_status, prepare_shutdown, read_shutdown_receipt, serve_with_options,
};
use quip_types::*;
use std::{
    fs,
    future::{self, Future},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), future)
        .await
        .expect("lifecycle fixture operation must complete within ten seconds")
}

struct Fixture {
    _directory: tempfile::TempDir,
    paths: RuntimePaths,
}

impl Fixture {
    fn new() -> Self {
        // Keep the socket path short enough for macOS.
        let directory = tempfile::Builder::new()
            .prefix("quip-stop-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path().join("state");
        let config = directory.path().join("config");
        for path in [&state, &config] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        Self {
            paths: RuntimePaths::new(state, config).unwrap(),
            _directory: directory,
        }
    }

    fn create_session(&self) -> Command {
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: self.paths.state.to_str().unwrap().into(),
            name: "lifecycle fixture".into(),
            environment: None,
            tools: None,
        }
    }

    async fn start(&self) -> (Daemon, Client) {
        self.start_options(ServeOptions::default()).await
    }

    async fn stopped_receipt(&self) -> ShutdownTicket {
        let (daemon, mut client) = self.start().await;
        let ticket = ShutdownTicket::new(&inspect(&mut client).await, false);
        prepared(&mut client, &ticket).await;
        bounded(commit_shutdown(&mut client, &ticket))
            .await
            .unwrap();
        daemon.finish().await;
        ticket
    }

    async fn start_options(&self, options: ServeOptions) -> (Daemon, Client) {
        let (shutdown, receiver) = oneshot::channel();
        let task = tokio::spawn(serve_with_options(self.paths.clone(), options, async {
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
                    Err(error) => panic!("cannot connect to lifecycle fixture: {error}"),
                }
                if daemon.task.as_ref().unwrap().is_finished() {
                    panic!(
                        "fixture exited before accepting clients: {:?}",
                        daemon.task.take().unwrap().await
                    );
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        (daemon, client)
    }

    async fn run(&self, client: &mut Client, state: RunState) -> Run {
        let CommandResult::Session(session) = execute(client, self.create_session()).await else {
            panic!("expected session");
        };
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
            panic!("expected run");
        };
        if state == RunState::Running {
            return run;
        }
        let CommandResult::Run(run) = execute(
            client,
            Command::SetRunState {
                lease: run.lease(),
                state,
                reason: Some(format!("existing {state:?} reason")),
            },
        )
        .await
        else {
            panic!("expected changed run");
        };
        run
    }
}

struct Daemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<quip_runtime::Result<()>>>,
}

impl Daemon {
    async fn finish(mut self) {
        bounded(self.task.take().unwrap()).await.unwrap().unwrap();
    }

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

async fn execute(client: &mut Client, command: Command) -> CommandResult {
    let response = bounded(
        client.request(ClientAction::Execute(Box::new(CommandRequest::new(
            command,
        )))),
    )
    .await
    .unwrap();
    let ServerResult::Command(outcome) = response else {
        panic!("expected command receipt, got {response:?}");
    };
    outcome.result
}

async fn get_run(client: &mut Client, id: RunId) -> Run {
    let response = bounded(client.request(ClientAction::GetRun { run_id: id }))
        .await
        .unwrap();
    let ServerResult::Run(run) = response else {
        panic!("expected run, got {response:?}");
    };
    run
}

async fn inspect(client: &mut Client) -> LifecycleStatus {
    bounded(lifecycle_status(client)).await.unwrap()
}

fn phase(status: &LifecycleStatus) -> ShutdownPhase {
    status.operation.as_ref().unwrap().phase
}

fn remote_error<T: std::fmt::Debug>(result: quip_runtime::Result<T>, code: ErrorCode) {
    let RuntimeError::Remote(error) = result.unwrap_err() else {
        panic!("expected protocol error");
    };
    assert_eq!(error.code, code, "{error}");
}

async fn prepared(client: &mut Client, ticket: &ShutdownTicket) -> LifecycleStatus {
    let initial = bounded(prepare_shutdown(client, ticket)).await.unwrap();
    bounded(async {
        let mut status = initial;
        loop {
            assert_eq!(&status.operation.as_ref().unwrap().ticket, ticket);
            match phase(&status) {
                ShutdownPhase::Prepared => break status,
                ShutdownPhase::Draining => {}
                other => panic!("shutdown preparation failed: {other:?}: {status:?}"),
            }
            sleep(Duration::from_millis(5)).await;
            status = inspect(client).await;
        }
    })
    .await
}

#[tokio::test]
async fn idle_stop_closes_admission_and_records_stopped_after_join() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let initial = inspect(&mut client).await;
    assert!(initial.admission_open);
    assert!(initial.operation.is_none());
    let ticket = ShutdownTicket::new(&initial, false);
    assert!(
        read_shutdown_receipt(&fixture.paths, &ticket)
            .unwrap()
            .is_none()
    );

    let status = prepared(&mut client, &ticket).await;
    assert!(!status.admission_open);
    assert_eq!(status.generation, initial.generation + 1);
    assert_eq!(
        read_shutdown_receipt(&fixture.paths, &ticket).unwrap(),
        status.operation
    );
    assert!(StateGuard::acquire(&fixture.paths).is_err());
    remote_error(
        bounded(
            client.request(ClientAction::Execute(Box::new(CommandRequest::new(
                fixture.create_session(),
            )))),
        )
        .await,
        ErrorCode::Busy,
    );

    let committed = bounded(commit_shutdown(&mut client, &ticket))
        .await
        .unwrap();
    assert_eq!(phase(&committed), ShutdownPhase::Committed);
    assert!(!committed.admission_open);
    daemon.finish().await;
    let receipt = read_shutdown_receipt(&fixture.paths, &ticket)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.ticket, ticket);
    assert_eq!(receipt.phase, ShutdownPhase::Stopped);
    assert!(receipt.reason.is_none());
    assert!(!fixture.paths.socket().exists());
    drop(StateGuard::acquire(&fixture.paths).expect("journal worker released state ownership"));
}

#[tokio::test]
async fn committed_stop_finishes_when_the_controller_disconnects_without_reading() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let ticket = ShutdownTicket::new(&inspect(&mut client).await, false);
    prepared(&mut client, &ticket).await;

    let mut controller = BufReader::new(
        bounded(UnixStream::connect(fixture.paths.socket()))
            .await
            .unwrap(),
    );
    // The listener must already have authenticated the connection when the
    // controller closes it. A pre-accept disconnect can fail peer validation.
    let inspect_request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::Lifecycle(LifecycleCommand::Inspect),
    };
    let mut frame = serde_json::to_vec(&inspect_request).unwrap();
    frame.push(b'\n');
    bounded(controller.write_all(&frame)).await.unwrap();
    let mut reply = String::new();
    bounded(controller.read_line(&mut reply)).await.unwrap();
    let reply: ServerResponse = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply.request_id, inspect_request.request_id);
    assert!(reply.result.is_ok());

    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::Lifecycle(LifecycleCommand::Commit {
            ticket: ticket.clone(),
        }),
    };
    let mut frame = serde_json::to_vec(&request).unwrap();
    frame.push(b'\n');
    bounded(controller.write_all(&frame)).await.unwrap();
    drop(controller);

    daemon.finish().await;
    let receipt = read_shutdown_receipt(&fixture.paths, &ticket)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.ticket, ticket);
    assert_eq!(receipt.phase, ShutdownPhase::Stopped);
    assert!(!fixture.paths.socket().exists());
    drop(StateGuard::acquire(&fixture.paths).expect("state ownership released after commit"));
}

#[tokio::test]
async fn a_service_update_waits_for_idle_memory_only_chats_on_other_connections() {
    for anonymous in [false, true] {
        let fixture = Fixture::new();
        let (daemon, mut client) = fixture.start().await;
        let mut chat = bounded(Client::connect(&fixture.paths)).await.unwrap();
        let request = Box::new(CommandRequest::new(fixture.create_session()));
        let creation = request.id;
        let environment = InlineEnvironment(String::new());
        let action = if anonymous {
            ClientAction::OpenAnonymous {
                request,
                environment,
                source: None,
            }
        } else {
            ClientAction::OpenEphemeral {
                request,
                environment,
            }
        };
        let ServerResult::Command(receipt) = bounded(chat.request(action)).await.unwrap() else {
            panic!("expected a new chat");
        };
        if anonymous {
            let CommandResult::Session(session) = receipt.result else {
                panic!("expected a session");
            };
            remote_error(
                bounded(chat.request(ClientAction::PreviewUpdate {
                    session_id: session.id,
                    creation,
                    allow: true,
                }))
                .await,
                ErrorCode::Conflict,
            );
        }

        // The hint must work before the service publishes an update marker.
        // An ordinary stop can still proceed.
        let status = inspect(&mut client).await;
        assert!(status.update_busy);
        let ticket = ShutdownTicket::new(&status, false);
        prepared(&mut client, &ticket).await;
        bounded(abort_shutdown(&mut client, &ticket)).await.unwrap();

        let service = fixture.paths.config.join("service");
        fs::create_dir_all(&service).unwrap();
        fs::write(service.join("update.json"), "{}").unwrap();
        let ticket = ShutdownTicket::new(&inspect(&mut client).await, false);
        let refused = bounded(prepare_shutdown(&mut client, &ticket))
            .await
            .unwrap();
        assert_eq!(phase(&refused), ShutdownPhase::Refused);
        assert!(refused.admission_open);
        assert!(
            refused
                .operation
                .unwrap()
                .reason
                .unwrap()
                .contains("temporary chat")
        );

        drop(chat);
        let ticket = bounded(async {
            loop {
                let ticket = ShutdownTicket::new(&inspect(&mut client).await, false);
                let status = prepare_shutdown(&mut client, &ticket).await.unwrap();
                match phase(&status) {
                    ShutdownPhase::Prepared => break ticket,
                    ShutdownPhase::Refused => sleep(Duration::from_millis(10)).await,
                    phase => panic!("unexpected shutdown phase {phase:?}"),
                }
            }
        })
        .await;
        bounded(abort_shutdown(&mut client, &ticket)).await.unwrap();
        daemon.stop().await;
    }
}

#[tokio::test]
async fn a_late_preview_withdrawal_cannot_cancel_a_prepared_switch() {
    let fixture = Fixture::new();
    let (daemon, mut controller) = fixture.start().await;
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let request = Box::new(CommandRequest::new(fixture.create_session()));
    let creation = request.id;
    let Command::CreateSession { id: session_id, .. } = request.command else {
        unreachable!()
    };
    bounded(owner.request(ClientAction::OpenEphemeral {
        request,
        environment: InlineEnvironment(String::new()),
    }))
    .await
    .unwrap();
    let service = fixture.paths.config.join("service");
    fs::create_dir_all(&service).unwrap();
    fs::write(service.join("update.json"), "{}").unwrap();

    let update = |allow| ClientAction::PreviewUpdate {
        session_id,
        creation,
        allow,
    };
    bounded(owner.request(update(true))).await.unwrap();
    let ticket = ShutdownTicket::new(&inspect(&mut controller).await, false);
    prepared(&mut controller, &ticket).await;
    remote_error(bounded(owner.request(update(false))).await, ErrorCode::Busy);
    let committed = bounded(commit_shutdown(&mut controller, &ticket))
        .await
        .unwrap();
    assert_eq!(phase(&committed), ShutdownPhase::Committed);
    daemon.finish().await;
}

#[tokio::test]
async fn only_an_untouched_bound_preview_can_yield_to_a_service_update() {
    let fixture = Fixture::new();
    let (daemon, mut controller) = fixture.start().await;
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let mut side = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let request = Box::new(CommandRequest::new(fixture.create_session()));
    let creation = request.id;
    let Command::CreateSession { id: session_id, .. } = request.command else {
        unreachable!()
    };
    bounded(owner.request(ClientAction::OpenEphemeral {
        request,
        environment: InlineEnvironment(String::new()),
    }))
    .await
    .unwrap();
    let service = fixture.paths.config.join("service");
    fs::create_dir_all(&service).unwrap();
    fs::write(service.join("update.json"), "{}").unwrap();

    let update = |allow| ClientAction::PreviewUpdate {
        session_id,
        creation,
        allow,
    };
    remote_error(
        bounded(side.request(update(true))).await,
        ErrorCode::Conflict,
    );
    for (id, key) in [(SessionId::new(), creation), (session_id, CommandId::new())] {
        remote_error(
            bounded(owner.request(ClientAction::PreviewUpdate {
                session_id: id,
                creation: key,
                allow: true,
            }))
            .await,
            ErrorCode::Conflict,
        );
    }

    for _ in 0..2 {
        assert!(matches!(
            bounded(owner.request(update(true))).await.unwrap(),
            ServerResult::PreviewUpdate
        ));
    }
    bounded(owner.request(ClientAction::GetSession { session_id }))
        .await
        .unwrap();
    let status = inspect(&mut controller).await;
    assert!(!status.update_busy, "untouched preview yielded");
    let ticket = ShutdownTicket::new(&status, false);
    prepared(&mut controller, &ticket).await;
    // Too late for this ticket. If the controller aborts, the lease
    // is still withdrawn for the next attempt.
    remote_error(bounded(owner.request(update(false))).await, ErrorCode::Busy);
    bounded(abort_shutdown(&mut controller, &ticket))
        .await
        .unwrap();
    let status = inspect(&mut controller).await;
    assert!(status.update_busy, "the preview withdrew its permission");
    let ticket = ShutdownTicket::new(&status, false);
    let status = bounded(prepare_shutdown(&mut controller, &ticket))
        .await
        .unwrap();
    assert_eq!(phase(&status), ShutdownPhase::Refused);

    // Another connection for this same lifetime can change the private
    // journal. A delayed heartbeat cannot give up that change.
    bounded(owner.request(update(true))).await.unwrap();
    bounded(side.request(ClientAction::BindEphemeral {
        session_id,
        creation,
    }))
    .await
    .unwrap();
    execute(
        &mut side,
        Command::RenameSession {
            session_id,
            expected_revision: 0,
            name: "keep this draft".into(),
        },
    )
    .await;
    let ticket = ShutdownTicket::new(&inspect(&mut controller).await, false);
    let status = bounded(prepare_shutdown(&mut controller, &ticket))
        .await
        .unwrap();
    assert_eq!(phase(&status), ShutdownPhase::Refused);
    bounded(owner.request(update(false))).await.unwrap();
    remote_error(
        bounded(owner.request(update(true))).await,
        ErrorCode::Conflict,
    );
    assert!(matches!(
        bounded(owner.request(ClientAction::GetSession { session_id })).await.unwrap(),
        ServerResult::Session(session) if session.name == "keep this draft"
    ));
    daemon.stop().await;
}

#[tokio::test]
async fn ordinary_busy_stop_refuses_without_pausing_and_restores_admission() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let running = fixture.run(&mut client, RunState::Running).await;
    let initial = inspect(&mut client).await;
    let ticket = ShutdownTicket::new(&initial, false);
    let refused = bounded(prepare_shutdown(&mut client, &ticket))
        .await
        .unwrap();
    assert_eq!(phase(&refused), ShutdownPhase::Refused);
    assert!(refused.admission_open);
    assert_eq!(refused.generation, initial.generation + 1);
    assert!(refused.operation.as_ref().unwrap().reason.is_some());
    assert_eq!(get_run(&mut client, running.id).await, running);
    assert_eq!(
        read_shutdown_receipt(&fixture.paths, &ticket).unwrap(),
        refused.operation
    );
    assert!(matches!(
        execute(&mut client, fixture.create_session()).await,
        CommandResult::Session(_)
    ));
    remote_error(
        bounded(commit_shutdown(&mut client, &ticket)).await,
        ErrorCode::Conflict,
    );
    assert_eq!(
        bounded(prepare_shutdown(&mut client, &ticket))
            .await
            .unwrap(),
        refused
    );
    for _ in 0..2 {
        let aborted = bounded(abort_shutdown(&mut client, &ticket)).await.unwrap();
        assert!(aborted.admission_open);
        assert_eq!(phase(&aborted), ShutdownPhase::Aborted);
        assert_eq!(
            aborted.operation.as_ref().unwrap().reason,
            refused.operation.as_ref().unwrap().reason
        );
        assert_eq!(
            read_shutdown_receipt(&fixture.paths, &ticket).unwrap(),
            aborted.operation
        );
    }
    assert_eq!(get_run(&mut client, running.id).await, running);
    daemon.stop().await;
}

#[tokio::test]
async fn force_stop_pauses_executing_runs_and_preserves_inactive_runs_across_restart() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let mut executing = Vec::new();
    for state in [RunState::Running, RunState::Waiting] {
        executing.push(fixture.run(&mut client, state).await);
    }
    let mut unchanged = Vec::new();
    for state in [RunState::Paused, RunState::Blocked, RunState::Interrupted] {
        unchanged.push(fixture.run(&mut client, state).await);
    }
    let ticket = ShutdownTicket::new(&inspect(&mut client).await, true);
    let status = prepared(&mut client, &ticket).await;
    assert!(!status.admission_open);
    let mut expected = Vec::new();
    for before in executing {
        let after = get_run(&mut client, before.id).await;
        assert_eq!(after.state, RunState::Paused);
        assert!(after.pause_requested);
        assert_eq!(after.pause_reason.as_deref(), Some("user_requested_stop"));
        assert_eq!(after.reason, after.pause_reason);
        assert_eq!(after.epoch, before.epoch + 1);
        expected.push(after);
    }
    for run in unchanged {
        assert_eq!(get_run(&mut client, run.id).await, run);
        expected.push(run);
    }
    assert_eq!(
        phase(
            &bounded(commit_shutdown(&mut client, &ticket))
                .await
                .unwrap()
        ),
        ShutdownPhase::Committed
    );
    daemon.finish().await;
    assert_eq!(
        read_shutdown_receipt(&fixture.paths, &ticket)
            .unwrap()
            .unwrap()
            .phase,
        ShutdownPhase::Stopped
    );

    let (daemon, mut client) = fixture.start().await;
    for run in expected {
        assert_eq!(get_run(&mut client, run.id).await, run);
    }
    daemon.stop().await;
}

#[tokio::test]
async fn abort_reopens_admission_without_resuming_force_paused_work() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let run = fixture.run(&mut client, RunState::Running).await;
    let ticket = ShutdownTicket::new(&inspect(&mut client).await, true);
    prepared(&mut client, &ticket).await;
    let paused = get_run(&mut client, run.id).await;
    assert_eq!(paused.state, RunState::Paused);
    assert_eq!(paused.reason.as_deref(), Some("user_requested_stop"));

    let aborted = bounded(abort_shutdown(&mut client, &ticket)).await.unwrap();
    assert_eq!(phase(&aborted), ShutdownPhase::Aborted);
    assert!(aborted.admission_open);
    assert_eq!(get_run(&mut client, run.id).await, paused);
    assert_eq!(
        read_shutdown_receipt(&fixture.paths, &ticket).unwrap(),
        aborted.operation
    );
    assert!(matches!(
        execute(&mut client, fixture.create_session()).await,
        CommandResult::Session(_)
    ));
    assert_eq!(get_run(&mut client, run.id).await, paused);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start().await;
    assert_eq!(get_run(&mut client, run.id).await, paused);
    daemon.stop().await;
}

#[tokio::test]
async fn prepare_retries_preserve_generation_and_do_not_restart_aborted_shutdown() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let ticket = ShutdownTicket::new(&inspect(&mut client).await, false);
    let first = prepared(&mut client, &ticket).await;
    for _ in 0..2 {
        assert_eq!(
            bounded(prepare_shutdown(&mut client, &ticket))
                .await
                .unwrap(),
            first
        );
    }
    let aborted = bounded(abort_shutdown(&mut client, &ticket)).await.unwrap();
    assert_eq!(
        bounded(prepare_shutdown(&mut client, &ticket))
            .await
            .unwrap(),
        aborted
    );
    assert!(aborted.admission_open);
    let next = ShutdownTicket::new(&aborted, false);
    let next_status = prepared(&mut client, &next).await;
    assert_eq!(next_status.generation, first.generation + 1);
    assert!(
        read_shutdown_receipt(&fixture.paths, &ticket)
            .unwrap()
            .is_none()
    );
    bounded(abort_shutdown(&mut client, &next)).await.unwrap();
    daemon.stop().await;
}

#[tokio::test]
async fn stale_generation_operation_and_incarnation_cannot_control_shutdown() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let initial = inspect(&mut client).await;
    let ticket = ShutdownTicket::new(&initial, false);
    let mut future_generation = ticket.clone();
    future_generation.generation += 1;
    remote_error(
        bounded(prepare_shutdown(&mut client, &future_generation)).await,
        ErrorCode::Conflict,
    );
    assert_eq!(inspect(&mut client).await, initial);
    let active = prepared(&mut client, &ticket).await;
    let mut other_operation = ticket.clone();
    other_operation.operation_id = CommandId::new();
    let mut other_generation = ticket.clone();
    other_generation.generation += 1;
    let mut other_mode = ticket.clone();
    other_mode.force = true;
    for invalid in [&other_operation, &other_generation, &other_mode] {
        for command in [
            LifecycleCommand::Prepare {
                ticket: invalid.clone(),
            },
            LifecycleCommand::Commit {
                ticket: invalid.clone(),
            },
            LifecycleCommand::Abort {
                ticket: invalid.clone(),
            },
        ] {
            remote_error(
                bounded(client.request(ClientAction::Lifecycle(command))).await,
                ErrorCode::Conflict,
            );
            assert_eq!(inspect(&mut client).await, active);
        }
    }
    let aborted = bounded(abort_shutdown(&mut client, &ticket)).await.unwrap();
    remote_error(
        bounded(prepare_shutdown(&mut client, &other_operation)).await,
        ErrorCode::Conflict,
    );
    assert_eq!(inspect(&mut client).await, aborted);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start().await;
    let restarted = inspect(&mut client).await;
    assert_ne!(restarted.identity.instance_id, initial.identity.instance_id);
    for command in [
        LifecycleCommand::Prepare {
            ticket: ticket.clone(),
        },
        LifecycleCommand::Commit {
            ticket: ticket.clone(),
        },
        LifecycleCommand::Abort { ticket },
    ] {
        remote_error(
            bounded(client.request(ClientAction::Lifecycle(command))).await,
            ErrorCode::Conflict,
        );
        assert_eq!(inspect(&mut client).await, restarted);
    }
    daemon.stop().await;
}

#[tokio::test]
async fn ready_hook_receives_the_public_identity_after_journal_and_socket_setup() {
    let fixture = Fixture::new();
    let (ready, identity) = oneshot::channel();
    let paths = fixture.paths.clone();
    let options = ServeOptions {
        service_id: Some("lifecycle-test-service".into()),
        on_ready: Some(Box::new(move |identity| {
            assert!(paths.database().is_file());
            assert!(paths.socket().exists());
            assert!(StateGuard::acquire(&paths).is_err());
            ready.send(identity.clone()).unwrap();
            Ok(())
        })),
        ..ServeOptions::default()
    };
    let (daemon, mut client) = fixture.start_options(options).await;
    let identity = bounded(identity).await.unwrap();
    assert_eq!(identity, inspect(&mut client).await.identity);
    assert_eq!(identity.pid, std::process::id());
    assert_eq!(
        identity.state_dir,
        fs::canonicalize(&fixture.paths.state).unwrap()
    );
    assert_eq!(
        identity.config_dir,
        fs::canonicalize(&fixture.paths.config).unwrap()
    );
    assert_eq!(
        identity.executable,
        fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
    );
    assert_eq!(
        identity.service_id.as_deref(),
        Some("lifecycle-test-service")
    );
    daemon.stop().await;
}

#[tokio::test]
async fn ready_hook_failure_returns_error_and_releases_socket_and_state_ownership() {
    let fixture = Fixture::new();
    let (ready, identity) = oneshot::channel();
    let error = bounded(serve_with_options(
        fixture.paths.clone(),
        ServeOptions {
            on_ready: Some(Box::new(move |identity| {
                ready.send(identity.clone()).unwrap();
                Err(RuntimeError::State("fixture ready hook failed".into()))
            })),
            ..ServeOptions::default()
        },
        future::pending(),
    ))
    .await
    .unwrap_err();
    assert!(
        matches!(error, RuntimeError::State(message) if message == "fixture ready hook failed")
    );
    let failed_identity = bounded(identity).await.unwrap();
    assert!(!fixture.paths.socket().exists());
    drop(StateGuard::acquire(&fixture.paths).expect("failed startup joined the journal worker"));
    let (daemon, mut client) = fixture.start().await;
    assert_ne!(
        inspect(&mut client).await.identity.instance_id,
        failed_identity.instance_id
    );
    daemon.stop().await;
}

#[tokio::test]
async fn shutdown_receipt_rejects_links_and_nonprivate_permissions() {
    let fixture = Fixture::new();
    let ticket = fixture.stopped_receipt().await;
    let expected = read_shutdown_receipt(&fixture.paths, &ticket).unwrap();
    assert_eq!(expected.as_ref().unwrap().phase, ShutdownPhase::Stopped);
    let receipt = fixture.paths.state.join("shutdown-receipt.json");
    let saved = fixture.paths.state.join("saved-receipt.json");
    fs::rename(&receipt, &saved).unwrap();

    symlink(&saved, &receipt).unwrap();
    assert!(matches!(
        read_shutdown_receipt(&fixture.paths, &ticket),
        Err(RuntimeError::Io(_))
    ));
    fs::remove_file(&receipt).unwrap();
    fs::hard_link(&saved, &receipt).unwrap();
    assert!(matches!(
        read_shutdown_receipt(&fixture.paths, &ticket),
        Err(RuntimeError::State(_))
    ));
    fs::remove_file(&receipt).unwrap();
    fs::rename(&saved, &receipt).unwrap();

    for mode in [0o640, 0o644] {
        fs::set_permissions(&receipt, fs::Permissions::from_mode(mode)).unwrap();
        assert!(matches!(
            read_shutdown_receipt(&fixture.paths, &ticket),
            Err(RuntimeError::State(_))
        ));
    }
    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        read_shutdown_receipt(&fixture.paths, &ticket).unwrap(),
        expected
    );
}

#[tokio::test]
async fn shutdown_receipt_bounds_input_and_only_matches_the_exact_ticket() {
    let fixture = Fixture::new();
    let ticket = fixture.stopped_receipt().await;
    let expected = read_shutdown_receipt(&fixture.paths, &ticket).unwrap();
    assert_eq!(expected.as_ref().unwrap().phase, ShutdownPhase::Stopped);
    let mut different_instance = ticket.clone();
    different_instance.instance_id = CommandId::new();
    let mut different_operation = ticket.clone();
    different_operation.operation_id = CommandId::new();
    let mut different_generation = ticket.clone();
    different_generation.generation += 1;
    let mut different_mode = ticket.clone();
    different_mode.force = !different_mode.force;
    for different in [
        different_instance,
        different_operation,
        different_generation,
        different_mode,
    ] {
        assert!(
            read_shutdown_receipt(&fixture.paths, &different)
                .unwrap()
                .is_none()
        );
    }

    let receipt = fixture.paths.state.join("shutdown-receipt.json");
    let mut bytes = fs::read(&receipt).unwrap();
    // Trailing whitespace keeps the JSON valid on both sides of the byte limit.
    bytes.resize(64 * 1024, b' ');
    fs::write(&receipt, &bytes).unwrap();
    assert_eq!(
        read_shutdown_receipt(&fixture.paths, &ticket).unwrap(),
        expected
    );
    bytes.push(b' ');
    fs::write(&receipt, bytes).unwrap();
    assert!(matches!(
        read_shutdown_receipt(&fixture.paths, &ticket),
        Err(RuntimeError::State(message)) if message.contains("size limit")
    ));
}
