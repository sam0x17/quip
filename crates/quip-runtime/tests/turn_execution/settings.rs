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
    begin(client, session, Message::text(Role::User, text)).await
}

/// Starts a turn with `message` as its user message.
async fn begin(client: &mut Client, session: &Session, message: Message) -> Run {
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
    let Command::BeginTurn {
        message: prompted, ..
    } = &mut request.command
    else {
        unreachable!()
    };
    *prompted = message;
    receipt_run(&accept_turn(client, ClientAction::StartTurn(Box::new(request))).await)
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
    config.custom_system_prompt = saved.system_prompt.as_str().into();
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
    let initial = lifecycle_status(&mut client).await.unwrap();
    assert!(!initial.update_busy);
    let identity = initial.identity;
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

    assert!(lifecycle_status(&mut client).await.unwrap().update_busy);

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
    assert!(system(&body).contains("Treat follow-ups as additions"));
    assert!(system(&body).contains("If asked to answer first, make only essential checks"));
    assert!(system(&body).contains("Between groups of tool calls"));
    assert!(!system(&body).contains("The user spoke while you were working"));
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
    assert_eq!(before, [16_384, 32_768, 65_536]);
    // About 25,000 estimated tokens: with Quip's own prompt and tools, more
    // than a 32,768-token ceiling's 24,576-token trigger holds beside room
    // for a summary.
    let mut settings = startup.settings.clone();
    settings.system_prompt = "Follow the house style. ".repeat(2_600);
    store.update(&startup.stamp, settings).unwrap();
    let after = context_choices(&mut client, session.id).await;
    assert_eq!(after, [65_536]);
    drop(client);
    daemon.stop().await;
}

