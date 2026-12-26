//! Claude models in chats (EP 1.5), against FakeAnthropic on loopback.

use super::*;
use fake_providers::{FakeAnthropic, anthropic};
use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsStore};

#[path = "../../../quip-models/tests/support/fake_providers.rs"]
#[allow(dead_code)]
pub(super) mod fake_providers;

const OPUS: &str = "claude/claude-opus-5-5";
const SNAPSHOT_TOKEN: &str = "quip-sentinel-snapshot-token-0001";
const SETTINGS_TOKEN: &str = "quip-sentinel-settings-token-0002";

pub(super) async fn state(client: &mut Client, session_id: SessionId) -> ChatModelState {
    let ServerResult::ChatModels(state) =
        ask(client, ClientAction::GetChatModels { session_id }).await
    else {
        panic!("expected chat model settings");
    };
    state
}

pub(super) async fn change(
    client: &mut Client,
    before: &ChatModelState,
    change: ChatModelChange,
) -> Result<ChatModelState, RuntimeError> {
    let response = client
        .request(ClientAction::SetChatModels(ChatModelUpdate {
            session_id: before.session_id,
            expected_revision: before.preferences.revision,
            change,
        }))
        .await?;
    let ServerResult::ChatModels(state) = response else {
        panic!("expected chat model settings");
    };
    Ok(state)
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

pub(super) fn environment(
    home: &std::path::Path,
    extra: &[(&str, &str)],
) -> Vec<(OsString, OsString)> {
    let mut variables = vec![
        (OsString::from("SHELL"), OsString::from("/bin/sh")),
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (OsString::from("HOME"), home.as_os_str().to_owned()),
    ];
    variables.extend(
        extra
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
    );
    variables
}

fn home(fixture: &Fixture, name: &str) -> PathBuf {
    let home = fixture._directory.path().join(name);
    fs::create_dir_all(home.join(".claude")).unwrap();
    home
}

pub(super) fn local_config(endpoint: &str) -> ExecutionConfig {
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = 4;
    config
}

#[tokio::test]
async fn claude_models_are_listed_per_chat_and_route_outside_local_admission() {
    let (listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let base = claude.base_url();
    let configured = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "configured home"),
                &[
                    ("ANTHROPIC_BASE_URL", &base),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                ],
            ),
        )
        .await;
    let bare = fixture
        .session_with_environment(&mut client, environment(&home(&fixture, "bare home"), &[]))
        .await;

    // Each chat lists what its own snapshot resolves to.
    let initial = state(&mut client, configured.id).await;
    assert_eq!(initial.display.model, "fixture-qwen");
    let opus = initial
        .models
        .iter()
        .find(|model| model.id == OPUS)
        .expect("the configured chat lists Claude Opus 5.5");
    assert_eq!(opus.provider, "Claude");
    assert_eq!(opus.display_id.as_deref(), Some("claude-opus-5-5"));
    let external = opus.external.as_ref().unwrap();
    assert_eq!(external.endpoint_label, "127.0.0.1");
    assert_eq!(external.billing, Billing::Unknown);
    assert_eq!(
        opus.context.as_ref().unwrap().choices,
        [200_000, 400_000, 1_000_000]
    );
    let listed = serde_json::to_string(&initial).unwrap();
    assert!(!listed.contains(SNAPSHOT_TOKEN), "{listed}");
    let unconfigured = state(&mut client, bare.id).await;
    assert!(
        unconfigured
            .models
            .iter()
            .all(|model| model.external.is_none())
    );
    // Each chat's state says, in labels, why Claude is or isn't there
    // (EP §6.2, §6.5), and local rows carry the daemon's own choices.
    // Codex, not configured in the chat's environment, says so; Claude's status
    // comes first.
    assert_eq!(initial.providers.len(), 2);
    assert_eq!(initial.providers[1].provider_id, ExternalProviderId::Codex);
    assert_eq!(initial.providers[1].state, ProviderState::Disabled);
    assert_eq!(
        initial.providers[..1],
        [ProviderStatus {
            provider_id: ExternalProviderId::Claude,
            state: ProviderState::Ready,
            code: String::new(),
            guidance: String::new(),
            credentials: vec![CredentialSlot {
                header: "authorization".into(),
                source: "ANTHROPIC_AUTH_TOKEN".into(),
                layer: "environment".into(),
            }],
            endpoint: "127.0.0.1".into(),
            transport: None,
        }]
    );
    let [status, _] = &unconfigured.providers[..] else {
        panic!("a status per provider: {:?}", unconfigured.providers);
    };
    assert_eq!(status.state, ProviderState::Unavailable);
    assert_eq!(status.code, "claude.no_usable_credential");
    assert!(status.guidance.contains("ANTHROPIC_API_KEY"), "{status:?}");
    let local = initial
        .models
        .iter()
        .find(|model| model.id == "fixture-qwen")
        .unwrap();
    let local_context = local.context.as_ref().expect("local rows carry context");
    assert_eq!(local_context.choices, initial.context_choices);
    assert_eq!(local_context.default, initial.context_limit);
    assert_eq!(local.context_tokens, initial.context_limit);

    // Model, effort and context change together as one revision.
    let selected = change(
        &mut client,
        &initial,
        ChatModelChange::Batch(vec![
            ChatModelChange::Model(OPUS.into()),
            ChatModelChange::Effort(Some("high".into())),
            ChatModelChange::Context(Some(1_000_000)),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(
        selected.preferences.revision,
        initial.preferences.revision + 1
    );
    assert_eq!(selected.display.model, OPUS);
    assert_eq!(selected.display.thinking, "high");
    assert_eq!(selected.display.context_tokens, 1_000_000);
    assert_eq!(selected.context_limit, 1_000_000);
    assert_eq!(selected.context_choices, [200_000, 400_000, 1_000_000]);
    assert_eq!(selected.preferences.effort.as_deref(), Some("high"));
    assert_eq!(
        selected.preferences.context_by_model.get(OPUS),
        Some(&1_000_000)
    );
    // The local ceiling is untouched.
    assert_eq!(selected.preferences.context_tokens, None);
    for refused in [
        ChatModelChange::Effort(Some("ultra".into())),
        ChatModelChange::Context(Some(300_000)),
        ChatModelChange::Thinking(ReasoningLevel::High),
    ] {
        assert!(change(&mut client, &selected, refused).await.is_err());
    }
    // Choosing the default again is automatic sizing.
    let automatic = change(
        &mut client,
        &selected,
        ChatModelChange::Context(Some(400_000)),
    )
    .await
    .unwrap();
    assert!(automatic.preferences.context_by_model.is_empty());
    assert_eq!(automatic.display.context_tokens, 400_000);

    // A local turn holds the only local admission slot while the Claude
    // chat's turn runs on the provider's own permit.
    let local = turn(&mut client, &bare, "local").await;
    let (mut local_stream, _) = request(&listener).await;
    claude.push(anthropic::text("claude-opus-5-5", "Hello from Claude."));
    let remote = turn(&mut client, &configured, "remote").await;
    let remote = finished_run(&mut client, remote.id).await;
    assert_eq!(remote.state, RunState::Completed, "{:?}", remote.reason);
    assert_eq!(
        get_run(&mut client, local.id).await.state,
        RunState::Running
    );
    reply(
        &mut local_stream,
        &(delta(json!({"content":"local done"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, local.id).await.state,
        RunState::Completed
    );

    let requests = claude.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].json();
    assert_eq!(body["model"], "claude-opus-5-5");
    assert_eq!(body["output_config"]["effort"], "high");
    // The Messages API refuses a top-level oneOf, anyOf or allOf in a tool's
    // schema, which Quip's `read` has.
    let tools = body["tools"].as_array().expect("the chat's tools");
    for tool in tools {
        for key in ["oneOf", "anyOf", "allOf"] {
            assert!(tool["input_schema"].get(key).is_none(), "{tool}");
        }
    }
    let read = tools.iter().find(|tool| tool["name"] == "read").unwrap();
    assert!(
        read["description"]
            .as_str()
            .is_some_and(|text| text.starts_with("Input constraint: Provide parameters for")),
        "{read}"
    );
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {SNAPSHOT_TOKEN}").as_str())
    );
    let nodes = history(&mut client, configured.active_branch).await;
    let journaled = serde_json::to_string(&nodes).unwrap();
    assert!(journaled.contains("Hello from Claude."));
    assert!(
        journaled.contains(&format!("\"model\":\"{OPUS}\"")),
        "{journaled}"
    );
    assert!(!journaled.contains(SNAPSHOT_TOKEN));

    // Switching to a local model clears the Claude effort.
    let current = state(&mut client, configured.id).await;
    let local_again = change(
        &mut client,
        &current,
        ChatModelChange::Model("fixture-qwen".into()),
    )
    .await
    .unwrap();
    assert_eq!(local_again.preferences.effort, None);
    daemon.stop().await;
}

/// `[providers.claude]` applies at the next turn of the same daemon; off
/// hides Claude and a chat still on a Claude model is refused with
/// `provider_unavailable`, never sent to a local model. Tool output that
/// holds a credential is journaled redacted.
#[tokio::test]
async fn provider_settings_apply_at_the_next_turn_and_unusable_claude_blocks_the_chat() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let home = home(&fixture, "settings home");
    let claude_settings = home.join(".claude/settings.json");
    fs::write(
        &claude_settings,
        json!({"env": {
            "ANTHROPIC_BASE_URL": claude.base_url(),
            "ANTHROPIC_AUTH_TOKEN": SETTINGS_TOKEN,
        }})
        .to_string(),
    )
    .unwrap();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    saved.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    let startup = store.initialize(saved.clone()).unwrap();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(local_config(&endpoint)),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let session = fixture
        .session_with_environment(&mut client, environment(&home, &[]))
        .await;
    let initial = state(&mut client, session.id).await;
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();

    // The credential comes from Claude Code's settings file; a tool that
    // reads that file returns it redacted.
    let settings_path = claude_settings.to_str().unwrap().to_owned();
    claude.push(anthropic::tool_use(
        "claude-opus-5-5",
        "toolu_read",
        "read",
        json!({"path": settings_path}),
    ));
    claude.push(anthropic::text("claude-opus-5-5", "Read it."));
    let first = turn(&mut client, &session, "read the settings").await;
    let first = finished_run(&mut client, first.id).await;
    assert_eq!(first.state, RunState::Completed, "{:?}", first.reason);
    let requests = claude.requests();
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {SETTINGS_TOKEN}").as_str())
    );
    let journaled =
        serde_json::to_string(&history(&mut client, session.active_branch).await).unwrap();
    assert!(
        journaled.contains("<redacted:ANTHROPIC_AUTH_TOKEN>"),
        "{journaled}"
    );
    assert!(!journaled.contains(SETTINGS_TOKEN));
    // The second request carried the redacted result, not the value.
    let body = String::from_utf8_lossy(&requests[1].body).into_owned();
    assert!(body.contains("<redacted:ANTHROPIC_AUTH_TOKEN>"), "{body}");
    assert!(!body.contains(SETTINGS_TOKEN));

    // Off hides Claude at once and refuses the chat's next turn.
    saved.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::Off;
    let off = store.update(&startup.stamp, saved.clone()).unwrap();
    let hidden = state(&mut client, session.id).await;
    assert!(hidden.models.iter().all(|model| model.external.is_none()));
    assert_eq!(hidden.display.model, OPUS);
    assert_eq!(hidden.providers.len(), 2);
    assert_eq!(hidden.providers[0].state, ProviderState::Disabled);
    assert!(hidden.providers[0].credentials.is_empty());
    let refused = turn(&mut client, &session, "still there?").await;
    let refused = finished_run(&mut client, refused.id).await;
    assert_eq!(refused.state, RunState::Blocked);
    let reason = refused.reason.unwrap();
    assert!(
        reason.starts_with("provider_unavailable: claude.disabled"),
        "{reason}"
    );
    let typed = ProviderUnavailable::parse(&reason).expect("a typed reason");
    assert_eq!(typed.code, "claude.disabled");
    assert!(typed.guidance.contains("/model"), "{reason}");

    // On again, without a usable credential: the chat is refused with the
    // resolver's reason code.
    fs::remove_file(&claude_settings).unwrap();
    saved.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    store.update(&off.stamp, saved).unwrap();
    // Resuming the blocked run routes again.
    let resumed = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
                run_id: refused.id,
                expected_epoch: refused.epoch,
            }))),
        )
        .await,
    ));
    let unusable = bounded(async {
        loop {
            let run = get_run(&mut client, resumed.id).await;
            if run.epoch > refused.epoch && run.state == RunState::Blocked {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(unusable.state, RunState::Blocked);
    let reason = unusable.reason.unwrap();
    assert!(
        reason.starts_with("provider_unavailable: claude."),
        "{reason}"
    );
    assert!(!reason.contains("claude.disabled"), "{reason}");
    assert_eq!(
        claude.requests().len(),
        2,
        "no request without a usable Claude"
    );
    daemon.stop().await;
}

/// Runs one local turn in which the model reads `path` and then answers,
/// and returns the journaled history and the second request's body.
pub(super) async fn read_on_the_local_model(
    client: &mut Client,
    listener: &TcpListener,
    session: &Session,
    path: &std::path::Path,
) -> (String, String) {
    let run = turn(client, session, "read the settings").await;
    let (mut call, _) = request(listener).await;
    reply(
        &mut call,
        &tool(
            "read-settings",
            "read",
            json!({"path": path.to_str().unwrap()}),
        ),
    )
    .await;
    let (mut call, body) = request(listener).await;
    reply(
        &mut call,
        &(delta(json!({"content":"Read it."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    let run = finished_run(client, run.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let journaled = serde_json::to_string(&history(client, session.active_branch).await).unwrap();
    (journaled, body.to_string())
}

/// Every chat's tool output loses the credentials in Claude Code's settings,
/// whatever Quip decides about them: with the provider off, with a
/// subscription token Quip refuses to send, and for values a usable endpoint
/// never sends. A routing header's value stays (EP §10.3).
#[tokio::test]
async fn settings_credentials_are_redacted_whatever_the_provider_decides() {
    const OAUTH: &str = "sk-ant-oat01-quip-sentinel-refused-0003";
    const UNSENT: &str = "quip-sentinel-unsent-setup-token-0004";
    const HEADER: &str = "quip-sentinel-gateway-header-0005";
    let claude = FakeAnthropic::start().await;
    use quip_runtime::settings::{ClaudeTransportSetting as Transport, ProviderEnabled};
    for (enabled, transport) in [
        (ProviderEnabled::Off, Transport::Auto),
        (ProviderEnabled::On, Transport::Auto),
        (ProviderEnabled::On, Transport::Direct),
    ] {
        let (listener, endpoint) = listener().await;
        let fixture = Fixture::new();
        let mut config = local_config(&endpoint);
        config.providers.claude.enabled = enabled;
        config.providers.claude.transport = transport;
        let (daemon, mut client) = fixture.start_config(Some(config)).await;
        let cases = [
            // A gateway token and a routing header.
            json!({
                "ANTHROPIC_BASE_URL": claude.base_url(),
                "ANTHROPIC_AUTH_TOKEN": SETTINGS_TOKEN,
                "ANTHROPIC_CUSTOM_HEADERS":
                    format!("x-portkey-provider: plain-routing-value\nx-gateway-key: {HEADER}"),
                // Never sent while a header slot is filled.
                "CLAUDE_CODE_OAUTH_TOKEN": UNSENT,
            }),
            // A subscription token Quip refuses to send.
            json!({"ANTHROPIC_AUTH_TOKEN": OAUTH}),
        ];
        for (index, env) in cases.into_iter().enumerate() {
            let home = home(&fixture, &format!("home {index}"));
            let settings = home.join(".claude/settings.json");
            fs::write(&settings, json!({ "env": env }).to_string()).unwrap();
            let session = fixture
                .session_with_environment(&mut client, environment(&home, &[]))
                .await;
            let listed = state(&mut client, session.id).await;
            let claude_rows = listed.models.iter().any(|model| model.external.is_some());
            assert_eq!(
                claude_rows,
                // No CLI is installed in this fixture. Only explicit direct mode
                // can serve the synthetic gateway without it.
                enabled == ProviderEnabled::On && transport == Transport::Direct && index == 0,
                "{enabled:?} {transport:?} {index}"
            );
            let (journaled, next_request) =
                read_on_the_local_model(&mut client, &listener, &session, &settings).await;
            for (place, text) in [("journal", &journaled), ("next request", &next_request)] {
                for value in [SETTINGS_TOKEN, OAUTH, UNSENT, HEADER] {
                    assert!(
                        !text.contains(value),
                        "{value} reached the {place} ({enabled:?}, case {index})"
                    );
                }
            }
            if index == 0 {
                for name in [
                    "<redacted:ANTHROPIC_AUTH_TOKEN>",
                    "<redacted:CLAUDE_CODE_OAUTH_TOKEN>",
                    "<redacted:ANTHROPIC_CUSTOM_HEADERS>",
                ] {
                    assert!(journaled.contains(name), "{name}: {journaled}");
                }
                assert!(next_request.contains("plain-routing-value"));
            } else {
                assert!(journaled.contains("<redacted:ANTHROPIC_AUTH_TOKEN>"));
            }
        }
        daemon.stop().await;
    }
    assert!(claude.requests().is_empty(), "every turn ran locally");
}

/// `[providers.claude] enabled = "off"` stops a running Claude turn at its
/// next model request, without a restart and before the run ends (EP §12).
#[tokio::test]
async fn turning_claude_off_stops_a_running_turn_at_its_next_request() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    saved.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    let startup = store.initialize(saved.clone()).unwrap();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(local_config(&endpoint)),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let home = home(&fixture, "running home");
    let readme = home.join("notes.txt");
    fs::write(&readme, "fixture notes").unwrap();
    let session = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home,
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, session.id).await;
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    // The first reply asks for a tool, late enough to turn Claude off
    // while the request is open; the second must never be requested.
    claude.push(
        anthropic::tool_use(
            "claude-opus-5-5",
            "toolu_read",
            "read",
            json!({"path": readme.to_str().unwrap()}),
        )
        .after(Duration::from_secs(2)),
    );
    claude.push(anthropic::text("claude-opus-5-5", "Still here."));
    let run = turn(&mut client, &session, "read the notes").await;
    bounded(async {
        while claude.requests().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    saved.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::Off;
    store.update(&startup.stamp, saved).unwrap();
    let run = finished_run(&mut client, run.id).await;
    assert_eq!(run.state, RunState::Blocked, "{:?}", run.reason);
    let reason = run.reason.unwrap();
    assert!(
        reason.starts_with("provider_unavailable: claude.disabled"),
        "{reason}"
    );
    assert_eq!(
        claude.requests().len(),
        1,
        "no request after Claude was off"
    );
    // The tool the first reply asked for still ran and was journaled.
    let journaled =
        serde_json::to_string(&history(&mut client, session.active_branch).await).unwrap();
    assert!(journaled.contains("fixture notes"), "{journaled}");
    daemon.stop().await;
}

#[tokio::test]
async fn a_child_spawned_on_claude_runs_on_claude() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let parent = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "parent home"),
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, parent.id).await;
    let chosen = change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    change(
        &mut client,
        &chosen,
        ChatModelChange::Effort(Some("low".into())),
    )
    .await
    .unwrap();
    claude.push(anthropic::tool_use(
        "claude-opus-5-5",
        "toolu_spawn",
        "agent_spawn",
        json!({"objective": "Find the fixture value", "workspace": "research"}),
    ));
    // The parent's next reply, the child's and any wake all end in text,
    // in whatever order they arrive.
    for _ in 0..4 {
        claude.push(anthropic::text("claude-opus-5-5", "Done."));
    }
    let run = turn(&mut client, &parent, "delegate the search").await;
    finished_run(&mut client, run.id).await;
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
        panic!("expected the spawned child");
    };
    let [child] = children.as_slice() else {
        panic!("expected one child, got {children:?}");
    };
    let child_models = state(&mut client, child.id).await;
    assert_eq!(child_models.preferences.model.as_deref(), Some(OPUS));
    assert_eq!(child_models.preferences.effort.as_deref(), Some("low"));
    assert_eq!(child_models.display.model, OPUS);
    // The child's own request goes to Claude with the parent's effort, and
    // nothing reaches the local model.
    let delegated = bounded(async {
        loop {
            if let Some(request) = claude.requests().into_iter().find(|request| {
                request.path() == "/v1/messages"
                    && request.text().contains("Find the fixture value")
                    && !request.text().contains("delegate the search")
            }) {
                return request.json();
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(delegated["model"], "claude-opus-5-5");
    assert_eq!(delegated["output_config"]["effort"], "low", "{delegated}");
    daemon.stop().await;
}

/// The `[context]` reserve, tail and automatic settings reach a Claude
/// model's policy: a reserve can only make it compact earlier than Claude
/// Code's own threshold, never later.
#[tokio::test]
async fn context_settings_apply_to_a_claude_models_policy() {
    use quip_agent::compaction::ContextOverrides;
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    config.policy = config.policy.with_overrides(ContextOverrides {
        automatic: false,
        reserve: Some(50_000),
        keep_recent: Some(20_000),
        reconstruction: None,
        recent_tools: None,
    });
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "context home"),
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, session.id).await;
    let chosen = change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    assert_eq!(chosen.display.context_tokens, 400_000);
    let policy = chosen.display.context_policy.expect("a Claude policy");
    // Claude Code compacts at 367,000 of 400,000; the reserve lowers that.
    assert_eq!(policy.trigger_tokens, 350_000);
    assert_eq!(policy.reserve.tokens, 50_000);
    assert_eq!(policy.reserve.configured, Some(50_000));
    assert_eq!(policy.keep_recent.tokens, 20_000);
    assert!(!policy.automatic);
    // At 1M the 50,000-token reserve is still larger than Claude Code's
    // 33,000, so it lowers the trigger to 950,000.
    let larger = change(
        &mut client,
        &chosen,
        ChatModelChange::Context(Some(1_000_000)),
    )
    .await
    .unwrap();
    let policy = larger.display.context_policy.expect("a Claude policy");
    assert_eq!(policy.trigger_tokens, 950_000);
    daemon.stop().await;
}

#[tokio::test]
async fn automatic_effort_distinguishes_an_adaptive_model_from_a_fixed_thinking_budget() {
    const HAIKU: &str = "claude/claude-haiku-4-5";
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    config
        .providers
        .claude
        .models
        .push("claude-haiku-4-5".into());
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "automatic effort home"),
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                    ("CLAUDE_CODE_EFFORT_LEVEL", "auto"),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, session.id).await;
    let haiku = change(&mut client, &initial, ChatModelChange::Model(HAIKU.into()))
        .await
        .unwrap();
    claude.push(anthropic::text("claude-haiku-4-5", "Budget."));
    let run = turn(&mut client, &session, "first").await;
    finished_run(&mut client, run.id).await;
    let opus = change(&mut client, &haiku, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    claude.push(anthropic::text("claude-opus-5-5", "Adaptive."));
    let run = turn(&mut client, &session, "second").await;
    finished_run(&mut client, run.id).await;
    let requests: Vec<_> = claude
        .requests()
        .iter()
        .filter(|request| request.path() == "/v1/messages")
        .map(|request| request.json())
        .collect();
    daemon.stop().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["thinking"]["budget_tokens"], 20_000);
    assert_eq!(requests[1]["thinking"]["type"], "adaptive");
    assert!(requests[1]["output_config"].get("effort").is_none());
    let listed = |id: &str| {
        initial
            .models
            .iter()
            .find(|m| m.id == id)
            .unwrap()
            .external
            .as_ref()
            .unwrap()
            .default_effort
            .as_deref()
    };
    assert_eq!(haiku.display.thinking, "high");
    assert_eq!(listed(HAIKU), Some("high"));
    assert_eq!(opus.display.thinking, "auto");
    assert_eq!(listed(OPUS), None);
    assert_eq!(haiku.preferences.effort, None);
    assert_eq!(opus.preferences.effort, None);
}

/// The effort `[thinking.models]` saves for a Claude model is the chat's
/// effort there until the chat picks one of its own (EP §6.3).
#[tokio::test]
async fn a_saved_model_effort_applies_until_the_chat_picks_its_own() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    config.thinking.models.insert(OPUS.into(), "low".into());
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "saved effort home"),
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, session.id).await;
    assert_eq!(initial.switch_effort[OPUS], "low");
    let chosen = change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    assert_eq!(chosen.preferences.effort, None);
    assert_eq!(chosen.display.thinking, "low");
    assert!(!chosen.switch_effort.contains_key(OPUS));
    claude.push(anthropic::text("claude-opus-5-5", "Saved."));
    let run = turn(&mut client, &session, "first").await;
    finished_run(&mut client, run.id).await;
    let own = change(
        &mut client,
        &chosen,
        ChatModelChange::Effort(Some("high".into())),
    )
    .await
    .unwrap();
    assert_eq!(own.display.thinking, "high");
    claude.push(anthropic::text("claude-opus-5-5", "Own."));
    let run = turn(&mut client, &session, "second").await;
    finished_run(&mut client, run.id).await;
    let efforts: Vec<_> = claude
        .requests()
        .iter()
        .filter(|request| request.path() == "/v1/messages")
        .map(|request| request.json()["output_config"]["effort"].clone())
        .collect();
    assert_eq!(efforts, [json!("low"), json!("high")]);
    daemon.stop().await;
}

/// A tool that prints its environment on a Claude chat journals and sends
/// the snapshot's credential only as its name (EP §11.4).
#[tokio::test]
async fn a_claude_chats_env_output_names_its_credential_without_the_value() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    // This helper stands in for Quip's exec helper: it takes the start gate
    // and then prints the environment the shell would run with, as `env`
    // does.
    let helper = fixture._directory.path().join("print-env-helper");
    fs::write(&helper, "#!/bin/sh\ncat >/dev/null\nexec /usr/bin/env\n").unwrap();
    fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut config =
        ExecutionConfig::qwen(&endpoint, "fixture-qwen", helper, 65_536, 4096).unwrap();
    config.max_active_runs = 4;
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "env home"),
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, session.id).await;
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    claude.push(anthropic::tool_use(
        "claude-opus-5-5",
        "toolu_env",
        "bash",
        json!({"command": "env"}),
    ));
    claude.push(anthropic::text("claude-opus-5-5", "Printed."));
    let run = turn(&mut client, &session, "print the environment").await;
    let run = finished_run(&mut client, run.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let journaled =
        serde_json::to_string(&history(&mut client, session.active_branch).await).unwrap();
    let requests = claude.requests();
    assert_eq!(requests.len(), 2);
    // The bearer header carries the token; the bodies never do.
    let next = requests[1].json().to_string();
    for (place, text) in [("journal", &journaled), ("next request", &next)] {
        assert!(
            !text.contains(SNAPSHOT_TOKEN),
            "the token reached the {place}"
        );
        assert!(
            text.contains("ANTHROPIC_AUTH_TOKEN=<redacted:ANTHROPIC_AUTH_TOKEN>"),
            "{place}: {text}"
        );
    }
    daemon.stop().await;
}

