use super::*;
use quip_runtime::{
    SessionCreation,
    chat_setup::{self, ChatOrigin, ChatSetup, Diagnostic, ModelChoice, ModelRequest},
    settings::{CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings},
};

fn config(endpoint: String) -> ExecutionConfig {
    Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint,
            model: "primary".into(),
            additional_models: vec!["alternate".into()],
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    }
    .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
    .unwrap()
    .unwrap()
}

async fn models(client: &mut Client, session_id: SessionId) -> ChatModelState {
    let ServerResult::ChatModels(state) =
        ask(client, ClientAction::GetChatModels { session_id }).await
    else {
        panic!("expected chat model settings");
    };
    state
}

async fn session(client: &mut Client, session_id: SessionId) -> Session {
    let ServerResult::Session(session) = ask(client, ClientAction::GetSession { session_id }).await
    else {
        panic!("expected a session");
    };
    session
}

/// [`chat_setup::apply`], returning the warnings it reported.
async fn apply(
    client: &mut Client,
    session_id: SessionId,
    setup: &chat_setup::PreparedSetup,
    apply_name: bool,
    origin: ChatOrigin,
) -> quip_runtime::Result<Vec<Diagnostic>> {
    let mut warnings = Vec::new();
    chat_setup::apply(client, session_id, setup, apply_name, origin, &mut warnings).await?;
    Ok(warnings)
}

fn setup(model: Option<&str>, thinking: Option<ThinkingLevel>, name: Option<&str>) -> ChatSetup {
    ChatSetup {
        models: ModelRequest {
            provider: None,
            model: model.map(Into::into),
            thinking,
            scope: None,
        },
        name: name.map(Into::into),
        tools: None,
        approve: None,
    }
}

