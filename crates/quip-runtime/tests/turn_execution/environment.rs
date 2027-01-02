//! A chat's environment binding at execution: a missing directory or an
//! unusable snapshot refuses the work with a typed detail before anything is
//! committed, and the daemon's own environment is never used instead.

use super::*;
use quip_test_support::mcp::CallBehavior;

fn snapshot_path(fixture: &Fixture, session: &Session) -> PathBuf {
    fixture
        .paths
        .state
        .join("environments")
        .join(format!("{}.json", session.environment.unwrap()))
}

pub(super) async fn remote_error(client: &mut Client, action: ClientAction) -> ProtocolError {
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
    let chat = chat_in(&fixture, &mut client, &gone).await;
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

fn create_goal(session_id: SessionId) -> GoalRequest {
    GoalRequest {
        id: CommandId::new(),
        session_id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: "Summarize the project.".into(),
                criteria: vec!["Name every file.".into()],
            },
        },
    }
}

async fn goal_view(client: &mut Client, session_id: SessionId, id: GoalId) -> GoalView {
    let ServerResult::Goal(Some(view)) = ask(
        client,
        ClientAction::GetGoal {
            session_id,
            goal_id: Some(id),
        },
    )
    .await
    else {
        panic!("expected goal view");
    };
    *view
}

