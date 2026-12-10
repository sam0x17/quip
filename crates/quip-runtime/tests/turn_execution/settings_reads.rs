//! The daemon reads the agent permissions, the MCP servers and the
//! extensions from their own tables of `settings.toml`. A table a newer Quip
//! added, a file a newer Quip saved, or a file an editor briefly renames
//! away leaves a running turn's tools as they were. A file gone for over a
//! second means the defaults, as it does for a daemon started without one.
use super::permissions_live::{
    NOTE_TOOL, advertised, assert_widened, begin, configure_external_tools, saved, say, start,
    switch_external_tools, system_patches,
};
use super::*;
use quip_runtime::CredentialMode;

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
#[tokio::test]
async fn a_file_renamed_away_and_rewritten_keeps_the_ceiling_and_one_gone_means_full() {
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
/// with the same tools within a second of the fix.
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
    assert!(fixed.elapsed() < Duration::from_secs(1));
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
