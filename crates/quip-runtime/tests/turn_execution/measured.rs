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