async fn goal_status(
    client: &mut Client,
    session_id: SessionId,
    id: GoalId,
    status: GoalStatusKind,
) -> GoalView {
    bounded(async {
        loop {
            let view = goal_view(client, session_id, id).await;
            if view.record.checkpoint.status == status && view.record.checkpoint.attempt.is_none() {
                break view;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// A chat whose stored directory is `directory`, sharing the snapshot of a
/// chat the fixture created.
pub(super) async fn chat_in(
    fixture: &Fixture,
    client: &mut Client,
    directory: &std::path::Path,
) -> Session {
    let template = fixture.session(client).await;
    let created = command(
        ask(
            client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: directory.to_str().unwrap().into(),
                name: String::new(),
                environment: template.environment,
                tools: None,
            }))),
        )
        .await,
    );
    let CommandResult::Session(chat) = created.result else {
        panic!("expected a chat");
    };
    chat
}

#[tokio::test]
async fn a_goal_blocks_on_its_missing_directory_or_snapshot_by_dependency() {
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;

    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let chat = chat_in(&fixture, &mut client, &gone).await;
    fs::remove_dir(&gone).unwrap();
    let request = create_goal(chat.id);
    let goal = GoalId(request.id.0);
    let ServerResult::GoalCommand(_) =
        ask(&mut client, ClientAction::GoalCommand(Box::new(request))).await
    else {
        panic!("expected a goal receipt");
    };
    let view = goal_status(&mut client, chat.id, goal, GoalStatusKind::Blocked).await;
    let reason = view.reason.unwrap();
    assert!(reason.contains("DependencyId(2)"), "{reason}");
    assert!(
        reason.contains(&format!("Session cwd does not exist: {}", gone.display())),
        "{reason}"
    );
    assert!(
        reason.contains(&format!(
            "Resume the chat in the TUI to choose a directory, or run `quip session refresh-env {} --cwd DIR`; the goal re-evaluates automatically.",
            chat.id
        )),
        "{reason}"
    );

    let unbound = fixture.session(&mut client).await;
    fs::remove_file(snapshot_path(&fixture, &unbound)).unwrap();
    let request = create_goal(unbound.id);
    let goal = GoalId(request.id.0);
    ask(&mut client, ClientAction::GoalCommand(Box::new(request))).await;
    let view = goal_status(&mut client, unbound.id, goal, GoalStatusKind::Blocked).await;
    let reason = view.reason.unwrap();
    assert!(reason.contains("DependencyId(3)"), "{reason}");
    assert!(reason.contains("snapshot is missing"), "{reason}");
    assert!(
        reason.contains(&format!(
            "Run /env refresh or `quip session refresh-env {}`; the goal re-evaluates automatically.",
            unbound.id
        )),
        "{reason}"
    );
    daemon.stop().await;
}

const NOTE: &str = "mcp__notes__write_note";

fn labelled(label: &str) -> Vec<(OsString, OsString)> {
    vec![
        ("SHELL".into(), "/bin/sh".into()),
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("QUIP_MCP_LABEL".into(), label.into()),
    ]
}

fn done() -> String {
    delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"
}

pub(super) async fn current(client: &mut Client, session: &Session) -> Session {
    let ServerResult::Session(session) = ask(
        client,
        ClientAction::GetSession {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected the chat");
    };
    session
}

pub(super) async fn context_revision(client: &mut Client, session: &Session) -> Revision {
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
    branch.context_revision
}

pub(super) async fn change_binding(
    client: &mut Client,
    command: Command,
) -> Result<CommandOutcome, ProtocolError> {
    match bounded(client.request(ClientAction::SessionEnvironment(Box::new(
        CommandRequest::new(command),
    ))))
    .await
    {
        Ok(response) => Ok(command_outcome(response)),
        Err(RuntimeError::Remote(error)) => Err(error),
        Err(error) => panic!("binding change failed: {error}"),
    }
}

fn command_outcome(response: ServerResult) -> CommandOutcome {
    command(response)
}

fn live_run(outcome: &CommandOutcome) -> bool {
    let CommandResult::EnvironmentBound { live_run, .. } = &outcome.result else {
        panic!("expected a binding receipt, got {:?}", outcome.result);
    };
    *live_run
}

async fn refresh_to(
    fixture: &Fixture,
    client: &mut Client,
    chat: &Session,
    variables: Vec<(OsString, OsString)>,
) -> CommandOutcome {
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save(variables)
        .unwrap();
    let chat = current(client, chat).await;
    change_binding(
        client,
        Command::RefreshSessionEnvironment {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            environment,
            cwd: None,
            descendants: true,
        },
    )
    .await
    .unwrap()
}

fn begin(session: &Session, revision: Revision) -> ClientAction {
    ClientAction::StartTurn(Box::new(prompt(session, revision)))
}

#[tokio::test]
async fn a_refresh_during_a_turn_applies_from_the_next_turn_and_reconnects_mcp() {
    let fixture = Fixture::new();
    super::mcp::initialize_with(&fixture, CallBehavior::Text("noted".into()));
    let (provider, endpoint) = listener().await;
    let (asked, asked_ready) = oneshot::channel();
    let (refreshed, refreshed_ready) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        // The first turn calls the server twice, with the refresh between.
        let (mut stream, _) = request(&provider).await;
        reply(&mut stream, &tool("first", NOTE, json!({}))).await;
        let (mut stream, _) = request(&provider).await;
        asked.send(()).unwrap();
        bounded(refreshed_ready).await.unwrap();
        reply(&mut stream, &silent_tool("second", NOTE, json!({}))).await;
        let (mut stream, _) = request(&provider).await;
        reply(&mut stream, &done()).await;
        // The next turn calls it once.
        let (mut stream, _) = request(&provider).await;
        reply(&mut stream, &tool("third", NOTE, json!({}))).await;
        let (mut stream, _) = request(&provider).await;
        reply(&mut stream, &done()).await;
        Vec::new()
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let chat = fixture
        .session_with_environment(&mut client, labelled("before"))
        .await;
    let run = receipt_run(&command(ask(&mut client, begin(&chat, 0)).await));
    bounded(asked_ready).await.unwrap();
    let outcome = refresh_to(&fixture, &mut client, &chat, labelled("after")).await;
    // The running turn keeps the snapshot it started with.
    assert!(live_run(&outcome));
    refreshed.send(()).unwrap();
    let finished = finished_run(&mut client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);
    let calls = || super::mcp::notes_calls(&fixture);
    assert_eq!(calls(), ["write_note before", "write_note before"]);

    // The next turn uses the new one, and its MCP server is started again
    // with it.
    let revision = context_revision(&mut client, &chat).await;
    let run = receipt_run(&command(ask(&mut client, begin(&chat, revision)).await));
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    assert_eq!(
        calls(),
        ["write_note before", "write_note before", "write_note after"]
    );
    let ids = super::mcp::pids(&fixture);
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);

    // With no turn running, nothing keeps the previous snapshot.
    let outcome = refresh_to(&fixture, &mut client, &chat, labelled("idle")).await;
    assert!(!live_run(&outcome));
    assert_eq!(current(&mut client, &chat).await.environment_revision(), 3);
    daemon.stop().await;
}

#[tokio::test]
async fn an_override_moves_execution_while_the_stored_directory_stays() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let chat = chat_in(&fixture, &mut client, &gone).await;
    fs::remove_dir(&gone).unwrap();
    let elsewhere = fixture.cwd.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let elsewhere = elsewhere.to_str().unwrap().to_owned();

    let outcome = change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            cwd: Some(elsewhere.clone()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    assert!(!live_run(&outcome));
    let stored = current(&mut client, &chat).await;
    assert_eq!(stored.cwd, gone.to_str().unwrap());
    assert_eq!(stored.effective_cwd(), elsewhere);
    // The turn the missing directory refused now reaches the model.
    let run = receipt_run(&command(ask(&mut client, begin(&chat, 0)).await));
    let (mut call, _) = request(&listener).await;
    reply(&mut call, &done()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    // Clearing the override returns the chat to its stored directory.
    let outcome = change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision: stored.metadata_revision,
            cwd: None,
            descendants: true,
        },
    )
    .await
    .unwrap();
    assert!(!live_run(&outcome));
    let revision = context_revision(&mut client, &chat).await;
    let error = remote_error(&mut client, begin(&chat, revision)).await;
    assert!(
        matches!(
            error.detail,
            Some(ErrorDetail::MissingWorkingDirectory { .. })
        ),
        "{error:?}"
    );
    daemon.stop().await;
}