/// The configured reserve decides the smallest usable ceiling too, so a
/// saved reserve changes the choices offered in /model without a restart.
#[tokio::test]
async fn context_choices_follow_a_saved_reserve() {
    use quip_agent::{
        compaction::FixedContextCosts, context::SystemState, executor::coordinated_tool_definitions,
    };
    let fixture = Fixture::new();
    let config = ExecutionConfig::qwen(
        "http://127.0.0.1:9/v1/chat/completions",
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    // What every chat carries with `prompt` as the custom prompt, counted
    // as the daemon counts it.
    let fixed = |prompt: &str| {
        let mut tools = quip_tools::native::NativeTools::new().definitions();
        tools.extend(coordinated_tool_definitions());
        let system = SystemState::new(
            config.base_system_prompt.clone(),
            vec![("custom".into(), prompt.into())],
            tools,
        );
        FixedContextCosts::from_system(&system, 0, 0).total()
    };
    // About 22,500 tokens, two for every five bytes of the prompt. A
    // 32,768-token ceiling's automatic 8,192-token reserve leaves a
    // 24,576-token trigger, which cannot hold them and room for a summary
    // (4,252 tokens); the minimum 4,096-token reserve a configured 2,048 is
    // clamped to leaves 28,672, which can.
    let prompt = "x".repeat(usize::try_from((22_528 - fixed("")) * 5 / 2).unwrap());
    let cost = fixed(&prompt);
    assert!((20_325..=24_420).contains(&cost), "{cost}");

    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let startup = store
        .initialize(Settings {
            system_prompt: prompt,
            ..Settings::default()
        })
        .unwrap();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(config.clone()),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let session = fixture.session(&mut client).await;
    assert_eq!(context_choices(&mut client, session.id).await, [65_536]);
    save_context(
        &store,
        ContextPreferences {
            reserve_tokens: Some(2_048),
            ..ContextPreferences::default()
        },
    );
    assert_eq!(
        context_choices(&mut client, session.id).await,
        [32_768, 65_536]
    );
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

/// Whether `request` asks for a summary, whose system prompt ends with the
/// data clause under the default `[security]` settings.
pub(super) fn summarizes(request: &Value) -> bool {
    use quip_agent::compaction::{SUMMARY_DATA_CLAUSE, SUMMARY_SYSTEM};
    system(request) == format!("{SUMMARY_SYSTEM}{SUMMARY_DATA_CLAUSE}")
}

fn answer(text: &str) -> String {
    delta(json!({ "content": text }), json!("stop")) + "data: [DONE]\n\n"
}

/// A daemon over `endpoint` with a 65,536-token window and a 4,096-token
/// output limit, which compacts automatically above 49,152 tokens, started
/// from saved settings it reads again at each turn. Skills are off, so the
/// fixed prompt is Quip's own prompt and tools, about 4,000 tokens.
pub(super) async fn context_daemon(
    fixture: &Fixture,
    endpoint: &str,
) -> (Daemon, Client, SettingsStore) {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.skills.enabled = false;
    let startup = store.initialize(saved).unwrap();
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.skill_settings = startup.settings.skills.skill_settings();
    let (daemon, client) = fixture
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
    (daemon, client, store)
}

fn save_context(store: &SettingsStore, context: ContextPreferences) {
    let current = store.load().unwrap();
    let mut settings = current.settings.clone();
    settings.context = context;
    store.update(&current.stamp, settings).unwrap();
}

async fn display_profile(client: &mut Client) -> DisplayProfile {
    let ServerResult::DisplayProfile(Some(profile)) =
        ask(client, ClientAction::GetDisplayProfile).await
    else {
        panic!("expected a display profile");
    };
    profile
}

/// About 49,700 estimated tokens. With Quip's prompt and tools a request
/// that carries it is above the automatic 49,152-token trigger, below the
/// 61,440-token trigger a 4,096-token reserve leaves, and leaves room for
/// the output in a 65,536-token window.
pub(super) fn long_answer() -> String {
    "context-settings ".repeat(2_600)
}

/// With `[context].auto_compaction` off, a request over the trigger is sent
/// as it is. A save while a turn runs leaves that turn's policy alone, the
/// next turn uses it, and the display profiles follow the saved value.
#[tokio::test]
async fn automatic_compaction_follows_the_saved_setting_from_the_next_turn() {
    use super::chat_models::state;
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = context_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    assert!(initial.display.automatic_compaction);
    assert_eq!(
        initial.display.context_policy.unwrap().trigger_tokens,
        49_152
    );
    assert!(display_profile(&mut client).await.automatic_compaction);

    let first = turn(&mut client, &session, "first").await;
    let (mut stream, body) = request(&listener).await;
    assert!(!summarizes(&body));
    reply(&mut stream, &answer(&long_answer())).await;
    assert_eq!(
        finished_run(&mut client, first.id).await.state,
        RunState::Completed
    );

    save_context(
        &store,
        ContextPreferences {
            auto_compaction: false,
            ..ContextPreferences::default()
        },
    );
    let off = state(&mut client, session.id).await.display;
    assert!(!off.automatic_compaction);
    assert!(!off.context_policy.unwrap().automatic);
    let profile = display_profile(&mut client).await;
    assert!(!profile.automatic_compaction);
    assert!(!profile.context_policy.unwrap().automatic);

    let second = turn(&mut client, &session, "second").await;
    let (mut stream, body) = request(&listener).await;
    assert!(!summarizes(&body), "automatic compaction is off");
    assert!(body.to_string().contains("context-settings"));
    // Turning it back on while the turn runs changes the next turn only.
    save_context(&store, ContextPreferences::default());
    reply(
        &mut stream,
        &tool("read-missing", "read", json!({"path":"absent.txt"})),
    )
    .await;
    let (mut stream, body) = request(&listener).await;
    assert!(!summarizes(&body), "the running turn keeps its policy");
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, second.id).await.state,
        RunState::Completed
    );
    assert!(
        state(&mut client, session.id)
            .await
            .display
            .automatic_compaction
    );
    assert!(display_profile(&mut client).await.automatic_compaction);

    let third = turn(&mut client, &session, "third").await;
    let (mut stream, body) = request(&listener).await;
    assert!(summarizes(&body), "the next turn compacts first");
    reply(&mut stream, &answer("Summary of the earlier turns.")).await;
    let (mut stream, body) = request(&listener).await;
    assert!(!summarizes(&body));
    assert!(!body.to_string().contains("context-settings"));
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, third.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

/// A saved reserve moves the trigger of the next turn and of the budgets
/// clients show. A reserve above a quarter of the window, or of a chat's
/// ceiling, is clamped there and shown as clamped.
#[tokio::test]
async fn a_saved_reserve_moves_the_trigger_and_a_chat_ceiling_clamps_it() {
    use super::chat_models::{change, state};
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = context_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    save_context(
        &store,
        ContextPreferences {
            reserve_tokens: Some(4_096),
            ..ContextPreferences::default()
        },
    );
    let shown = state(&mut client, session.id).await;
    // Quip's own prompt and tools, estimated: no turn has counted them.
    let fixed_tokens = shown.display.context_policy.unwrap().fixed_tokens;
    assert!(
        fixed_tokens.is_some_and(|tokens| (3_072..6_144).contains(&tokens)),
        "{fixed_tokens:?}"
    );
    let configured = ContextPolicyView {
        automatic: true,
        trigger_tokens: 61_440,
        reserve: ContextBudget {
            tokens: 4_096,
            configured: Some(4_096),
            clamp: None,
        },
        keep_recent: ContextBudget {
            tokens: 4_096,
            configured: None,
            clamp: None,
        },
        reconstruction: Some(ContextBudget {
            tokens: 8_192,
            configured: None,
            clamp: None,
        }),
        recent_tools: Some(ContextBudget {
            tokens: 5_000,
            configured: None,
            clamp: None,
        }),
        fixed_tokens,
        fixed_counted: false,
    };
    assert_eq!(shown.display.context_policy, Some(configured));
    assert_eq!(shown.context_choices, [16_384, 32_768, 65_536]);
    assert_eq!(
        display_profile(&mut client).await.context_policy,
        Some(configured)
    );

    for (text, answer_text) in [("first", long_answer()), ("second", "done".into())] {
        let run = turn(&mut client, &session, text).await;
        let (mut stream, body) = request(&listener).await;
        assert!(!summarizes(&body), "{text} is below the moved trigger");
        reply(&mut stream, &answer(&answer_text)).await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
    }

    save_context(
        &store,
        ContextPreferences {
            reserve_tokens: Some(65_536),
            reconstruction_tokens: Some(12_288),
            recent_tool_tokens: Some(10_000),
            ..ContextPreferences::default()
        },
    );
    let clamped = state(&mut client, session.id).await;
    let view = clamped.display.context_policy.unwrap();
    assert_eq!(view.trigger_tokens, 49_152);
    assert_eq!(
        view.reconstruction,
        Some(ContextBudget {
            tokens: 12_288,
            configured: Some(12_288),
            clamp: None,
        })
    );
    assert_eq!(
        view.recent_tools,
        Some(ContextBudget {
            tokens: 10_000,
            configured: Some(10_000),
            clamp: None,
        })
    );
    assert_eq!(
        view.reserve,
        ContextBudget {
            tokens: 16_384,
            configured: Some(65_536),
            clamp: Some(ContextClamp::Backend),
        }
    );
    let third = turn(&mut client, &session, "third").await;
    let (mut stream, body) = request(&listener).await;
    assert!(
        summarizes(&body),
        "the clamped reserve restores the trigger"
    );
    reply(&mut stream, &answer("Summary of the earlier turns.")).await;
    let (mut stream, _) = request(&listener).await;
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, third.id).await.state,
        RunState::Completed
    );

    // Both budgets stop at a quarter of the smaller chat ceiling.
    let small = change(
        &mut client,
        &clamped,
        ChatModelChange::Context(Some(32_768)),
    )
    .await;
    assert_eq!(small.display.context_tokens, 32_768);
    assert_eq!(
        small.display.context_policy,
        Some(ContextPolicyView {
            automatic: true,
            trigger_tokens: 24_576,
            reserve: ContextBudget {
                tokens: 8_192,
                configured: Some(65_536),
                clamp: Some(ContextClamp::Backend),
            },
            keep_recent: ContextBudget {
                tokens: 2_048,
                configured: None,
                clamp: None,
            },
            reconstruction: Some(ContextBudget {
                tokens: 8_192,
                configured: Some(12_288),
                clamp: Some(ContextClamp::Backend),
            }),
            recent_tools: Some(ContextBudget {
                tokens: 8_192,
                configured: Some(10_000),
                clamp: Some(ContextClamp::Backend),
            }),
            fixed_tokens,
            fixed_counted: false,
        })
    );
    // The daemon's profile stays at the daemon's ceiling.
    assert_eq!(
        display_profile(&mut client).await.context_policy,
        Some(view)
    );
    // Clearing both settings restores automatic sizing for this chat.
    save_context(&store, ContextPreferences::default());
    let small = state(&mut client, session.id).await;
    let automatic = small.display.context_policy.unwrap();
    let eighth = Some(ContextBudget {
        tokens: 4_096,
        configured: None,
        clamp: None,
    });
    assert_eq!(automatic.reconstruction, eighth);
    assert_eq!(automatic.recent_tools, eighth);
    drop(client);
    daemon.stop().await;
}

