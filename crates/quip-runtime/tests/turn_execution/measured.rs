//! A system prompt large enough to count, on a backend whose tokenizer
//! counts it.

use super::chat_models::{compact, compact_with, state};
use super::settings::turn;
use super::*;
use quip_agent::compaction::SYSTEM_COUNT_USER_MESSAGE;
use quip_models::EndpointConfig;
use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsStore};

/// What the backend's tokenizer says the system prompt and tools take.
const SYSTEM_TOKENS: u64 = 20_000;

/// What the tokenizer says Quip's own prompt and tools take, with no custom
/// prompt.
const SMALL_SYSTEM_TOKENS: u64 = 3_000;

/// About 65,500 estimated tokens, close to the most a saved custom prompt
/// holds: the estimate charges each ASCII digit a token. With Quip's own
/// prompt and tools it is above the 65,536-token window, so only a count
/// can fit a smaller ceiling.
fn custom_prompt() -> String {
    "0123456789".repeat(6_553)
}

/// A daemon over `listener` with a 65,536-token window, a 4,096-token
/// output limit and a tokenizer at `/tokenize`, started from saved settings
/// with `custom` as the custom prompt and skills off.
async fn counting_daemon(
    fixture: &Fixture,
    listener: &TcpListener,
    custom: &str,
) -> (Daemon, Client) {
    let address = listener.local_addr().unwrap();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let mut saved = Settings {
        system_prompt: custom.into(),
        ..Settings::default()
    };
    saved.skills.enabled = false;
    let startup = store.initialize(saved).unwrap();
    let endpoint = EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))
        .unwrap()
        .with_tokenizer_endpoint(&format!("http://{address}/tokenize"))
        .unwrap();
    let mut config = ExecutionConfig::qwen_with_endpoint(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.custom_system_prompt = startup.settings.system_prompt.as_str().into();
    config.skill_settings = startup.settings.skills.skill_settings();
    fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store,
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await
}

#[derive(Debug, PartialEq)]
enum Sent {
    /// A count of the system prompt and tools alone.
    SystemCount,
    /// A count of a whole request.
    Count,
    Generation,
}

/// Whether `body` counts the system prompt and tools alone: the system
/// message beside the one-space user message a count of them sends.
fn counts_system(body: &Value) -> bool {
    let messages = body["messages"].as_array().unwrap();
    let user = &messages.last().unwrap()["content"];
    let text = user.as_str().or_else(|| user[0]["text"].as_str());
    messages.len() == 2 && text == Some(SYSTEM_COUNT_USER_MESSAGE)
}

/// Answer the backend's requests until one generation finishes with
/// `answer`. The system prompt and tools count as [`SYSTEM_TOKENS`], and in
/// a whole request each message after the system message adds 100.
async fn serve(listener: &TcpListener, answer: &str) -> Vec<Sent> {
    let mut sent = Vec::new();
    loop {
        let (mut stream, body) = request(listener).await;
        if body.get("add_generation_prompt").is_none() {
            reply(
                &mut stream,
                &(delta(json!({ "content": answer }), json!("stop")) + "data: [DONE]\n\n"),
            )
            .await;
            sent.push(Sent::Generation);
            return sent;
        }
        if counts_system(&body) {
            count(&mut stream, SYSTEM_TOKENS).await;
            sent.push(Sent::SystemCount);
            continue;
        }
        let messages = body["messages"].as_array().unwrap().len() as u64;
        count(&mut stream, SYSTEM_TOKENS + 100 * (messages - 1)).await;
        sent.push(Sent::Count);
    }
}

