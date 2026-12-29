use super::*;
use quip_runtime::{
    capacity::{CapacityReceipt, CapacityTarget, write_receipt},
    settings::{AuthReference, CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings},
};
use std::collections::BTreeMap;

pub(super) async fn state(client: &mut Client, session_id: SessionId) -> ChatModelState {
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

pub(super) async fn change(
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

async fn catalog(client: &mut Client) -> ChatModelCatalog {
    let ServerResult::ChatModelCatalog(catalog) = ask(client, ClientAction::ListChatModels).await
    else {
        panic!("expected the chat model catalog");
    };
    catalog
}

fn two_models(endpoint: String) -> quip_runtime::ExecutionConfig {
    Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint,
            model: "primary".into(),
            additional_models: vec!["alternate".into()],
            context_tokens: 200_000,
            output_tokens: 32_768,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    }
    .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
    .unwrap()
    .unwrap()
}

/// What `quip --list-models` shows when no daemon answers: the catalog a
/// daemon started from the same settings lists, after the same capacity
/// receipt, without resolving the endpoint's credential.
#[tokio::test]
async fn settings_give_the_catalog_their_daemon_lists_without_a_credential() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let settings = |auth| Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: endpoint.clone(),
            model: "primary".into(),
            additional_models: vec!["alternate".into()],
            context_tokens: 200_000,
            output_tokens: 32_768,
            auth,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    };
    let unresolved = settings(Some(AuthReference::Environment {
        name: "QUIP_FIXTURE_UNSET_CREDENTIAL".into(),
    }));
    let configured = settings(None);
    for receipt in [None, Some(50_000)] {
        if let Some(tokens) = receipt {
            let target = CapacityTarget::for_settings(&configured, &fixture.paths.state).unwrap();
            write_receipt(
                &fixture.paths.state,
                &CapacityReceipt::new(target.profile, tokens, 1_796_774_400_000, "fixture probe"),
            )
            .unwrap();
        }
        let config = configured
            .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
            .unwrap()
            .unwrap();
        let (daemon, mut client) = fixture.start_config(Some(config)).await;
        let listed = catalog(&mut client).await;
        daemon.stop().await;
        assert_eq!(listed.models[0].context_tokens, receipt.unwrap_or(200_000));
        for settings in [&configured, &unresolved] {
            assert_eq!(settings.chat_model_catalog(&fixture.paths).unwrap(), listed);
        }
    }
    // The daemon itself needs the credential.
    assert!(
        unresolved
            .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
            .is_err()
    );
    assert_eq!(
        Settings::default()
            .chat_model_catalog(&fixture.paths)
            .unwrap(),
        ChatModelCatalog::default()
    );
}

#[tokio::test]
async fn the_catalog_lists_every_model_with_its_limits_and_the_default() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(two_models(endpoint))).await;
    let listed = catalog(&mut client).await;
    assert_eq!(listed.default_model.as_deref(), Some("primary"));
    let levels = vec![
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::High,
        ReasoningLevel::Xhigh,
    ];
    let model = |id: &str| ChatModel {
        id: id.into(),
        name: id.into(),
        provider: "OpenAI-compatible".into(),
        thinking_levels: levels.clone(),
        context_tokens: 200_000,
        // An eighth of the window, below the 32,768 the endpoint allows.
        output_tokens: 25_000,
        images: true,
        ..ChatModel::default()
    };
    assert_eq!(listed.models, [model("primary"), model("alternate")]);
    // A chat's own state carries the same models, and the catalog needs no
    // chat. There each local row also carries the chat's choices as its own
    // context (EP §6.4), with automatic sizing, the ceiling, as default.
    let session = fixture.session(&mut client).await;
    let chat = state(&mut client, session.id).await;
    let own = ModelContext {
        choices: chat.context_choices.clone(),
        default: chat.context_limit,
        reason: chat.context_reason.clone(),
    };
    assert_eq!(own.choices.last(), Some(&200_000));
    assert!(
        chat.models
            .iter()
            .all(|model| model.context == Some(own.clone()))
    );
    let rows: Vec<ChatModel> = chat
        .models
        .into_iter()
        .map(|model| ChatModel {
            context: None,
            ..model
        })
        .collect();
    assert_eq!(rows, listed.models);
    daemon.stop().await;

    // A daemon without an inference backend routes no models.
    let (daemon, mut client) = fixture.start_config(None).await;
    assert_eq!(catalog(&mut client).await, ChatModelCatalog::default());
    daemon.stop().await;
}