/// `/compact` keeps the saved recent tail, as a turn's compaction does.
#[tokio::test]
async fn compact_keeps_the_saved_recent_tail() {
    use super::chat_models::{compact, finish_turn_with};
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = context_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    // About 2,000 estimated tokens: inside the automatic 4,096-token tail,
    // so there is nothing to compact until a smaller tail is saved.
    let padding = "older-turn-padding|".repeat(95);
    finish_turn_with(&mut client, &listener, &session, &padding).await;
    finish_turn_with(&mut client, &listener, &session, "newest-turn-marker").await;
    assert_eq!(compact(&mut client, &listener, &session, false).await, None);
    save_context(
        &store,
        ContextPreferences {
            keep_recent_tokens: Some(1_000),
            ..ContextPreferences::default()
        },
    );
    let summary = compact(&mut client, &listener, &session, true)
        .await
        .unwrap()
        .to_string();
    assert!(summary.contains("older-turn-padding|"));
    assert!(!summary.contains("newest-turn-marker"), "{summary}");
    drop(client);
    daemon.stop().await;
}

/// A daemon over `endpoint` that routes the external models `primary` and
/// `alternate`, each with Quip's four levels, started from saved settings
/// it reads again at each turn. Skills are off.
pub(super) async fn thinking_daemon(
    fixture: &Fixture,
    endpoint: &str,
) -> (Daemon, Client, SettingsStore) {
    use quip_runtime::settings::{CredentialMode, ExecutionSettings, ExternalQwenSettings};
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: endpoint.into(),
            model: "primary".into(),
            additional_models: vec!["alternate".into()],
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    };
    saved.skills.enabled = false;
    let startup = store.initialize(saved).unwrap();
    let config = startup
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap();
    let (daemon, client) = fixture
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
    (daemon, client, store)
}

pub(super) fn save_thinking(store: &SettingsStore, thinking: ThinkingPreferences) {
    let current = store.load().unwrap();
    let mut settings = current.settings.clone();
    settings.thinking = thinking;
    store.update(&current.stamp, settings).unwrap();
}

/// The level each request asks for.
fn effort(request: &Value) -> &str {
    request["reasoning_effort"].as_str().unwrap()
}

