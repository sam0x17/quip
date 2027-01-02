//! The daemon reads the agent permissions, the MCP servers and the
//! extensions from their own tables of `settings.toml`. A table a newer Quip
//! added, a file a newer Quip saved, or a file an editor briefly renames
//! away leaves a running turn's tools as they were. A file this build cannot
//! read whole never widens the permissions, so a misspelled restriction
//! cannot read as full access, and a narrowing in it applies at once. A
//! file gone for over a second means the defaults, as it does for a daemon
//! started without one.
use super::permissions_live::{
    NOTE_TOOL, advertised, assert_widened, begin, configure_external_tools, saved, say, start,
    switch_external_tools, system_patches,
};
use super::*;
use quip_runtime::{CredentialMode, Settings};

fn settings_file(fixture: &Fixture) -> PathBuf {
    fixture.paths.config.join("settings.toml")
}

fn contents(fixture: &Fixture) -> String {
    fs::read_to_string(settings_file(fixture)).unwrap()
}

/// Replaces `settings.toml` the way an editor that saves atomically does.
fn rewrite(fixture: &Fixture, text: &str) {
    let temporary = fixture.paths.config.join("settings.toml.edit");
    fs::write(&temporary, text).unwrap();
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&temporary, settings_file(fixture)).unwrap();
}

/// No patch the turn journaled took a tool away.
fn assert_nothing_removed(nodes: &[ConversationNode]) {
    let patches = system_patches(nodes);
    assert!(
        patches.iter().all(|patch| patch.tools_removed.is_empty()),
        "{patches:?}"
    );
}