/// `max_concurrent_requests` bounds the requests in flight to Claude across
/// chats, and a waiting request goes once a permit frees (EP §11.4).
#[tokio::test]
async fn the_claude_concurrency_cap_holds_across_chats() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    config.providers.claude.max_concurrent_requests = 1;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let mut sessions = Vec::new();
    for name in ["first home", "second home"] {
        let session = fixture
            .session_with_environment(
                &mut client,
                environment(
                    &home(&fixture, name),
                    &[
                        ("ANTHROPIC_BASE_URL", &claude.base_url()),
                        ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                    ],
                ),
            )
            .await;
        let initial = state(&mut client, session.id).await;
        change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
            .await
            .unwrap();
        sessions.push(session);
    }
    // The first reply waits long enough that a loaded machine still starts
    // the second turn and checks it while the first holds the permit.
    claude.push(anthropic::text("claude-opus-5-5", "First.").after(Duration::from_secs(3)));
    claude.push(anthropic::text("claude-opus-5-5", "Second."));
    let first = turn(&mut client, &sessions[0], "first").await;
    bounded(async {
        while claude.requests().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let second = turn(&mut client, &sessions[1], "second").await;
    // The second chat's request waits for the first's permit.
    sleep(Duration::from_millis(600)).await;
    assert_eq!(claude.requests().len(), 1, "a second request went at once");
    for run in [first, second] {
        let run = finished_run(&mut client, run.id).await;
        assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    }
    assert_eq!(claude.requests().len(), 2);
    daemon.stop().await;
}

/// `apiKeyHelper` fills both slots of a chat whose environment has no key
/// (EP §4.2.5): its value is sent, reused within its TTL, run again once
/// after a 401, and a tool that prints it is journaled and sent on only
/// redacted (EP §10.3).
#[tokio::test]
async fn an_api_key_helper_fills_the_slots_and_its_value_is_redacted() {
    const HELPER_TOKEN: &str = "quip-sentinel-helper-token-0006";
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let home = home(&fixture, "helper home");
    let token_file = home.join("helper-token.txt");
    fs::write(&token_file, format!("{HELPER_TOKEN}\n")).unwrap();
    let runs = home.join("helper-runs.log");
    let helper = format!(
        "echo run >> '{}'; cat '{}'",
        runs.display(),
        token_file.display()
    );
    fs::write(
        home.join(".claude/settings.json"),
        json!({
            "apiKeyHelper": helper,
            "env": {"ANTHROPIC_BASE_URL": claude.base_url()},
        })
        .to_string(),
    )
    .unwrap();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(&mut client, environment(&home, &[]))
        .await;
    let initial = state(&mut client, session.id).await;
    let claude_status = &initial.providers[0];
    assert_eq!(claude_status.state, ProviderState::Ready);
    let layers: Vec<_> = claude_status
        .credentials
        .iter()
        .map(|slot| (slot.source.as_str(), slot.layer.as_str()))
        .collect();
    assert_eq!(
        layers,
        [
            ("apiKeyHelper", "user settings"),
            ("apiKeyHelper", "user settings")
        ]
    );
    assert!(!runs.exists(), "listing models runs no helper");
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();

    claude.push(anthropic::error(
        401,
        "authentication_error",
        "invalid x-api-key",
    ));
    claude.push(anthropic::tool_use(
        "claude-opus-5-5",
        "toolu_read",
        "read",
        json!({"path": token_file.to_str().unwrap()}),
    ));
    claude.push(anthropic::text("claude-opus-5-5", "Read it."));
    let run = turn(&mut client, &session, "read the token").await;
    let run = finished_run(&mut client, run.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let requests = claude.requests();
    assert_eq!(requests.len(), 3);
    for captured in &requests {
        assert_eq!(captured.header("x-api-key"), Some(HELPER_TOKEN));
        assert_eq!(
            captured.header("authorization"),
            Some(format!("Bearer {HELPER_TOKEN}").as_str())
        );
    }
    // Once for the first request, once after its 401; the third request
    // reuses the value.
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 2);
    let journaled =
        serde_json::to_string(&history(&mut client, session.active_branch).await).unwrap();
    assert!(journaled.contains("<redacted:apiKeyHelper>"), "{journaled}");
    assert!(!journaled.contains(HELPER_TOKEN));
    let body = String::from_utf8_lossy(&requests[2].body).into_owned();
    assert!(body.contains("<redacted:apiKeyHelper>"), "{body}");
    assert!(!body.contains(HELPER_TOKEN));
    daemon.stop().await;
}

/// A helper that fails three times in a row blocks the turn with its
/// reason code and one scrubbed line of its standard error, sends nothing,
/// and runs again on the next message (EP §4.2.5).
#[tokio::test]
async fn a_failing_helper_blocks_the_turn_without_its_output() {
    const PRINTED: &str = "quip-sentinel-helper-printed-0007";
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let home = home(&fixture, "failing helper home");
    let runs = home.join("helper-runs.log");
    let helper = format!(
        "echo run >> '{}'; echo {PRINTED}; echo \"vault sealed for {PRINTED}\" >&2; exit 3",
        runs.display()
    );
    fs::write(
        home.join(".claude/settings.json"),
        json!({
            "apiKeyHelper": helper,
            "env": {"ANTHROPIC_BASE_URL": claude.base_url()},
        })
        .to_string(),
    )
    .unwrap();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(&mut client, environment(&home, &[]))
        .await;
    let initial = state(&mut client, session.id).await;
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    let run = turn(&mut client, &session, "hello").await;
    let run = finished_run(&mut client, run.id).await;
    assert_ne!(run.state, RunState::Completed);
    let reason = run.reason.clone().unwrap_or_default();
    assert!(
        reason.starts_with(
            "Authentication: apiKeyHelper in user settings failed 3 times in a row (exited \
             with status 3: vault sealed for <redacted>)."
        ),
        "{reason}"
    );
    assert!(!reason.contains(PRINTED), "{reason}");
    assert!(claude.requests().is_empty(), "nothing is sent");
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 3);
    let journaled =
        serde_json::to_string(&history(&mut client, session.active_branch).await).unwrap();
    assert!(!journaled.contains(PRINTED), "{journaled}");
    daemon.stop().await;
}