/// Creates a goal in `chat` and waits for it to block.
async fn blocked_goal(client: &mut Client, chat: &Session) -> GoalId {
    let creation = create_goal(chat.id);
    let goal = GoalId(creation.id.0);
    ask(client, ClientAction::GoalCommand(Box::new(creation))).await;
    goal_status(client, chat.id, goal, GoalStatusKind::Blocked).await;
    goal
}

/// Waits for the goal's next turn to reach the model, which the user did
/// not ask for, and returns the open model request.
async fn admitted(
    listener: &TcpListener,
    client: &mut Client,
    chat: &Session,
    goal: GoalId,
) -> TcpStream {
    let (call, _) = request(listener).await;
    let view = goal_view(client, chat.id, goal).await;
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Running);
    assert!(view.record.checkpoint.attempt.is_some());
    call
}

#[tokio::test]
async fn a_directory_override_lets_a_goal_blocked_on_its_directory_run_again() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let chat = chat_in(&fixture, &mut client, &gone).await;
    fs::remove_dir(&gone).unwrap();
    let goal = blocked_goal(&mut client, &chat).await;
    let expected_revision = current(&mut client, &chat).await.metadata_revision;
    change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision,
            cwd: Some(fixture.cwd.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    let call = admitted(&listener, &mut client, &chat, goal).await;
    drop(call);
    daemon.stop().await;
}

