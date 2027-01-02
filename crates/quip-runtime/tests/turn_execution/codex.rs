//! Codex models in chats (EP 2.3), against FakeResponses on loopback. Each
//! chat's `CODEX_HOME` is a temporary directory with a synthetic catalog;
//! no test reads the real one, and nothing runs `codex`.

use super::claude::fake_providers::{FakeResponses, responses};
use super::claude::{change, environment, local_config, read_on_the_local_model, state, turn};
use super::*;
use quip_runtime::settings::ProviderEnabled;
use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsStore};

const GPT: &str = "codex/gpt-5.5";
const BEARER: &str = "quip-sentinel-codex-bearer-0001";

/// A catalog shaped like Codex 0.175's: one drivable model and one that
/// uses the code-mode tool format.
fn catalog() -> Value {
    let level = |effort: &str| json!({"effort": effort, "description": format!("{effort} effort")});
    json!({"models": [
        {
            "slug": "gpt-5.5", "display_name": "GPT-5.5", "context_window": 272_000,
            "max_context_window": 272_000, "effective_context_window_percent": 95,
            "visibility": "list", "priority": 2, "supported_in_api": true,
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [level("low"), level("medium"), level("high")],
            "input_modalities": ["text", "image"],
            "supports_reasoning_summary_parameter": true, "default_reasoning_summary": "none",
            "support_verbosity": true, "default_verbosity": "low",
        },
        {
            "slug": "gpt-lite", "display_name": "GPT Lite", "context_window": 272_000,
            "visibility": "list", "priority": 1, "supported_in_api": true,
            "supported_reasoning_levels": [level("low")],
            "use_responses_lite": true, "tool_mode": "code_mode_only",
        },
    ]})
}

/// A temporary `CODEX_HOME` whose provider is a bearer gateway, as a
/// codex-lb style block configures one: OpenAI's name, a `/backend-api/codex`
/// path on its own host, and `experimental_bearer_token`.
fn codex_home(fixture: &Fixture, name: &str, base: &str) -> PathBuf {
    let home = fixture._directory.path().join(name);
    fs::create_dir_all(&home).unwrap();
    let catalog_path = home.join("catalog.json");
    fs::write(&catalog_path, catalog().to_string()).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "model_catalog_json = {:?}\nmodel = \"gpt-5.5\"\nmodel_provider = \"gateway\"\n\n\
             [model_providers.gateway]\nname = \"OpenAI\"\nbase_url = {base:?}\n\
             wire_api = \"responses\"\nrequires_openai_auth = true\n\
             experimental_bearer_token = {BEARER:?}\n",
            catalog_path.to_str().unwrap()
        ),
    )
    .unwrap();
    home
}

fn codex_environment(fixture: &Fixture, home: &std::path::Path) -> Vec<(OsString, OsString)> {
    let user = fixture._directory.path().join("user home");
    fs::create_dir_all(&user).unwrap();
    environment(&user, &[("CODEX_HOME", home.to_str().unwrap())])
}