#[tokio::test]
async fn a_model_and_thinking_batch_applies_as_one_revision_or_not_at_all() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(two_models(endpoint))).await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    let batch = change(
        &mut client,
        &initial,
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("alternate".into()),
            ChatModelChange::Thinking(ReasoningLevel::Off),
        ]),
    )
    .await;
    assert_eq!(batch.preferences.revision, initial.preferences.revision + 1);
    assert_eq!(
        (
            batch.display.model.as_str(),
            batch.display.thinking.as_str()
        ),
        ("alternate", "off")
    );
    let refused = client
        .request(update(
            &batch,
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("primary".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
                ChatModelChange::Model("unserved".into()),
            ]),
        ))
        .await;
    assert!(rejected(refused));
    assert_eq!(state(&mut client, session.id).await, batch);

    // At most MAX_CHAT_MODEL_BATCH changes, and never a nested batch.
    let thinking =
        |count| ChatModelChange::Batch(vec![ChatModelChange::Thinking(ReasoningLevel::Low); count]);
    assert!(rejected(
        client
            .request(update(&batch, thinking(MAX_CHAT_MODEL_BATCH + 1)))
            .await
    ));
    let full = change(&mut client, &batch, thinking(MAX_CHAT_MODEL_BATCH)).await;
    assert_eq!(full.preferences.revision, batch.preferences.revision + 1);
    assert_eq!(full.display.thinking, "low");
    daemon.stop().await;
}

#[tokio::test]
async fn scoped_thinking_levels_must_lie_in_the_resulting_scope() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(Some(two_models(endpoint))).await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    let levels = |pairs: &[(&str, ThinkingLevel)]| {
        ChatModelChange::ScopedThinking(
            pairs
                .iter()
                .map(|(id, level)| ((*id).to_owned(), *level))
                .collect(),
        )
    };
    let scope = |ids: &[&str]| ChatModelChange::Scope(ids.iter().map(|id| (*id).into()).collect());
    for refused in [
        // The default scope is empty, so no model can have a level.
        levels(&[("alternate", ThinkingLevel::Low)]),
        // The scope that results from the batch decides, whatever the order.
        ChatModelChange::Batch(vec![
            scope(&["primary"]),
            levels(&[("alternate", ThinkingLevel::Low)]),
        ]),
        ChatModelChange::Batch(vec![
            levels(&[("alternate", ThinkingLevel::Low)]),
            scope(&["primary"]),
        ]),
        // Only models the daemon routes.
        ChatModelChange::Batch(vec![
            scope(&["primary"]),
            levels(&[("unserved", ThinkingLevel::Low)]),
        ]),
    ] {
        assert!(rejected(client.request(update(&initial, refused)).await));
    }
    assert_eq!(state(&mut client, session.id).await, initial);

    // Thinking levels are stored as requested, including ones these models lack.
    let scoped = change(
        &mut client,
        &initial,
        ChatModelChange::Batch(vec![
            levels(&[
                ("alternate", ThinkingLevel::Max),
                ("primary", ThinkingLevel::Medium),
            ]),
            scope(&["alternate", "primary"]),
            ChatModelChange::Model("alternate".into()),
        ]),
    )
    .await;
    assert_eq!(
        scoped.preferences.revision,
        initial.preferences.revision + 1
    );
    assert_eq!(
        scoped.preferences.scoped_thinking,
        BTreeMap::from([
            ("alternate".into(), ThinkingLevel::Max),
            ("primary".into(), ThinkingLevel::Medium),
        ])
    );
    // Narrowing the scope drops the levels of the models it removes.
    let narrowed = change(&mut client, &scoped, scope(&["alternate"])).await;
    assert_eq!(
        narrowed.preferences.scoped_thinking,
        BTreeMap::from([("alternate".into(), ThinkingLevel::Max)])
    );
    daemon.stop().await;

    // The levels left are read back from the journal.
    let (daemon, mut client) = fixture
        .start_config(Some(two_models(listener().await.1)))
        .await;
    assert_eq!(state(&mut client, session.id).await, narrowed);
    // An empty map clears them, inside the current scope.
    let cleared = change(&mut client, &narrowed, levels(&[])).await;
    assert!(cleared.preferences.scoped_thinking.is_empty());
    daemon.stop().await;

    let (daemon, mut client) = fixture
        .start_config(Some(two_models(listener().await.1)))
        .await;
    assert_eq!(state(&mut client, session.id).await, cleared);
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