#[tokio::test]
async fn a_goal_losing_its_directory_mid_attempt_continues_once_after_reconnect_and_override() {
    use super::goals::{completion, say, submit};

    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let chat = chat_in(&fixture, &mut client, &gone).await;
    let spec = create_goal(chat.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;

    // Losing the directory while the first request is open only blocks
    // the next attempt. An ordinary answer leaves the goal unfinished.
    let (mut call, _) = request(&listener).await;
    let first = goal_view(&mut client, chat.id, goal).await;
    let first = first.record.checkpoint.attempt.unwrap().lease;
    fs::remove_dir(&gone).unwrap();
    reply(&mut call, &done()).await;
    assert_eq!(
        finished_run(&mut client, first.run_id).await.state,
        RunState::Completed
    );
    let blocked = goal_status(&mut client, chat.id, goal, GoalStatusKind::Blocked).await;
    let reason = blocked.reason.as_deref().unwrap();
    assert!(reason.contains("DependencyId(2)"), "{reason}");
    assert!(reason.contains(gone.to_str().unwrap()), "{reason}");

    drop(client);
    let mut client = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let saved = current(&mut client, &chat).await;
    assert_eq!(saved.active_branch, chat.active_branch);
    assert_eq!(goal_view(&mut client, saved.id, goal).await, blocked);
    no_request(&listener).await;

    let repaired = fixture.cwd.join("repaired");
    fs::create_dir(&repaired).unwrap();
    fs::write(
        repaired.join("project.txt"),
        "only in the repaired directory",
    )
    .unwrap();
    let outcome = change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: saved.id,
            expected_revision: saved.metadata_revision,
            cwd: Some(repaired.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    assert!(!live_run(&outcome));

    // The override alone wakes the same goal. A relative read verifies
    // the new attempt actually uses the chosen directory.
    let (mut call, _) = request(&listener).await;
    let next = goal_view(&mut client, chat.id, goal).await;
    let next = next.record.checkpoint.attempt.unwrap().lease;
    assert_ne!(next.run_id, first.run_id);
    reply(
        &mut call,
        &silent_tool("read-project", "read", json!({"path":"project.txt"})),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(body["messages"].as_array().unwrap().iter().any(|item| {
        item["role"] == "tool"
            && item["content"]
                .to_string()
                .contains("only in the repaired directory")
    }));
    say(&mut call, &completion("The only file is project.txt.", &[])).await;
    goal_status(&mut client, chat.id, goal, GoalStatusKind::Complete).await;
    let ServerResult::Runs(runs) = ask(
        &mut client,
        ClientAction::ListRuns {
            session_id: Some(chat.id),
            after: None,
            limit: 3,
        },
    )
    .await
    else {
        panic!("expected runs");
    };
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().any(|run| run.id == first.run_id));
    assert!(runs.iter().any(|run| run.id == next.run_id));
    no_request(&listener).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_refresh_during_a_goal_attempt_applies_to_its_automatic_continuation() {
    use super::goals::{completion, say, submit};

    let fixture = Fixture::new();
    super::mcp::initialize(&fixture);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let chat = fixture
        .session_with_environment(&mut client, labelled("before"))
        .await;
    let spec = create_goal(chat.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;

    // Hold the first model request open across the refresh. Its tool
    // still runs with the snapshot bound when this attempt started.
    let (mut call, _) = request(&listener).await;
    let first = goal_view(&mut client, chat.id, goal).await;
    let first = first.record.checkpoint.attempt.unwrap().lease;
    let outcome = refresh_to(&fixture, &mut client, &chat, labelled("after")).await;
    assert!(live_run(&outcome));
    reply(&mut call, &silent_tool("first", NOTE, json!({}))).await;
    let (mut call, _) = request(&listener).await;
    assert_eq!(super::mcp::notes_calls(&fixture), ["write_note before"]);
    reply(&mut call, &done()).await;

    // No new user turn. The goal continues on a new lease and the MCP
    // server must receive the refreshed value.
    let (mut call, _) = request(&listener).await;
    let next = goal_view(&mut client, chat.id, goal).await;
    assert_ne!(next.record.checkpoint.attempt.unwrap().lease, first);
    reply(&mut call, &silent_tool("second", NOTE, json!({}))).await;
    let (mut call, _) = request(&listener).await;
    assert_eq!(
        super::mcp::notes_calls(&fixture),
        ["write_note before", "write_note after"]
    );
    say(&mut call, &completion("Listed all project files.", &[])).await;
    goal_status(&mut client, chat.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_refresh_lets_a_goal_blocked_on_its_snapshot_run_again() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let chat = fixture.session(&mut client).await;
    fs::remove_file(snapshot_path(&fixture, &chat)).unwrap();
    let goal = blocked_goal(&mut client, &chat).await;
    refresh_to(&fixture, &mut client, &chat, labelled("fixed")).await;
    let call = admitted(&listener, &mut client, &chat, goal).await;
    drop(call);
    daemon.stop().await;
}

#[tokio::test]
async fn a_refresh_lets_a_descendants_goal_blocked_on_the_shared_snapshot_run_again() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let CommandResult::Session(child) = command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: Some(parent.id),
                cwd: fixture.cwd.to_str().unwrap().into(),
                name: String::new(),
                environment: parent.environment,
                tools: None,
            }))),
        )
        .await,
    )
    .result
    else {
        panic!("expected a child chat");
    };
    fs::remove_file(snapshot_path(&fixture, &parent)).unwrap();
    let goal = blocked_goal(&mut client, &child).await;
    // Refreshing the parent rebinds the child, which shared its snapshot,
    // and the child's goal runs again.
    let outcome = refresh_to(&fixture, &mut client, &parent, labelled("fixed")).await;
    let CommandResult::EnvironmentBound { descendants, .. } = &outcome.result else {
        panic!("expected a binding receipt, got {:?}", outcome.result);
    };
    assert_eq!(descendants, &[child.id]);
    let call = admitted(&listener, &mut client, &child, goal).await;
    drop(call);
    daemon.stop().await;
}

