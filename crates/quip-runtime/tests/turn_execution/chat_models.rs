use super::*;
use quip_runtime::{
    capacity::{CapacityReceipt, CapacityTarget, write_receipt},
    settings::{CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings},
};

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
    assert_eq!(initial.default_thinking, Some(ReasoningLevel::High));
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

fn context_settings(endpoint: &str, context_tokens: u64) -> Settings {
    Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: endpoint.into(),
            model: "primary".into(),
            context_tokens,
            output_tokens: 32_768,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    }
}

fn context_config(endpoint: &str, context_tokens: u64) -> quip_runtime::ExecutionConfig {
    context_settings(endpoint, context_tokens)
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap()
}

async fn finish_turn(client: &mut Client, listener: &TcpListener, session: &Session) -> Value {
    finish_turn_with(client, listener, session, "Ceiling fixture.").await
}

async fn finish_turn_with(
    client: &mut Client,
    listener: &TcpListener,
    session: &Session,
    answer: &str,
) -> Value {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the active branch");
    };
    let receipt = command(
        ask(
            client,
            ClientAction::StartTurn(Box::new(prompt(session, branch.context_revision))),
        )
        .await,
    );
    let (mut stream, payload) = request(listener).await;
    reply(
        &mut stream,
        &(delta(json!({ "content": answer }), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(client, receipt_run(&receipt).id).await.state,
        RunState::Completed
    );
    payload
}

/// Run `/compact` and return the summary request the endpoint received, or
/// `None` when the daemon found nothing to compact.
async fn compact(
    client: &mut Client,
    listener: &TcpListener,
    session: &Session,
    summarizes: bool,
) -> Option<Value> {
    let ServerResult::Session(current) = ask(
        client,
        ClientAction::GetSession {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected the session");
    };
    let ServerResult::Branch(branch) = ask(
        client,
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
    let started = ask(client, action(CompactionAction::Start)).await;
    assert!(
        matches!(started, ServerResult::Compaction(CompactionStatus::Running)),
        "{started:?}"
    );
    let payload = if summarizes {
        let (mut stream, payload) = request(listener).await;
        reply(
            &mut stream,
            &(delta(
                json!({"content":"Summary of the earlier turns."}),
                json!("stop"),
            ) + "data: [DONE]\n\n"),
        )
        .await;
        Some(payload)
    } else {
        None
    };
    bounded(async {
        loop {
            match ask(client, action(CompactionAction::Inspect)).await {
                ServerResult::Compaction(CompactionStatus::Completed(_)) if summarizes => break,
                ServerResult::Compaction(CompactionStatus::NothingToCompact) if !summarizes => {
                    break;
                }
                ServerResult::Compaction(CompactionStatus::Running) => {
                    sleep(Duration::from_millis(5)).await;
                }
                other => panic!("unexpected compaction status: {other:?}"),
            }
        }
    })
    .await;
    payload
}

fn rejected(result: Result<ServerResult, RuntimeError>) -> bool {
    matches!(
        result,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        }))
    )
}

#[tokio::test]
async fn context_ceilings_are_validated_clamped_and_reach_the_request() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture
        .start_config(Some(context_config(&endpoint, 200_000)))
        .await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    assert_eq!(initial.context_limit, 200_000);
    // The configured limit is not a power of two but remains selectable.
    assert_eq!(
        initial.context_choices,
        [16_384, 32_768, 65_536, 131_072, 200_000]
    );
    assert_eq!(initial.display.context_tokens, 200_000);
    assert_eq!(
        initial.context_reason,
        "configured backend limit; not measured on this host"
    );
    assert_eq!(
        initial.context_hint,
        "Raising it requires a larger context_tokens in the backend settings."
    );
    // An endpoint Quip does not manage keeps its configured limit.
    assert!(!initial.context_conservative);
    for tokens in [8_192, 50_000, 262_144] {
        let result = client
            .request(update(&initial, ChatModelChange::Context(Some(tokens))))
            .await;
        assert!(rejected(result), "{tokens} must be rejected");
    }
    let automatic = change(
        &mut client,
        &initial,
        ChatModelChange::Context(Some(200_000)),
    )
    .await;
    assert_eq!(automatic.preferences.context_tokens, None);
    assert_eq!(automatic.preferences.revision, initial.preferences.revision);

    // Without a chat ceiling the request reserves output for the full window.
    let payload = finish_turn(&mut client, &listener, &session).await;
    assert_eq!(payload["max_tokens"], 25_000);

    let chosen = change(
        &mut client,
        &automatic,
        ChatModelChange::Context(Some(65_536)),
    )
    .await;
    assert_eq!(chosen.preferences.context_tokens, Some(65_536));
    assert_eq!(chosen.display.context_tokens, 65_536);
    let payload = finish_turn(&mut client, &listener, &session).await;
    assert_eq!(payload["max_tokens"], 8_192, "the chat ceiling must route");

    let reset = change(&mut client, &chosen, ChatModelChange::Context(None)).await;
    assert_eq!(reset.preferences.context_tokens, None);
    assert_eq!(reset.display.context_tokens, 200_000);

    // A batch applies as one revision, and any invalid element rejects all.
    let batch = change(
        &mut client,
        &reset,
        ChatModelChange::Batch(vec![
            ChatModelChange::Thinking(ReasoningLevel::Low),
            ChatModelChange::Context(Some(131_072)),
        ]),
    )
    .await;
    assert_eq!(batch.preferences.revision, reset.preferences.revision + 1);
    assert_eq!(
        (
            batch.display.thinking.as_str(),
            batch.display.context_tokens
        ),
        ("low", 131_072)
    );
    for invalid in [
        vec![
            ChatModelChange::Context(Some(32_768)),
            ChatModelChange::Model("unserved".into()),
        ],
        vec![ChatModelChange::Batch(vec![ChatModelChange::Context(None)])],
        Vec::new(),
    ] {
        let result = client
            .request(update(&batch, ChatModelChange::Batch(invalid)))
            .await;
        assert!(rejected(result));
    }
    assert_eq!(state(&mut client, session.id).await, batch);
    daemon.stop().await;

    // A smaller ceiling clamps the stored request without discarding it.
    let (daemon, mut client) = fixture
        .start_config(Some(context_config(&endpoint, 100_000)))
        .await;
    let shrunk = state(&mut client, session.id).await;
    assert_eq!(shrunk.preferences.context_tokens, Some(131_072));
    assert_eq!(shrunk.display.context_tokens, 100_000);
    assert_eq!(shrunk.context_choices, [16_384, 32_768, 65_536, 100_000]);
    let payload = finish_turn(&mut client, &listener, &session).await;
    assert_eq!(payload["max_tokens"], 12_500);
    daemon.stop().await;

    // A matching capacity receipt lowers the ceiling at the next start.
    let target = CapacityTarget::for_settings(&context_settings(&endpoint, 100_000)).unwrap();
    write_receipt(
        &fixture.paths.state,
        &CapacityReceipt::new(target.profile, 50_000, 1_796_774_400_000, "fixture probe"),
    )
    .unwrap();
    let (daemon, mut client) = fixture
        .start_config(Some(context_config(&endpoint, 100_000)))
        .await;
    let measured = state(&mut client, session.id).await;
    assert_eq!(measured.context_limit, 50_000);
    assert_eq!(measured.context_choices, [16_384, 32_768, 50_000]);
    assert_eq!(measured.display.context_tokens, 50_000);
    assert_eq!(
        measured.context_reason,
        "measured on 2026-12-09; configured 100,000"
    );
    assert_eq!(
        measured.context_hint,
        "Raising it requires a new capacity measurement."
    );
    let payload = finish_turn(&mut client, &listener, &session).await;
    assert_eq!(payload["max_tokens"], 6_250);
    daemon.stop().await;
}