/// On the first-party endpoint an unanchored turn counts its request first.
/// A failing helper fails that count, and the turn ends there: three runs
/// per message, as for a gateway, not three for the count and three more
/// for the request (EP §4.2.5, §5.5).
#[tokio::test]
async fn a_failing_helper_runs_three_times_per_message_on_the_first_party_endpoint() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let home = home(&fixture, "first-party failing helper home");
    let runs = home.join("helper-runs.log");
    let helper = format!("echo run >> '{}'; echo locked >&2; exit 3", runs.display());
    // No ANTHROPIC_BASE_URL: api.anthropic.com, which counts unanchored
    // requests. Nothing reaches it, since the helper fails first.
    fs::write(
        home.join(".claude/settings.json"),
        json!({"apiKeyHelper": helper}).to_string(),
    )
    .unwrap();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(&mut client, environment(&home, &[]))
        .await;
    let initial = state(&mut client, session.id).await;
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    let expected_reason = "Authentication: apiKeyHelper in user settings failed 3 times in a \
                           row (exited with status 3: locked).";
    let run = turn(&mut client, &session, "hello").await;
    let blocked = finished_run(&mut client, run.id).await;
    assert_eq!(blocked.state, RunState::Blocked);
    let reason = blocked.reason.clone().unwrap_or_default();
    assert!(reason.starts_with(expected_reason), "{reason}");
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 3);
    // Trying again runs the helper three more times.
    let resumed = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
                run_id: blocked.id,
                expected_epoch: blocked.epoch,
            }))),
        )
        .await,
    ));
    let again = bounded(async {
        loop {
            let run = get_run(&mut client, resumed.id).await;
            if run.epoch > blocked.epoch && run.state == RunState::Blocked {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let reason = again.reason.unwrap_or_default();
    assert!(reason.starts_with(expected_reason), "{reason}");
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 6);
    daemon.stop().await;
}

/// An Anthropic profile on disk comes after Claude Code's claude.ai login,
/// as in Claude Code: with that login a chat goes through the Claude-session
/// transport (CT §3.1) and `ant` never runs; without it the profile's `ant`
/// token goes to the profile's own base_url. The daemon asks `claude auth
/// status --json` once per environment (EP §4.2.4 step 3, §4.4).
#[tokio::test]
async fn a_profile_on_disk_yields_to_a_claude_ai_login() {
    const ANT_TOKEN: &str = "quip-sentinel-ant-token-0008";
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let home = home(&fixture, "profile home");
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for (name, script) in [
        (
            "claude",
            include_str!("../../../../fixtures/fake-cli/claude"),
        ),
        ("ant", include_str!("../../../../fixtures/fake-cli/ant")),
    ] {
        use std::os::unix::fs::PermissionsExt;
        let program = bin.join(name);
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let profiles = home.join(".config/anthropic");
    fs::create_dir_all(profiles.join("configs")).unwrap();
    fs::write(profiles.join("active_config"), "work\n").unwrap();
    fs::write(
        profiles.join("configs/work.json"),
        json!({"base_url": claude.base_url(), "authentication": {"type": "user_oauth"}})
            .to_string(),
    )
    .unwrap();
    let log = home.join("fake-cli.log");
    let statuses = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/claude-2.1.341/auth-status");
    let variables = |status: &str| {
        [
            ("SHELL", "/bin/sh".to_owned()),
            ("PATH", format!("{}:/usr/bin:/bin", bin.display())),
            ("HOME", home.display().to_string()),
            ("FAKE_CLI_LOG", log.display().to_string()),
            ("FAKE_ANT_TOKEN", ANT_TOKEN.to_owned()),
            (
                "FAKE_CLAUDE_AUTH",
                statuses
                    .join(format!("{status}.json"))
                    .display()
                    .to_string(),
            ),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect::<Vec<_>>()
    };
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let runs = |program: &str| {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with(&format!("{program}\t")))
            .map(|line| line.rsplit('\t').next().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    let asked = || {
        runs("claude")
            .iter()
            .filter(|arguments| *arguments == "auth status --json")
            .count()
    };

    // Signed in to claude.ai: that login takes the profile's place, through
    // the Claude-session transport.
    let session = fixture
        .session_with_environment(&mut client, variables("claude-ai"))
        .await;
    let status = state(&mut client, session.id).await.providers[0].clone();
    assert_eq!(status.state, ProviderState::Ready, "{}", status.guidance);
    assert_eq!(status.endpoint, "Claude session");
    assert_eq!(
        status
            .transport
            .as_ref()
            .map(|transport| transport.kind.as_str()),
        Some("subscription")
    );
    state(&mut client, session.id).await;
    assert_eq!(asked(), 1, "{:?}", runs("claude"));
    assert!(
        runs("claude")
            .iter()
            .all(|arguments| arguments == "auth status --json" || arguments == "--version"),
        "{:?}",
        runs("claude")
    );
    assert!(runs("ant").is_empty());

    // Signed out: the profile is what Claude Code uses.
    let session = fixture
        .session_with_environment(&mut client, variables("none"))
        .await;
    let initial = state(&mut client, session.id).await;
    let status = &initial.providers[0];
    assert_eq!(status.state, ProviderState::Ready, "{}", status.guidance);
    assert_eq!(status.endpoint, "127.0.0.1");
    let layers: Vec<_> = status
        .credentials
        .iter()
        .map(|slot| (slot.source.as_str(), slot.layer.as_str()))
        .collect();
    assert_eq!(layers, [("ant", "ant CLI")]);
    assert_eq!(asked(), 2);
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    claude.push(anthropic::text("claude-opus-5-5", "Hello."));
    let run = turn(&mut client, &session, "hello").await;
    let run = finished_run(&mut client, run.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let requests = claude.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {ANT_TOKEN}").as_str())
    );
    assert_eq!(runs("ant"), ["auth print-credentials --access-token"]);
    assert_eq!(asked(), 2, "the answer is reused");
    daemon.stop().await;
}

/// The Claude-session transport's one-time notice reaches a client through
/// the turn's preview (CT §3.3): the route of a subscription chat's first
/// turn carries `claude.session_notice`, the executor puts it on the
/// preview before the request, and once a client has fetched that preview
/// routing the chat again, as resuming the turn does, no longer carries it.
/// A client that reads only the turn's phase, as `quip rpc`'s `get_state`
/// does, leaves it due.
/// The fake `claude` answers only `--version` and `auth status`, so each
/// step fails at calibration, which the notice doesn't wait for.
#[tokio::test]
async fn the_claude_session_notice_reaches_the_first_turns_preview_only() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let home = home(&fixture, "session home");
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let program = bin.join("claude");
        fs::write(
            &program,
            include_str!("../../../../fixtures/fake-cli/claude"),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let auth = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/claude-2.1.341/auth-status/claude-ai.json");
    let variables: Vec<(OsString, OsString)> = [
        ("SHELL", "/bin/sh".to_owned()),
        ("PATH", format!("{}:/usr/bin:/bin", bin.display())),
        ("HOME", home.display().to_string()),
        ("FAKE_CLAUDE_AUTH", auth.display().to_string()),
    ]
    .into_iter()
    .map(|(name, value)| (OsString::from(name), OsString::from(value)))
    .collect();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture
        .session_with_environment(&mut client, variables)
        .await;
    let initial = state(&mut client, session.id).await;
    let status = &initial.providers[0];
    assert_eq!(status.state, ProviderState::Ready, "{}", status.guidance);
    assert_eq!(
        status
            .transport
            .as_ref()
            .map(|transport| transport.kind.as_str()),
        Some("subscription")
    );
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();

    let preview = async |client: &mut Client, run_id: RunId| {
        let ServerResult::TurnPreview(preview) = ask(
            client,
            ClientAction::GetTurnPreview {
                run_id,
                after: None,
            },
        )
        .await
        else {
            panic!("expected preview");
        };
        preview
    };

    // Resuming the blocked turn routes the chat again.
    let resume = async |client: &mut Client, run: &Run| {
        let resumed = receipt_run(&command(
            ask(
                client,
                ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
                    run_id: run.id,
                    expected_epoch: run.epoch,
                }))),
            )
            .await,
        ));
        bounded(async {
            loop {
                let next = get_run(client, resumed.id).await;
                if next.epoch > run.epoch && next.state == RunState::Blocked {
                    break next;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
    };

    let unread = turn(&mut client, &session, "hello").await;
    let unread = finished_run(&mut client, unread.id).await;
    assert_eq!(unread.state, RunState::Blocked, "{:?}", unread.reason);
    assert!(
        unread
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("couldn't check Claude Code")),
        "{:?}",
        unread.reason
    );
    // Reading the phase alone hands the preview over to nobody, so the
    // next route carries the notice again.
    assert!(matches!(
        ask(
            &mut client,
            ClientAction::GetTurnPhase { run_id: unread.id }
        )
        .await,
        ServerResult::TurnPhase(Some(_))
    ));
    let first = resume(&mut client, &unread).await;
    let shown = preview(&mut client, first.id)
        .await
        .expect("the turn's preview");
    let lease = shown.lease;
    let shown = shown.notices;
    let session_notices: Vec<_> = shown
        .iter()
        .filter(|notice| notice.starts_with("Quip is using your Claude Code login"))
        .collect();
    assert_eq!(session_notices.len(), 1, "{shown:?}");
    assert!(
        session_notices[0].contains("(Claude subscription, ")
            && session_notices[0].contains("[providers.claude.session] enabled = \"off\""),
        "{}",
        session_notices[0]
    );

    // A client has it: routing the chat again, as resuming the blocked turn
    // does, doesn't carry it again.
    let second = resume(&mut client, &first).await;
    let again = preview(&mut client, second.id)
        .await
        .expect("the resumed turn's preview");
    assert!(again.lease.epoch > lease.epoch, "{again:?}");
    assert!(
        !again
            .notices
            .iter()
            .any(|notice| notice.starts_with("Quip is using your Claude Code login")),
        "{:?}",
        again.notices
    );
    daemon.stop().await;
}

/// A Claude chat's `/compact` checks the system prompt and tool schemas
/// against its route's context, as its turns do, not against the daemon's
/// own window: a custom prompt the 32K local context cannot hold with a
/// summary still fits Claude's 200K, so the chat compacts on Claude.
#[tokio::test]
async fn a_claude_chat_compacts_with_a_prompt_the_local_context_cannot_hold() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        32_768,
        4096,
    )
    .unwrap();
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    // About 29,000 estimated tokens: more than the 32K window's 24,576-token
    // trigger holds with room for a summary.
    config.custom_system_prompt = "Follow this house rule. ".repeat(3_000).into();
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let base = claude.base_url();
    let session = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "home"),
                &[
                    ("ANTHROPIC_BASE_URL", &base),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, session.id).await;
    change(&mut client, &initial, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    // More history than the 12,500 recent tokens Claude's 200K context
    // keeps, so there is something to summarize.
    for answer in [
        "older-answer-padding|".repeat(4_000),
        "newest-turn-marker".into(),
    ] {
        claude.push(anthropic::text("claude-opus-5-5", &answer));
        let run = turn(&mut client, &session, "next").await;
        let run = finished_run(&mut client, run.id).await;
        assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    }

    claude.push(anthropic::text(
        "claude-opus-5-5",
        "Summary of the earlier turns.",
    ));
    let ServerResult::Session(current) = ask(
        &mut client,
        ClientAction::GetSession {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected the session");
    };
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the active branch");
    };
    let compaction = CompactionRequest {
        id: CommandId::new(),
        session_id: session.id,
        expected_revision: current.metadata_revision,
        expected_context_revision: branch.context_revision,
        summary_node_id: NodeId::new(),
        instructions: None,
    };
    let action = |action: fn(CompactionRequest) -> CompactionAction| {
        ClientAction::Compact(Box::new(action(compaction.clone())))
    };
    let started = ask(&mut client, action(CompactionAction::Start)).await;
    assert!(
        matches!(started, ServerResult::Compaction(CompactionStatus::Running)),
        "{started:?}"
    );
    bounded(async {
        loop {
            match ask(&mut client, action(CompactionAction::Inspect)).await {
                ServerResult::Compaction(CompactionStatus::Completed(_)) => break,
                ServerResult::Compaction(CompactionStatus::Running) => {
                    sleep(Duration::from_millis(5)).await;
                }
                other => panic!("unexpected compaction status: {other:?}"),
            }
        }
    })
    .await;
    // The summary request went to Claude with the older answer.
    let requests = claude.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].text().contains("older-answer-padding|"));
    daemon.stop().await;
}

