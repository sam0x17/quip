//! A goal whose work needs something the agent permissions in settings
//! turned off waits for it without being charged for the attempt, whether
//! the model says so, cannot verify its file changes, was refused, or
//! ignores the instruction to say so. Turning it on in settings resumes the
//! goal by itself, without /goal resume, unless the user paused it.
use super::goals::{await_status, submit, view};
use super::permissions_live::{NO_SHELL, advertised, saved, say, set_permissions};
use super::*;
use quip_runtime::{CredentialMode, SettingsStore};

const NEEDS_SHELL: &str = "Needs shell commands. Turn them on with /permissions or in /settings, \
                           under Agent permissions and coordination, and the goal resumes by \
                           itself.";

/// Starts the daemon with a shell helper that runs nothing and succeeds, so
/// a granted `bash` call can verify work.
async fn start(fixture: &Fixture, store: &SettingsStore) -> (Daemon, Client) {
    let helper = fixture.paths.config.with_file_name("exec-helper");
    crate::write_executable(
        &helper,
        "#!/bin/sh\n/bin/cat >/dev/null\nprintf 'checked\\n'\n",
    );
    let config = store
        .load()
        .unwrap()
        .settings
        .execution_config(helper, CredentialMode::Foreground)
        .unwrap()
        .unwrap();
    fixture.start_config(Some(config)).await
}

async fn create(client: &mut Client, session: &Session) -> GoalId {
    let request = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: "Write summary.txt with a one-line summary.".into(),
                criteria: vec!["summary.txt holds the summary.".into()],
            },
        },
    };
    submit(client, &request).await;
    GoalId(request.id.0)
}

fn report(value: Value) -> String {
    format!("Reporting.\n```quip-goal\n{value}\n```")
}

fn completion(checks: &[&str]) -> String {
    report(json!({
        "revision": 1,
        "criteria": {"1": {"assessment": "summary.txt holds it.", "checks": checks}},
    }))
}

async fn blocked(client: &mut Client, session: &Session, goal: GoalId, reason: &str) -> GoalView {
    let view = await_status(client, session.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(view.reason.as_deref(), Some(reason));
    // A permission block charges nothing.
    assert_eq!(view.work_items[0].consecutive_unchanged, 0);
    view
}

/// The goal's next attempt, which a grant starts at the watch's next
/// 500 ms tick. Without the watch the goal would never resume, so the
/// property is that the attempt comes at all, within the bound every
/// fixture request has. How soon is not: on a loaded machine the first
/// attempt of a new goal, which no watch delays, takes as long to arrive.
async fn resumed(listener: &TcpListener) -> (TcpStream, Value) {
    request(listener).await
}

async fn complete(client: &mut Client, session: &Session, goal: GoalId) {
    let done = await_status(client, session.id, goal, GoalStatusKind::Complete).await;
    assert_eq!(done.record.slot, GoalSlot::History);
}

fn target(view: &GoalView) -> GoalTarget {
    GoalTarget {
        id: view.record.id,
        revision: view.record.revision,
    }
}

async fn control(client: &mut Client, session: &Session, command: GoalUserCommand) {
    submit(
        client,
        &GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command,
        },
    )
    .await;
}

fn needs_shell() -> String {
    report(json!({"revision": 1, "needs": ["shell"]}))
}

