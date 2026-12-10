//! A chat's environment binding at execution: a missing directory or an
//! unusable snapshot refuses the work with a typed detail before anything is
//! committed, and the daemon's own environment is never used instead.

use super::*;

fn snapshot_path(fixture: &Fixture, session: &Session) -> PathBuf {
    fixture
        .paths
        .state
        .join("environments")
        .join(format!("{}.json", session.environment.unwrap()))
}

async fn remote_error(client: &mut Client, action: ClientAction) -> ProtocolError {
    match bounded(client.request(action)).await {
        Err(RuntimeError::Remote(error)) => error,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

async fn nothing_committed(client: &mut Client, session: &Session) {
    let ServerResult::ActiveRun(run) = ask(
        client,
        ClientAction::GetActiveRun {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected the active run");
    };
    assert_eq!(run, None);
    assert!(history(client, session.active_branch).await.is_empty());
}

fn shell(session: &Session, command: &str) -> ClientAction {
    ClientAction::UserShell(Box::new(UserShellAction::Start(UserShellRequest {
        id: CommandId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        command: command.into(),
        exclude_from_context: false,
    })))
}

fn unavailable(error: &ProtocolError, session: &Session, problem: EnvironmentProblem) {
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(
        error.detail,
        Some(ErrorDetail::EnvironmentUnavailable {
            session_id: session.id,
            environment: session.environment,
            problem,
        }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_turn_in_a_missing_directory_is_refused_before_it_commits() {
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    // The fixture creates its chats in its project directory; this one
    // records a directory that is removed afterwards.
    let template = fixture.session(&mut client).await;
    let created = command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: gone.to_str().unwrap().into(),
                name: String::new(),
                environment: template.environment,
            }))),
        )
        .await,
    );
    let CommandResult::Session(chat) = created.result else {
        panic!("expected a chat");
    };
    fs::remove_dir(&gone).unwrap();

    let expected = Some(ErrorDetail::MissingWorkingDirectory {
        session_id: chat.id,
        cwd: gone.to_str().unwrap().into(),
        cwd_override: None,
    });
    let error = remote_error(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&chat, 0))),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(
        error.message,
        format!("Session cwd does not exist: {}", gone.display())
    );
    assert_eq!(error.detail, expected);
    nothing_committed(&mut client, &chat).await;

    // A `!` command needs the directory as much as a turn does.
    let error = remote_error(&mut client, shell(&chat, "pwd")).await;
    assert_eq!(error.detail, expected);
    nothing_committed(&mut client, &chat).await;

    // A regular file where the directory was is not a directory either.
    fs::write(&gone, "not a directory").unwrap();
    let error = remote_error(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&chat, 0))),
    )
    .await;
    assert_eq!(error.detail, expected);
    daemon.stop().await;
}

#[tokio::test]
async fn an_unusable_snapshot_is_refused_by_kind_without_its_values() {
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let private = "never put this in model context";

    // Deleted: the daemon does not run the turn in its own environment.
    let missing = fixture.session(&mut client).await;
    fs::remove_file(snapshot_path(&fixture, &missing)).unwrap();
    let error = remote_error(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&missing, 0))),
    )
    .await;
    unavailable(&error, &missing, EnvironmentProblem::Missing);
    assert_eq!(
        error.message,
        format!(
            "This chat's environment snapshot is missing. Run /env refresh in the TUI or `quip session refresh-env {}`.",
            missing.id
        )
    );
    nothing_committed(&mut client, &missing).await;
    let error = remote_error(&mut client, shell(&missing, "env")).await;
    unavailable(&error, &missing, EnvironmentProblem::Missing);

    // Readable by others: refused before it is opened.
    let shared = fixture.session(&mut client).await;
    fs::set_permissions(
        snapshot_path(&fixture, &shared),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let error = remote_error(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&shared, 0))),
    )
    .await;
    unavailable(&error, &shared, EnvironmentProblem::Unreadable);
    assert!(error.message.contains("cannot be read"), "{error:?}");
    nothing_committed(&mut client, &shared).await;

    // Not a snapshot: the message names no part of the file.
    let damaged = fixture.session(&mut client).await;
    fs::write(
        snapshot_path(&fixture, &damaged),
        format!("{{\"version\":1,\"variables\":\"{private}"),
    )
    .unwrap();
    let error = remote_error(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&damaged, 0))),
    )
    .await;
    unavailable(&error, &damaged, EnvironmentProblem::Invalid);
    assert!(!format!("{error:?}").contains(private), "{error:?}");
    nothing_committed(&mut client, &damaged).await;

    // A SHELL that names no file is not replaced with /bin/sh.
    let shell_gone = fixture
        .session_with_environment(
            &mut client,
            vec![
                ("SHELL".into(), "/nonexistent/quip-shell".into()),
                ("PRIVATE_TEST_VALUE".into(), private.into()),
            ],
        )
        .await;
    let error = remote_error(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&shell_gone, 0))),
    )
    .await;
    unavailable(&error, &shell_gone, EnvironmentProblem::InvalidShell);
    assert_eq!(
        error.message,
        "The captured SHELL is not an existing absolute file. Run /env refresh from a terminal with a valid SHELL."
    );
    assert!(!format!("{error:?}").contains(private), "{error:?}");
    nothing_committed(&mut client, &shell_gone).await;
    daemon.stop().await;
}