#[tokio::test]
async fn local_chat_delegates_to_fable_max_on_the_selected_route() {
    delegate_to_fable(None).await;
}

#[tokio::test]
async fn restricted_fable_delegation_requires_the_attached_users_decision() {
    delegate_to_fable(Some(true)).await;
    delegate_to_fable(Some(false)).await;
}

fn fable_messages(claude: &FakeAnthropic) -> Vec<Value> {
    let bearer = format!("Bearer {SNAPSHOT_TOKEN}");
    claude
        .requests()
        .into_iter()
        .filter_map(|request| {
            assert_eq!(request.header("authorization"), Some(bearer.as_str()));
            assert!(!request.target.contains(SNAPSHOT_TOKEN));
            for (name, value) in &request.headers {
                if name != "authorization" {
                    assert!(!value.contains(SNAPSHOT_TOKEN));
                }
            }
            let body = request.json();
            assert!(!body.to_string().contains(SNAPSHOT_TOKEN));
            (request.path() == "/v1/messages").then_some(body)
        })
        .collect()
}

async fn check_fable_read(client: &mut Client, child: &AgentRecord) {
    let ServerResult::Runs(runs) = ask(
        client,
        ClientAction::ListRuns {
            session_id: Some(child.id),
            after: None,
            limit: 2,
        },
    )
    .await
    else {
        panic!("expected child runs");
    };
    let [run] = runs.as_slice() else {
        panic!("expected one child run");
    };
    let tools = invocations(client, run.id).await;
    let [read] = tools.as_slice() else {
        panic!("expected one child tool");
    };
    assert_eq!(read.name, "read");
    assert!(!read.outcome.as_ref().unwrap().is_error);
    let ServerResult::TurnPreview(Some(preview)) = ask(
        client,
        ClientAction::GetTurnPreview {
            run_id: run.id,
            after: None,
        },
    )
    .await
    else {
        panic!("expected the child's retained preview");
    };
    let nodes = history(client, child.branch_id).await;
    for text in [
        serde_json::to_string(&nodes).unwrap(),
        serde_json::to_string(read).unwrap(),
    ] {
        assert!(text.contains("<redacted:ANTHROPIC_AUTH_TOKEN>"));
        assert!(!text.contains(SNAPSHOT_TOKEN));
    }
    assert!(
        !serde_json::to_string(&(child, preview))
            .unwrap()
            .contains(SNAPSHOT_TOKEN)
    );
}