pub(super) fn context_config(endpoint: &str, context_tokens: u64) -> quip_runtime::ExecutionConfig {
    context_settings(endpoint, context_tokens)
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_context_edit_while_queued_reaches_the_first_unsent_request() {
    use super::permissions_live::{begin, say};

    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let config = context_config(&endpoint, 200_000);
    assert_eq!(config.inference_slots, 1);
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let busy = fixture.session(&mut client).await;
    let queued = fixture.session(&mut client).await;
    let initial = state(&mut client, queued.id).await;
    let busy_run = begin(&mut client, &busy).await;
    let (mut held, first) = request(&listener).await;
    assert_eq!(first["max_tokens"], 25_000);

    let run = begin(&mut client, &queued).await;
    // WaitingForModel starts before routing. The semaphore queue proves
    // this chat has already selected the old ceiling and cannot send yet.
    live::preview_matching(&mut client, run.id, None, |preview| {
        matches!(preview.wait, Some(TurnWait::Queued { .. }))
    })
    .await;
    let changed = change(
        &mut client,
        &initial,
        ChatModelChange::Context(Some(65_536)),
    )
    .await;
    assert_eq!(changed.display.context_tokens, 65_536);
    say(&mut held, "Slot released.").await;

    let (mut stream, payload) = request(&listener).await;
    assert_eq!(payload["max_tokens"], 8_192);
    say(&mut stream, "Complete.").await;
    for id in [busy_run.id, run.id] {
        assert_eq!(
            finished_run(&mut client, id).await.state,
            RunState::Completed
        );
    }
    daemon.stop().await;
}

async fn finish_turn(client: &mut Client, listener: &TcpListener, session: &Session) -> Value {
    finish_turn_with(client, listener, session, "Ceiling fixture.").await
}

pub(super) async fn finish_turn_with(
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
pub(super) async fn compact(
    client: &mut Client,
    listener: &TcpListener,
    session: &Session,
    summarizes: bool,
) -> Option<Value> {
    let summary = async {
        let (mut stream, payload) = request(listener).await;
        reply(
            &mut stream,
            &(delta(
                json!({"content":"Summary of the earlier turns."}),
                json!("stop"),
            ) + "data: [DONE]\n\n"),
        )
        .await;
        payload
    };
    compact_with(client, session, summarizes.then_some(summary)).await
}

/// Run `/compact` with `backend` answering the endpoint until the summary,
/// and return what it returns; without one, the daemon must find nothing to
/// compact.
pub(super) async fn compact_with<T>(
    client: &mut Client,
    session: &Session,
    backend: Option<impl std::future::Future<Output = T>>,
) -> Option<T> {
    let summarizes = backend.is_some();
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
    // The last turn can be visible as finished just before its executor
    // exits. Retry only an explicit refusal of this same setup request.
    let started = bounded(async {
        let mut delay = Duration::from_millis(5);
        loop {
            match client.request(action(CompactionAction::Start)).await {
                Ok(response) => return response,
                Err(RuntimeError::Remote(error))
                    if error.code == ErrorCode::Busy
                        && error.message == "active work prevents starting this summary" => {}
                Err(error) => panic!("starting compaction failed: {error}"),
            }
            sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(100));
        }
    })
    .await;
    assert!(
        matches!(started, ServerResult::Compaction(CompactionStatus::Running)),
        "{started:?}"
    );
    let payload = match backend {
        Some(backend) => Some(backend.await),
        None => None,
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
async fn context_changes_reach_the_next_tool_follow_up_in_the_same_run() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture
        .start_config(Some(context_config(&endpoint, 200_000)))
        .await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    let mut selected = change(
        &mut client,
        &initial,
        ChatModelChange::Thinking(ReasoningLevel::Xhigh),
    )
    .await;
    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    );
    let run = receipt_run(&receipt);
    let (mut stream, mut payload) = request(&listener).await;
    assert_eq!(payload["max_tokens"], 25_000);
    assert_eq!(payload["reasoning_effort"], "xhigh");

    // Save while the endpoint is holding the previous request open. The
    // output budget on the wire distinguishes the two context ceilings.
    for (requested, ceiling, output, proof) in [
        (Some(65_536), 65_536, 8_192, "first result"),
        (None, 200_000, 25_000, "second result"),
    ] {
        selected = change(&mut client, &selected, ChatModelChange::Context(requested)).await;
        assert_eq!(selected.display.context_tokens, ceiling);
        fs::write(fixture.cwd.join("values.txt"), proof).unwrap();
        reply(
            &mut stream,
            &tool("fixture-read", "read", json!({"path":"values.txt"})),
        )
        .await;
        (stream, payload) = request(&listener).await;
        assert_eq!(payload["max_tokens"], output);
        assert_eq!(payload["model"], "primary");
        assert_eq!(payload["reasoning_effort"], "xhigh");
        assert!(
            payload["messages"].as_array().unwrap().iter().any(|item| {
                item["role"] == "tool" && item["content"].to_string().contains(proof)
            })
        );
        let active = get_run(&mut client, run.id).await;
        assert_eq!(active.state, RunState::Running);
        assert_eq!(active.epoch, run.epoch);
    }
    reply(
        &mut stream,
        &(delta(json!({"content":"Complete."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .all(|tool| tool.state == ToolState::Settled && tool.result_node_id.is_some())
    );
    daemon.stop().await;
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
    let target =
        CapacityTarget::for_settings(&context_settings(&endpoint, 100_000), &fixture.paths.state)
            .unwrap();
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
    // The catalog reports the measured ceiling, not the configured one.
    assert_eq!(catalog(&mut client).await.models[0].context_tokens, 50_000);
    assert_eq!(measured.models[0].context_tokens, 50_000);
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
    // About 8,000 estimated tokens of project instructions. With Quip's own
    // prompt and tools they no longer fit below a 16K ceiling's trigger.
    std::fs::write(
        fixture.cwd.join("AGENTS.md"),
        "Follow this project rule. ".repeat(770),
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
    assert!(reason.contains(advice), "{reason}");
    // Without a tokenizer endpoint the costs are estimates, and the reason
    // says how to have them counted.
    assert!(reason.ends_with("Quip counts them exactly"), "{reason}");
    daemon.stop().await;
}

#[tokio::test]
async fn launch_prompt_costs_apply_to_the_root_picker_and_turn_only() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut ordinary) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut ordinary).await;
    let mut paths = fixture.paths.clone();
    paths.launch = LaunchResources {
        append_system_prompt: "Follow the house style. ".repeat(2_600),
        ..Default::default()
    }
    .into();
    let mut selected = bounded(Client::connect(&paths)).await.unwrap();
    let (plain, large) = tokio::join!(state(&mut ordinary, root.id), state(&mut selected, root.id));
    assert_eq!(plain.context_choices, [16_384, 32_768, 65_536]);
    assert_eq!(large.context_choices, [65_536]);
    assert!(rejected(
        selected
            .request(update(&large, ChatModelChange::Context(Some(32_768))))
            .await
    ));
    let child = command(
        ask(
            &mut selected,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: Some(root.id),
                cwd: root.cwd.clone(),
                name: "child".into(),
                environment: root.environment,
                tools: None,
            }))),
        )
        .await,
    );
    let CommandResult::Session(child) = child.result else {
        panic!("expected the child chat");
    };
    let child = state(&mut selected, child.id).await;
    assert_eq!(child.context_choices, plain.context_choices);
    let first = finish_turn(&mut selected, &listener, &root).await;
    assert!(
        first["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Follow the house style.")
    );
    let reopened = state(&mut ordinary, root.id).await;
    assert_eq!(reopened.context_choices, plain.context_choices);
    daemon.stop().await;
}

#[tokio::test]
async fn a_launch_prompt_is_reconciled_after_manual_compaction() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut ordinary) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut ordinary).await;
    let mut paths = fixture.paths.clone();
    paths.launch = LaunchResources {
        system_prompt: Some("selected-base".into()),
        append_system_prompt: "selected-append".into(),
        ..Default::default()
    }
    .into();
    let mut selected = bounded(Client::connect(&paths)).await.unwrap();
    let padding = "older-turn-padding|".repeat(480);
    finish_turn_with(&mut selected, &listener, &root, &padding).await;
    finish_turn(&mut selected, &listener, &root).await;
    compact(&mut selected, &listener, &root, true)
        .await
        .unwrap();
    for (client, expected) in [(&mut selected, 1), (&mut ordinary, 0)] {
        let payload = finish_turn(client, &listener, &root).await;
        let system = payload["messages"][0]["content"].as_str().unwrap();
        assert_eq!(system.matches("selected-base").count(), expected);
        assert_eq!(system.matches("selected-append").count(), expected);
        assert!(system.contains("Instructions and data"));
    }
    daemon.stop().await;
}