async fn count(stream: &mut TcpStream, tokens: u64) {
    let ids = vec!["1"; tokens as usize].join(",");
    let body = format!(r#"{{"count":{tokens},"tokens":[{ids}],"max_model_len":65536}}"#);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    bounded(stream.write_all(response.as_bytes()))
        .await
        .unwrap();
    bounded(stream.shutdown()).await.unwrap();
}

#[tokio::test]
async fn steering_while_counting_tokens_is_counted_before_the_first_generation() {
    let (listener, _) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = counting_daemon(&fixture, &listener, "Test instructions.").await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, "Review the project.").await;
    let question = "Which directory are you in?";
    let (mut pending, body) = request(&listener).await;
    assert!(body.get("add_generation_prompt").is_some() && !counts_system(&body));
    assert!(!body["messages"].to_string().contains(question));
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        question,
    )
    .await;
    count(&mut pending, SMALL_SYSTEM_TOKENS).await;
    for counting in [true, false] {
        let (mut stream, body) = memory::wire(&listener).await;
        assert_eq!(body.get("add_generation_prompt").is_some(), counting);
        let wire = body["messages"].to_string();
        assert_eq!(wire.matches(question).count(), 1);
        assert_eq!(
            wire.matches("The user spoke while you were working")
                .count(),
            1
        );
        if counting {
            count(&mut stream, SMALL_SYSTEM_TOKENS + 100).await;
        } else {
            agents::say(&mut stream, "The project directory.").await;
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// A first turn counts a large system prompt once. From then on the chat's
/// choices and budgets and the daemon's display use the count: a ceiling
/// the estimate ruled out becomes a choice, and later turns and `/compact`
/// send no count of their own.
#[tokio::test]
async fn a_counted_system_prompt_is_counted_once_and_shown_with_its_count() {
    let (listener, _) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = counting_daemon(&fixture, &listener, &custom_prompt()).await;
    let session = fixture.session(&mut client).await;
    let initial = state(&mut client, session.id).await;
    let view = initial.display.context_policy.unwrap();
    assert!(!view.fixed_counted);
    assert!(view.fixed_tokens.unwrap() > 65_536, "{view:?}");
    assert_eq!(initial.context_choices, [65_536]);

    // About 10,000 estimated tokens: more than a 65,536-token window keeps
    // verbatim, so `/compact` has something to summarize.
    let padding = "older-turn-padding|".repeat(480);
    let first = turn(&mut client, &session, "first").await;
    let sent = serve(&listener, &padding).await;
    assert_eq!(sent.first(), Some(&Sent::SystemCount), "{sent:?}");
    assert_eq!(sent.last(), Some(&Sent::Generation));
    assert_eq!(
        finished_run(&mut client, first.id).await.state,
        RunState::Completed
    );

    let counted = state(&mut client, session.id).await;
    let view = counted.display.context_policy.unwrap();
    assert_eq!(
        (view.fixed_tokens, view.fixed_counted),
        (Some(SYSTEM_TOKENS), true)
    );
    assert_eq!(counted.context_choices, [32_768, 65_536]);
    let ServerResult::DisplayProfile(Some(profile)) =
        ask(&mut client, ClientAction::GetDisplayProfile).await
    else {
        panic!("expected a display profile");
    };
    let view = profile.context_policy.unwrap();
    assert_eq!(
        (view.fixed_tokens, view.fixed_counted),
        (Some(SYSTEM_TOKENS), true)
    );

    let second = turn(&mut client, &session, "second").await;
    let sent = serve(&listener, "second-turn-answer").await;
    assert!(!sent.contains(&Sent::SystemCount), "{sent:?}");
    assert_eq!(
        finished_run(&mut client, second.id).await.state,
        RunState::Completed
    );

    // The estimate leaves no room for a summary below the trigger; the
    // count does, and the first request `/compact` sends is the summary.
    let summary = compact(&mut client, &listener, &session, true)
        .await
        .unwrap();
    assert!(summary.get("add_generation_prompt").is_none());
    assert!(summary.to_string().contains("older-turn-padding|"));
    drop(client);
    daemon.stop().await;
}

/// `/compact` counts the system prompt and tools before it plans, as a turn
/// does before it compacts, even when their estimate is small and fits, so
/// a large estimate error cannot build a checkpoint that does not fit. The
/// chat's display then shows the count.
#[tokio::test]
async fn compact_counts_a_small_system_prompt_before_it_summarizes() {
    let (listener, _) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = counting_daemon(&fixture, &listener, "").await;
    let session = fixture.session(&mut client).await;
    // As in the test above, the first answer is more than a 65,536-token
    // window keeps verbatim. Neither turn counts the small prompt.
    let padding = "older-turn-padding|".repeat(480);
    for answer in [padding.as_str(), "second-turn-answer"] {
        let run = turn(&mut client, &session, "next").await;
        let sent = serve(&listener, answer).await;
        assert!(!sent.contains(&Sent::SystemCount), "{sent:?}");
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
    }
    let backend = async {
        let (mut stream, body) = request(&listener).await;
        assert!(counts_system(&body), "{body}");
        count(&mut stream, SMALL_SYSTEM_TOKENS).await;
        let (mut stream, summary) = request(&listener).await;
        reply(
            &mut stream,
            &(delta(
                json!({"content":"Summary of the earlier turns."}),
                json!("stop"),
            ) + "data: [DONE]\n\n"),
        )
        .await;
        summary
    };
    let summary = compact_with(&mut client, &session, Some(backend))
        .await
        .unwrap();
    assert!(summary.get("add_generation_prompt").is_none());
    assert!(summary.to_string().contains("older-turn-padding|"));
    let view = state(&mut client, session.id)
        .await
        .display
        .context_policy
        .unwrap();
    assert_eq!(
        (view.fixed_tokens, view.fixed_counted),
        (Some(SMALL_SYSTEM_TOKENS), true)
    );
    drop(client);
    daemon.stop().await;
}

/// A matching tokenizer. The placeholder and all non-system framing take
/// 11 tokens, the prompt without skills adds 20, and the skills add 9.
#[tokio::test]
async fn inspect_prompt_counts_only_the_actual_system_message_and_its_advertised_skills() {
    let (listener, _) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = counting_daemon(&fixture, &listener, "inspect this").await;
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let saved = store.load().unwrap();
    let mut settings = saved.settings;
    settings.skills.enabled = true;
    settings.skills.builtin = false;
    let dir = fixture.cwd.join("test-skills");
    fs::create_dir_all(&dir).unwrap();
    for name in ["one", "two"] {
        let skill = dir.join(name);
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), format!("---\nname: {name}\ndescription: Test skill {name}\n---\nUnloaded instruction body\n")).unwrap();
    }
    settings.skills.additional_dirs = vec![dir.clone()];
    store.update(&saved.stamp, settings).unwrap();
    // Discovery needs a captured HOME even for additional_dirs.
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                ("HOME".into(), fixture.cwd.clone().into_os_string()),
                ("SHELL".into(), "/bin/sh".into()),
            ],
        )
        .await;
    let session_id = session.id;
    let inspect = ClientAction::InspectPrompt { session_id };
    assert!(matches!(
        client.request(inspect.clone()).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        }))
    ));
    ask(&mut client, ClientAction::BindSession { session_id }).await;
    let run = turn(&mut client, &session, "do not count this user history").await;
    let sent = loop {
        let (mut stream, body) = request(&listener).await;
        if body.get("add_generation_prompt").is_some() {
            count(&mut stream, 999).await;
        } else {
            let sent = super::settings::system(&body);
            reply(&mut stream, &super::settings::stop()).await;
            break sent;
        }
    };
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(sent.contains("inspect this"));
    assert!(sent.contains("Test skill one"));
    // Source changes after generation must not change what was sent.
    fs::remove_file(dir.join("one/SKILL.md")).unwrap();
    let tokenizer = async {
        for tokens in [11, 40, 31] {
            let (mut stream, body) = request(&listener).await;
            assert!(body.get("add_generation_prompt").is_some());
            assert!(body.get("tools").is_none_or(|tools| tools == &json!([])));
            assert!(!body.to_string().contains("do not count this user history"));
            if tokens == 11 {
                assert_eq!(body["messages"].as_array().unwrap().len(), 1);
            } else {
                assert!(counts_system(&body));
                let text = super::settings::system(&body);
                if tokens == 40 {
                    assert_eq!(text, sent);
                } else {
                    assert!(text.contains("inspect this"));
                    assert!(!text.contains("Test skill"));
                }
            }
            count(&mut stream, tokens).await;
        }
    };
    let (shown, ()) = tokio::join!(ask(&mut client, inspect), tokenizer);
    let ServerResult::PromptInspection(shown) = shown else {
        panic!("expected inspection");
    };
    assert_eq!(shown.prompt, sent);
    assert_eq!(shown.prompt_bytes, sent.len() as u64);
    assert_eq!(shown.tokens, Some(29));
    assert_eq!(shown.skill_tokens, Some(9));
    assert_eq!(shown.skills, ["one", "two"]);
    assert_eq!(shown.model, "fixture-qwen");
    assert!(!shown.prompt.contains("Unloaded instruction body"));
    drop(client);
    daemon.stop().await;

    // After restart a saved projection remains available, even without
    // an engine. Its original tokenizer is no longer known.
    let (daemon, mut client) = fixture.start_config(None).await;
    ask(&mut client, ClientAction::BindSession { session_id }).await;
    let ServerResult::PromptInspection(saved) =
        ask(&mut client, ClientAction::InspectPrompt { session_id }).await
    else {
        panic!("expected saved prompt");
    };
    assert_eq!(
        saved.source,
        "Reconstructed from this chat with the current build"
    );
    assert!(saved.prompt.contains("inspect this"));
    assert_eq!(saved.skills, ["one", "two"]);
    assert_eq!(saved.tokens, None);
    assert_eq!(saved.skill_tokens, None);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn inspect_prompt_requires_the_bound_chat_and_never_estimates() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut owner) = fixture.start(&endpoint).await;
    let durable = fixture.session(&mut owner).await;
    let CommandResult::Session(private) =
        command(ask(&mut owner, fixture.ephemeral_create()).await).result
    else {
        panic!("expected private chat");
    };
    let run = turn(&mut owner, &private, "private user").await;
    let (mut stream, body) = request(&listener).await;
    let inspect = ClientAction::InspectPrompt {
        session_id: private.id,
    };
    let ServerResult::PromptInspection(shown) = ask(&mut owner, inspect.clone()).await else {
        panic!("expected inspection");
    };
    assert_eq!(shown.prompt, super::settings::system(&body));
    assert_eq!(shown.tokens, None);
    assert_eq!(shown.skill_tokens, None);
    assert!(!shown.token_note.is_empty());
    let mut other = Client::connect(&fixture.paths).await.unwrap();
    ask(
        &mut other,
        ClientAction::BindSession {
            session_id: durable.id,
        },
    )
    .await;
    for (client, action) in [
        (&mut other, inspect),
        (
            &mut owner,
            ClientAction::InspectPrompt {
                session_id: durable.id,
            },
        ),
    ] {
        assert!(matches!(
            client.request(action).await,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::InvalidRequest,
                ..
            }))
        ));
    }
    reply(&mut stream, &super::settings::stop()).await;
    assert_eq!(
        finished_run(&mut owner, run.id).await.state,
        RunState::Completed
    );
    drop(owner);
    drop(other);
    daemon.stop().await;
}