async fn delegate_to_fable(decision: Option<bool>) {
    use super::agents::{child_at, list, say};
    let (local, endpoint) = listener().await;
    let read_parent = async |mut stream: TcpStream| {
        let request = quip_test_support::http::receive(&mut stream).await;
        assert!(!request.target.contains(SNAPSHOT_TOKEN));
        assert!(
            request
                .headers
                .iter()
                .all(|(_, value)| !value.contains(SNAPSHOT_TOKEN))
        );
        let body = request.chat_request();
        assert!(!body.to_string().contains(SNAPSHOT_TOKEN));
        (stream, body)
    };
    let parent_request = async || {
        let (stream, _) = bounded(local.accept()).await.unwrap();
        read_parent(stream).await
    };
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    if decision.is_some() {
        config.agents.permissions.shell = false;
    }
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let parent = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "parent home"),
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                    ("ANTHROPIC_DEFAULT_FABLE_MODEL", "claude-fable-5-1"),
                ],
            ),
        )
        .await;
    let initial = state(&mut client, parent.id).await;
    let before = turn(&mut client, &parent, "Keep this chat on the local model.").await;
    let (mut first, _) = parent_request().await;
    say(&mut first, "OK.").await;
    assert_eq!(
        finished_run(&mut client, before.id).await.state,
        RunState::Completed
    );
    let poll = || ClientAction::GetMailboxSummary {
        gent_secrets: false,
        session_id: parent.id,
    };
    if decision.is_some() {
        assert!(
            matches!(ask(&mut client,poll()).await,ServerResult::MailboxSummary(m) if m.child_model_review.is_none())
        );
    }
    let run = turn(
        &mut client,
        &parent,
        "Ask Fable Max to review this independently.",
    )
    .await;
    let (mut call, body) = parent_request().await;
    assert_eq!(body["model"], "fixture-qwen");
    let spawn = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "agent_spawn")
        .unwrap();
    assert!(
        spawn["function"]["description"]
            .as_str()
            .unwrap()
            .contains("explicitly")
    );
    assert!(spawn["function"]["parameters"]["properties"]["effort"].is_object());
    // A research child may read a workspace file containing a copy of
    // its parent's captured credential. Only the provider header gets it.
    fs::write(fixture.cwd.join("review.txt"), SNAPSHOT_TOKEN).unwrap();
    claude.push(anthropic::tool_use(
        "claude-fable-5-1",
        "toolu_review",
        "read",
        json!({"path":"review.txt"}),
    ));
    claude.push(anthropic::text(
        "claude-fable-5-1",
        "Independent review complete.",
    ));
    reply(
        &mut call,
        &tool(
            "choose",
            "agent_spawn",
            json!({
                "objective":"Independent fixture review",
                "workspace":"research", "model":"fable", "effort":"max", "context":"full",
            }),
        ),
    )
    .await;
    if let Some(allow) = decision {
        let review = bounded(async {
            loop {
                let ServerResult::MailboxSummary(view) = ask(&mut client, poll()).await else {
                    panic!("mailbox")
                };
                if let Some(pending) = view.child_model_review {
                    break pending;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert_eq!(review.model, "claude/claude-fable-5-1");
        assert_eq!(review.effort, "max");
        assert!(list(&mut client, parent.id).await.is_empty());
        assert!(claude.requests().is_empty());
        assert!(
            !serde_json::to_string(&review)
                .unwrap()
                .contains(SNAPSHOT_TOKEN)
        );
        let approve = || {
            ClientAction::AgentCommand(Box::new(AgentControlRequest {
                id: CommandId::new(),
                session_id: parent.id,
                command: AgentUserCommand::DecideModel {
                    review: review.id,
                    allow,
                },
            }))
        };
        let mut other = Client::connect(&fixture.paths).await.unwrap();
        assert!(other.request(approve()).await.is_err());
        assert!(matches!(
            ask(&mut client, approve()).await,
            ServerResult::ChildModelDecisionRecorded
        ));
        assert!(client.request(approve()).await.is_err());
        assert!(
            matches!(ask(&mut client,poll()).await,ServerResult::MailboxSummary(m) if m.child_model_review.is_none())
        );
    }
    let (mut next, body) = parent_request().await;
    assert_eq!(body["model"], "fixture-qwen");
    let result = super::child_permissions::last_result(&body);
    if decision == Some(false) {
        assert!(result.contains("declined"), "{result}");
        assert!(list(&mut client, parent.id).await.is_empty());
        assert!(claude.requests().is_empty());
    } else {
        let children = list(&mut client, parent.id).await;
        assert_eq!(children.len(), 1, "{result}");
        let child = &children[0];
        assert_eq!(child.model, "claude/claude-fable-5-1");
        let complete = child_at(&mut client, child.id, AgentState::Complete).await;
        check_fable_read(&mut client, &complete).await;
        assert_eq!(
            complete.result.unwrap().summary,
            "Independent review complete."
        );
        let delegated = fable_messages(&claude);
        assert_eq!(delegated.len(), 2);
        assert!(
            delegated[1]["messages"]
                .to_string()
                .contains("<redacted:ANTHROPIC_AUTH_TOKEN>")
        );
        assert_eq!(delegated[0]["model"], "claude-fable-5-1");
        assert_eq!(delegated[0]["output_config"]["effort"], "max");
        assert!(
            !delegated[0]
                .to_string()
                .contains("Keep this chat on the local model.")
        );
        if decision == Some(true) {
            // One cold read is not permission for a new assignment or
            // another paid answer. Exercise both ways of redirecting it.
            for (index, (name, arguments)) in [
                (
                    "agent_follow_up",
                    json!({"agent_id":child.id, "question":"What did you check?"}),
                ),
                (
                    "agent_follow_up",
                    json!({"agent_id":child.id, "objective":"Review the second version."}),
                ),
                (
                    "agent_send",
                    json!({"recipient":child.id, "kind":"redirect", "body":"Check it again."}),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                reply(&mut next, &tool(&format!("again-{index}"), name, arguments)).await;
                let review = bounded(async {
                    loop {
                        let ServerResult::MailboxSummary(view) = ask(&mut client, poll()).await
                        else {
                            panic!("mailbox")
                        };
                        if let Some(pending) = view.child_model_review {
                            break pending;
                        }
                        assert_eq!(
                            list(&mut client, parent.id).await[0].state,
                            AgentState::Complete
                        );
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await;
                assert_eq!(review.model, "claude/claude-fable-5-1");
                assert_eq!(review.effort, "max");
                assert_eq!(
                    review.task,
                    [
                        "What did you check?",
                        "Review the second version.",
                        "Check it again."
                    ][index]
                );
                let decline = ClientAction::AgentCommand(Box::new(AgentControlRequest {
                    id: CommandId::new(),
                    session_id: parent.id,
                    command: AgentUserCommand::DecideModel {
                        review: review.id,
                        allow: false,
                    },
                }));
                assert!(matches!(
                    ask(&mut client, decline).await,
                    ServerResult::ChildModelDecisionRecorded
                ));
                let (response, body) = parent_request().await;
                // The child's completion mail can follow the refusal.
                let results = super::child_permissions::call_results(&body);
                assert_eq!(results.len(), index + 2);
                assert!(results.last().unwrap().contains("declined"), "{results:?}");
                next = response;
                assert_eq!(
                    list(&mut client, parent.id).await[0].state,
                    AgentState::Complete
                );
                assert_eq!(fable_messages(&claude).len(), delegated.len());
            }
        }
        // A fresh approval or Full access admits exactly one new assignment.
        // The replacement task must reach the child in its own system prompt.
        let task = "Reassess the revised API.";
        claude.push(anthropic::text("claude-fable-5-1", "Revision verified."));
        reply(
            &mut next,
            &tool(
                "approved-again",
                "agent_follow_up",
                json!({"agent_id":child.id, "objective":task}),
            ),
        )
        .await;
        if decision.is_some() {
            let review = bounded(async {
                loop {
                    let ServerResult::MailboxSummary(view) = ask(&mut client, poll()).await else {
                        panic!("mailbox")
                    };
                    if let Some(pending) = view.child_model_review {
                        break pending;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert_eq!(review.task, task);
            let approve = ClientAction::AgentCommand(Box::new(AgentControlRequest {
                id: CommandId::new(),
                session_id: parent.id,
                command: AgentUserCommand::DecideModel {
                    review: review.id,
                    allow: true,
                },
            }));
            assert!(matches!(
                ask(&mut client, approve).await,
                ServerResult::ChildModelDecisionRecorded
            ));
        }
        let (response, body) = parent_request().await;
        let results = super::child_permissions::call_results(&body);
        assert!(results.last().unwrap().contains("Sent"), "{results:?}");
        next = response;
        let completed = child_at(&mut client, child.id, AgentState::Complete).await;
        assert_eq!(completed.objective, task);
        assert_eq!(completed.result.unwrap().summary, "Revision verified.");
        let delegated = fable_messages(&claude);
        assert_eq!(delegated.len(), 3);
        assert_eq!(delegated[2]["model"], "claude-fable-5-1");
        assert_eq!(delegated[2]["output_config"]["effort"], "max");
        let system = delegated[2]["system"].to_string();
        assert_eq!(system.matches(task).count(), 1);
        assert!(!system.contains("Independent fixture review"));
    }
    assert_eq!(
        initial.preferences,
        state(&mut client, parent.id).await.preferences
    );
    say(&mut next, "Finished.").await;
    // Child completion can enqueue a parent wake. Race only the accept
    // against settlement, keeping every accepted request intact. A busy
    // runner may deliver the wake well after the final parent response.
    let finished = {
        let finished = finished_run(&mut client, run.id);
        tokio::pin!(finished);
        tokio::select! {
            run = &mut finished => run,
            connection = local.accept() => {
                let (mut wake, _) = read_parent(connection.unwrap().0).await;
                say(&mut wake, "Read the review.").await;
                finished.await
            }
        }
    };
    assert_eq!(finished.state, RunState::Completed);
    let nodes = history(&mut client, parent.active_branch).await;
    let tools = invocations(&mut client, run.id).await;
    assert!(
        !serde_json::to_string(&(nodes, tools))
            .unwrap()
            .contains(SNAPSHOT_TOKEN)
    );
    if decision == Some(false) {
        assert!(claude.requests().is_empty());
    }
    daemon.stop().await;
}

/// A child that was explicitly sent to an external model may delegate
/// back to the user's chosen local model within its own permission cap.
#[tokio::test]
async fn fable_child_can_delegate_to_the_local_model() {
    let (local, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    config.agents.max_depth = std::num::NonZeroU16::new(3).unwrap();
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture
        .session_with_environment(
            &mut client,
            environment(
                &home(&fixture, "chat"),
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", SNAPSHOT_TOKEN),
                    ("ANTHROPIC_DEFAULT_FABLE_MODEL", "claude-fable-5-1"),
                ],
            ),
        )
        .await;
    claude.push(anthropic::tool_use(
        "claude-fable-5-1",
        "toolu_back",
        "agent_spawn",
        json!({
            "model":"fixture-qwen","context":"full","objective":"Check the local fixture.",
        }),
    ));
    for _ in 0..4 {
        claude.push(anthropic::text("claude-fable-5-1", "Review sent."));
    }
    let request_child = AgentControlRequest {
        id: CommandId::new(),
        session_id: root.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            effort: Some("max".into()),
            model: Some("fable".into()),
            name: Some("Reviewer".into()),
            objective: "Delegate checking the local fixture to fixture-qwen.".into(),
            context: None,
            reason: None,
            permissions: None,
            workspace: Some(AgentWorkspaceChoice::Research),
        })),
    };
    let ServerResult::AgentCommand(receipt) = ask(
        &mut client,
        ClientAction::AgentCommand(Box::new(request_child)),
    )
    .await
    else {
        panic!("spawn receipt")
    };
    let AgentCommandResult::Agent(child) = receipt.result else {
        panic!("expected a child")
    };
    let (mut call, body) = bounded(async {
        loop {
            let (mut call, body) = request(&local).await;
            if super::child_permissions::delegated(&body).is_some() {
                break (call, body);
            }
            super::agents::say(&mut call, "Received.").await;
        }
    })
    .await;
    assert_eq!(body["model"], "fixture-qwen");
    assert_eq!(
        super::child_permissions::delegated(&body).as_deref(),
        Some("Check the local fixture.")
    );
    let children = super::agents::list(&mut client, child.id).await;
    let [grandchild] = children.as_slice() else {
        panic!("expected one grandchild")
    };
    assert_eq!(grandchild.parent_id, child.id);
    assert_eq!(grandchild.root_id, root.id);
    assert_eq!(grandchild.model, "fixture-qwen");
    assert_eq!(grandchild.workspace, AgentWorkspace::Research);
    assert_eq!(
        grandchild.context.as_ref().unwrap().window_tokens,
        Some(65_536)
    );
    assert_eq!(grandchild.permissions, AgentPermissions::RESEARCH);
    assert_eq!(child.model, "claude/claude-fable-5-1");
    super::agents::say(&mut call, "Verified.").await;
    super::agents::child_at(&mut client, grandchild.id, AgentState::Complete).await;
    daemon.stop().await;
}