/// A saved default or per-model level reaches the next turn without a
/// restart, clamped to the levels the model offers, as any applied level
/// is. A running turn keeps the levels it started with, and a chat's
/// own level comes first.
#[tokio::test]
async fn saved_thinking_levels_apply_from_the_next_turn_clamped_to_the_model() {
    use super::chat_models::{change, state};
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = thinking_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    assert_eq!(initial.display.thinking, "high");
    assert_eq!(initial.default_thinking, Some(ReasoningLevel::High));
    assert_eq!(initial.thinking_default.as_deref(), Some("high"));
    assert_eq!(display_profile(&mut client).await.thinking, "high");

    // Minimal is clamped up to the first level the model offers.
    save_thinking(
        &store,
        ThinkingPreferences {
            default: Some(ThinkingLevel::Minimal),
            ..ThinkingPreferences::default()
        },
    );
    let minimal = state(&mut client, session.id).await;
    assert_eq!(minimal.display.thinking, "low");
    assert_eq!(minimal.default_thinking, Some(ReasoningLevel::Low));
    // The global default is marked as saved, so no Quip level is marked.
    assert_eq!(minimal.thinking_default.as_deref(), Some("minimal"));
    assert_eq!(minimal.preferences.thinking, None, "nothing is written");
    assert_eq!(display_profile(&mut client).await.thinking, "low");

    let first = turn(&mut client, &session, "first").await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(effort(&body), "low");
    // A level saved for the chat's model while the turn runs waits for the
    // next turn. Max is clamped down to the highest level offered.
    save_thinking(
        &store,
        ThinkingPreferences {
            default: Some(ThinkingLevel::Minimal),
            models: [("primary".to_owned(), "max".to_owned())].into(),
        },
    );
    reply(
        &mut stream,
        &tool("read-missing", "read", json!({"path":"absent.txt"})),
    )
    .await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(effort(&body), "low", "the running turn keeps its levels");
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, first.id).await.state,
        RunState::Completed
    );
    let per_model = state(&mut client, session.id).await;
    assert_eq!(per_model.display.thinking, "xhigh");
    assert_eq!(per_model.default_thinking, Some(ReasoningLevel::Xhigh));
    assert_eq!(per_model.thinking_default.as_deref(), Some("minimal"));
    assert_eq!(display_profile(&mut client).await.thinking, "xhigh");

    let second = turn(&mut client, &session, "second").await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(effort(&body), "xhigh");
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, second.id).await.state,
        RunState::Completed
    );

    // The chat's own level comes before every saved one.
    let own = change(
        &mut client,
        &per_model,
        ChatModelChange::Thinking(ReasoningLevel::Off),
    )
    .await;
    assert_eq!(own.display.thinking, "off");
    assert_eq!(own.default_thinking, Some(ReasoningLevel::Xhigh));
    let third = turn(&mut client, &session, "third").await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(effort(&body), "off");
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, third.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

/// A model switch without a level takes the level saved for the new model,
/// or the saved default, in place of the chat's own level, as a model
/// switch does. A switch that sets a level keeps it, and once the chat
/// follows the saved levels a later save reaches it.
#[tokio::test]
async fn a_model_switch_takes_the_saved_level_for_the_new_model() {
    use super::chat_models::{change, state};
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = thinking_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    let own = change(
        &mut client,
        &initial,
        ChatModelChange::Thinking(ReasoningLevel::Low),
    )
    .await;

    // Nothing saved applies, so the chat keeps its level.
    let kept = change(
        &mut client,
        &own,
        ChatModelChange::Model("alternate".into()),
    )
    .await;
    assert_eq!(kept.preferences.thinking, Some(ReasoningLevel::Low));
    assert_eq!(kept.display.thinking, "low");
    // The chat's model state says what a switch would give.
    assert_eq!(
        kept.switch_thinking,
        [("primary".to_owned(), ReasoningLevel::Low)].into()
    );

    save_thinking(
        &store,
        ThinkingPreferences {
            default: None,
            models: [("primary".to_owned(), "xhigh".to_owned())].into(),
        },
    );
    // Saving changes no chat's own level, only what a switch would give.
    let saved = state(&mut client, session.id).await;
    assert_eq!(saved.display.thinking, "low");
    assert_eq!(
        saved.switch_thinking,
        [("primary".to_owned(), ReasoningLevel::Xhigh)].into()
    );
    let switched = change(&mut client, &kept, ChatModelChange::Model("primary".into())).await;
    assert_eq!(switched.preferences.thinking, None);
    assert_eq!(switched.display.thinking, "xhigh");
    let run = turn(&mut client, &session, "first").await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(
        (body["model"].as_str(), effort(&body)),
        (Some("primary"), "xhigh")
    );
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    // A level in the same change is kept.
    let chosen = change(
        &mut client,
        &switched,
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("alternate".into()),
            ChatModelChange::Thinking(ReasoningLevel::Off),
        ]),
    )
    .await;
    assert_eq!(chosen.preferences.thinking, Some(ReasoningLevel::Off));
    assert_eq!(chosen.display.thinking, "off");

    // A saved default applies to a model without its own saved level.
    save_thinking(
        &store,
        ThinkingPreferences {
            default: Some(ThinkingLevel::Minimal),
            models: [("primary".to_owned(), "xhigh".to_owned())].into(),
        },
    );
    let chosen = state(&mut client, session.id).await;
    assert_eq!(chosen.display.thinking, "off");
    let defaulted = change(
        &mut client,
        &chosen,
        ChatModelChange::Model("alternate".into()),
    )
    .await;
    assert_eq!(defaulted.preferences.thinking, None);
    assert_eq!(defaulted.display.thinking, "low");
    // The chat now follows the saved levels, so a later save reaches it.
    save_thinking(
        &store,
        ThinkingPreferences {
            default: Some(ThinkingLevel::Max),
            models: [("primary".to_owned(), "xhigh".to_owned())].into(),
        },
    );
    assert_eq!(
        state(&mut client, session.id).await.display.thinking,
        "xhigh"
    );
    drop(client);
    daemon.stop().await;
}