#[tokio::test]
async fn compact_keeps_recent_messages_within_the_chat_ceiling() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture
        .start_config(Some(context_config(&endpoint, 200_000)))
        .await;
    // About 10K estimated tokens: inside the 12,500 recent tokens a 200K
    // window keeps, so there is nothing to compact, but beyond the 4,096 a
    // 64K ceiling keeps.
    let padding = "older-turn-padding|".repeat(480);
    for ceiling in [None, Some(65_536)] {
        let session = fixture.session(&mut client).await;
        if ceiling.is_some() {
            let initial = state(&mut client, session.id).await;
            change(&mut client, &initial, ChatModelChange::Context(ceiling)).await;
        }
        finish_turn_with(&mut client, &listener, &session, &padding).await;
        finish_turn_with(&mut client, &listener, &session, "newest-turn-marker").await;
        let summary = compact(&mut client, &listener, &session, ceiling.is_some()).await;
        if let Some(summary) = summary {
            // The chat's policy keeps only the newest turn verbatim.
            let summary = summary.to_string();
            assert!(summary.contains("older-turn-padding|"));
            assert!(!summary.contains("newest-turn-marker"), "{summary}");
        }
    }
    daemon.stop().await;
}

#[tokio::test]
async fn a_ceiling_too_small_for_project_instructions_names_a_larger_choice() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    // About 6,750 estimated tokens of project instructions. With Quip's own
    // prompt and tools they no longer fit below a 16K ceiling's trigger.
    std::fs::write(
        fixture.cwd.join("AGENTS.md"),
        "Follow this project rule. ".repeat(240),
    )
    .unwrap();
    let (daemon, mut client) = fixture
        .start_config(Some(context_config(&endpoint, 200_000)))
        .await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    assert_eq!(initial.context_choices.first(), Some(&16_384));
    finish_turn_with(
        &mut client,
        &listener,
        &session,
        &"earlier-answer|".repeat(120),
    )
    .await;
    change(
        &mut client,
        &initial,
        ChatModelChange::Context(Some(16_384)),
    )
    .await;
    let advice = "choose 32768 tokens or more in /model";

    // /compact cannot make room: it says so before sending any request.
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
    ask(
        &mut client,
        ClientAction::Compact(Box::new(CompactionAction::Start(compaction.clone()))),
    )
    .await;
    let failure = bounded(async {
        loop {
            match ask(
                &mut client,
                ClientAction::Compact(Box::new(CompactionAction::Inspect(compaction.clone()))),
            )
            .await
            {
                ServerResult::Compaction(CompactionStatus::Running) => {
                    sleep(Duration::from_millis(5)).await;
                }
                ServerResult::Compaction(CompactionStatus::Failed(message)) => break message,
                other => panic!("unexpected compaction status: {other:?}"),
            }
        }
    })
    .await;
    assert!(failure.contains(advice), "{failure}");

    // The next turn stops before compacting or calling the model.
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
    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, branch.context_revision))),
        )
        .await,
    );
    let run = finished_run(&mut client, receipt_run(&receipt).id).await;
    assert_eq!(run.state, RunState::Blocked);
    let reason = run.reason.unwrap_or_default();
    assert!(
        reason.starts_with("the chat's 16384-token context ceiling cannot hold"),
        "{reason}"
    );
    assert!(reason.ends_with(advice), "{reason}");
    daemon.stop().await;
}