#[tokio::test]
async fn codex_models_are_listed_per_chat_and_route_to_the_gateway_directly() {
    let (_listener, endpoint) = listener().await;
    let codex = FakeResponses::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.codex.enabled = ProviderEnabled::On;
    config.thinking.models.insert(GPT.into(), "low".into());
    config
        .thinking
        .models
        .insert("codex/gpt-lite".into(), "low".into());
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let base = format!("{}/backend-api/codex", codex.origin());
    let home = codex_home(&fixture, "codex home", &base);
    let configured = fixture
        .session_with_environment(&mut client, codex_environment(&fixture, &home))
        .await;
    let bare_home = fixture._directory.path().join("bare home");
    fs::create_dir_all(bare_home.join(".codex")).unwrap();
    let bare = fixture
        .session_with_environment(&mut client, environment(&bare_home, &[]))
        .await;

    let initial = state(&mut client, configured.id).await;
    assert_eq!(initial.display.model, "fixture-qwen");
    let ids: Vec<&str> = initial
        .models
        .iter()
        .filter(|model| model.external.is_some())
        .map(|model| model.id.as_str())
        .collect();
    // The code-mode model is hidden unless untested_models asks for it.
    assert_eq!(ids, [GPT]);
    let gpt = initial.models.iter().find(|model| model.id == GPT).unwrap();
    assert_eq!(gpt.provider, "Codex");
    assert_eq!(gpt.display_id.as_deref(), Some("gpt-5.5"));
    assert_eq!(gpt.context_tokens, 258_400);
    let external = gpt.external.as_ref().unwrap();
    assert_eq!(external.default_effort.as_deref(), Some("medium"));
    assert_eq!(initial.switch_effort.len(), 1);
    assert_eq!(initial.switch_effort[GPT], "low");
    assert_eq!(external.endpoint_label, "127.0.0.1");
    assert_eq!(external.billing, Billing::Unknown);
    assert_eq!(external.via.as_deref(), Some("Codex provider gateway"));
    assert_eq!(
        gpt.context.as_ref().unwrap().choices,
        [65_536, 131_072, 258_400]
    );
    let codex_status = initial
        .providers
        .iter()
        .find(|status| status.provider_id == ExternalProviderId::Codex)
        .unwrap();
    assert_eq!(codex_status.state, ProviderState::Ready);
    assert_eq!(codex_status.endpoint, "127.0.0.1");
    assert_eq!(codex_status.credentials.len(), 1);
    assert_eq!(codex_status.credentials[0].header, "authorization");
    assert_eq!(
        codex_status.credentials[0].source,
        "experimental_bearer_token"
    );
    let listed = serde_json::to_string(&initial).unwrap();
    assert!(!listed.contains(BEARER), "{listed}");

    // Codex's default provider without a credential needs the Codex login,
    // which Quip can't use.
    let unconfigured = state(&mut client, bare.id).await;
    assert!(unconfigured.switch_effort.is_empty());
    assert!(
        unconfigured
            .models
            .iter()
            .all(|model| model.external.is_none())
    );
    let status = unconfigured
        .providers
        .iter()
        .find(|status| status.provider_id == ExternalProviderId::Codex)
        .unwrap();
    assert_eq!(status.state, ProviderState::Unavailable);
    assert_eq!(status.code, "codex.needs_codex_login");

    // Model, effort and context change together as one revision.
    let selected = change(
        &mut client,
        &initial,
        ChatModelChange::Batch(vec![
            ChatModelChange::Model(GPT.into()),
            ChatModelChange::Effort(Some("high".into())),
            ChatModelChange::Context(Some(131_072)),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(
        selected.preferences.revision,
        initial.preferences.revision + 1
    );
    assert_eq!(selected.display.model, GPT);
    assert_eq!(selected.display.thinking, "high");
    assert_eq!(selected.display.context_tokens, 131_072);
    assert_eq!(selected.context_limit, 258_400);
    for refused in [
        ChatModelChange::Effort(Some("xhigh".into())),
        ChatModelChange::Context(Some(200_000)),
        ChatModelChange::Model("codex/gpt-lite".into()),
    ] {
        assert!(change(&mut client, &selected, refused).await.is_err());
    }

    codex.push(responses::text("gpt-5.5", "Hello from Codex."));
    let run = turn(&mut client, &configured, "remote").await;
    let run = finished_run(&mut client, run.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let requests = codex.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path(), "/backend-api/codex/responses");
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {BEARER}").as_str())
    );
    let body = requests[0].json();
    assert_eq!(body["model"], "gpt-5.5");
    assert_eq!(body["reasoning"]["effort"], "high");
    // Quip's `reasoning_summary` default applies where Codex sets none.
    assert_eq!(body["reasoning"]["summary"], "auto");
    assert_eq!(body["text"]["verbosity"], "low");
    assert_eq!(body["store"], false);
    assert_eq!(body["prompt_cache_key"], configured.id.to_string());
    assert!(body.get("max_output_tokens").is_none());
    // Quip's `read` has a top-level oneOf, folded as for the Messages API.
    let tools = body["tools"].as_array().expect("the chat's tools");
    for tool in tools {
        for key in ["oneOf", "anyOf", "allOf"] {
            assert!(tool["parameters"].get(key).is_none(), "{tool}");
        }
    }
    let read = tools.iter().find(|tool| tool["name"] == "read").unwrap();
    assert!(
        read["description"]
            .as_str()
            .is_some_and(|text| text.starts_with("Input constraint: Provide parameters for")),
        "{read}"
    );
    let nodes = history(&mut client, configured.active_branch).await;
    let journaled = serde_json::to_string(&nodes).unwrap();
    assert!(journaled.contains("Hello from Codex."));
    assert!(
        journaled.contains(&format!("\"model\":\"{GPT}\"")),
        "{journaled}"
    );
    assert!(!journaled.contains(BEARER));

    // A local model clears the Codex effort.
    let current = state(&mut client, configured.id).await;
    let local_again = change(
        &mut client,
        &current,
        ChatModelChange::Model("fixture-qwen".into()),
    )
    .await
    .unwrap();
    assert_eq!(local_again.preferences.effort, None);
    let switched = change(
        &mut client,
        &local_again,
        ChatModelChange::Model(GPT.into()),
    )
    .await
    .unwrap();
    assert_eq!(switched.display.thinking, local_again.switch_effort[GPT]);
    assert_eq!(switched.preferences.effort, None);
    daemon.stop().await;
}

/// The bearer in Codex's configuration is redacted from every chat's tool
/// output whatever `[providers.codex] enabled` says; turning Codex off
/// hides it and blocks a chat still on a Codex model with
/// `provider_unavailable`, never falling back to a local model.
#[tokio::test]
async fn codex_credentials_are_redacted_and_off_blocks_a_codex_chat() {
    let (listener, endpoint) = listener().await;
    let codex = FakeResponses::start().await;
    let fixture = Fixture::new();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.providers.codex.enabled = ProviderEnabled::Off;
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
    let home = codex_home(&fixture, "codex home", &codex.base_url());
    let session = fixture
        .session_with_environment(&mut client, codex_environment(&fixture, &home))
        .await;

    // Off: no Codex rows, and the bearer still never reaches the journal
    // or the next request.
    let off = state(&mut client, session.id).await;
    assert!(off.models.iter().all(|model| model.external.is_none()));
    let config = home.join("config.toml");
    let (journaled, next_request) =
        read_on_the_local_model(&mut client, &listener, &session, &config).await;
    for text in [&journaled, &next_request] {
        assert!(!text.contains(BEARER), "{text}");
    }
    assert!(
        journaled.contains("<redacted:experimental_bearer_token>"),
        "{journaled}"
    );

    // On: the chat moves to Codex; off again blocks its next turn.
    saved.providers.codex.enabled = ProviderEnabled::On;
    let on = store.update(&startup.stamp, saved.clone()).unwrap();
    let listed = state(&mut client, session.id).await;
    change(&mut client, &listed, ChatModelChange::Model(GPT.into()))
        .await
        .unwrap();
    saved.providers.codex.enabled = ProviderEnabled::Off;
    store.update(&on.stamp, saved).unwrap();
    let hidden = state(&mut client, session.id).await;
    assert_eq!(hidden.display.model, GPT);
    assert!(hidden.models.iter().all(|model| model.external.is_none()));
    let refused = turn(&mut client, &session, "still there?").await;
    let refused = finished_run(&mut client, refused.id).await;
    assert_eq!(refused.state, RunState::Blocked);
    let reason = refused.reason.unwrap();
    assert!(
        reason.starts_with("provider_unavailable: codex.disabled"),
        "{reason}"
    );
    let typed = ProviderUnavailable::parse(&reason).expect("a typed reason");
    assert_eq!(typed.code, "codex.disabled");
    assert!(codex.requests().is_empty(), "nothing reached the gateway");
    daemon.stop().await;
}

/// A provider's `[auth]` command gives the chat's bearer (EP §4.3.4): it
/// runs with its arguments in `CODEX_HOME` on the first request, again
/// after a 401, and a tool that prints its token is journaled and sent on
/// only redacted.
#[tokio::test]
async fn a_codex_auth_command_gives_the_bearer_and_its_token_is_redacted() {
    const COMMAND_TOKEN: &str = "quip-sentinel-codex-command-0002";
    let (_listener, endpoint) = listener().await;
    let codex = FakeResponses::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.codex.enabled = ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = fixture._directory.path().join("auth command home");
    fs::create_dir_all(&home).unwrap();
    let catalog_path = home.join("catalog.json");
    fs::write(&catalog_path, catalog().to_string()).unwrap();
    let token_file = home.join("token.txt");
    fs::write(&token_file, format!("{COMMAND_TOKEN}\n")).unwrap();
    // The script reads the token from its working folder, CODEX_HOME.
    fs::write(
        home.join("config.toml"),
        format!(
            "model_catalog_json = {:?}\nmodel = \"gpt-5.5\"\nmodel_provider = \"gateway\"\n\n\
             [model_providers.gateway]\nname = \"OpenAI\"\nbase_url = {:?}\n\
             wire_api = \"responses\"\n\n[model_providers.gateway.auth]\n\
             command = \"/bin/sh\"\nargs = [\"-c\", \"echo run >> runs.log; cat token.txt\"]\n",
            catalog_path.to_str().unwrap(),
            codex.base_url(),
        ),
    )
    .unwrap();
    let session = fixture
        .session_with_environment(&mut client, codex_environment(&fixture, &home))
        .await;
    let initial = state(&mut client, session.id).await;
    let status = initial
        .providers
        .iter()
        .find(|status| status.provider_id == ExternalProviderId::Codex)
        .unwrap();
    assert_eq!(status.state, ProviderState::Ready, "{}", status.guidance);
    assert_eq!(status.credentials[0].source, "auth.command");
    assert!(!home.join("runs.log").exists(), "listing runs no command");
    change(&mut client, &initial, ChatModelChange::Model(GPT.into()))
        .await
        .unwrap();

    codex.push(responses::error(
        401,
        "invalid_request_error",
        Some("invalid_api_key"),
        "expired token",
    ));
    codex.push(responses::text_then_function_call(
        "gpt-5.5",
        "call_read",
        "read",
        json!({"path": token_file.to_str().unwrap()}),
    ));
    codex.push(responses::text("gpt-5.5", "Read it."));
    let run = turn(&mut client, &session, "read the token").await;
    let run = finished_run(&mut client, run.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let requests = codex.requests();
    assert_eq!(requests.len(), 3);
    for captured in &requests {
        assert_eq!(
            captured.header("authorization"),
            Some(format!("Bearer {COMMAND_TOKEN}").as_str())
        );
    }
    assert_eq!(
        fs::read_to_string(home.join("runs.log"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    let journaled =
        serde_json::to_string(&history(&mut client, session.active_branch).await).unwrap();
    assert!(journaled.contains("<redacted:auth.command>"), "{journaled}");
    assert!(!journaled.contains(COMMAND_TOKEN));
    let body = String::from_utf8_lossy(&requests[2].body).into_owned();
    assert!(body.contains("<redacted:auth.command>"), "{body}");
    assert!(!body.contains(COMMAND_TOKEN));
    daemon.stop().await;
}

#[tokio::test]
async fn opus_medium_can_delegate_to_astra_max_without_changing_its_own_effort() {
    use super::claude::fake_providers::{FakeAnthropic, anthropic};
    let (_local, endpoint) = listener().await;
    let codex = FakeResponses::start().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.codex.enabled = ProviderEnabled::On;
    config.providers.claude.enabled = ProviderEnabled::On;
    // The fixture serves the Messages API directly.
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let base = format!("{}/backend-api/codex", codex.origin());
    let home = codex_home(&fixture, "fixture codex", &base);
    let mut catalog = catalog();
    let model = &mut catalog["models"][0];
    model["slug"] = "gpt-fixture-astra".into();
    model["display_name"] = "GPT fixture Astra".into();
    model["supported_reasoning_levels"]
        .as_array_mut()
        .unwrap()
        .push(json!({"effort":"max","description":"Maximum"}));
    fs::write(home.join("catalog.json"), catalog.to_string()).unwrap();
    let mut env = codex_environment(&fixture, &home);
    env.extend([
        ("ANTHROPIC_BASE_URL".into(), claude.base_url().into()),
        (
            "ANTHROPIC_AUTH_TOKEN".into(),
            "quip-sentinel-anthropic".into(),
        ),
    ]);
    let chat = fixture.session_with_environment(&mut client, env).await;
    let initial = state(&mut client, chat.id).await;
    let before = change(
        &mut client,
        &initial,
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("claude/claude-opus-5-5".into()),
            ChatModelChange::Effort(Some("medium".into())),
        ]),
    )
    .await
    .unwrap();
    claude.push(anthropic::text_then_tool_use("claude-opus-5-5","toolu_astra","agent_spawn",json!({
        "model":"astra","effort":"max","objective":"Review from a different model.","workspace":"research",
    })));
    for _ in 0..4 {
        claude.push(anthropic::text("claude-opus-5-5", "Received."));
    }
    codex.push(responses::text("gpt-fixture-astra", "Independent result."));
    let run = turn(&mut client, &chat, "Please ask Astra Max to review.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let children = super::agents::list(&mut client, chat.id).await;
    let [child] = children.as_slice() else {
        panic!("expected one independent review")
    };
    assert_eq!(child.model, "codex/gpt-fixture-astra");
    let done = super::agents::child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, "Independent result.");
    let requests = codex.requests();
    assert_eq!(requests.len(), 1);
    let sent = requests[0].json();
    assert_eq!(sent["model"], "gpt-fixture-astra");
    assert_eq!(sent["reasoning"]["effort"], "max");
    assert_eq!(
        state(&mut client, chat.id).await.preferences,
        before.preferences
    );
    assert_eq!(
        claude
            .requests()
            .into_iter()
            .find(|req| req.path() == "/v1/messages")
            .unwrap()
            .json()["output_config"]["effort"],
        "medium"
    );
    daemon.stop().await;
}