/// `--model` without a level on a chat with its own level keeps that level,
/// clamped to the model, as a resumed session keeps its level when
/// `--continue --model X` gives none, even with saved levels that a model switch
/// would apply. That holds when the flag names the model the chat already
/// follows and when it names another one with a saved level of its own.
#[tokio::test]
async fn launch_flags_without_a_level_keep_the_chat_level() {
    use super::chat_models::{change, state};
    use quip_runtime::chat_setup::{self, ModelChoice, PreparedSetup};
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = thinking_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    assert_eq!(initial.preferences.model, None);
    change(
        &mut client,
        &initial,
        ChatModelChange::Thinking(ReasoningLevel::Xhigh),
    )
    .await;
    save_thinking(
        &store,
        ThinkingPreferences {
            default: Some(ThinkingLevel::Low),
            models: [("alternate".to_owned(), "off".to_owned())].into(),
        },
    );
    let launch = |model: &str| PreparedSetup {
        initial_id: None,
        models: ModelChoice {
            model: Some(model.into()),
            thinking: None,
            scope: None,
        },
        name: None,
        tools: None,
        approve: None,
    };
    let shown = |state: &ChatModelState| {
        (
            state.display.model.clone(),
            state.display.thinking.clone(),
            state.preferences.thinking,
        )
    };

    bounded(chat_setup::apply(
        &mut client,
        session.id,
        &launch("primary"),
        true,
        chat_setup::ChatOrigin::Existing,
        &mut Vec::new(),
    ))
    .await
    .unwrap();
    assert_eq!(
        shown(&state(&mut client, session.id).await),
        (
            "primary".into(),
            "xhigh".into(),
            Some(ReasoningLevel::Xhigh)
        )
    );
    bounded(chat_setup::apply(
        &mut client,
        session.id,
        &launch("alternate"),
        true,
        chat_setup::ChatOrigin::Existing,
        &mut Vec::new(),
    ))
    .await
    .unwrap();
    assert_eq!(
        shown(&state(&mut client, session.id).await),
        (
            "alternate".into(),
            "xhigh".into(),
            Some(ReasoningLevel::Xhigh)
        )
    );

    let run = turn(&mut client, &session, "first").await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(
        (body["model"].as_str(), effort(&body)),
        (Some("alternate"), "xhigh")
    );
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

fn save_images(store: &SettingsStore, block_images: bool) {
    let current = store.load().unwrap();
    let mut settings = current.settings.clone();
    settings.images.block_images = block_images;
    store.update(&current.stamp, settings).unwrap();
}

/// Stores a PNG whose header declares 64 x 64 pixels. `seed` keeps copies
/// distinct.
async fn store_png(client: &mut Client, seed: u8) -> BlobRef {
    store_png_of(client, (64, 64), seed).await
}

/// Stores a PNG whose header declares `width` x `height` pixels.
async fn store_png_of(client: &mut Client, (width, height): (u32, u32), seed: u8) -> BlobRef {
    use base64::Engine as _;
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, seed]);
    let ServerResult::StoredBlob(reference) = ask(
        client,
        ClientAction::StoreImageBlob {
            base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        },
    )
    .await
    else {
        panic!("expected a stored image");
    };
    reference
}

/// The images a request sends.
fn image_parts(request: &Value) -> usize {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "image_url")
        .count()
}

/// The text parts of the newest user message in a request.
fn prompt_parts(request: &Value) -> Vec<String> {
    let messages = request["messages"].as_array().unwrap();
    let prompt = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap();
    prompt["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| part["text"].as_str().unwrap_or("<image>").to_owned())
        .collect()
}

/// `[images].block_images` applies at the next model request, even in a
/// running turn. Each image is sent as the placeholder text, consecutive
/// copies merge, and the chat keeps its images, so a turn after the setting
/// is turned off sends them again.
#[tokio::test]
async fn a_saved_image_block_applies_at_the_next_model_request() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = context_daemon(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let first_image = store_png(&mut client, 1).await;
    let second_image = store_png(&mut client, 2).await;
    let image = |source: &BlobRef| ContentBlock::Image {
        source: source.clone(),
    };
    let mut message = Message::text(Role::User, "Compare these");
    message.content.extend([
        image(&first_image),
        image(&second_image),
        ContentBlock::text("with this"),
        image(&first_image),
    ]);
    let first = begin(&mut client, &session, message.clone()).await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(image_parts(&body), 3);
    assert_eq!(
        prompt_parts(&body),
        [
            "Compare these",
            "<image>",
            "<image>",
            "with this",
            "<image>"
        ]
    );

    // Saved while the turn runs: the turn's next request blocks the images.
    save_images(&store, true);
    reply(
        &mut stream,
        &tool("read-missing", "read", json!({"path":"absent.txt"})),
    )
    .await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(image_parts(&body), 0);
    let placeholder = quip_agent::bridge::BLOCKED_IMAGE_TEXT;
    assert_eq!(
        prompt_parts(&body),
        ["Compare these", placeholder, "with this", placeholder]
    );
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, first.id).await.state,
        RunState::Completed
    );
    let kept = history(&mut client, session.active_branch).await;
    assert!(
        kept.iter()
            .any(|node| node.payload == NodePayload::Message(message.clone())),
        "the chat keeps the images"
    );
    let status = lifecycle_status(&mut client).await.unwrap();
    assert!(status.settings.unwrap().restart_pending.is_empty());

    save_images(&store, false);
    let second = turn(&mut client, &session, "again").await;
    let (mut stream, body) = request(&listener).await;
    assert_eq!(image_parts(&body), 3);
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, second.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