#[tokio::test]
async fn a_goal_that_needs_the_shell_waits_for_it_and_resumes_when_it_is_granted() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "bash") && advertised(&first, "write"));
    let text = first.to_string();
    assert!(text.contains(
        "In this goal, if the work needs something that is off in Quip settings, end your \
         message with a quip-goal block that names it by key (shell for shell commands)"
    ));
    say(&mut call, &needs_shell()).await;
    blocked(&mut client, &session, goal, NEEDS_SHELL).await;
    let ServerResult::SessionCard(card) = ask(
        &mut client,
        ClientAction::GetSessionCard {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected session card");
    };
    assert_eq!(
        card.goal.unwrap().blocked_on.as_deref(),
        Some("needs shell commands")
    );
    assert!(
        timeout(Duration::from_millis(600), listener.accept())
            .await
            .is_err()
    );

    set_permissions(&store, AgentPermissions::FULL);
    let (mut call, body) = resumed(&listener).await;
    assert!(advertised(&body, "bash"));
    say(&mut call, &completion(&[])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// A grant cannot take over the ordinary turn, even on startup when
/// that turn has no executor. Completing it must recheck the grant
/// without another settings edit or a manual goal resume.
#[tokio::test]
async fn a_grant_waits_for_the_paused_chat_turn_to_finish_across_restart() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &needs_shell()).await;
    let held = blocked(&mut client, &session, goal, NEEDS_SHELL).await;

    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the chat branch");
    };
    let chat = prompt(&session, branch.context_revision);
    let turn = receipt_run(&command(
        ask(&mut client, ClientAction::StartTurn(Box::new(chat))).await,
    ));
    let (call, _) = request(&listener).await;
    ask(
        &mut client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease: turn.lease(),
        }))),
    )
    .await;
    let stopped = finished_run(&mut client, turn.id).await;
    assert_eq!(stopped.state, RunState::Paused);
    drop(call);
    daemon.stop().await;

    set_permissions(&store, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let current = view(&mut client, session.id, goal).await;
    assert_eq!(current.record, held.record);
    assert_eq!(current.stopped_chat_turn, Some(stopped.lease()));
    let resume = CommandRequest::new(Command::ResumeRun {
        run_id: turn.id,
        expected_epoch: stopped.epoch,
    });
    let resumed_turn = receipt_run(&command(
        ask(&mut client, ClientAction::ResumeTurn(Box::new(resume))).await,
    ));
    assert_eq!(resumed_turn.id, turn.id);
    let (mut call, _) = request(&listener).await;
    assert_eq!(
        view(&mut client, session.id, goal).await.record,
        held.record
    );
    say(&mut call, "Here is the requested output.").await;

    let (mut call, body) = resumed(&listener).await;
    assert!(advertised(&body, "bash"));
    assert_eq!(
        finished_run(&mut client, turn.id).await.state,
        RunState::Completed
    );
    say(&mut call, &completion(&[])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// A model that never names what it needs blocks on everything the
/// settings keep from it, where it would otherwise stall.
#[tokio::test]
async fn a_goal_that_ignores_the_permissions_blocks_on_them_instead_of_stalling() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    for unchanged in 1..=2 {
        let (mut call, _) = request(&listener).await;
        say(&mut call, "I cannot write files here.").await;
        let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
        assert_eq!(waiting.work_items[0].consecutive_unchanged, unchanged);
    }
    let (mut call, _) = request(&listener).await;
    say(&mut call, "I still cannot write files here.").await;
    let view = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(
        view.reason.as_deref(),
        Some(
            "No progress while shell commands and file writes are off. Turn them on with \
             /permissions or in /settings, under Agent permissions and coordination, and the goal \
             resumes by itself, or use /goal resume to retry as is."
        )
    );
    assert_eq!(view.work_items[0].consecutive_unchanged, 2);

    // Any of them resumes it.
    set_permissions(&store, NO_SHELL);
    let (mut call, body) = resumed(&listener).await;
    assert!(advertised(&body, "write") && !advertised(&body, "bash"));
    say(&mut call, &completion(&[])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// A write the model prepared before the user narrowed the settings is
/// refused by them, and the goal waits for file writes.
#[tokio::test]
async fn a_write_refused_by_a_narrowing_blocks_on_file_writes() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "write"));
    // A concurrent effort change leaves this reply in flight. The permission
    // change must still refuse its write before the next model request.
    assert_eq!(first["reasoning_effort"], "high");
    let before = chat_models::state(&mut client, session.id).await;
    chat_models::change(
        &mut client,
        &before,
        ChatModelChange::Thinking(ReasoningLevel::Off),
    )
    .await;
    set_permissions(&store, AgentPermissions::RESEARCH);
    reply(
        &mut call,
        &silent_tool(
            "prepared-write",
            "write",
            json!({"path": "summary.txt", "content": "One line.\n"}),
        ),
    )
    .await;
    let (mut call, second) = request(&listener).await;
    assert_eq!(second["reasoning_effort"], "off");
    assert!(!advertised(&second, "write"));
    say(&mut call, "The write was refused.").await;
    blocked(
        &mut client,
        &session,
        goal,
        "Needs file writes. Turn them on with /permissions or in /settings, under Agent \
         permissions and coordination, and the goal resumes by itself.",
    )
    .await;
    assert!(!fixture.cwd.join("summary.txt").exists());

    set_permissions(&store, AgentPermissions::FULL);
    let (mut call, body) = resumed(&listener).await;
    assert!(advertised(&body, "write"));
    assert_eq!(body["reasoning_effort"], "off");
    say(&mut call, &completion(&[])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// File changes need a shell command to verify them, so a goal that made
/// them without the shell waits for it.
#[tokio::test]
async fn a_goal_that_wrote_a_file_without_the_shell_waits_to_verify_it() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &silent_tool(
            "goal-write",
            "write",
            json!({"path": "summary.txt", "content": "One line.\n"}),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &completion(&[])).await;
    blocked(&mut client, &session, goal, NEEDS_SHELL).await;
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("summary.txt")).unwrap(),
        "One line.\n"
    );

    // No /goal resume: the grant alone lets the goal verify and complete.
    set_permissions(&store, AgentPermissions::FULL);
    let (mut call, body) = resumed(&listener).await;
    assert!(advertised(&body, "bash"));
    reply(
        &mut call,
        &silent_tool("check", "bash", json!({"command": "cat summary.txt"})),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &completion(&["cat summary.txt"])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// The model asked for the shell before the user turned it on, so the
/// attempt blocks, and the check right after it readies the work at once:
/// the next attempt starts without a backoff and without a charge.
#[tokio::test]
async fn a_grant_during_the_attempt_that_needs_it_starts_the_next_at_once() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "bash"));
    set_permissions(&store, AgentPermissions::FULL);
    say(&mut call, &needs_shell()).await;
    let (mut call, body) = request(&listener).await;
    assert!(advertised(&body, "bash"));
    // A backoff follows only an attempt charged as one without progress.
    let current = view(&mut client, session.id, goal).await;
    assert_eq!(current.work_items[0].consecutive_unchanged, 0);
    say(&mut call, &completion(&[])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// A pause is the user's, so a grant does not undo it; /goal resume then
/// runs the work.
#[tokio::test]
async fn a_paused_goal_waiting_for_a_permission_stays_paused_after_the_grant() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &needs_shell()).await;
    let waiting = blocked(&mut client, &session, goal, NEEDS_SHELL).await;
    control(
        &mut client,
        &session,
        GoalUserCommand::Pause {
            target: target(&waiting),
        },
    )
    .await;
    let paused = await_status(&mut client, session.id, goal, GoalStatusKind::Paused).await;

    set_permissions(&store, AgentPermissions::FULL);
    assert!(
        timeout(Duration::from_millis(1200), listener.accept())
            .await
            .is_err()
    );
    let current = view(&mut client, session.id, goal).await;
    assert_eq!(current.record.checkpoint.status, GoalStatusKind::Paused);
    control(
        &mut client,
        &session,
        GoalUserCommand::Resume {
            target: target(&paused),
            retry_item: None,
        },
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(advertised(&body, "bash"));
    say(&mut call, &completion(&[])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// The settings may change while the daemon is stopped, so it checks
/// waiting work when it starts.
#[tokio::test]
async fn a_grant_saved_while_the_daemon_was_stopped_resumes_the_goal_at_start() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &needs_shell()).await;
    blocked(&mut client, &session, goal, NEEDS_SHELL).await;
    daemon.stop().await;

    set_permissions(&store, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let (mut call, body) = request(&listener).await;
    assert!(advertised(&body, "bash"));
    say(&mut call, &completion(&[])).await;
    complete(&mut client, &session, goal).await;
    daemon.stop().await;
}

/// /goal resume retries work that waits for a permission as it is, and an
/// attempt that still needs it waits again without a charge.
#[tokio::test]
async fn goal_resume_retries_work_waiting_for_a_permission() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create(&mut client, &session).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &needs_shell()).await;
    let waiting = blocked(&mut client, &session, goal, NEEDS_SHELL).await;
    control(
        &mut client,
        &session,
        GoalUserCommand::Resume {
            target: target(&waiting),
            retry_item: None,
        },
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(!advertised(&body, "bash"));
    say(&mut call, &needs_shell()).await;
    blocked(&mut client, &session, goal, NEEDS_SHELL).await;
    daemon.stop().await;
}