#[tokio::test]
async fn unknown_settings_saved_mid_turn_keep_the_tools_and_the_mcp_server() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    configure_external_tools(&fixture, &store);
    switch_external_tools(&store, true, false);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    for name in ["write", "bash", NOTE_TOOL] {
        assert!(advertised(&first, name), "{name}: {first}");
    }
    // A newer Quip's save: a top-level key, and a table inside `[agents]`.
    rewrite(
        &fixture,
        &format!(
            "future_switch = true\n{}\n[agents.child_models]\nexplore = \"small\"\n",
            contents(&fixture)
        ),
    );
    assert!(
        store.load().is_err(),
        "this build cannot read the whole file"
    );
    reply(
        &mut call,
        &tool(
            "after-save",
            "write",
            json!({"path":"output.txt","content":"still allowed\n"}),
        ),
    )
    .await;
    let (mut call, second) = request(&listener).await;
    for name in ["write", "bash", NOTE_TOOL] {
        assert!(advertised(&second, name), "{name}: {second}");
    }
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("output.txt")).unwrap(),
        "still allowed\n"
    );
    let tools = invocations(&mut client, run.id).await;
    assert!(!tools[0].outcome.as_ref().unwrap().is_error);
    assert_nothing_removed(&history(&mut client, session.active_branch).await);
    say(&mut call, "Saved.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// Polls a run's preview until, while the turn works, it names what in
/// `settings.toml` cannot be read.
async fn naming_unread(client: &mut Client, run_id: RunId) -> String {
    bounded(async {
        loop {
            if let ServerResult::TurnPreview(Some(preview)) = ask(
                client,
                ClientAction::GetTurnPreview {
                    run_id,
                    after: None,
                },
            )
            .await
                && preview.phase != TurnPhase::WaitingForSettings
                && let Some(unread) = preview.settings_keys
            {
                break unread;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// A research chat whose file is saved mid-turn with `[agents.permission]`,
/// which reads as the defaults' full access: its next request gets neither
/// write nor bash, and the turn's preview names the key.
#[tokio::test]
async fn a_misspelled_restriction_saved_mid_turn_never_widens() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "write") && !advertised(&first, "bash"));
    let text = contents(&fixture).replace("[agents.permissions]", "[agents.permission]");
    assert!(text.contains("[agents.permission]\n"), "{text}");
    rewrite(&fixture, &text);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(!advertised(&second, "write") && !advertised(&second, "bash"));
    assert!(advertised(&second, "read"));
    assert_eq!(
        naming_unread(&mut client, run.id).await,
        "agents.permission is unknown"
    );
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(system_patches(&nodes).len(), 1, "only the turn's first");
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// A narrowing saved in a file this build cannot read whole applies at
/// once: the rest of the file still restricts.
#[tokio::test]
async fn a_narrowing_in_a_file_read_in_part_applies_at_once() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "write") && advertised(&first, "bash"));
    let mut research = store.load().unwrap().settings;
    research.agents.permissions = AgentPermissions::RESEARCH;
    let text = format!("future_switch = true\n{}", research.to_toml().unwrap());
    assert!(store.load().is_ok() && Settings::from_toml(&text).is_err());
    rewrite(&fixture, &text);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(!advertised(&second, "write") && !advertised(&second, "bash"));
    assert!(advertised(&second, "read"));
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// A key this build does not know inside an MCP server's table leaves the
/// server and its tools in force mid-turn, and the server status names the
/// key.
#[tokio::test]
async fn an_unknown_key_in_an_mcp_server_saved_mid_turn_keeps_the_server() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    configure_external_tools(&fixture, &store);
    switch_external_tools(&store, true, false);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, NOTE_TOOL), "{first}");
    let text = contents(&fixture).replace(
        "[mcp.servers.notes]",
        "[mcp.servers.notes]\nfuture_field = 1",
    );
    assert!(text.contains("future_field = 1"), "{text}");
    rewrite(&fixture, &text);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, NOTE_TOOL), "{second}");
    let status = bounded(client.request(ClientAction::GetMcpStatus))
        .await
        .unwrap_err()
        .to_string();
    assert!(status.contains("`future_field`"), "{status}");
    assert_nothing_removed(&history(&mut client, session.active_branch).await);
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// The newer file grants everything, but this daemon cannot know what else
/// it says, so the permissions it last read stay in force until it restarts.
#[tokio::test]
async fn settings_saved_by_a_newer_quip_keep_the_permissions_last_read() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "write"));
    let mut newer = store.load().unwrap().settings;
    newer.agents.permissions = AgentPermissions::FULL;
    let text = newer
        .to_toml()
        .unwrap()
        .replace("schema_version = 1", "schema_version = 2");
    assert!(text.contains("schema_version = 2"));
    rewrite(&fixture, &text);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(!advertised(&second, "write") && !advertised(&second, "bash"));
    assert!(advertised(&second, "read"));
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(system_patches(&nodes).len(), 1, "only the turn's first");
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// An editor that renames the file away before it writes the new one leaves
/// the ceiling as it was. Once the file has been gone for over a second, the
/// defaults apply: the answer a daemon started without the file gives.
///
/// Here the file stays away for as long as a tool call and the next request
/// take, which on a loaded machine has been over the second, so while it is
/// renamed away the readers' grace is a minute instead. The file then goes
/// for good with the second of grace a daemon has.
#[tokio::test]
async fn a_file_renamed_away_and_rewritten_keeps_the_ceiling_and_one_gone_means_full() {
    use quip_types::fault::{Action, FaultPlan};

    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let config = store
        .load()
        .unwrap()
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap();
    let original = contents(&fixture);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "write"));

    let grace = FaultPlan::new()
        .at("settings.vanished_grace_ms", Action::Param(60_000))
        .scoped(fixture.paths.config.clone())
        .install();
    let backup = fixture.paths.config.join("settings.toml~");
    fs::rename(settings_file(&fixture), &backup).unwrap();
    reply(&mut call, &tool("while-gone", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(!advertised(&second, "write") && !advertised(&second, "bash"));
    rewrite(&fixture, &original);
    reply(&mut call, &tool("rewritten", "ls", json!({}))).await;
    let (mut call, third) = request(&listener).await;
    assert!(!advertised(&third, "write") && !advertised(&third, "bash"));
    assert_eq!(
        system_patches(&history(&mut client, session.active_branch).await).len(),
        1,
        "the ceiling never changed"
    );

    drop(grace);
    fs::remove_file(&backup).unwrap();
    fs::remove_file(settings_file(&fixture)).unwrap();
    sleep(Duration::from_millis(1_100)).await;
    reply(&mut call, &tool("long-gone", "ls", json!({}))).await;
    let (mut call, fourth) = request(&listener).await;
    assert!(advertised(&fourth, "write") && advertised(&fourth, "bash"));
    assert_widened(&system_patches(
        &history(&mut client, session.active_branch).await,
    ));
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;

    // A daemon whose startup settings were restricted, started without the
    // file.
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture.session(&mut client).await;
    begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "write") && advertised(&first, "bash"));
    say(&mut call, "Done.").await;
    daemon.stop().await;
}

