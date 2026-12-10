//! A goal whose work needs something the agent permissions in settings
//! turned off waits for it without being charged for the attempt, whether
//! the model says so, cannot verify its file changes, was refused, or
//! ignores the instruction to say so.
use super::goals::{await_status, submit};
use super::permissions_live::{NO_SHELL, advertised, saved, say, set_permissions};
use super::*;
use quip_runtime::{CredentialMode, SettingsStore};

const NEEDS_SHELL: &str = "Needs shell commands. Turn them on in /settings, under Agent \
                           permissions and coordination, and the goal resumes by itself.";

/// Starts the daemon with a shell helper that runs nothing and succeeds, so
/// a granted `bash` call can verify work.
async fn start(fixture: &Fixture, store: &SettingsStore) -> (Daemon, Client) {
    let helper = fixture.paths.config.with_file_name("exec-helper");
    fs::write(
        &helper,
        "#!/bin/sh\n/bin/cat >/dev/null\nprintf 'checked\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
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

async fn blocked(client: &mut Client, session: &Session, goal: GoalId, reason: &str) {
    let view = await_status(client, session.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(view.reason.as_deref(), Some(reason));
    // A permission block charges nothing.
    assert_eq!(view.work_items[0].consecutive_unchanged, 0);
}

#[tokio::test]
async fn a_goal_that_reports_it_needs_the_shell_waits_for_it() {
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
    say(
        &mut call,
        &report(json!({"revision": 1, "needs": ["shell"]})),
    )
    .await;
    blocked(&mut client, &session, goal, NEEDS_SHELL).await;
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
            "No progress while shell commands and file writes are off. Turn them on in \
             /settings, under Agent permissions and coordination, and the goal resumes by \
             itself, or use /goal resume to retry as is."
        )
    );
    assert_eq!(view.work_items[0].consecutive_unchanged, 2);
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
    set_permissions(&store, AgentPermissions::RESEARCH);
    reply(
        &mut call,
        &tool(
            "prepared-write",
            "write",
            json!({"path": "summary.txt", "content": "One line.\n"}),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "The write was refused.").await;
    blocked(
        &mut client,
        &session,
        goal,
        "Needs file writes. Turn them on in /settings, under Agent permissions and \
         coordination, and the goal resumes by itself.",
    )
    .await;
    assert!(!fixture.cwd.join("summary.txt").exists());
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
        &tool(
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
    daemon.stop().await;
}