#[tokio::test]
async fn a_root_its_child_woke_while_its_directory_was_missing_runs_after_an_override() {
    const RESULT: &str = "The fixture value is 42.";
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let root = chat_in(&fixture, &mut client, &gone).await;
    let run = receipt_run(&command(ask(&mut client, begin(&root, 0)).await));
    let (mut call, _) = request(&listener).await;
    let spawn = json!({"objective": "Find the fixture value", "workspace": "research"});
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    let (mut call, _) = request(&listener).await;
    let ServerResult::Agents(children) = ask(
        &mut client,
        ClientAction::ListAgents {
            parent_id: root.id,
            after: None,
            limit: 10,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected the child");
    };
    let child = children[0].id;
    let wait = json!({"kind": "child", "agent_id": child});
    reply(&mut call, &silent_tool("wait", "agent_wait", wait)).await;

    // The child runs, and the root's directory goes away before it reports.
    let (mut call, _) = request(&listener).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    fs::remove_dir(&gone).unwrap();
    reply(
        &mut call,
        &(delta(json!({"content": RESULT}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    bounded(async {
        loop {
            let ServerResult::Agent(record) =
                ask(&mut client, ClientAction::GetAgent { agent_id: child }).await
            else {
                panic!("expected the child");
            };
            if record.state == AgentState::Complete {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    // The result wakes the root, which cannot run in a missing directory.
    assert!(
        timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err()
    );

    // The override lets the scheduler claim the wake it skipped.
    let expected_revision = current(&mut client, &root).await.metadata_revision;
    change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: root.id,
            expected_revision,
            cwd: Some(fixture.cwd.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    // Agent comms delivers the child's result to the root as status mail.
    let (call, body) = request(&listener).await;
    let woken = format!("completed its assignment. Summary: {RESULT}");
    assert!(body["messages"].to_string().contains(&woken), "{body}");
    // The request belongs to the root's new turn.
    live_turn(&mut client, root.id).await;
    drop(call);
    daemon.stop().await;
}

async fn live_turn(client: &mut Client, session_id: SessionId) {
    let ServerResult::ActiveRun(Some(run)) =
        ask(client, ClientAction::GetActiveRun { session_id }).await
    else {
        panic!("expected a live turn for {session_id}");
    };
    assert!(matches!(run.state, RunState::Running | RunState::Waiting));
}

#[tokio::test]
async fn a_child_spawned_after_a_refresh_during_its_parents_turn_runs_with_the_new_snapshot() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture
        .session_with_environment(&mut client, labelled("before"))
        .await;
    let run = receipt_run(&command(ask(&mut client, begin(&parent, 0)).await));
    let (mut call, _) = request(&listener).await;
    // The parent's running turn keeps its snapshot; the child it spawns
    // after the refresh copies the chat's new one.
    let outcome = refresh_to(&fixture, &mut client, &parent, labelled("after")).await;
    assert!(live_run(&outcome));
    let CommandResult::EnvironmentBound { session, .. } = &outcome.result else {
        panic!("expected a binding receipt, got {:?}", outcome.result);
    };
    let refreshed = session.environment;
    assert_ne!(refreshed, parent.environment);
    let spawn = json!({"objective": "Report the label", "workspace": "research"});
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    let (mut call, _) = request(&listener).await;
    let ServerResult::Agents(children) = ask(
        &mut client,
        ClientAction::ListAgents {
            parent_id: parent.id,
            after: None,
            limit: 10,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected the child");
    };
    let child = children[0].id;
    let wait = json!({"kind": "child", "agent_id": child});
    reply(&mut call, &silent_tool("wait", "agent_wait", wait)).await;

    // The child's turn reaches the model, prepared from the new snapshot.
    let (call, _) = request(&listener).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let ServerResult::Session(spawned) =
        ask(&mut client, ClientAction::GetSession { session_id: child }).await
    else {
        panic!("expected the child's chat");
    };
    assert_eq!(spawned.environment, refreshed);
    live_turn(&mut client, child).await;
    drop(call);
    daemon.stop().await;
}

#[tokio::test]
async fn a_refresh_reports_no_live_run_while_the_chats_turn_is_paused() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let chat = fixture.session(&mut client).await;
    let run = receipt_run(&command(ask(&mut client, begin(&chat, 0)).await));
    let (call, _) = request(&listener).await;
    let pause = CommandRequest::new(Command::RequestRunPause { lease: run.lease() });
    ask(&mut client, ClientAction::CancelTurn(Box::new(pause))).await;
    let paused = finished_run(&mut client, run.id).await;
    assert_eq!(paused.state, RunState::Paused, "{:?}", paused.reason);
    drop(call);
    // The paused turn resumes with the new snapshot, so nothing still runs
    // with the old one.
    let outcome = refresh_to(&fixture, &mut client, &chat, labelled("later")).await;
    assert!(!live_run(&outcome));
    daemon.stop().await;
}

#[tokio::test]
async fn a_repeated_binding_change_lets_a_goal_blocked_since_it_committed_run_again() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let chat = fixture.session(&mut client).await;
    let moved = fixture.cwd.join("moved");
    fs::create_dir(&moved).unwrap();
    let request = ClientAction::SessionEnvironment(Box::new(CommandRequest::new(
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            cwd: Some(moved.to_str().unwrap().into()),
            descendants: true,
        },
    )));
    let first = command(ask(&mut client, request.clone()).await);
    // The goal blocks after the change committed, as when a lost reply or a
    // crash kept the change from re-evaluating it.
    fs::remove_dir(&moved).unwrap();
    let goal = blocked_goal(&mut client, &chat).await;
    fs::create_dir(&moved).unwrap();
    // The client's retry gets the receipt and re-evaluates the goal.
    assert_eq!(command(ask(&mut client, request).await), first);
    let call = admitted(&listener, &mut client, &chat, goal).await;
    drop(call);
    daemon.stop().await;
}

#[tokio::test]
async fn a_goal_runs_again_at_start_after_its_chat_was_fixed_while_no_executing_daemon_ran() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let overridden = chat_in(&fixture, &mut client, &gone).await;
    fs::remove_dir(&gone).unwrap();
    let goal = blocked_goal(&mut client, &overridden).await;
    drop(client);
    daemon.stop().await;

    // A daemon without a model commits the override, so no goal is
    // re-evaluated then.
    let (daemon, mut client) = fixture.start_config(None).await;
    let chat = current(&mut client, &overridden).await;
    change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            cwd: Some(fixture.cwd.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    let view = goal_view(&mut client, chat.id, goal).await;
    assert!(view.reason.unwrap().contains("DependencyId(2)"));
    drop(client);
    daemon.stop().await;

    // The next executing daemon finds the chat can run when it starts.
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let call = admitted(&listener, &mut client, &chat, goal).await;
    drop(call);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_goal_runs_again_at_start_once_its_missing_directory_is_back() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let unmounted = fixture.cwd.join("unmounted");
    fs::create_dir(&unmounted).unwrap();
    let chat = chat_in(&fixture, &mut client, &unmounted).await;
    fs::remove_dir(&unmounted).unwrap();
    let goal = blocked_goal(&mut client, &chat).await;
    drop(client);
    daemon.stop().await;

    // The directory comes back with no change to the chat, as a volume
    // that is mounted again.
    fs::create_dir(&unmounted).unwrap();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let call = admitted(&listener, &mut client, &chat, goal).await;
    drop(call);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_repeated_refresh_returns_its_receipt_after_its_snapshot_was_deleted() {
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let chat = fixture.session(&mut client).await;
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save(labelled("refreshed"))
        .unwrap();
    let refresh = |expected_revision| Command::RefreshSessionEnvironment {
        session_id: chat.id,
        expected_revision,
        environment,
        cwd: None,
        descendants: true,
    };
    let request = CommandRequest::new(refresh(chat.metadata_revision));
    let send =
        |request: &CommandRequest| ClientAction::SessionEnvironment(Box::new(request.clone()));
    let first = command(ask(&mut client, send(&request)).await);
    let refreshed = current(&mut client, &chat).await;
    fs::remove_file(snapshot_path(&fixture, &refreshed)).unwrap();
    // The executing daemon replays the committed request before it would
    // check the snapshot that is now gone.
    assert_eq!(command(ask(&mut client, send(&request)).await), first);
    let error = change_binding(&mut client, refresh(refreshed.metadata_revision))
        .await
        .unwrap_err();
    unavailable(&error, &refreshed, EnvironmentProblem::Missing);
    assert_eq!(current(&mut client, &chat).await, refreshed);
    daemon.stop().await;
}

#[tokio::test]
async fn a_binding_change_returns_its_receipt_when_its_goals_cannot_be_re_evaluated() {
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let chat = chat_in(&fixture, &mut client, &gone).await;
    fs::remove_dir(&gone).unwrap();
    let goal = blocked_goal(&mut client, &chat).await;
    // The goal's state can no longer be read, so re-evaluating it fails
    // after the override has committed.
    let state = goal_view(&mut client, chat.id, goal)
        .await
        .record
        .checkpoint
        .state;
    fs::remove_file(fixture.paths.state.join("blobs").join(&state.sha256)).unwrap();
    let before = current(&mut client, &chat).await;
    let outcome = change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision: before.metadata_revision,
            cwd: Some(fixture.cwd.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    let CommandResult::EnvironmentBound { session, .. } = &outcome.result else {
        panic!("expected a binding receipt, got {:?}", outcome.result);
    };
    assert_eq!(session.metadata_revision, before.metadata_revision + 1);
    assert_eq!(
        current(&mut client, &chat).await.effective_cwd(),
        fixture.cwd.to_str().unwrap()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn an_ephemeral_chat_with_an_unusable_shell_names_a_new_ephemeral_chat_as_the_recovery() {
    use base64::Engine as _;
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let ClientAction::OpenEphemeral { request, .. } = fixture.ephemeral_create() else {
        panic!("expected an ephemeral chat request");
    };
    let variables =
        base64::engine::general_purpose::STANDARD.encode(b"SHELL=/nonexistent/quip-shell\0");
    let CommandResult::Session(ephemeral) = command(
        ask(
            &mut client,
            ClientAction::OpenEphemeral {
                request,
                environment: InlineEnvironment(variables),
            },
        )
        .await,
    )
    .result
    else {
        panic!("expected an ephemeral chat");
    };
    let error = remote_error(&mut client, begin(&ephemeral, 0)).await;
    unavailable(&error, &ephemeral, EnvironmentProblem::InvalidShell);
    // Its environment lives in the daemon's memory, so a refresh cannot fix
    // it; a new ephemeral chat from a terminal with a valid SHELL can.
    assert_eq!(
        error.message,
        "The captured SHELL is not an existing absolute file. Start a new ephemeral chat from a terminal with a valid SHELL."
    );
    let error = remote_error(&mut client, shell(&ephemeral, "true")).await;
    unavailable(&error, &ephemeral, EnvironmentProblem::InvalidShell);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_temporary_chat_has_no_binding_to_change() {
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let CommandResult::Session(temporary) =
        command(ask(&mut client, fixture.ephemeral_create()).await).result
    else {
        panic!("expected a temporary chat");
    };
    let directory = Command::SetSessionCwdOverride {
        session_id: temporary.id,
        expected_revision: temporary.metadata_revision,
        cwd: Some(fixture.cwd.to_str().unwrap().into()),
        descendants: false,
    };
    let error = change_binding(&mut client, directory.clone())
        .await
        .unwrap_err();
    assert_eq!(error.message, "this operation requires a persistent chat");
    let mut other = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let error = change_binding(&mut other, directory).await.unwrap_err();
    assert_eq!(
        error.message,
        "bind the ephemeral session before sending commands"
    );
    drop((client, other));
    daemon.stop().await;
}

/// The user spawns a child of `parent` that works in its parent's directory
/// with the parent's permissions, so it writes there and waits for any turn
/// in that directory.
async fn shared_child(client: &mut Client, parent: &Session) -> AgentId {
    let ServerResult::AgentCommand(outcome) = ask(
        client,
        ClientAction::AgentCommand(Box::new(AgentControlRequest {
            id: CommandId::new(),
            session_id: parent.id,
            command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
                inherit_memory: false,
                context: None,
                effort: None,
                reason: None,
                name: None,
                objective: "Edit the fixture.".into(),
                model: None,
                workspace: Some(AgentWorkspaceChoice::Shared),
                permissions: None,
            })),
        })),
    )
    .await
    else {
        panic!("expected a receipt");
    };
    let AgentCommandResult::Agent(child) = outcome.result else {
        panic!("expected the child");
    };
    assert_eq!(child.permissions.files, AgentFileAccess::ReadWrite);
    child.id
}

async fn agent(client: &mut Client, id: AgentId) -> AgentRecord {
    let ServerResult::Agent(record) = ask(client, ClientAction::GetAgent { agent_id: id }).await
    else {
        panic!("expected the agent");
    };
    *record
}

/// Waits for `id` to pause because its chat cannot run.
async fn environment_paused(client: &mut Client, id: AgentId) -> AgentRecord {
    bounded(async {
        loop {
            let record = agent(client, id).await;
            if record.paused_by() == Some(PauseCause::Environment) {
                return record;
            }
            assert!(!record.state.is_terminal(), "{record:?}");
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

/// The bodies of the status mail `from` sent `to`.
async fn notices(client: &mut Client, from: AgentId, to: SessionId) -> Vec<String> {
    let ServerResult::AgentInbox(items) = ask(
        client,
        ClientAction::ReadAgentInbox {
            session_id: to,
            after: 0,
            limit: 10,
            unread_only: false,
            newest_first: false,
            before: None,
        },
    )
    .await
    else {
        panic!("expected the inbox");
    };
    items
        .into_iter()
        .filter(|item| item.item.mail.from == from && item.item.mail.kind == MailKind::Status)
        .map(|item| item.item.mail.body)
        .collect()
}

async fn no_request(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_shared_child_whose_directory_went_away_pauses_and_resumes_after_its_roots_override() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let root = chat_in(&fixture, &mut client, &gone).await;
    let run = receipt_run(&command(ask(&mut client, begin(&root, 0)).await));
    let (mut call, _) = request(&listener).await;
    // The child waits for the root's turn in the directory they share.
    let child = shared_child(&mut client, &root).await;
    no_request(&listener).await;

    // The directory goes away before the child's first turn.
    fs::remove_dir(&gone).unwrap();
    reply(&mut call, &done()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let paused = environment_paused(&mut client, child).await;
    assert_eq!(paused.state, AgentState::Paused);
    let reason = format!("working directory missing: {}", gone.display());
    assert_eq!(paused.reason.as_deref(), Some(reason.as_str()));
    let sent = notices(&mut client, child, root.id).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("does not exist"), "{}", sent[0]);
    // The child shares the root's missing directory, so a directory chosen
    // in the root chat fixes it too.
    assert!(
        sent[0].contains("or resume the root chat in the TUI and choose a directory"),
        "{}",
        sent[0]
    );
    // The notice wakes the root, which cannot run in the missing directory
    // either, and the child stays paused rather than failing.
    no_request(&listener).await;
    assert_eq!(agent(&mut client, child).await, paused);

    let expected_revision = current(&mut client, &root).await.metadata_revision;
    change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: root.id,
            expected_revision,
            cwd: Some(fixture.cwd.to_str().unwrap().into()),
            descendants: true,
        },
    )
    .await
    .unwrap();
    // The root runs first, with the notice in its request.
    let (mut call, body) = request(&listener).await;
    assert!(
        body["messages"]
            .to_string()
            .contains("its working directory"),
        "{body}"
    );
    live_turn(&mut client, root.id).await;
    reply(&mut call, &done()).await;
    // Then the resumed child takes its first turn in the new directory.
    let (call, body) = request(&listener).await;
    assert!(body["messages"].to_string().contains("Edit the fixture."));
    live_turn(&mut client, child).await;
    assert_eq!(agent(&mut client, child).await.paused_by(), None);
    assert_eq!(notices(&mut client, child, root.id).await.len(), 1);
    drop(call);
    daemon.stop().await;
}

#[tokio::test]
async fn a_child_whose_snapshot_is_gone_pauses_while_its_root_runs_and_resumes_after_a_refresh() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let run = receipt_run(&command(ask(&mut client, begin(&root, 0)).await));
    let (mut call, _) = request(&listener).await;
    let child = shared_child(&mut client, &root).await;
    // The child alone takes a snapshot that is then deleted.
    let snapshots = EnvironmentStore::open(&fixture.paths.state).unwrap();
    let chat = current_chat(&mut client, child).await;
    let refreshed = refresh_to(&fixture, &mut client, &chat, labelled("child")).await;
    let CommandResult::EnvironmentBound { session, .. } = &refreshed.result else {
        panic!("expected a binding receipt");
    };
    snapshots.discard(session.environment.unwrap()).unwrap();

    reply(&mut call, &done()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let paused = environment_paused(&mut client, child).await;
    assert_eq!(
        paused.reason.as_deref(),
        Some("environment snapshot missing")
    );
    // The root can run, and its turn reads the notice; the child stays
    // paused.
    let (mut call, body) = request(&listener).await;
    assert!(
        body["messages"]
            .to_string()
            .contains("its environment snapshot is missing"),
        "{body}"
    );
    live_turn(&mut client, root.id).await;
    reply(&mut call, &done()).await;
    no_request(&listener).await;
    assert_eq!(agent(&mut client, child).await.reason, paused.reason);
    // A refresh of the root would not rebind the child's own snapshot, so
    // the notice names only the child's refresh.
    let sent = notices(&mut client, child, root.id).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].contains(&format!("Run `quip session refresh-env {child}`;")),
        "{}",
        sent[0]
    );
    assert!(!sent[0].contains("/env refresh"), "{}", sent[0]);

    // A refresh of the child resumes it.
    let chat = current_chat(&mut client, child).await;
    refresh_to(&fixture, &mut client, &chat, labelled("again")).await;
    let (call, _) = request(&listener).await;
    live_turn(&mut client, child).await;
    drop(call);
    daemon.stop().await;
}

async fn current_chat(client: &mut Client, session_id: SessionId) -> Session {
    let ServerResult::Session(session) = ask(client, ClientAction::GetSession { session_id }).await
    else {
        panic!("expected the chat");
    };
    session
}