/// How soon after the fix a held turn's next request goes out. The hold
/// reads the file again every 250 ms; the bound leaves room for a loaded
/// test machine. Without the re-read the turn would wait for a restart.
const FIXED_WITHIN: Duration = Duration::from_secs(3);

/// Polls a run's preview until it waits for the settings.
async fn held_for_settings(client: &mut Client, run_id: RunId) -> TurnPreview {
    bounded(async {
        loop {
            if let ServerResult::TurnPreview(Some(preview)) = ask(
                client,
                ClientAction::GetTurnPreview {
                    run_id,
                    after: None,
                },
            )
            .await
                && preview.phase == TurnPhase::WaitingForSettings
            {
                break preview;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// A save with a syntax error mid-turn is a hold, not a narrowing: the
/// turn's next request waits, with nothing patched or refused, and goes out
/// with the same tools soon after the fix, without a restart.
#[tokio::test]
async fn invalid_settings_saved_mid_turn_hold_the_turn_until_fixed() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    configure_external_tools(&fixture, &store);
    switch_external_tools(&store, true, false);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    for name in ["write", "bash", NOTE_TOOL] {
        assert!(advertised(&first, name), "{name}: {first}");
    }
    let patches = system_patches(&history(&mut client, session.active_branch).await).len();
    let good = contents(&fixture);
    rewrite(
        &fixture,
        &good.replace("schema_version = 1", "schema_version = 1\nbroken = ["),
    );
    reply(
        &mut call,
        &tool(
            "after-the-fix",
            "write",
            json!({"path":"held.txt","content":"written after the fix\n"}),
        ),
    )
    .await;
    let preview = held_for_settings(&mut client, run.id).await;
    let keys = preview.settings_keys.unwrap();
    assert!(keys.starts_with("invalid TOML at line "), "{keys}");
    assert!(
        timeout(Duration::from_millis(700), listener.accept())
            .await
            .is_err(),
        "no request while held"
    );
    assert!(!fixture.cwd.join("held.txt").exists());
    assert!(
        invocations(&mut client, run.id).await.is_empty(),
        "nothing refused"
    );

    rewrite(&fixture, &good);
    let fixed = std::time::Instant::now();
    let (mut call, second) = request(&listener).await;
    assert!(fixed.elapsed() < FIXED_WITHIN, "resumed after the fix");
    for name in ["write", "bash", NOTE_TOOL] {
        assert!(advertised(&second, name), "{name}: {second}");
    }
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("held.txt")).unwrap(),
        "written after the fix\n"
    );
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(system_patches(&nodes).len(), patches, "nothing patched");
    say(&mut call, "Saved.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// A file with a syntax error at line 2.
fn broken(good: &str) -> String {
    good.replace("schema_version = 1", "schema_version = 1\nbroken = [")
}

async fn create_goal(client: &mut Client, session: &Session, objective: &str) -> GoalId {
    let create = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: objective.into(),
                criteria: vec!["the file exists".into()],
            },
        },
    };
    let goal = GoalId(create.id.0);
    let ServerResult::GoalCommand(_) =
        ask(client, ClientAction::GoalCommand(Box::new(create))).await
    else {
        panic!("expected goal receipt");
    };
    goal
}

async fn goal_view(client: &mut Client, session: &Session, goal: GoalId) -> GoalView {
    let ServerResult::Goal(Some(view)) = ask(
        client,
        ClientAction::GetGoal {
            session_id: session.id,
            goal_id: Some(goal),
        },
    )
    .await
    else {
        panic!("expected goal view");
    };
    *view
}

/// The goal is still running, its status says why its work waits, and no
/// attempt has been charged.
fn assert_uncharged(view: &GoalView) {
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Running);
    let reason = view.reason.as_deref().unwrap_or_default();
    assert!(
        reason.starts_with("Waiting for settings.toml (invalid TOML at line ")
            && reason.ends_with("). Fix settings.toml; quip doctor shows the problem."),
        "{reason}"
    );
    assert!(
        view.work_items
            .iter()
            .all(|item| item.consecutive_unchanged == 0),
        "{:?}",
        view.work_items
    );
}