/// `/compact` charges images as the next request would send them. Four
/// screenshots cost about 8,000 tokens of vision input, more than a saved
/// 1,000-token recent tail, so their prompt is summarized. While images are
/// blocked they cost one placeholder, and the prompt stays in the tail.
#[tokio::test]
async fn compact_charges_blocked_images_as_their_placeholder() {
    use super::chat_models::{compact, finish_turn_with};
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store) = context_daemon(&fixture, &endpoint).await;
    save_context(
        &store,
        ContextPreferences {
            keep_recent_tokens: Some(1_000),
            ..ContextPreferences::default()
        },
    );
    let mut chats = Vec::new();
    for chat in 0..2_u8 {
        let session = fixture.session(&mut client).await;
        let padding = "older-turn-padding|".repeat(95);
        finish_turn_with(&mut client, &listener, &session, &padding).await;
        let mut message = Message::text(Role::User, "image-turn-marker");
        for seed in 0..4 {
            let source = store_png_of(&mut client, (1920, 1080), chat * 4 + seed).await;
            message.content.push(ContentBlock::Image { source });
        }
        let run = begin(&mut client, &session, message).await;
        let (mut stream, body) = request(&listener).await;
        assert_eq!(image_parts(&body), 4);
        reply(&mut stream, &stop()).await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
        finish_turn_with(&mut client, &listener, &session, "newest-turn-marker").await;
        chats.push(session);
    }

    save_images(&store, true);
    let blocked = compact(&mut client, &listener, &chats[0], true)
        .await
        .unwrap()
        .to_string();
    assert!(blocked.contains("older-turn-padding|"), "{blocked}");
    assert!(
        !blocked.contains("image-turn-marker"),
        "the blocked images' prompt stays: {blocked}"
    );

    save_images(&store, false);
    let sent = compact(&mut client, &listener, &chats[1], true)
        .await
        .unwrap()
        .to_string();
    assert!(
        sent.contains("image-turn-marker"),
        "the images' prompt is summarized: {sent}"
    );
    assert!(!sent.contains("newest-turn-marker"), "{sent}");
    drop(client);
    daemon.stop().await;
}

/// Starts a daemon from the settings saved now, as `quip daemon run` does.
pub(super) async fn goal_daemon(
    fixture: &Fixture,
    endpoint: &str,
    store: &SettingsStore,
) -> (Daemon, Client) {
    let saved = store.load().unwrap();
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.skill_settings = saved.settings.skills.skill_settings();
    fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(saved.clone()),
                saved.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await
}

/// The goals of three chats when their daemon stopped without warning.
struct StoppedGoals {
    /// Paused by the user.
    held: (SessionId, GoalView),
    /// Waiting for a timed retry after an unchanged attempt.
    waiting: (SessionId, GoalView),
    /// Its model request was in flight.
    running: (SessionId, GoalId),
}

async fn goal_in_new_chat(fixture: &Fixture, client: &mut Client) -> (SessionId, GoalId) {
    let session = fixture.session(client).await;
    let create = goals::create(session.id);
    goals::submit(client, &create).await;
    (session.id, GoalId(create.id.0))
}