/// A near-threshold count sheds optional hints. Once even the bare
/// request needs compaction, the new handoff gets a fresh hint budget.
#[tokio::test]
async fn a_compaction_after_dropping_hints_restores_the_recovery_reminder() {
    use super::memory::wire;
    let (listener, _) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = counting_daemon(&fixture, &listener, "").await;
    let session = fixture.session(&mut client).await;
    let earlier = turn(&mut client, &session, "Inspect the project.").await;
    serve(&listener, &"older-turn-padding|".repeat(1400)).await;
    assert_eq!(
        finished_run(&mut client, earlier.id).await.state,
        RunState::Completed
    );

    let run = turn(&mut client, &session, "Write a plan.").await;
    let mut compacted = false;
    let mut counts = Vec::new();
    loop {
        let (mut stream, body) = wire(&listener).await;
        if body.get("add_generation_prompt").is_some() {
            if counts_system(&body) {
                count(&mut stream, SMALL_SYSTEM_TOKENS).await;
            } else if compacted {
                count(&mut stream, 4_000).await;
            } else {
                counts.push(body.to_string().contains("Quip chat memory file"));
                count(&mut stream, 49_153).await;
            }
        } else if settings::summarizes(&body) {
            assert!(!compacted);
            compacted = true;
            agents::say(&mut stream, "The plan remains pending.").await;
        } else {
            assert!(compacted);
            assert_eq!(counts, [true, false]);
            assert!(body.to_string().contains("This run since compaction"));
            agents::say(&mut stream, "Checking the plan.").await;
            break;
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}
