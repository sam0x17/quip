use quip_types::*;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    process::Command as ProcessCommand,
    time::Duration,
};

#[test]
fn prompt_uses_branch_revision_and_returns_after_durable_acceptance() {
    let directory = tempfile::Builder::new()
        .prefix("quip-cli-")
        .tempdir_in("/tmp")
        .unwrap();
    let state = directory.path().join("state with spaces");
    std::fs::create_dir(&state).unwrap();
    let listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let expected_text = "Inspect the files.\nKeep the user's Unicode: café.";
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut stream = BufReader::new(stream);
        let request = read_request(&mut stream);
        assert!(
            matches!(request.action, ClientAction::BindSession { session_id: id } if id == session_id)
        );
        respond(
            &mut stream,
            &request,
            ServerResult::BoundSession {
                ephemeral: false,
                session: Session {
                    id: session_id,
                    root_id: session_id,
                    parent_id: None,
                    copied_from: None,
                    cwd: "/tmp".into(),
                    name: "test".into(),
                    environment: None,
                    active_branch: branch_id,
                    metadata_revision: 2,
                    created_at: 1,
                    updated_at: 1,
                    archived: false,
                    binding: None,
                },
            },
        );
        let request = read_request(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetBranch { branch_id: id } if id == branch_id)
        );
        respond(
            &mut stream,
            &request,
            ServerResult::Branch(Branch {
                id: branch_id,
                session_id,
                head: Some(NodeId::new()),
                context_revision: 17,
            }),
        );
        let request = read_request(&mut stream);
        let ClientAction::StartTurn(command) = &request.action else {
            panic!("prompt must submit a supervised turn");
        };
        let Command::BeginTurn {
            id,
            session_id: actual_session,
            branch_id: actual_branch,
            expected_revision,
            message,
            ..
        } = &command.command
        else {
            panic!("prompt must atomically append its user message and begin a run");
        };
        assert_eq!(*actual_session, session_id);
        assert_eq!(*actual_branch, branch_id);
        assert_eq!(*expected_revision, 17);
        assert_eq!(*message, Message::text(Role::User, expected_text));
        let run_id = *id;
        respond(
            &mut stream,
            &request,
            ServerResult::Command(Box::new(CommandOutcome {
                command_id: command.id,
                first_event: 10,
                last_event: 11,
                result: CommandResult::Run(Run {
                    id: run_id,
                    session_id,
                    branch_id,
                    epoch: 1,
                    state: RunState::Running,
                    reason: None,
                    pause_requested: false,
                    pause_reason: None,
                    final_response: None,
                    attempt_started_at: None,
                    model_retry: None,
                }),
            })),
        );
        let mut extra = String::new();
        assert_eq!(
            stream.read_line(&mut extra).unwrap(),
            0,
            "prompt should disconnect after acceptance without waiting for inference"
        );
        run_id
    });
    let output = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("HOME")
        .arg("--state-dir")
        .arg(&state)
        .arg("--config-dir")
        .arg(directory.path().join("config with spaces"))
        .args(["session", "prompt", &session_id.to_string(), expected_text])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let run_id = server.join().unwrap();
    let ServerResult::Command(receipt) = serde_json::from_slice(&output.stdout).unwrap() else {
        panic!("expected a machine-readable command receipt");
    };
    assert!(
        matches!(receipt.result, CommandResult::Run(Run { id, state: RunState::Running, .. }) if id == run_id)
    );
}

#[test]
fn run_control_uses_the_observed_or_explicit_epoch_without_appending_a_prompt() {
    for (verb, explicit_epoch) in [
        ("resume", false),
        ("resume", true),
        ("cancel", false),
        ("cancel", true),
    ] {
        let directory = tempfile::Builder::new()
            .prefix("quip-resume-")
            .tempdir_in("/tmp")
            .unwrap();
        let listener = UnixListener::bind(directory.path().join("daemon.sock")).unwrap();
        let run_id = RunId::new();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut stream = BufReader::new(stream);
            let mut run = Run {
                id: run_id,
                session_id: SessionId::new(),
                branch_id: BranchId::new(),
                epoch: 7,
                state: if verb == "resume" {
                    RunState::Paused
                } else {
                    RunState::Running
                },
                reason: None,
                pause_requested: false,
                pause_reason: None,
                final_response: None,
                attempt_started_at: None,
                model_retry: None,
            };
            if !explicit_epoch {
                let request = read_request(&mut stream);
                assert!(
                    matches!(request.action, ClientAction::GetRun { run_id: id } if id == run_id)
                );
                respond(&mut stream, &request, ServerResult::Run(run.clone()));
            }
            let request = read_request(&mut stream);
            let command = match (verb, &request.action) {
                ("resume", ClientAction::ResumeTurn(command)) => {
                    assert!(
                        matches!(command.command, Command::ResumeRun { run_id: id, expected_epoch: 7 } if id == run_id)
                    );
                    run.epoch = 8;
                    run.state = RunState::Running;
                    command
                }
                ("cancel", ClientAction::CancelTurn(command)) => {
                    assert!(
                        matches!(command.command, Command::RequestRunPause { lease: RunLease { run_id: id, epoch: 7 } } if id == run_id)
                    );
                    run.pause_requested = true;
                    command
                }
                _ => panic!("run control must use its supervised ingress"),
            };
            respond(
                &mut stream,
                &request,
                ServerResult::Command(Box::new(CommandOutcome {
                    command_id: command.id,
                    first_event: 12,
                    last_event: 12,
                    result: CommandResult::Run(run),
                })),
            );
            let mut extra = String::new();
            assert_eq!(stream.read_line(&mut extra).unwrap(), 0);
        });
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_remove("HOME")
            .arg("--state-dir")
            .arg(directory.path())
            .arg("--config-dir")
            .arg(directory.path().join("config"))
            .args(["run", verb, &run_id.to_string()]);
        if explicit_epoch {
            command.args(["--epoch", "7"]);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        server.join().unwrap();
        let ServerResult::Command(receipt) = serde_json::from_slice(&output.stdout).unwrap() else {
            panic!("expected a command receipt");
        };
        let CommandResult::Run(run) = receipt.result else {
            panic!("expected run receipt");
        };
        assert_eq!(run.id, run_id);
        assert_eq!(run.state, RunState::Running);
        assert_eq!(run.epoch, if verb == "resume" { 8 } else { 7 });
        assert_eq!(run.pause_requested, verb == "cancel");
    }
}

fn read_request(stream: &mut BufReader<std::os::unix::net::UnixStream>) -> ClientRequest {
    let mut line = String::new();
    assert!(stream.read_line(&mut line).unwrap() > 0);
    let request: ClientRequest = serde_json::from_str(&line).unwrap();
    assert_eq!(request.version, PROTOCOL_VERSION);
    request
}

fn respond(
    stream: &mut BufReader<std::os::unix::net::UnixStream>,
    request: &ClientRequest,
    result: ServerResult,
) {
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: request.request_id,
        result: Ok(result),
    };
    serde_json::to_writer(stream.get_mut(), &response).unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
    stream.get_mut().flush().unwrap();
}
