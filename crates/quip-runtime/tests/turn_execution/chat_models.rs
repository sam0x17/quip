use super::*;
use quip_runtime::settings::{CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings};

async fn state(client: &mut Client, session_id: SessionId) -> ChatModelState {
    let ServerResult::ChatModels(state) =
        ask(client, ClientAction::GetChatModels { session_id }).await
    else {
        panic!("expected chat model settings");
    };
    state
}

fn update(state: &ChatModelState, change: ChatModelChange) -> ClientAction {
    ClientAction::SetChatModels(ChatModelUpdate {
        session_id: state.session_id,
        expected_revision: state.preferences.revision,
        change,
    })
}

async fn change(
    client: &mut Client,
    before: &ChatModelState,
    change: ChatModelChange,
) -> ChatModelState {
    let ServerResult::ChatModels(state) = ask(client, update(before, change)).await else {
        panic!("expected updated chat model settings");
    };
    state
}

#[tokio::test]
async fn model_and_thinking_changes_reach_the_next_request_and_survive_daemon_restart() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint,
            model: "primary".into(),
            additional_models: vec!["alternate".into()],
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    };
    let config = settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap();
    let (daemon, mut client) = fixture.start_config(Some(config.clone())).await;
    let session = fixture.session(&mut client).await;
    let untreated = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    assert_eq!(initial.display.model, "primary");
    assert_eq!(initial.display.thinking, "high");
    assert_eq!(initial.models.len(), 2);

    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&receipt);
    let (mut stream, payload) = request(&listener).await;
    assert_eq!(payload["model"], "primary");
    assert_eq!(payload["reasoning_effort"], "high");

    let changed = change(
        &mut client,
        &initial,
        ChatModelChange::Model("alternate".into()),
    )
    .await;
    let changed = change(
        &mut client,
        &changed,
        ChatModelChange::Thinking(ReasoningLevel::Off),
    )
    .await;
    let wanted = change(
        &mut client,
        &changed,
        ChatModelChange::Scope(vec!["alternate".into()]),
    )
    .await;
    assert_eq!(wanted.display.model, "alternate");
    assert_eq!(wanted.display.thinking, "off");
    let stale = client
        .request(update(
            &initial,
            ChatModelChange::Thinking(ReasoningLevel::Low),
        ))
        .await;
    assert!(matches!(
        stale,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    let unserved = client
        .request(update(&wanted, ChatModelChange::Model("unserved".into())))
        .await;
    assert!(matches!(
        unserved,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        }))
    ));

    // The first request can finish with a tool. Its next request takes the
    // revised chat model and thinking only after the tool's durable receipt.
    fs::write(fixture.cwd.join("values.txt"), "sample proof").unwrap();
    reply(
        &mut stream,
        &tool("fixture-read", "read", json!({"path":"values.txt"})),
    )
    .await;
    let (mut stream, payload) = request(&listener).await;
    assert_eq!(payload["model"], "alternate");
    assert_eq!(payload["reasoning_effort"], "off");
    assert_eq!(payload["temperature"], 0.7);
    assert!(payload["messages"].as_array().unwrap().iter().any(|item| {
        item["role"] == "tool" && item["content"].to_string().contains("sample proof")
    }));
    reply(
        &mut stream,
        &(delta(json!({"content":"Fixture complete."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        state(&mut client, untreated.id).await.display.model,
        "primary"
    );
    assert_eq!(
        state(&mut client, untreated.id).await.display.thinking,
        "high"
    );
    daemon.stop().await;

    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let reopened = state(&mut client, session.id).await;
    assert_eq!(reopened, wanted);
    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&untreated, 0))),
        )
        .await,
    );
    let (mut stream, payload) = request(&listener).await;
    assert_eq!(payload["model"], "primary");
    assert_eq!(payload["reasoning_effort"], "high");
    reply(
        &mut stream,
        &(delta(
            json!({"content":"Independent chat complete."}),
            json!("stop"),
        ) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, receipt_run(&receipt).id)
            .await
            .state,
        RunState::Completed
    );
    daemon.stop().await;
}
