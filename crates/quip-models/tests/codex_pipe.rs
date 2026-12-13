//! The codex-pipe provider against `quip-fake-codex-appserver` (CP §4.2-§4.5,
//! §7, §8.1, §19.1): one model step on a fresh ephemeral thread, with the
//! `thread/start` golden, inject chunking and the item cap, held calls, and
//! the purity checks. `codex_pipe_sessions` covers session threads, cancel,
//! the watchdogs, the leases and the sweep.
//!
//! The golden lives in `tests/fixtures/external/codex_pipe/`; run with
//! `QUIP_UPDATE_GOLDENS=1` to rewrite it after an intended change.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_models::{
    AssistantPart, BlockKind, ErrorKind, FinishReason, ModelError, ModelEvent, ModelProvider,
    RequestMessage, ToolCall,
    wire::codex_pipe::{
        CHUNK_BYTES, CodexPipeSettings, ECHO_WAIT, INJECT_ENVELOPE_BYTES, ITEM_TOO_LARGE, LOGIN,
        LOGIN_MESSAGE, PURITY, PipeNotice, PureCatalog, SETTLE, foreign_name,
    },
};
use quip_types::{SealFamily, SealKind};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::Path, time::Instant};

#[tokio::test(flavor = "multi_thread")]
async fn a_text_step_streams_and_completes_on_one_connection() {
    let mut fake = Fake::start("text");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["Hello", " from Codex."]);
    assert_eq!(events.last(), Some(&ModelEvent::Finish(FinishReason::Stop)));
    let usage = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Usage(usage) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage");
    assert_eq!(usage.input, 120 - 64);
    assert_eq!(usage.cache_read, 64);
    assert_eq!(usage.output, 20);
    // One echo per scaffold item (the tools and the instructions) and per
    // injected item.
    assert_eq!(stream.echoes(), 3);
    assert!(stream.held_calls().is_empty());
    assert!(!stream.sampled_again());
    let thread = stream.thread_id().clone();
    let response = stream.into_result().unwrap();
    assert_eq!(response.text, "Hello from Codex.");
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert!(response.tool_calls.is_empty());
    assert!(matches!(
        response.parts.as_slice(),
        [AssistantPart::Text { text, item }]
            if text == "Hello from Codex."
                && item.as_ref().and_then(|item| item.id.as_deref()) == Some("msg_fake_1_0")
    ));

    // The request Codex would send: its scaffold, then the history Quip
    // injected, and nothing of Codex's own.
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(record["unsubscribes"], json!([thread.as_str()]));
    let requests = record["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    let input = requests[0]["input"].as_array().unwrap();
    assert_eq!(input.len(), 3, "{input:#?}");
    assert_eq!(input[0]["type"], "additional_tools");
    assert_eq!(input[0]["tools"][0]["name"], "quip");
    assert_eq!(input[1]["role"], "developer");
    assert_eq!(input_text(&input[1]), Some("You are Quip."));
    assert_eq!(input[2]["role"], "user");
    assert_eq!(input_text(&input[2]), Some("hi"));
    assert_eq!(
        requests[0]["tools"],
        json!([{"namespace": "quip", "name": "read"}])
    );
    assert_eq!(
        len(&record, "interrupts"),
        0,
        "a completed turn isn't interrupted"
    );

    // The next step reuses the connection, on a thread of its own.
    let mut again = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut again).await;
    assert_eq!(error, None);
    assert_ne!(again.thread_id(), &thread);
    drop(again);
    let record = fake.released(2).await;
    no_violations(&record);
    assert_eq!(record["connections"], 1);
    assert_eq!(record["threads_started"], 2);
    assert_eq!(frames(&record, "initialize").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_tool_calls_are_held_and_never_answered() {
    let mut fake = Fake::start("tool_calls");
    let provider = fake.provider(fake.settings(PROVIDER));
    let conversation = request(
        vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::user("Look up two things."),
        ],
        &["read", "write"],
    );
    let mut stream = provider.stream(conversation).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["Let me check."]);
    assert!(events.contains(&ModelEvent::Thinking("Two lookups.".into())));
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Finish(FinishReason::ToolCalls))
    );
    let held: Vec<&str> = stream
        .held_calls()
        .iter()
        .map(|call| call.call_id.as_str())
        .collect();
    assert_eq!(held, ["call_1_1", "call_1_2"]);
    assert_eq!(stream.foreign_calls(), 0);
    assert_eq!(stream.undeclared_calls(), 0);
    assert!(!stream.sampled_again());
    let turn = stream.turn_id().clone();
    let thread = stream.thread_id().clone();
    let response = stream.into_result().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    let calls: Vec<(&str, &str, &Value)> = response
        .tool_calls
        .iter()
        .map(|call: &ToolCall| (call.id.as_str(), call.name.as_str(), &call.arguments))
        .collect();
    assert_eq!(
        calls,
        [
            ("call_1_1", "read", &json!({"n": 1})),
            ("call_1_2", "write", &json!({"n": 2})),
        ]
    );

    // Releasing the thread interrupts the held turn and unsubscribes. Codex
    // settles the calls itself; Quip answered none, Codex executed none and
    // sampled nothing more.
    let record = fake
        .record_when(|record| {
            len(record, "interrupts") == 1
                && len(record, "unsubscribes") == 1
                && len(record, "loaded_threads") == 0
        })
        .await;
    no_violations(&record);
    assert_eq!(len(&record, "tool_requests"), 2);
    assert_eq!(record["tool_answers"], json!([]));
    assert_eq!(
        record["interrupts"],
        json!([{"thread": thread.as_str(), "turn": turn.as_str()}])
    );
    assert_eq!(len(&record, "requests"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn reasoning_deltas_stream_as_thinking_with_the_seal() {
    let mut fake = Fake::start("reasoning");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(events[0], ModelEvent::Boundary(BlockKind::Thinking));
    let thinking: String = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Thinking(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(thinking.starts_with("Thinking about it."), "{thinking:?}");
    assert!(thinking.ends_with("Deciding."), "{thinking:?}");
    let seal = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Seal(seal) => Some(seal.clone()),
            _ => None,
        })
        .expect("the reasoning's seal");
    assert_eq!(seal.family, SealFamily::OpenAiResponses);
    assert_eq!(seal.kind, SealKind::Encrypted);
    assert_eq!(seal.payload, "gAAAA-fake-sealed-1");
    assert_eq!(seal.endpoint, provider.endpoint_key().as_str());
    assert_eq!(seal.model, MODEL);
    assert_eq!(seal.item_id.as_deref(), Some("rs_fake_1"));
    assert_eq!(texts(&events), ["Done."]);
    let response = stream.into_result().unwrap();
    assert_eq!(response.text, "Done.");
    assert_eq!(response.thinking, thinking);
    assert!(matches!(
        response.parts.as_slice(),
        [
            AssistantPart::Thinking { seal: Some(_), .. },
            AssistantPart::Text { .. }
        ]
    ));
    no_violations(&fake.released(1).await);
}

/// `thread/start` with every control set: the §4.3 overrides, the pure
/// catalog, Quip's tools in the `quip` namespace, no environments, an
/// ephemeral thread in the neutral directory.
#[tokio::test(flavor = "multi_thread")]
async fn thread_start_carries_the_overrides_the_pure_catalog_and_quip_tools() {
    let mut fake = Fake::start("text");
    let source = json!({"models": [
        {"slug": MODEL, "context_window": 272000, "max_context_window": 272000,
         "auto_compact_token_limit": 240000, "tool_mode": "code_mode",
         "multi_agent_version": "v2", "experimental_supported_tools": ["shell"],
         "apply_patch_tool_type": "freeform",
         "truncation_policy": {"mode": "tokens", "limit": 10000}},
        {"slug": "gpt-unlisted", "context_window": 1},
    ]});
    let catalog = PureCatalog::build(source.to_string().as_bytes(), &[MODEL]).unwrap();
    let catalog = catalog.write(&fake.state().join("catalog")).unwrap();
    let catalog_path = catalog.path().to_owned();
    assert_eq!(
        std::fs::metadata(&catalog_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let mut settings = CodexPipeSettings::new(MODEL, PROVIDER, catalog);
    settings.effort = Some("low".into());
    settings.summary = Some("auto".into());
    settings.verbosity = Some("low".into());
    settings.disabled_mcp_servers = vec!["docs".into()];
    let provider = fake.provider(settings);
    let conversation = request(
        vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::user("hi"),
        ],
        &["read", "bash", "mcp__docs__search"],
    );
    let mut stream = provider.stream(conversation).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    drop(stream);
    let record = fake.released(1).await;
    no_violations(&record);

    let starts = frames(&record, "thread/start");
    assert_eq!(starts.len(), 1);
    let mut params = starts[0]["params"].clone();
    let neutral = std::fs::canonicalize(fake.state().join("neutral")).unwrap();
    assert_eq!(
        std::fs::canonicalize(params["cwd"].as_str().unwrap()).unwrap(),
        neutral
    );
    assert_eq!(
        std::fs::metadata(&neutral).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        params["config"]["model_catalog_json"],
        json!(catalog_path.to_str().unwrap())
    );
    params["cwd"] = json!("<NEUTRAL>");
    params["config"]["model_catalog_json"] = json!("<CATALOG>");
    golden("thread_start", &params);

    // The catalog Codex read is pure for the listed model only.
    let written: Value = serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
    let models = written["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["tool_mode"], "direct");
    assert_eq!(models[0]["context_window"], 10_000_000);
    // Nothing of the step reached the fake's CODEX_HOME but its socket link.
    let entries: Vec<String> = std::fs::read_dir(fake.home())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, ["app-server-control"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn built_in_providers_get_no_retry_overrides() {
    let mut fake = Fake::start("text");
    let provider = fake.provider(fake.settings("openai"));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    // Codex refuses any override of a built-in provider, so a step that
    // sent one would have failed at `thread/start`.
    assert_eq!(error, None);
    drop(stream);
    let record = fake.released(1).await;
    no_violations(&record);
    let config = frames(&record, "thread/start")[0]["params"]["config"].clone();
    let provider_keys: Vec<&String> = config
        .as_object()
        .unwrap()
        .keys()
        .filter(|key| key.starts_with("model_providers."))
        .collect();
    assert!(provider_keys.is_empty(), "{provider_keys:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn long_histories_are_injected_in_frames_under_eight_mib() {
    let mut fake = Fake::start("text");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut messages = vec![RequestMessage::system("You are Quip.")];
    let mut expected = Vec::new();
    // Seven items of 1.5 MiB: more than one frame holds.
    for index in 0..7 {
        let text = format!("{index:02} {}", "x".repeat(1536 * 1024));
        expected.push(text.clone());
        messages.push(RequestMessage::user(text));
        let answer = format!("answer {index}");
        expected.push(answer.clone());
        messages.push(RequestMessage::Assistant {
            parts: vec![AssistantPart::text(answer)],
        });
    }
    messages.push(RequestMessage::user("go"));
    expected.push("go".into());
    let mut stream = provider.stream(request(messages, &[])).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    drop(stream);
    let record = fake.released(1).await;
    no_violations(&record);

    let injected = record["inject_frames"].as_array().unwrap();
    assert!(injected.len() >= 2, "{injected:?}");
    let mut total = 0;
    for frame in injected {
        let bytes = frame["bytes"].as_u64().unwrap() as usize;
        assert!(bytes <= CHUNK_BYTES + INJECT_ENVELOPE_BYTES, "{bytes}");
        total += bytes;
    }
    assert!(total > CHUNK_BYTES, "{total}");
    let items: u64 = injected
        .iter()
        .map(|frame| frame["items"].as_u64().unwrap())
        .sum();
    assert_eq!(items as usize, expected.len());
    // Order and content survive the split: the request holds the history
    // after the scaffold (here only the instructions, with no tools).
    let input = record["requests"][0]["input"].as_array().unwrap();
    let history: Vec<&str> = input[1..]
        .iter()
        .map(|item| input_text(item).unwrap())
        .collect();
    assert_eq!(history, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_item_over_twelve_mib_fails_before_anything_reaches_codex() {
    let mut fake = Fake::start("text");
    let provider = fake.provider(fake.settings(PROVIDER));
    let secret = "SENTINEL-CONTENT-NOT-IN-ERRORS";
    let big = format!("{secret}{}", "y".repeat(13 * 1024 * 1024));
    let error = provider
        .stream(request(
            vec![
                RequestMessage::system("You are Quip."),
                RequestMessage::user(big),
            ],
            &["read"],
        ))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
    assert_eq!(error.provider_code.as_deref(), Some(ITEM_TOO_LARGE));
    assert!(error.message.contains("12 MiB"), "{}", error.message);
    assert!(!error.message.contains(secret));
    let record = fake.record();
    assert_eq!(record["connections"], 0);
    assert_eq!(len(&record, "frames"), 0);
}

/// The fake credentials the error scenarios put in Codex's text, as the
/// fake's `scenario::FAKE_SECRETS` lists them.
const FAKE_SECRETS: [&str; 5] = [
    "FAKE-SENTINEL-TOKEN-0123456789",
    "sk-FAKESENTINEL0123456789abcdef",
    "eyJhbGciOiJub25lIn0.eyJzdWIiOiJmYWtlIn0.ZmFrZS1zaWc",
    "FAKE-QUERY-SENTINEL-0123",
    "opaque-fake-gateway-token-0123",
];

fn assert_no_fake_secrets(error: &ModelError) {
    for secret in FAKE_SECRETS {
        assert!(!error.message.contains(secret), "{}", error.message);
    }
    assert!(!format!("{error:?}").contains("FAKE"), "{error:?}");
}

/// Codex's error for a failed upstream request quotes the response body
/// and the request URL; neither's credentials reach the step's error.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_error_reaches_quip_without_credentials() {
    let mut fake = Fake::start("upstream_unauthorized");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    let error = error.expect("the turn failed");
    // Codex tried its own refresh already: the user's login needs them.
    assert_eq!(error.kind, ErrorKind::Authentication);
    assert_eq!(error.provider_code.as_deref(), Some(LOGIN));
    assert_eq!(error.message, LOGIN_MESSAGE);
    assert_no_fake_secrets(&error);
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(len(&record, "requests"), 1);
}

/// A configuration error quotes the offending line of the user's
/// `config.toml`, which can be a token's; the line doesn't reach Quip.
#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_error_reaches_quip_without_the_quoted_line() {
    let mut fake = Fake::start("config_error");
    let provider = fake.provider(fake.settings(PROVIDER));
    let error = provider.stream(hello()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Backend);
    assert!(
        error
            .message
            .contains("failed to load configuration: TOML parse error at line 7"),
        "{}",
        error.message
    );
    assert_no_fake_secrets(&error);
    let record = fake.record();
    no_violations(&record);
    assert!(frames(&record, "turn/start").is_empty());
}

/// A model the pure catalog lacks would run on Codex's own catalog, with
/// its code mode, agent tools, truncation and compaction: nothing is sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_missing_from_the_pure_catalog_never_reaches_codex() {
    let mut fake = Fake::start("text");
    let source = json!({"models": [{"slug": "gpt-other"}]});
    let catalog = PureCatalog::build(source.to_string().as_bytes(), &[])
        .unwrap()
        .write(&fake.state().join("catalog"))
        .unwrap();
    let provider = fake.provider(CodexPipeSettings::new(MODEL, PROVIDER, catalog));
    let error = provider.stream(hello()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    let record = fake.record();
    assert_eq!(record["connections"], 0);
    assert_eq!(len(&record, "frames"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_start_answer_that_drifted_releases_the_thread() {
    let mut fake = Fake::start("thread_start_drift");
    let provider = fake.provider(fake.settings(PROVIDER));
    let error = provider.stream(hello()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    assert!(error.message.contains("sandbox"), "{}", error.message);
    let record = fake.released(1).await;
    no_violations(&record);
    assert!(frames(&record, "thread/inject_items").is_empty());
    assert!(frames(&record, "turn/start").is_empty());
}

/// An MCP server that reports starting for the thread before its turn,
/// and that the route's list didn't name, is turned off for the pipe's
/// threads, with a notice naming it, and the step runs on a second fresh
/// thread; the first never reached a turn (CP §12.1). A server the list
/// already named fails the step instead. The server reports starting right
/// after `thread/start`, or after the inject answer but before the echoes,
/// which the step waits for.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_server_starting_before_the_turn_is_turned_off_and_the_step_retried() {
    for (scenario, server) in [("mcp_startup_status", "docs"), ("mcp_startup_late", "late")] {
        let mut fake = Fake::start(scenario);
        let provider = fake.provider(fake.settings(PROVIDER));
        let mut stream = provider.stream(hello()).await.unwrap();
        let (events, error) = drain(&mut stream).await;
        assert_eq!(error, None, "{scenario}");
        assert_eq!(texts(&events), ["Hello", " from Codex."], "{scenario}");
        assert_eq!(
            provider.pipe().take_notices(),
            [PipeNotice::McpServerDisabled {
                name: server.into()
            }],
            "{scenario}"
        );
        assert!(provider.pipe().take_notices().is_empty(), "once");
        drop(stream);
        let record = fake.released(2).await;
        no_violations(&record);
        let starts = frames(&record, "thread/start");
        assert_eq!(starts.len(), 2, "{scenario}");
        let disabled = format!("mcp_servers.{server}.enabled");
        assert!(starts[0]["params"]["config"].get(&disabled).is_none());
        assert_eq!(starts[1]["params"]["config"][&disabled], false);
        assert_eq!(frames(&record, "turn/start").len(), 1, "{scenario}");
        assert_eq!(len(&record, "requests"), 1, "{scenario}");
    }
    // A server that starts although turned off fails the step after the one
    // retry, before any turn.
    let mut fake = Fake::start("mcp_startup_stubborn");
    let provider = fake.provider(fake.settings(PROVIDER));
    let error = provider.stream(hello()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    assert!(error.message.contains("MCP server"), "{}", error.message);
    let record = fake.released(2).await;
    no_violations(&record);
    assert_eq!(frames(&record, "thread/start").len(), 2);
    assert!(frames(&record, "turn/start").is_empty());
    assert!(record["requests"].as_array().unwrap().is_empty());
}

/// A server whose name holds any character Codex allows but the dot, such
/// as `@scope/docs`, is turned off by name like any other. One whose name
/// has a dot can't be: Codex splits a config key on every dot, so
/// `mcp_servers.my.server.enabled` would address another key. The step
/// fails as impure without retrying, nothing is turned off, and the
/// pipe's later threads start as before; a route that names such a server
/// leaves it out of the thread's config.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_server_a_thread_config_cant_address_fails_the_step_without_poisoning_the_pipe() {
    let mut fake = Fake::start("mcp_startup_scoped");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(
        provider.pipe().take_notices(),
        [PipeNotice::McpServerDisabled {
            name: "@scope/docs".into()
        }]
    );
    drop(stream);
    let record = fake.released(2).await;
    no_violations(&record);
    let starts = frames(&record, "thread/start");
    assert_eq!(
        starts[1]["params"]["config"]["mcp_servers.@scope/docs.enabled"],
        false
    );

    let mut fake = Fake::start("mcp_startup_dotted");
    let mut settings = fake.settings(PROVIDER);
    settings.disabled_mcp_servers = vec!["other.server".into(), "docs".into()];
    let provider = fake.provider(settings);
    let error = provider.stream(hello()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    assert!(
        error.message.contains("can't turn off"),
        "{}",
        error.message
    );
    assert!(provider.pipe().take_notices().is_empty());
    // The next step starts its thread as the first did, and runs.
    let mut stream = provider.stream(hello()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["Hello", " from Codex."]);
    drop(stream);
    let record = fake.released(2).await;
    no_violations(&record);
    let starts = frames(&record, "thread/start");
    assert_eq!(starts.len(), 2);
    for start in &starts {
        let disabled: Vec<&str> = start["params"]["config"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| key.starts_with("mcp_servers."))
            .map(String::as_str)
            .collect();
        assert_eq!(disabled, ["mcp_servers.docs.enabled"]);
    }
}

/// The limit of the pre-flight check: a server whose status arrives only
/// after `turn/start` fails the step as impure once the request has gone
/// out.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_server_starting_after_the_turn_fails_the_step_after_its_request() {
    let mut fake = Fake::start("mcp_startup_after_turn");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    let error = error.expect("the step failed");
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    assert!(stream.result().is_none());
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(len(&record, "requests"), 1);
}

/// Without the echoes, the thread can't be shown to hold what Quip
/// injected: the step fails as impure once [`ECHO_WAIT`] runs out, and no
/// turn starts (CP §8.2, §12.4).
#[tokio::test(flavor = "multi_thread")]
async fn missing_echoes_fail_the_step_before_the_turn() {
    let mut fake = Fake::start("no_echoes");
    let provider = fake.provider(fake.settings(PROVIDER));
    let started = Instant::now();
    let error = provider.stream(hello()).await.unwrap_err();
    assert!(started.elapsed() >= ECHO_WAIT, "{:?}", started.elapsed());
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    assert!(error.message.contains("echo"), "{}", error.message);
    let record = fake.released(1).await;
    no_violations(&record);
    assert!(frames(&record, "turn/start").is_empty());
}

/// The fake counts a call to a tool of Codex's own as executed by Codex,
/// so the zero counts above mean something. The pipe hands such a call to
/// Quip's loop under a name no Quip tool has.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_outside_quips_namespace_reaches_the_loop_as_unknown() {
    let mut fake = Fake::start("codex_tool");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(stream.foreign_calls(), 1);
    assert!(stream.held_calls().is_empty());
    let response = stream.into_result().unwrap();
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].name, foreign_name(None, "shell"));
    let record = fake.released(1).await;
    assert_eq!(record["codex_tool_executions"], 1);
    assert_eq!(record["violations"], json!([]));
    assert_eq!(len(&record, "tool_requests"), 0);
    // Codex samples again with the call's output; the step had already
    // ended, at the first response.
    assert_eq!(len(&record, "requests"), 2);
}

/// Codex answers a `quip` call to a tool Quip never declared itself, sends
/// no handle for it, and samples again at once. The step doesn't wait for a
/// handle: it ends as soon as the response completes, and the loop answers
/// the call as an unknown tool.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_an_undeclared_tool_ends_the_step_at_once() {
    let mut fake = Fake::start("undeclared_tool");
    let provider = fake.provider(fake.settings(PROVIDER));
    let started = Instant::now();
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(started.elapsed() < SETTLE, "{:?}", started.elapsed());
    assert_eq!(error, None);
    assert_eq!(stream.undeclared_calls(), 1);
    assert_eq!(stream.foreign_calls(), 0);
    assert!(stream.held_calls().is_empty());
    let response = stream.into_result().unwrap();
    let names: Vec<&str> = response
        .tool_calls
        .iter()
        .map(|call| call.name.as_str())
        .collect();
    assert_eq!(names, ["nope"]);
    let record = fake.released(1).await;
    assert_eq!(record["violations"], json!([]));
    assert_eq!(len(&record, "tool_requests"), 0);
    assert_eq!(record["tool_answers"], json!([]));
    // Codex's own follow-up went out before the release could stop it.
    let requests = record["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    let last = requests[1]["input"].as_array().unwrap().last().unwrap();
    assert_eq!(last["output"], "unsupported call: quip.nope");
}

/// With a declared call held, Codex waits for it after answering the
/// undeclared one itself; the step waits for the declared call's handle
/// only, and nothing more is sampled.
#[tokio::test(flavor = "multi_thread")]
async fn a_mixed_response_holds_only_the_declared_call() {
    let mut fake = Fake::start("mixed_undeclared_tool");
    let provider = fake.provider(fake.settings(PROVIDER));
    let started = Instant::now();
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(started.elapsed() < SETTLE, "{:?}", started.elapsed());
    assert_eq!(error, None);
    let held: Vec<&str> = stream
        .held_calls()
        .iter()
        .map(|call| call.call_id.as_str())
        .collect();
    assert_eq!(held, ["call_1_1"]);
    assert_eq!(stream.undeclared_calls(), 1);
    assert!(!stream.sampled_again());
    let response = stream.into_result().unwrap();
    let names: Vec<&str> = response
        .tool_calls
        .iter()
        .map(|call| call.name.as_str())
        .collect();
    assert_eq!(names, ["read", "nope"]);
    let record = fake
        .record_when(|record| len(record, "interrupts") == 1 && len(record, "loaded_threads") == 0)
        .await;
    assert_eq!(record["violations"], json!([]));
    assert_eq!(record["tool_answers"], json!([]));
    assert_eq!(len(&record, "requests"), 1);
}

/// A response that ends with `end_turn: false` makes Codex sample again
/// within the turn without asking Quip. The step ends at the first sign of
/// it, with the first response, and records it.
/// The same when the only sign is the follow-up's errors: the step still
/// succeeds with the first response.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_codex_makes_on_its_own_ends_the_step_and_is_recorded() {
    for scenario in ["follow_up", "follow_up_retry"] {
        let mut fake = Fake::start(scenario);
        let provider = fake.provider(fake.settings(PROVIDER));
        let started = Instant::now();
        let mut stream = provider.stream(hello()).await.unwrap();
        let (events, error) = drain(&mut stream).await;
        assert!(
            started.elapsed() < SETTLE,
            "{scenario}: {:?}",
            started.elapsed()
        );
        assert_eq!(error, None, "{scenario}");
        assert_eq!(texts(&events), ["First answer."], "{scenario}");
        assert!(stream.sampled_again(), "{scenario}");
        let response = stream.into_result().unwrap();
        assert_eq!(response.text, "First answer.");
        assert_eq!(response.finish_reason, FinishReason::Stop);
        let record = fake.released(1).await;
        no_violations(&record);
        assert_eq!(len(&record, "requests"), 2, "{scenario}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_provider_runs_a_pipe_step() {
    let mut fake = Fake::start("text");
    let provider = ModelProvider::from(fake.provider(fake.settings(PROVIDER)));
    assert_eq!(provider.model(), MODEL);
    assert!(!provider.supports_token_counting());
    let response = provider.complete(hello()).await.unwrap();
    assert_eq!(response.text, "Hello from Codex.");
    no_violations(&fake.released(1).await);
}

/// The fake's own checks, driven by hand with frames the pipe can't send:
/// a refreshing `account/read`, a method outside the allowlist, a
/// `thread/start` without the overrides or the pure catalog, a `jsonrpc`
/// field, an override of a built-in provider, and any path but `/`.
#[tokio::test(flavor = "multi_thread")]
async fn the_fake_flags_what_the_pipe_must_never_send() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let mut fake = Fake::start("text");
    let path = fake.socket().path().to_owned();
    let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    assert!(
        tokio_tungstenite::client_async("ws://localhost/daemon/shutdown", stream)
            .await
            .is_err(),
        "only `/` serves"
    );
    let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    let (mut socket, _) = tokio_tungstenite::client_async("ws://localhost/", stream)
        .await
        .unwrap();
    let cwd = fake.state();
    let frames = [
        json!({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "quip", "title": "Quip", "version": VERSION},
            "capabilities": {"experimentalApi": true}}}),
        json!({"id": 2, "method": "account/read", "params": {"refreshToken": true}}),
        json!({"id": 3, "method": "config/read", "params": {}}),
        json!({"id": 4, "method": "thread/start", "params": {
            "model": MODEL, "modelProvider": PROVIDER, "ephemeral": true,
            "approvalPolicy": "never", "sandbox": "read-only", "cwd": cwd,
            "baseInstructions": "", "developerInstructions": "", "environments": [],
            "experimentalRawEvents": true, "dynamicTools": [], "config": {}}}),
        json!({"id": 5, "jsonrpc": "2.0", "method": "modelProvider/list", "params": {}}),
        json!({"id": 6, "method": "thread/start", "params": {
            "model": MODEL, "modelProvider": "openai", "cwd": cwd,
            "config": {"model_providers.openai.request_max_retries": 0}}}),
    ];
    for frame in &frames {
        socket.send(Message::text(frame.to_string())).await.unwrap();
    }
    let mut answers = std::collections::HashMap::new();
    while answers.len() < frames.len() {
        let Some(Ok(Message::Text(text))) = socket.next().await else {
            panic!("the fake closed the connection");
        };
        let frame: Value = serde_json::from_str(text.as_str()).unwrap();
        if let Some(id) = frame["id"].as_i64() {
            answers.insert(id, frame);
        }
    }
    assert_eq!(answers[&3]["error"]["code"], -32601);
    assert_eq!(answers[&6]["error"]["code"], -32600);
    assert!(
        answers[&6]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reserved built-in provider")
    );
    let record = fake.record();
    let violations: Vec<&str> = record["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|violation| violation.as_str().unwrap())
        .collect();
    for expected in [
        r#"account/read params {"refreshToken":true}"#,
        "method config/read",
        "thread/start without serviceTier",
        "config without notify",
        "config without developer_instructions",
        "config without features.unbounded_connection_retries",
        "config without model_catalog_json",
        "retries left on for custom provider: request_max_retries",
        "a jsonrpc field",
    ] {
        assert!(
            violations.contains(&expected),
            "{expected}: {violations:#?}"
        );
    }
}

/// The pipe's provider code reaches the daemon only through the client's
/// closed method set: nothing under `src/wire/codex_pipe/` names another
/// method or endpoint, writes a frame of its own, or names Codex's
/// credential file (CP §15.2).
#[test]
fn the_pipe_provider_names_nothing_outside_the_client() {
    const FORBIDDEN: &[&str] = &[
        "/daemon",
        "getAuthStatus",
        "includeToken",
        "config/read",
        "config/value",
        "config/batchWrite",
        "account/login",
        "account/logout",
        "thread/resume",
        "thread/fork",
        "thread/compact",
        "thread/read",
        "auth.json",
        "\"method\"",
        "\"jsonrpc\"",
    ];
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/wire/codex_pipe");
    let mut scanned = 0;
    for entry in std::fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        let source = std::fs::read_to_string(&path).unwrap();
        for forbidden in FORBIDDEN {
            assert!(
                !source.contains(forbidden),
                "{} names {forbidden}",
                path.display()
            );
        }
        scanned += 1;
    }
    assert!(scanned >= 8, "{scanned}");
}