/// The goal scheduler starts no attempt while the settings cannot be read,
/// and starts it once they read again. No other work runs, so only the
/// settings watch can wake the scheduler; how soon after the watch's next
/// 500 ms tick the request arrives depends on the machine's load, and the
/// request waits with the fixture's bound.
#[tokio::test]
async fn goal_attempts_wait_to_start_until_the_settings_read() {
    const GOAL: &str = "Write goal.txt with one line.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let good = contents(&fixture);
    rewrite(&fixture, &broken(&good));

    let goal = create_goal(&mut client, &session, GOAL).await;
    assert!(
        timeout(Duration::from_millis(700), listener.accept())
            .await
            .is_err(),
        "no attempt starts while held"
    );
    let view = goal_view(&mut client, &session, goal).await;
    assert!(view.record.checkpoint.attempt.is_none(), "no attempt");
    assert_uncharged(&view);

    rewrite(&fixture, &good);
    let (mut call, request) = request(&listener).await;
    assert!(request.to_string().contains(GOAL), "{request}");
    say(&mut call, "Done.").await;
    daemon.stop().await;
}

/// The agent scheduler starts no child turn while the settings cannot be
/// read, and starts it once they read again. As with a goal attempt, only
/// the settings watch can wake the scheduler, and the request waits with
/// the fixture's bound.
#[tokio::test]
async fn child_turns_wait_to_start_until_the_settings_read() {
    const CHILD: &str = "List the fixture files.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let good = contents(&fixture);
    rewrite(&fixture, &broken(&good));

    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            objective: CHILD.into(),
            model: None,
            name: None,
            permissions: None,
            workspace: Some(AgentWorkspaceChoice::Shared),
        })),
    };
    let ServerResult::AgentCommand(receipt) =
        ask(&mut client, ClientAction::AgentCommand(Box::new(spawn))).await
    else {
        panic!("expected a spawn receipt");
    };
    let AgentCommandResult::Agent(child) = receipt.result else {
        panic!("expected a child");
    };
    assert!(
        timeout(Duration::from_millis(700), listener.accept())
            .await
            .is_err(),
        "no child turn starts while held"
    );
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
        panic!("expected the parent's children");
    };
    let [listed] = children.as_slice() else {
        panic!("expected one child: {children:?}");
    };
    assert_eq!((listed.id, listed.state), (child.id, AgentState::Pending));

    rewrite(&fixture, &good);
    let (mut call, request) = request(&listener).await;
    assert!(request.to_string().contains(CHILD), "{request}");
    say(&mut call, "Done.").await;
    daemon.stop().await;
}

/// A goal attempt whose settings break mid-turn waits running: its goal is
/// not charged, and it goes on soon after the fix, without a restart.
#[tokio::test]
async fn a_held_goal_attempt_is_not_charged_and_resumes_after_the_fix() {
    const GOAL: &str = "Write summary.txt with a one-line summary.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let goal = create_goal(&mut client, &session, GOAL).await;
    let (mut call, first) = request(&listener).await;
    assert!(first.to_string().contains(GOAL));
    let attempt = goal_view(&mut client, &session, goal)
        .await
        .record
        .checkpoint
        .attempt
        .unwrap()
        .lease
        .run_id;
    let good = contents(&fixture);
    rewrite(&fixture, &broken(&good));
    reply(
        &mut call,
        &silent_tool(
            "goal-write",
            "write",
            json!({"path":"summary.txt","content":"One line.\n"}),
        ),
    )
    .await;
    held_for_settings(&mut client, attempt).await;
    assert!(
        timeout(Duration::from_millis(700), listener.accept())
            .await
            .is_err(),
        "no request while held"
    );
    let view = goal_view(&mut client, &session, goal).await;
    assert_eq!(
        view.record
            .checkpoint
            .attempt
            .map(|attempt| attempt.lease.run_id),
        Some(attempt),
        "the attempt is still running"
    );
    assert_uncharged(&view);
    assert!(!fixture.cwd.join("summary.txt").exists());

    rewrite(&fixture, &good);
    let fixed = std::time::Instant::now();
    let (mut call, second) = request(&listener).await;
    assert!(fixed.elapsed() < FIXED_WITHIN, "resumed after the fix");
    assert!(advertised(&second, "write") && advertised(&second, "bash"));
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("summary.txt")).unwrap(),
        "One line.\n"
    );
    assert_eq!(goal_view(&mut client, &session, goal).await.reason, None);
    say(&mut call, "Wrote summary.txt.").await;
    finished_run(&mut client, attempt).await;
    daemon.stop().await;
}
