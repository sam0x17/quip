use super::*;
use quip_runtime::{
    SessionCreation,
    chat_setup::{self, ChatSetup, ModelChoice, ModelRequest},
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

fn setup(model: Option<&str>, thinking: Option<ThinkingLevel>, name: Option<&str>) -> ChatSetup {
    ChatSetup {
        models: ModelRequest {
            provider: None,
            model: model.map(Into::into),
            thinking,
        },
        name: name.map(Into::into),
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
        }
    );

    let first = fixture.session(&mut client).await;
    let second = fixture.session(&mut client).await;
    let before = models(&mut client, first.id).await;
    bounded(chat_setup::apply(&mut client, first.id, &prepared, true))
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
    bounded(chat_setup::apply(&mut client, first.id, &prepared, true))
        .await
        .unwrap();
    assert_eq!(models(&mut client, first.id).await, applied);
    assert_eq!(session(&mut client, first.id).await, renamed);

    bounded(chat_setup::apply(&mut client, second.id, &prepared, false))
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
    bounded(chat_setup::apply(&mut client, chat.id, &prepared, true))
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