async fn stop_with_goals_in_flight(
    fixture: &Fixture,
    listener: &TcpListener,
    endpoint: &str,
    store: &SettingsStore,
) -> StoppedGoals {
    let (mut daemon, mut client) = goal_daemon(fixture, endpoint, store).await;

    let (session, held) = goal_in_new_chat(fixture, &mut client).await;
    let (call, _) = request(listener).await;
    let current = goals::view(&mut client, session, held).await;
    let pause = GoalRequest {
        id: CommandId::new(),
        session_id: session,
        command: GoalUserCommand::Pause {
            target: GoalTarget {
                id: held,
                revision: current.record.revision,
            },
        },
    };
    goals::submit(&mut client, &pause).await;
    drop(call);
    let paused = goals::await_status(&mut client, session, held, GoalStatusKind::Paused).await;
    assert_eq!(paused.reason.as_deref(), Some("UserRequested"));
    let held = (session, paused);

    let (session, waiting) = goal_in_new_chat(fixture, &mut client).await;
    let (mut call, _) = request(listener).await;
    goals::say(&mut call, "All done.").await;
    let view = goals::await_status(&mut client, session, waiting, GoalStatusKind::Waiting).await;
    assert!(view.work_items[0].eligible_at.is_some());
    let waiting = (session, view);

    let running = goal_in_new_chat(fixture, &mut client).await;
    let (call, _) = request(listener).await;
    let task = daemon.task.take().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    drop(daemon);
    drop(call);
    drop(client);
    // The journal worker keeps the state lock until its store has closed.
    let guard = bounded(async {
        loop {
            if let Ok(guard) = quip_runtime::StateGuard::acquire(&fixture.paths) {
                break guard;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    drop(guard);
    StoppedGoals {
        held,
        waiting,
        running,
    }
}

/// With `resume_after_restart = false`, the next start pauses the goal whose
/// request was in flight and the one waiting for a timed retry before it
/// claims either, and reports how many it paused. A goal the user paused
/// keeps its reason, and a paused goal runs again when the user resumes it.
#[tokio::test]
async fn goals_stay_paused_after_a_restart_when_saved_settings_say_so() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.skills.enabled = false;
    store.initialize(saved).unwrap();
    let stopped = stop_with_goals_in_flight(&fixture, &listener, &endpoint, &store).await;

    let current = store.load().unwrap();
    let mut settings = current.settings.clone();
    settings.goals.resume_after_restart = false;
    store.update(&current.stamp, settings).unwrap();
    let (daemon, mut client) = goal_daemon(&fixture, &endpoint, &store).await;
    let status = lifecycle_status(&mut client).await.unwrap();
    assert_eq!(status.goals_paused_at_startup, 2);

    let (session, held) = &stopped.held;
    assert_eq!(
        &goals::view(&mut client, *session, held.record.id).await,
        held
    );
    for (session, goal) in [
        (stopped.waiting.0, stopped.waiting.1.record.id),
        stopped.running,
    ] {
        let view = goals::view(&mut client, session, goal).await;
        assert_eq!(view.record.checkpoint.status, GoalStatusKind::Paused);
        assert_eq!(view.reason.as_deref(), Some("RuntimeStopped"));
        assert_eq!(view.record.checkpoint.attempt, None);
        assert_eq!(view.record.checkpoint.wake_at, None);
    }
    // Past the retry's time, the scheduler still sends nothing.
    let retry_at = stopped.waiting.1.work_items[0].eligible_at.unwrap();
    sleep(Duration::from_millis(
        retry_at.saturating_sub(quip_runtime::now_ms()) + 50,
    ))
    .await;
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );

    let (session, goal) = stopped.running;
    let paused = goals::view(&mut client, session, goal).await;
    let resume = GoalRequest {
        id: CommandId::new(),
        session_id: session,
        command: GoalUserCommand::Resume {
            target: GoalTarget {
                id: goal,
                revision: paused.record.revision,
            },
            retry_item: None,
        },
    };
    goals::submit(&mut client, &resume).await;
    let (mut call, body) = request(&listener).await;
    assert!(body.to_string().contains("Cover the fixture's result."));
    goals::say(
        &mut call,
        &goals::completion("Covered the fixture's result.", &[]),
    )
    .await;
    goals::await_status(&mut client, session, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

/// By default a restarted daemon continues the goals it stopped, as it did
/// before `[goals]` existed, and leaves the user's pause alone.
#[tokio::test]
async fn goals_continue_after_a_restart_by_default() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.skills.enabled = false;
    store.initialize(saved).unwrap();
    let stopped = stop_with_goals_in_flight(&fixture, &listener, &endpoint, &store).await;

    let (daemon, mut client) = goal_daemon(&fixture, &endpoint, &store).await;
    let (call, _) = request(&listener).await;
    let status = lifecycle_status(&mut client).await.unwrap();
    assert_eq!(status.goals_paused_at_startup, 0);
    let (session, held) = &stopped.held;
    assert_eq!(
        &goals::view(&mut client, *session, held.record.id).await,
        held
    );
    daemon.stop().await;
    drop(call);
}

/// A shell or a file tool may work in a checkout below the directory
/// where the chat started. The model's summary knows nothing about it.
#[tokio::test]
async fn compact_restates_own_receipts_and_observed_git_separately() {
    Box::pin(check_compaction_modes()).await;
}

async fn check_compaction_modes() {
    use super::chat_models::{compact, finish_turn_with};
    for mode in [
        "automatic",
        "manual",
        "restricted",
        "chat-local",
        "no-shell",
    ] {
        let (listener, endpoint) = listener().await;
        let fixture = Fixture::new();
        let project = fixture.cwd.join("nested project");
        fs::create_dir(&project).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&project)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &fixture.cwd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap()
                .success()
        );
        let store = super::permissions_live::saved(&fixture, endpoint, AgentPermissions::FULL);
        let (daemon, mut client) = super::permissions_live::start(&fixture, &store).await;
        let session = fixture
            .session_with_environment(
                &mut client,
                vec![
                    ("HOME".into(), fixture.cwd.as_os_str().into()),
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    ("SHELL".into(), "/bin/sh".into()),
                    ("PRIVATE_TOKEN".into(), "checkpoint-example-secret".into()),
                ],
            )
            .await;
        let run = turn(&mut client, &session, "start").await;
        let (mut stream, _) = request(&listener).await;
        reply(
            &mut stream,
            &tool(
                "a",
                "write",
                json!({"path":"nested project/work.txt","content":"hello"}),
            ),
        )
        .await;
        let (mut stream, _) = request(&listener).await;
        reply(&mut stream, &answer(&long_answer())).await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
        assert!(project.join("work.txt").is_file());
        fs::write(project.join("checkpoint-example-secret"), "outside work").unwrap();
        if mode == "chat-local" {
            command(
                ask(
                    &mut client,
                    ClientAction::Execute(Box::new(CommandRequest::new(Command::SetChatTools {
                        session_id: session.id,
                        expected_revision: 0,
                        flags: ToolFlags {
                            exclude: vec!["read".into()],
                            ..Default::default()
                        },
                    }))),
                )
                .await,
            );
        }
        if mode == "no-shell" {
            super::permissions_live::set_permissions(&store, super::permissions_live::NO_SHELL);
        }
        if mode == "restricted" {
            let saved = store.load().unwrap();
            let mut settings = saved.settings.clone();
            settings.tools.exclude.push("bash".into());
            store.update(&saved.stamp, settings).unwrap();
        }
        let payload = if mode == "automatic" {
            let next = turn(&mut client, &session, "continue").await;
            let (mut stream, body) = request(&listener).await;
            assert!(summarizes(&body));
            reply(&mut stream, &answer("Previous work.")).await;
            let (mut stream, body) = request(&listener).await;
            reply(&mut stream, &stop()).await;
            assert_eq!(
                finished_run(&mut client, next.id).await.state,
                RunState::Completed
            );
            body
        } else {
            Box::pin(compact(&mut client, &listener, &session, true))
                .await
                .unwrap();
            let response = if mode == "manual" {
                long_answer()
            } else {
                "done".into()
            };
            finish_turn_with(&mut client, &listener, &session, &response).await
        };
        let messages = payload["messages"].to_string();
        assert!(messages.contains("Quip checkpoint observed"), "{mode}");
        assert!(!messages.contains("checkpoint-example-secret"));
        let allowed = matches!(mode, "automatic" | "manual");
        for marker in [
            "session-receipts",
            "successful writes 1",
            "recent-tools",
            "completed, result id",
            "git-checkout",
            "?? work.txt",
            "redacted:PRIVATE_TOKEN",
        ] {
            assert_eq!(messages.contains(marker), allowed, "{mode} {marker}");
        }
        if mode == "manual" {
            Box::pin(check_repeated_receipt(
                &mut client,
                &listener,
                &session,
                &messages,
            ))
            .await;
        }
        drop(client);
        daemon.stop().await;
    }
}

#[tokio::test]
async fn history_pages_a_saved_tool_result_after_two_checkpoints_without_file_access() {
    use super::{
        chat_models::{compact, finish_turn_with},
        permissions_live::{advertised, saved, set_permissions, start},
    };
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    // Split a multibyte character at the page limit. The final marker
    // also falls outside the journal's inline preview.
    let text = format!("{}雪{}saved ending", "x".repeat(11_999), "y".repeat(5_000));
    let file = fixture.cwd.join("saved.txt");
    fs::write(&file, &text).unwrap();
    let run = turn(&mut client, &session, "inspect").await;
    let (mut stream, _) = request(&listener).await;
    reply(&mut stream, &tool("a", "read", json!({"path":"saved.txt"}))).await;
    let (mut stream, _) = request(&listener).await;
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let calls = invocations(&mut client, run.id).await;
    let id = calls[0].result_node_id.unwrap();
    let output = calls[0].outcome.as_ref().unwrap();
    let [ContentBlock::TextBlob { preview, .. }] = output.content.as_slice() else {
        panic!("expected a saved text blob");
    };
    assert!(!preview.contains("saved ending"));
    Box::pin(compact(&mut client, &listener, &session, true))
        .await
        .unwrap();
    finish_turn_with(&mut client, &listener, &session, &"later ".repeat(1_500)).await;
    Box::pin(compact(&mut client, &listener, &session, true))
        .await
        .unwrap();

    fs::write(file, "changed on disk").unwrap();
    set_permissions(
        &store,
        AgentPermissions {
            files: AgentFileAccess::None,
            shell: false,
            ..AgentPermissions::FULL
        },
    );
    let run = turn(&mut client, &session, "recall").await;
    let (mut stream, body) = request(&listener).await;
    assert!(!advertised(&body, "read") && advertised(&body, "read_history"));
    let rebuilt = body["messages"].to_string();
    assert!(rebuilt.contains(&format!("result id {id}")));
    assert!(!rebuilt.contains("saved ending"));
    let mut args = json!({"id":id});
    let mut recovered = String::new();
    for call in ["first", "next"] {
        reply(&mut stream, &tool(call, "read_history", args.clone())).await;
        let (next, body) = request(&listener).await;
        stream = next;
        let content = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|msg| msg["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let page = content
            .lines()
            .find_map(|line| serde_json::from_str::<Value>(line).ok())
            .unwrap();
        let row = &page["messages"][0];
        assert_eq!(row["id"], json!(id));
        assert_eq!(row["offset"], recovered.len());
        assert_eq!(row["visible_text_bytes"], text.len());
        recovered.push_str(row["text"].as_str().unwrap());
        args["offset"] = row["next_offset"].clone();
    }
    assert!(args["offset"].is_null());
    assert_eq!(recovered, text);
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

async fn check_repeated_receipt(
    client: &mut Client,
    listener: &TcpListener,
    session: &Session,
    messages: &str,
) {
    use super::chat_models::compact;
    // Neither generated summary mentions the write. Its original
    // result must still be addressable after the second checkpoint.
    let id = history(client, session.active_branch)
        .await
        .iter()
        .find_map(|node| match &node.payload {
            NodePayload::Message(message) if message.role == Role::Tool => Some(node.id),
            _ => None,
        })
        .unwrap();
    let pointer = format!("completed, result id {id}");
    let output = "Wrote 5 bytes to nested project/work.txt.";
    assert!(messages.contains(&pointer));
    assert!(!messages.contains(output));
    Box::pin(compact(client, listener, session, true))
        .await
        .unwrap();
    let next = turn(client, session, "verify").await;
    let (mut stream, body) = request(listener).await;
    let rebuilt = body["messages"].to_string();
    assert_eq!(rebuilt.matches(&pointer).count(), 1);
    assert!(!rebuilt.contains(output));
    assert!(!rebuilt.contains("checkpoint-example-secret"));
    reply(&mut stream, &tool("b", "read_history", json!({"id": id}))).await;
    let (mut stream, body) = request(listener).await;
    let result = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let content = result["content"].to_string();
    assert!(content.contains(&id.to_string()) && content.contains(output));
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(client, next.id).await.state,
        RunState::Completed
    );
}
