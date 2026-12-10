use super::*;
use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsStore, lifecycle_status};

pub(super) fn system(request: &Value) -> String {
    request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

pub(super) fn stop() -> String {
    delta(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n"
}

pub(super) async fn turn(client: &mut Client, session: &Session, text: &str) -> Run {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch");
    };
    let mut request = prompt(session, branch.context_revision);
    let Command::BeginTurn { message, .. } = &mut request.command else {
        unreachable!()
    };
    *message = Message::text(Role::User, text);
    receipt_run(&command(
        ask(client, ClientAction::StartTurn(Box::new(request))).await,
    ))
}

/// A saved prompt or skill change reaches the next turn of the same daemon. A
/// running turn keeps the values it started with, and the daemon reports the
/// saved revision as applied without a restart.
#[tokio::test]
async fn saved_prompt_and_skills_apply_at_the_next_turn_without_a_restart() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let home = fixture._directory.path().join("captured home");
    let codex = fixture._directory.path().join("captured codex");
    let skill = codex.join("skills/live");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: live-settings-skill\ndescription: Appears once skills are enabled.\n---\nBody.\n",
    )
    .unwrap();

    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings {
        system_prompt: "prompt-at-startup".into(),
        ..Settings::default()
    };
    saved.skills.enabled = false;
    let startup = store.initialize(saved.clone()).unwrap();
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.custom_system_prompt = saved.system_prompt.clone();
    config.skill_settings = saved.skills.skill_settings();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let identity = lifecycle_status(&mut client).await.unwrap().identity;
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                ("HOME".into(), home.into_os_string()),
                ("CODEX_HOME".into(), codex.into_os_string()),
                ("SHELL".into(), "/bin/sh".into()),
            ],
        )
        .await;

    let first = turn(&mut client, &session, "first").await;
    let (mut stream, body) = request(&listener).await;
    assert!(system(&body).contains("prompt-at-startup"));
    assert!(!body.to_string().contains("live-settings-skill"));

    // Save while the turn runs: its next request keeps the startup values.
    saved.system_prompt = "prompt-after-save".into();
    saved.skills.enabled = true;
    saved.skills.claude = false;
    let changed = store.update(&startup.stamp, saved.clone()).unwrap();
    reply(
        &mut stream,
        &tool("read-missing", "read", json!({"path":"absent.txt"})),
    )
    .await;
    let (mut stream, body) = request(&listener).await;
    assert!(system(&body).contains("prompt-at-startup"));
    assert!(!system(&body).contains("prompt-after-save"));
    assert!(!body.to_string().contains("live-settings-skill"));
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, first.id).await.state,
        RunState::Completed
    );

    let second = turn(&mut client, &session, "second").await;
    let (mut stream, body) = request(&listener).await;
    assert!(system(&body).contains("prompt-after-save"));
    assert!(!system(&body).contains("prompt-at-startup"));
    assert!(body.to_string().contains("live-settings-skill"));
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, second.id).await.state,
        RunState::Completed
    );

    let status = lifecycle_status(&mut client).await.unwrap();
    assert_eq!(status.identity, identity, "the daemon was not restarted");
    let live = status.settings.unwrap();
    assert_eq!(live.structural, Some(startup.stamp.to_revision()));
    assert_eq!(live.hot, Some(changed.stamp.to_revision()));
    assert!(live.restart_pending.is_empty());
    assert_eq!(live.error, None);

    // A setting read only at startup is reported, not applied.
    saved.lightpanda_idle_timeout_seconds = 5;
    let structural = store.update(&changed.stamp, saved).unwrap();
    let live = lifecycle_status(&mut client)
        .await
        .unwrap()
        .settings
        .unwrap();
    assert_eq!(live.hot, Some(structural.stamp.to_revision()));
    assert_eq!(live.restart_pending, ["lightpanda_idle_timeout_seconds"]);

    // Invalid settings keep the last valid values for the next turn.
    fs::write(
        fixture.paths.config.join("settings.toml"),
        "schema_version = 1\nrevision = 9\n[unknown_table]\n",
    )
    .unwrap();
    let live = lifecycle_status(&mut client)
        .await
        .unwrap()
        .settings
        .unwrap();
    assert!(live.error.unwrap().contains("unknown_table"));
    assert_eq!(live.hot, Some(structural.stamp.to_revision()));
    let third = turn(&mut client, &session, "third").await;
    let (mut stream, body) = request(&listener).await;
    assert!(system(&body).contains("prompt-after-save"));
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, third.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

async fn context_choices(client: &mut Client, session_id: SessionId) -> Vec<u64> {
    let ServerResult::ChatModels(state) =
        ask(client, ClientAction::GetChatModels { session_id }).await
    else {
        panic!("expected chat models");
    };
    state.context_choices
}

/// The custom prompt counts toward the smallest usable ceiling, so the
/// choices offered in /model follow a saved prompt without a restart.
#[tokio::test]
async fn context_choices_follow_a_saved_prompt() {
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let startup = store.initialize(Settings::default()).unwrap();
    let config = ExecutionConfig::qwen(
        "http://127.0.0.1:9/v1/chat/completions",
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let session = fixture.session(&mut client).await;
    let before = context_choices(&mut client, session.id).await;
    assert_eq!(before.first(), Some(&16_384), "{before:?}");
    let mut settings = startup.settings.clone();
    settings.system_prompt = "Follow the house style. ".repeat(2_600);
    store.update(&startup.stamp, settings).unwrap();
    let after = context_choices(&mut client, session.id).await;
    assert!(!after.contains(&16_384), "{after:?}");
    assert_eq!(after.last(), Some(&65_536));
    drop(client);
    daemon.stop().await;
}

/// An embedder that passes no baseline keeps the configured prompt and
/// reports no live settings.
#[tokio::test]
async fn a_daemon_without_a_settings_baseline_reports_no_live_settings() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(None).await;
    assert_eq!(lifecycle_status(&mut client).await.unwrap().settings, None);
    drop(client);
    daemon.stop().await;
}