#[tokio::test]
async fn a_prepared_setup_reaches_each_chat_once_and_names_only_the_first() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(config(endpoint))).await;
    let (prepared, diagnostics) = bounded(chat_setup::prepare(
        &mut client,
        &setup(Some("alt:minimal"), None, Some("Named by flag")),
    ))
    .await
    .unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(
        prepared.models,
        ModelChoice {
            model: Some("alternate".into()),
            thinking: Some(ThinkingLevel::Minimal),
            scope: None,
        }
    );

    let first = fixture.session(&mut client).await;
    let second = fixture.session(&mut client).await;
    let before = models(&mut client, first.id).await;
    bounded(apply(
        &mut client,
        first.id,
        &prepared,
        true,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    let applied = models(&mut client, first.id).await;
    // The model and the clamped level are one revision.
    assert_eq!(
        applied.preferences.revision,
        before.preferences.revision + 1
    );
    assert_eq!(
        (
            applied.display.model.as_str(),
            applied.display.thinking.as_str()
        ),
        ("alternate", "low")
    );
    let renamed = session(&mut client, first.id).await;
    assert_eq!(renamed.name, "Named by flag");
    // Applying again changes nothing.
    bounded(apply(
        &mut client,
        first.id,
        &prepared,
        true,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    assert_eq!(models(&mut client, first.id).await, applied);
    assert_eq!(session(&mut client, first.id).await, renamed);

    bounded(apply(
        &mut client,
        second.id,
        &prepared,
        false,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    assert_eq!(
        models(&mut client, second.id).await.display.model,
        "alternate"
    );
    assert_eq!(session(&mut client, second.id).await.name, second.name);

    // The next request of the first chat uses the applied model and level.
    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&renamed, 0))),
        )
        .await,
    );
    let (mut stream, payload) = request(&listener).await;
    assert_eq!(payload["model"], "alternate");
    assert_eq!(payload["reasoning_effort"], "low");
    reply(
        &mut stream,
        &(delta(json!({"content":"Applied."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, receipt_run(&receipt).id)
            .await
            .state,
        RunState::Completed
    );

    // A bad model fails before any chat exists, and nothing is written.
    let (failed, diagnostics) = bounded(chat_setup::prepare(
        &mut client,
        &setup(Some("nosuch"), Some(ThinkingLevel::High), None),
    ))
    .await
    .unwrap();
    assert_eq!(
        diagnostics
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["Error: Model \"nosuch\" not found. Use --list-models to see available models."]
    );
    assert_eq!(failed.models.model, None);
    daemon.stop().await;
}

#[tokio::test]
async fn a_new_chat_takes_its_reserved_id_and_name_in_the_creating_command() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(config(endpoint))).await;
    let reserved = SessionId::new();
    let action = quip_runtime::EnvironmentStore::create_session_with(
        &fixture.paths.state,
        &fixture.cwd,
        true,
        SessionCreation {
            id: Some(reserved),
            name: "Reserved chat".into(),
            tools: None,
        },
    )
    .unwrap();
    let ClientAction::OpenEphemeral { request, .. } = action else {
        panic!("expected an ephemeral chat");
    };
    let Command::CreateSession { id, name, .. } = &request.command else {
        panic!("expected a chat creation");
    };
    assert_eq!((*id, name.as_str()), (reserved, "Reserved chat"));
    // The fixture sends no captured variables to the daemon.
    let outcome = command(
        ask(
            &mut client,
            ClientAction::OpenEphemeral {
                request,
                environment: InlineEnvironment(String::new()),
            },
        )
        .await,
    );
    let CommandResult::Session(chat) = outcome.result else {
        panic!("expected a session");
    };
    assert_eq!((chat.id, chat.name.as_str()), (reserved, "Reserved chat"));
    // The name came with the chat, so applying it again writes nothing, and
    // the bound connection applies the level to the default model.
    let (prepared, _) = bounded(chat_setup::prepare(
        &mut client,
        &setup(None, Some(ThinkingLevel::Max), Some("Reserved chat")),
    ))
    .await
    .unwrap();
    bounded(apply(
        &mut client,
        chat.id,
        &prepared,
        true,
        ChatOrigin::Created,
    ))
    .await
    .unwrap();
    let state = models(&mut client, chat.id).await;
    assert_eq!(
        (
            state.display.model.as_str(),
            state.display.thinking.as_str()
        ),
        ("primary", "xhigh")
    );
    assert_eq!(
        session(&mut client, chat.id).await.metadata_revision,
        chat.metadata_revision
    );
    drop(client);
    daemon.stop().await;
}

async fn saved_tools(client: &mut Client, session_id: SessionId) -> ToolFlagRecord {
    let ServerResult::ChatTools(state) =
        ask(client, ClientAction::GetChatTools { session_id }).await
    else {
        panic!("expected a tool selection");
    };
    state.record
}

/// A daemon keeps the selection a new chat was created with, replaces an
/// existing chat's with a warning naming both, and keeps it, with a warning,
/// for a process without tool flags.
#[tokio::test]
async fn tool_flags_reach_a_new_chat_at_creation_and_replace_or_keep_a_saved_one() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(config(endpoint))).await;
    let only_read = ToolFlags {
        tools: Some(vec!["read".into()]),
        ..ToolFlags::default()
    };
    let action = quip_runtime::EnvironmentStore::create_session_with(
        &fixture.paths.state,
        &fixture.cwd,
        false,
        SessionCreation {
            tools: Some(only_read.clone()),
            ..SessionCreation::default()
        },
    )
    .unwrap();
    let CommandResult::Session(chat) = command(ask(&mut client, action).await).result else {
        panic!("expected a session");
    };
    assert_eq!(
        saved_tools(&mut client, chat.id).await,
        ToolFlagRecord {
            revision: 0,
            flags: only_read.clone(),
        }
    );

    let no_tools = ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    };
    let replace = quip_runtime::chat_setup::PreparedSetup {
        tools: Some(no_tools.clone()),
        ..Default::default()
    };
    let warnings = bounded(apply(
        &mut client,
        chat.id,
        &replace,
        true,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    assert_eq!(
        warnings,
        [Diagnostic::warning(
            "Saved tool selection for this chat replaced: --tools read \u{2192} --no-tools"
        )]
    );
    assert_eq!(
        saved_tools(&mut client, chat.id).await,
        ToolFlagRecord {
            revision: 1,
            flags: no_tools.clone(),
        }
    );
    // The same flags again change nothing and say nothing.
    let again = bounded(apply(
        &mut client,
        chat.id,
        &replace,
        false,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    assert!(again.is_empty());
    assert_eq!(saved_tools(&mut client, chat.id).await.revision, 1);

    let kept = bounded(apply(
        &mut client,
        chat.id,
        &Default::default(),
        false,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    assert_eq!(
        kept,
        [Diagnostic::warning(format!(
            "This chat keeps its saved tool selection: --no-tools. Run quip session tools {} --reset to clear it.",
            chat.id
        ))]
    );
    assert_eq!(saved_tools(&mut client, chat.id).await.flags, no_tools);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn the_default_prompt_tracks_tool_selection_across_turns() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let mut config = config(endpoint);
    config.custom_system_prompt = "Keep the answer short.".into();
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let chat = fixture.session(&mut client).await;
    let disabled = ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    };
    let read = ToolFlags {
        tools: Some(vec!["read".into()]),
        ..ToolFlags::default()
    };
    for (flags, enabled) in [(disabled.clone(), false), (read, true), (disabled, false)] {
        let setup = chat_setup::PreparedSetup {
            tools: Some(flags),
            ..Default::default()
        };
        bounded(apply(
            &mut client,
            chat.id,
            &setup,
            false,
            ChatOrigin::Existing,
        ))
        .await
        .unwrap();
        let run = settings::turn(&mut client, &chat, "Reply with only OK.").await;
        let (mut stream, body) = request(&listener).await;
        let system = settings::system(&body);
        assert!(system.contains("Keep the answer short."));
        assert_eq!(
            system.contains("No tools are available for this request."),
            !enabled
        );
        assert_eq!(system.contains("using the available tools"), enabled);
        assert_eq!(system.contains("Report what you changed"), enabled);
        assert_eq!(
            body["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty()),
            enabled
        );
        goals::say(&mut stream, "OK").await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
    }
    drop(client);
    daemon.stop().await;
}

/// `--models` gives a chat without history its scope, the levels its
/// patterns gave, and the scoped model it starts on, which a turn then
/// uses; a chat with history gets the scope and keeps its model.
#[tokio::test]
async fn a_model_scope_starts_a_new_chat_and_leaves_a_used_chat_on_its_model() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(config(endpoint))).await;
    let scoped = |patterns: &[&str]| ChatSetup {
        models: ModelRequest {
            scope: Some(
                patterns
                    .iter()
                    .map(|pattern| (*pattern).to_owned())
                    .collect(),
            ),
            ..ModelRequest::default()
        },
        ..ChatSetup::default()
    };
    let (prepared, diagnostics) = bounded(chat_setup::prepare(
        &mut client,
        &scoped(&["alt*", "primary:low", "nomatch*"]),
    ))
    .await
    .unwrap();
    assert_eq!(
        diagnostics,
        [Diagnostic::warning("No models match pattern \"nomatch*\"")]
    );

    let chat = fixture.session(&mut client).await;
    let before = models(&mut client, chat.id).await;
    bounded(apply(
        &mut client,
        chat.id,
        &prepared,
        true,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    let applied = models(&mut client, chat.id).await;
    // The scope, its levels, and the daemon's default model, which the
    // scope holds, with its level, are one revision.
    assert_eq!(
        applied.preferences.revision,
        before.preferences.revision + 1
    );
    assert_eq!(
        applied.preferences.scoped_models,
        ["alternate".to_owned(), "primary".to_owned()]
    );
    assert_eq!(
        applied.preferences.scoped_thinking,
        [("primary".to_owned(), ThinkingLevel::Low)].into()
    );
    assert_eq!(applied.preferences.model.as_deref(), Some("primary"));
    assert_eq!(applied.display.thinking, "low");

    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&chat, 0))),
        )
        .await,
    );
    let (mut stream, payload) = request(&listener).await;
    assert_eq!(payload["model"], "primary");
    assert_eq!(payload["reasoning_effort"], "low");
    reply(
        &mut stream,
        &(delta(json!({"content":"Scoped."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, receipt_run(&receipt).id)
            .await
            .state,
        RunState::Completed
    );

    // With history, a scope that starts elsewhere changes only the scope.
    let (other, _) = bounded(chat_setup::prepare(
        &mut client,
        &scoped(&["alternate:xhigh"]),
    ))
    .await
    .unwrap();
    bounded(apply(
        &mut client,
        chat.id,
        &other,
        false,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    let rescoped = models(&mut client, chat.id).await;
    assert_eq!(rescoped.preferences.scoped_models, ["alternate".to_owned()]);
    assert_eq!(
        rescoped.preferences.scoped_thinking,
        [("alternate".to_owned(), ThinkingLevel::Xhigh)].into()
    );
    assert_eq!(
        (
            rescoped.display.model.as_str(),
            rescoped.display.thinking.as_str()
        ),
        ("primary", "low")
    );

    // An empty value clears the scope and its levels, so the chat cycles
    // every model, and keeps the chat's model and level.
    let (cleared, diagnostics) = bounded(chat_setup::prepare(&mut client, &scoped(&[])))
        .await
        .unwrap();
    assert!(diagnostics.is_empty());
    bounded(apply(
        &mut client,
        chat.id,
        &cleared,
        false,
        ChatOrigin::Existing,
    ))
    .await
    .unwrap();
    let unscoped = models(&mut client, chat.id).await;
    assert!(unscoped.preferences.scoped_models.is_empty());
    assert!(unscoped.preferences.scoped_thinking.is_empty());
    assert_eq!(
        unscoped.preferences.revision,
        rescoped.preferences.revision + 1
    );
    assert_eq!(
        (
            unscoped.display.model.as_str(),
            unscoped.display.thinking.as_str()
        ),
        ("primary", "low")
    );
    drop(client);
    daemon.stop().await;
}

/// `--models primary:high,alternate` and then the requests Ctrl+P sends:
/// the chat starts on `primary` at `high`, `alternate`, which the scope
/// gives no level, keeps the chat's level, and returning to `primary`
/// restores `high` after the level changed on `alternate`.
#[tokio::test]
async fn ctrl_p_requests_keep_the_chat_level_and_restore_a_scoped_one() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(config(endpoint))).await;
    let setup = ChatSetup {
        models: ModelRequest {
            scope: Some(vec!["primary:high".into(), "alternate".into()]),
            ..ModelRequest::default()
        },
        ..ChatSetup::default()
    };
    let (prepared, diagnostics) = bounded(chat_setup::prepare(&mut client, &setup))
        .await
        .unwrap();
    assert!(diagnostics.is_empty());
    let chat = fixture.session(&mut client).await;
    bounded(apply(
        &mut client,
        chat.id,
        &prepared,
        true,
        ChatOrigin::Created,
    ))
    .await
    .unwrap();
    let started = models(&mut client, chat.id).await;
    let shown =
        |state: &ChatModelState| (state.display.model.clone(), state.display.thinking.clone());
    assert_eq!(shown(&started), ("primary".into(), "high".into()));

    let mut state = started;
    for (change, expected) in [
        (
            ChatModelChange::Model("alternate".into()),
            ("alternate", "high"),
        ),
        (
            ChatModelChange::Thinking(ReasoningLevel::Low),
            ("alternate", "low"),
        ),
        (
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("primary".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]),
            ("primary", "high"),
        ),
    ] {
        let ServerResult::ChatModels(next) = ask(
            &mut client,
            ClientAction::SetChatModels(ChatModelUpdate {
                session_id: chat.id,
                expected_revision: state.preferences.revision,
                change,
            }),
        )
        .await
        else {
            panic!("expected updated chat model settings");
        };
        assert_eq!(next.preferences.revision, state.preferences.revision + 1);
        assert_eq!(shown(&next), (expected.0.into(), expected.1.into()));
        // The scope and its level stay as `--models` saved them.
        assert_eq!(
            next.preferences.scoped_models,
            ["primary".to_owned(), "alternate".to_owned()]
        );
        assert_eq!(
            next.preferences.scoped_thinking,
            [("primary".to_owned(), ReasoningLevel::High.into())].into()
        );
        state = next;
    }
    drop(client);
    daemon.stop().await;
}
