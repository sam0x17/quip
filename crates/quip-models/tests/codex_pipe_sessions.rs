//! Session threads, cancel, the watchdogs, the leases and the sweep against
//! `quip-fake-codex-appserver` (CP §4.1, §5, §8.2, §8.3, §13, §14).
//!
//! A chat's steps continue one thread while its history only grows and
//! nothing else changes; a continued request equals, apart from ids, the
//! one a fresh thread would send for the same history. Anything else
//! releases the thread. Every live thread has a lease until it is released,
//! and the sweep releases what a crashed Quip left behind: the crash is a
//! real `SIGKILL` of a child process running this binary's `crash_child`.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_codex_pipe::{
    ConnectOptions, Connection, ServiceTier, ThreadConfig, ThreadStart, socket,
    tools::ToolNamespace,
};
use quip_models::{
    AssistantResponse, ErrorKind, FinishReason, ModelEvent, RequestMessage, TransientCause,
    wire::codex_pipe::{
        CodexPipeProvider, CodexPipeSettings, CodexPipeStream, PipeOptions, SweepReport, ThreadUse,
    },
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

/// Settings for a chat's session thread.
fn chat(fake: &Fake, key: &str) -> CodexPipeSettings {
    let mut settings = fake.settings(PROVIDER);
    settings.session = Some(key.into());
    settings
}

/// Runs a step to its end.
async fn step(
    provider: &CodexPipeProvider,
    messages: Vec<RequestMessage>,
    tools: &[&str],
) -> CodexPipeStream {
    let mut stream = provider.stream(request(messages, tools)).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    stream
}

/// The history after `response`, as Quip's loop builds it.
fn with_response(
    mut messages: Vec<RequestMessage>,
    response: &AssistantResponse,
) -> Vec<RequestMessage> {
    messages.push(RequestMessage::Assistant {
        parts: response.parts.clone(),
    });
    messages
}

fn tool_result(call_id: &str, content: &str) -> RequestMessage {
    RequestMessage::Tool {
        call_id: call_id.into(),
        content: content.into(),
        images: Vec::new(),
        image_frame: None,
    }
}

/// An item as the model sees it: without the ids, statuses, annotations
/// and null fields Codex adds or leaves out, and with a call's arguments as
/// JSON.
fn seen(item: &Value) -> Value {
    match item {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, value)| {
                    !matches!(key.as_str(), "id" | "status" | "annotations") && !value.is_null()
                })
                .map(|(key, value)| match (key.as_str(), value) {
                    ("arguments", Value::String(raw)) => (
                        key.clone(),
                        serde_json::from_str(raw).unwrap_or_else(|_| value.clone()),
                    ),
                    _ => (key.clone(), seen(value)),
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(seen).collect()),
        other => other.clone(),
    }
}

fn request_input(record: &Value, index: usize) -> Vec<Value> {
    record["requests"][index]["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(seen)
        .collect()
}

fn unsubscribed(record: &Value) -> Vec<&str> {
    record["unsubscribes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

fn interrupted(record: &Value) -> Vec<(&str, &str)> {
    record["interrupts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|interrupt| {
            (
                interrupt["thread"].as_str().unwrap(),
                interrupt["turn"].as_str().unwrap(),
            )
        })
        .collect()
}

fn loaded(record: &Value) -> Vec<&str> {
    record["loaded_threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

fn opening() -> Vec<RequestMessage> {
    vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("hi"),
    ]
}

/// A chat's steps continue its thread while the history only grows: the
/// new items are injected and a turn started, and the request equals,
/// apart from ids, the one a fresh thread sends for the same history. An
/// edit, or a change to the model's settings, the prompt or the tools,
/// releases the thread and starts a fresh one.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_continues_its_thread_only_while_the_history_grows() {
    let mut fake = Fake::start("text");
    let provider = fake.provider(chat(&fake, "chat-1"));

    let first = step(&provider, opening(), &["read"]).await;
    assert_eq!(first.thread_use(), ThreadUse::Fresh);
    assert!(first.parked());
    let thread = first.thread_id().clone();
    let history = with_response(opening(), first.result().unwrap());
    drop(first);
    assert_eq!(provider.pipe().live_sessions(), 1);
    // Parked idle: its lease names no turn.
    let leases = fake.leases();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].1.thread_id, thread.as_str());
    assert_eq!(leases[0].1.turn_id, None);

    let mut grown = history.clone();
    grown.push(RequestMessage::user("again"));
    let second = step(&provider, grown.clone(), &["read"]).await;
    assert_eq!(second.thread_use(), ThreadUse::Continued);
    assert_eq!(second.thread_id(), &thread);
    assert_eq!(second.result().unwrap().text, "Hello from Codex.");
    assert!(second.parked());
    let continued_history = with_response(grown.clone(), second.result().unwrap());
    drop(second);

    let record = fake.record();
    no_violations(&record);
    assert_eq!(record["threads_started"], 1);
    assert_eq!(frames(&record, "turn/start").len(), 2);
    let injects = record["inject_frames"].as_array().unwrap();
    assert_eq!(injects.len(), 2);
    assert_eq!(injects[1]["items"], 1, "only the new message");
    assert_eq!(unsubscribed(&record), Vec::<&str>::new());

    // The same history on a thread of its own.
    let fresh = fake.provider(fake.settings(PROVIDER));
    let alone = step(&fresh, grown, &["read"]).await;
    assert_eq!(alone.thread_use(), ThreadUse::PerStep);
    drop(alone);
    let record = fake.record();
    let continued = request_input(&record, 1);
    assert_eq!(continued, request_input(&record, 2));
    assert_eq!(continued.len(), 2 + 3, "{continued:#?}");

    // An edit: the history no longer extends what the thread holds.
    let mut edited = continued_history.clone();
    edited[1] = RequestMessage::user("hello");
    let third = step(&provider, edited.clone(), &["read"]).await;
    assert!(
        matches!(third.thread_use(), ThreadUse::Replaced(reason) if reason.contains("history")),
        "{:?}",
        third.thread_use()
    );
    let replacement = third.thread_id().clone();
    assert_ne!(replacement, thread);
    let history = with_response(edited, third.result().unwrap());
    drop(third);
    let record = fake
        .record_when(|record| unsubscribed(record).contains(&thread.as_str()))
        .await;
    assert!(!loaded(&record).contains(&thread.as_str()));
    assert_eq!(provider.pipe().live_sessions(), 1);

    // A change of effort, of tools or of the system prompt.
    let mut effort = chat(&fake, "chat-1");
    effort.effort = Some("low".into());
    let mut grown = history.clone();
    grown.push(RequestMessage::user("more"));
    let changes: [(CodexPipeSettings, Vec<RequestMessage>, &[&str]); 3] = [
        (effort.clone(), grown.clone(), &["read"]),
        (effort.clone(), grown.clone(), &["read", "write"]),
        (
            effort,
            {
                let mut prompt = grown.clone();
                prompt[0] = RequestMessage::system("You are Quip, briefly.");
                prompt
            },
            &["read", "write"],
        ),
    ];
    let mut threads = vec![replacement];
    for (settings, messages, tools) in changes {
        let changed = step(&provider.with_settings(settings), messages, tools).await;
        assert!(
            matches!(changed.thread_use(), ThreadUse::Replaced(reason) if reason.contains("settings")),
            "{:?}",
            changed.thread_use()
        );
        threads.push(changed.thread_id().clone());
    }
    let record = fake
        .record_when(|record| {
            threads[..3]
                .iter()
                .all(|thread| unsubscribed(record).contains(&thread.as_str()))
        })
        .await;
    no_violations(&record);
    assert_eq!(record["threads_started"], 6);
    assert_eq!(provider.pipe().live_sessions(), 1);
    assert_eq!(fake.leased_threads(), [threads[3].as_str()]);

    // The pipe's end releases the chat's thread.
    drop(fresh);
    drop(provider);
    let record = fake
        .record_when(|record| loaded(record).is_empty() && unsubscribed(record).len() == 6)
        .await;
    no_violations(&record);
    fake.until("the leases are gone", || fake.leases().is_empty())
        .await;
}

/// A chat without tools, as one saved with `--no-tools`, starts its thread
/// with an empty `dynamicTools` list and continues it while the history
/// grows; a saved selection that then adds a tool starts a fresh thread
/// that lists it.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_without_tools_continues_its_thread_until_its_tools_change() {
    let mut fake = Fake::start("text");
    let provider = fake.provider(chat(&fake, "chat-untooled"));
    let first = step(&provider, opening(), &[]).await;
    assert_eq!(first.thread_use(), ThreadUse::Fresh);
    let mut history = with_response(opening(), first.result().unwrap());
    drop(first);
    history.push(RequestMessage::user("again"));
    let second = step(&provider, history.clone(), &[]).await;
    assert_eq!(second.thread_use(), ThreadUse::Continued);
    let mut history = with_response(history, second.result().unwrap());
    drop(second);
    history.push(RequestMessage::user("now read the file"));
    let third = step(&provider, history, &["read"]).await;
    assert!(
        matches!(third.thread_use(), ThreadUse::Replaced(reason) if reason.contains("settings")),
        "{:?}",
        third.thread_use()
    );
    drop(third);
    let record = fake.record();
    no_violations(&record);
    let starts = frames(&record, "thread/start");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["params"]["dynamicTools"], json!([]));
    let listed = starts[1]["params"]["dynamicTools"].to_string();
    assert!(listed.contains("read"), "{listed}");
}

/// The step after a response with calls answers the held calls instead of
/// starting a turn, after injecting the message the user queued meanwhile,
/// which Codex records after the outputs (CP §5.3, D5). The request equals
/// a fresh thread's for the same history.
#[tokio::test(flavor = "multi_thread")]
async fn held_calls_are_answered_on_the_next_step_after_the_queued_message() {
    let mut fake = Fake::start("tool_calls");
    let provider = fake.provider(chat(&fake, "chat-1"));
    let opening = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    let first = step(&provider, opening.clone(), &["read", "write"]).await;
    assert_eq!(first.thread_use(), ThreadUse::Fresh);
    assert!(first.parked(), "a response with held calls is kept");
    let held: Vec<&str> = first
        .held_calls()
        .iter()
        .map(|call| call.call_id.as_str())
        .collect();
    assert_eq!(held, ["call_1_1", "call_1_2"]);
    let thread = first.thread_id().clone();
    let turn = first.turn_id().clone();
    let response = first.result().unwrap().clone();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    drop(first);
    // The held turn is in the lease, for the sweep.
    let leases = fake.leases();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].1.turn_id.as_deref(), Some(turn.as_str()));

    let mut answered = with_response(opening, &response);
    answered.push(tool_result("call_1_1", "one"));
    answered.push(tool_result("call_1_2", "two"));
    answered.push(RequestMessage::user("Also check the date."));
    let mut second = provider
        .stream(request(answered.clone(), &["read", "write"]))
        .await
        .unwrap();
    assert_eq!(second.thread_use(), ThreadUse::Continued);
    assert_eq!(second.thread_id(), &thread);
    assert_eq!(second.turn_id(), &turn, "the held turn goes on");
    let (events, error) = drain(&mut second).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["All done."]);
    assert_eq!(second.unexpected_records(), 0);
    assert!(!second.sampled_again());
    assert!(second.parked());
    drop(second);
    assert_eq!(fake.leases()[0].1.turn_id, None, "the turn ended");

    let record = fake.record();
    no_violations(&record);
    assert_eq!(record["threads_started"], 1);
    assert_eq!(frames(&record, "turn/start").len(), 1);
    assert_eq!(record["tool_answers"], json!([{"id": 0}, {"id": 1}]));
    assert_eq!(len(&record, "interrupts"), 0);
    // The queued message went in before the answers.
    let all = record["frames"].as_array().unwrap();
    let steering = all
        .iter()
        .rposition(|frame| frame["method"] == "thread/inject_items")
        .unwrap();
    let first_answer = all
        .iter()
        .position(|frame| frame.get("result").is_some())
        .unwrap();
    assert!(steering < first_answer);
    // ... and Codex recorded it after the outputs.
    let input = request_input(&record, 1);
    let tail: Vec<Value> = input[input.len() - 3..].to_vec();
    assert_eq!(
        tail,
        [
            json!({"type": "function_call_output", "call_id": "call_1_1", "output": "one"}),
            json!({"type": "function_call_output", "call_id": "call_1_2", "output": "two"}),
            json!({"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "Also check the date."}]}),
        ]
    );

    let fresh = fake.provider(fake.settings(PROVIDER));
    let alone = step(&fresh, answered, &["read", "write"]).await;
    drop(alone);
    let record = fake.record();
    assert_eq!(request_input(&record, 1), request_input(&record, 2));
}

/// A held thread continues only when the history answers exactly its
/// calls, in order. Anything else releases it, interrupting its turn, and
/// the step starts fresh.
#[tokio::test(flavor = "multi_thread")]
async fn outputs_that_dont_match_the_held_calls_start_fresh() {
    let mut fake = Fake::start("tool_calls");
    let provider = fake.provider(chat(&fake, "chat-1"));
    let opening = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    let first = step(&provider, opening.clone(), &["read", "write"]).await;
    let thread = first.thread_id().clone();
    let turn = first.turn_id().clone();
    let mut swapped = with_response(opening, first.result().unwrap());
    drop(first);
    swapped.push(tool_result("call_1_2", "two"));
    swapped.push(tool_result("call_1_1", "one"));
    let second = step(&provider, swapped, &["read", "write"]).await;
    assert!(
        matches!(second.thread_use(), ThreadUse::Replaced(reason) if reason.contains("held calls")),
        "{:?}",
        second.thread_use()
    );
    assert_ne!(second.thread_id(), &thread);
    drop(second);
    let record = fake
        .record_when(|record| unsubscribed(record).contains(&thread.as_str()))
        .await;
    no_violations(&record);
    assert_eq!(interrupted(&record), [(thread.as_str(), turn.as_str())]);
    assert_eq!(record["tool_answers"], json!([]));
    assert!(!loaded(&record).contains(&thread.as_str()));
}

/// An output item of a type Quip doesn't replay, such as `compaction`,
/// would stay in Codex's copy of the thread but not in Quip's history, so
/// the thread is released instead of parked, and the chat's next step
/// starts fresh with exactly Quip's history (CP §5.2).
#[tokio::test(flavor = "multi_thread")]
async fn an_output_item_quip_doesnt_replay_keeps_the_thread_from_being_parked() {
    let mut fake = Fake::start("unknown_item");
    let provider = fake.provider(chat(&fake, "chat-1"));
    let first = step(&provider, opening(), &["read"]).await;
    assert_eq!(first.result().unwrap().text, "Hello from Codex.");
    assert!(!first.parked());
    let thread = first.thread_id().clone();
    let mut grown = with_response(opening(), first.result().unwrap());
    drop(first);
    let record = fake
        .record_when(|record| unsubscribed(record).contains(&thread.as_str()))
        .await;
    assert!(!loaded(&record).contains(&thread.as_str()));
    assert_eq!(provider.pipe().live_sessions(), 0);

    grown.push(RequestMessage::user("again"));
    let second = step(&provider, grown, &["read"]).await;
    assert_eq!(second.thread_use(), ThreadUse::Fresh);
    assert_ne!(second.thread_id(), &thread);
    drop(second);
    let record = fake.record();
    no_violations(&record);
    let input = request_input(&record, 1);
    assert!(
        input.iter().all(|item| item["type"] != "compaction"),
        "{input:#?}"
    );
}

/// Cancel interrupts the turn, keeps the partial output and releases the
/// thread, whether the stream is cancelled or dropped (CP §8.3). The chat's
/// next step starts fresh.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_interrupts_the_turn_and_releases_the_thread() {
    let mut fake = Fake::start("stall");
    let provider = fake.provider(chat(&fake, "chat-1"));
    for (round, by_drop) in [(1, false), (2, true)] {
        let mut stream = provider
            .stream(request(opening(), &["read"]))
            .await
            .unwrap();
        assert_eq!(stream.thread_use(), ThreadUse::Fresh);
        loop {
            match stream.next_event().await.unwrap() {
                Some(ModelEvent::Text(text)) => {
                    assert_eq!(text, "Partial");
                    break;
                }
                Some(_) => {}
                None => panic!("the stream ended"),
            }
        }
        let thread = stream.thread_id().clone();
        let turn = stream.turn_id().clone();
        if by_drop {
            drop(stream);
        } else {
            stream.cancel();
            let error = stream.next_event().await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Cancelled);
            assert_eq!(stream.next_event().await.unwrap(), None);
            assert_eq!(stream.partial().text, "Partial");
            assert!(!stream.parked());
            drop(stream);
        }
        let record = fake
            .record_when(|record| {
                unsubscribed(record).len() == round && !loaded(record).contains(&thread.as_str())
            })
            .await;
        no_violations(&record);
        assert_eq!(
            interrupted(&record)[round - 1],
            (thread.as_str(), turn.as_str())
        );
        fake.until("the lease is gone", || fake.leases().is_empty())
            .await;
        assert_eq!(provider.pipe().live_sessions(), 0);
    }
}

/// A turn that doesn't end within the cancel wait is unsubscribed anyway,
/// and its lease stays for the sweep (CP §8.3, §14.2).
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_that_settles_late_keeps_the_lease_for_the_sweep() {
    let mut fake = Fake::start("slow_interrupt");
    let options = PipeOptions {
        cancel_wait: Duration::from_millis(200),
        ..PipeOptions::default()
    };
    let pipe = fake.pipe_with(options);
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), chat(&fake, "chat-1"));
    let mut stream = provider
        .stream(request(opening(), &["read"]))
        .await
        .unwrap();
    while !matches!(
        stream.next_event().await.unwrap(),
        Some(ModelEvent::Text(_))
    ) {}
    let thread = stream.thread_id().clone();
    let turn = stream.turn_id().clone();
    stream.cancel();
    drop(stream);
    let record = fake
        .record_when(|record| unsubscribed(record).len() == 1)
        .await;
    assert_eq!(interrupted(&record), [(thread.as_str(), turn.as_str())]);
    let leases = fake.leases();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].1.turn_id.as_deref(), Some(turn.as_str()));
    // This pipe holds it: no leftover yet.
    assert!(!pipe.has_leftovers());
    // The turn ends late; nobody subscribes, so the thread unloads.
    fake.record_when(|record| loaded(record).is_empty()).await;

    drop(provider);
    drop(pipe);
    let next = fake.pipe();
    assert!(next.has_leftovers());
    let report = next.sweep().await.unwrap();
    assert_eq!(
        report,
        SweepReport {
            released: 1,
            kept: 0
        }
    );
    assert!(fake.leases().is_empty());
    assert!(!next.has_leftovers());
    let record = fake.record();
    no_violations(&record);
    assert_eq!(unsubscribed(&record), [thread.as_str(), thread.as_str()]);
    assert_eq!(interrupted(&record).len(), 2);
}

/// A `turn/interrupt` the daemon refuses as overloaded (-32001) is sent
/// again, at most three more times (CP §11.1). A turn still not interrupted
/// keeps its lease, so a later sweep interrupts it: only "thread not found"
/// and "no active turn" mean nothing is left to interrupt (CP §14.2).
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_refused_as_overloaded_is_retried_then_left_to_the_sweep() {
    let mut fake = Fake::start("overloaded_interrupt");
    let pipe = fake.pipe();
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), chat(&fake, "chat-1"));
    let mut stream = provider
        .stream(request(opening(), &["read"]))
        .await
        .unwrap();
    while !matches!(
        stream.next_event().await.unwrap(),
        Some(ModelEvent::Text(_))
    ) {}
    let thread = stream.thread_id().clone();
    let turn = stream.turn_id().clone();
    stream.cancel();
    drop(stream);
    let record = fake
        .record_when(|record| unsubscribed(record).len() == 1)
        .await;
    // The first try and three more, each refused without being handled.
    assert_eq!(len(&record, "overloaded"), 4);
    assert!(interrupted(&record).is_empty());
    // The turn runs on, so the thread stays loaded and keeps its lease.
    assert_eq!(loaded(&record), [thread.as_str()]);
    let leases = fake.leases();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].1.turn_id.as_deref(), Some(turn.as_str()));
    assert_eq!(pipe.live_sessions(), 0);

    drop(provider);
    drop(pipe);
    let next = fake.pipe();
    let report = next.sweep().await.unwrap();
    assert_eq!(
        report,
        SweepReport {
            released: 1,
            kept: 0
        }
    );
    let record = fake.record();
    no_violations(&record);
    assert_eq!(len(&record, "overloaded"), 5);
    assert_eq!(interrupted(&record), [(thread.as_str(), turn.as_str())]);
    assert!(loaded(&record).is_empty());
    assert!(fake.leases().is_empty());
}

/// The same for `thread/unsubscribe`: refused as overloaded past the
/// retries, the thread keeps its lease, and the sweep releases it once its
/// connection is gone.
#[tokio::test(flavor = "multi_thread")]
async fn an_unsubscribe_refused_as_overloaded_is_retried_then_left_to_the_sweep() {
    let mut fake = Fake::start("overloaded_unsubscribe");
    let pipe = fake.pipe();
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), fake.settings(PROVIDER));
    let stream = step(&provider, opening(), &["read"]).await;
    assert_eq!(stream.thread_use(), ThreadUse::PerStep);
    let thread = stream.thread_id().clone();
    drop(stream);
    // The first try and three more, each refused without being handled.
    let record = fake
        .record_when(|record| len(record, "overloaded") == 4)
        .await;
    assert!(unsubscribed(&record).is_empty());
    assert_eq!(fake.leased_threads(), [thread.as_str()]);

    drop(provider);
    drop(pipe);
    let record = fake.record_when(|record| loaded(record).is_empty()).await;
    assert_eq!(record["disconnects"], 1);
    let next = fake.pipe();
    let report = next.sweep().await.unwrap();
    assert_eq!(
        report,
        SweepReport {
            released: 1,
            kept: 0
        }
    );
    let record = fake.record();
    no_violations(&record);
    assert_eq!(len(&record, "overloaded"), 5);
    assert_eq!(unsubscribed(&record), [thread.as_str()]);
    assert!(fake.leases().is_empty());
}

/// A request the daemon never answers trips the watchdog, which closes the
/// connection and fails the step as a timeout (CP §8.2). The thread's lease
/// stays for the sweep, which the next connection runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_the_daemon_never_answers_closes_the_connection() {
    for scenario in ["slow_inject", "unresponsive_turn_start"] {
        let mut fake = Fake::start(scenario);
        let options = PipeOptions {
            rpc_watchdog: Duration::from_millis(300),
            ..PipeOptions::default()
        };
        let pipe = fake.pipe_with(options);
        let provider = CodexPipeProvider::new(Arc::clone(&pipe), chat(&fake, "chat-1"));
        let error = provider.stream(hello()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Transport, "{scenario}: {error:?}");
        assert_eq!(error.transient, Some(TransientCause::Timeout), "{scenario}");
        let record = fake.record_when(|record| record["disconnects"] == 1).await;
        no_violations(&record);
        assert_eq!(record["threads_started"], 1);
        // Idle and unsubscribed by the disconnect, the thread unloaded.
        assert!(loaded(&record).is_empty(), "{scenario}");
        assert_eq!(fake.leases().len(), 1, "{scenario}");
        assert_eq!(pipe.live_sessions(), 0);

        let report = pipe.sweep().await.unwrap();
        assert_eq!(report.released, 1, "{scenario}");
        assert!(fake.leases().is_empty());
        let record = fake.record();
        assert_eq!(record["connections"], 2);
    }
}

/// A turn that starts though `turn/start`'s answer never comes goes in the
/// lease all the same, from the `turn/started` the thread reported (CP
/// §8.1), so the sweep interrupts it instead of leaving it to run with
/// nobody listening.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_whose_start_goes_unanswered_is_interrupted_by_the_sweep() {
    let mut fake = Fake::start("turn_start_answer_lost");
    let options = PipeOptions {
        rpc_watchdog: Duration::from_millis(300),
        ..PipeOptions::default()
    };
    let pipe = fake.pipe_with(options);
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), chat(&fake, "chat-1"));
    let error = provider.stream(hello()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transport, "{error:?}");
    assert_eq!(error.transient, Some(TransientCause::Timeout));
    let record = fake.record_when(|record| record["disconnects"] == 1).await;
    let thread = record["requests"][0]["thread"].as_str().unwrap().to_owned();
    let turn = record["requests"][0]["turn"].as_str().unwrap().to_owned();
    // The turn runs on without a subscriber, so the thread stays loaded.
    assert_eq!(loaded(&record), [thread.as_str()]);
    fake.until("the lease names the turn", || {
        fake.leases()
            .iter()
            .any(|(_, lease)| lease.turn_id.as_deref() == Some(turn.as_str()))
    })
    .await;

    let report = pipe.sweep().await.unwrap();
    assert_eq!(
        report,
        SweepReport {
            released: 1,
            kept: 0
        }
    );
    let record = fake.record();
    no_violations(&record);
    assert_eq!(interrupted(&record), [(thread.as_str(), turn.as_str())]);
    assert!(loaded(&record).is_empty());
    assert!(fake.leases().is_empty());
}

/// The stream's watchdog fails a step whose events stop for the idle
/// budget, before any output or after some, and releases the thread.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_goes_quiet_fails_after_the_idle_budget() {
    for (scenario, kind) in [
        ("silent", ErrorKind::Transport),
        ("stall", ErrorKind::UncertainResponse),
    ] {
        let mut fake = Fake::start(scenario);
        let mut settings = chat(&fake, "chat-1");
        settings.stream_idle = Duration::from_millis(300);
        let provider = fake.provider(settings);
        let mut stream = provider.stream(hello()).await.unwrap();
        let thread = stream.thread_id().clone();
        let (_, error) = drain(&mut stream).await;
        let error = error.expect("the watchdog fires");
        assert_eq!(error.kind, kind, "{scenario}");
        assert_eq!(error.transient, Some(TransientCause::Timeout), "{scenario}");
        assert!(!stream.parked());
        drop(stream);
        let record = fake.released(1).await;
        no_violations(&record);
        assert_eq!(interrupted(&record).len(), 1);
        assert_eq!(unsubscribed(&record), [thread.as_str()]);
        assert_eq!(provider.pipe().live_sessions(), 0);
    }
}

/// Every live thread has an owner-only lease naming its daemon, its open
/// turn and the connection, until it is released (CP §14.2).
#[tokio::test(flavor = "multi_thread")]
async fn each_live_thread_has_a_lease_until_it_is_released() {
    let mut fake = Fake::start("tool_calls");
    let pipe = fake.pipe();
    let opening = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    let mut held = Vec::new();
    for key in ["a", "b"] {
        let provider = CodexPipeProvider::new(Arc::clone(&pipe), chat(&fake, key));
        let stream = step(&provider, opening.clone(), &["read", "write"]).await;
        held.push((
            provider,
            stream.thread_id().clone(),
            stream.turn_id().clone(),
            stream.result().unwrap().clone(),
        ));
    }
    let directory = fake.state().join("leases");
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let socket = std::fs::canonicalize(fake.socket().path()).unwrap();
    let leases = fake.leases();
    assert_eq!(leases.len(), 2);
    for (name, lease) in &leases {
        let (_, thread, turn, _) = held
            .iter()
            .find(|(_, thread, _, _)| thread.as_str() == lease.thread_id)
            .expect("a lease per live thread");
        assert_eq!(name, &format!("{thread}.json"));
        assert_eq!(lease.turn_id.as_deref(), Some(turn.as_str()));
        assert_eq!(lease.connection_epoch, 1);
        assert_eq!(lease.socket, socket);
        assert_eq!(lease.quip_pid, std::process::id());
        assert_eq!(lease.codex_home_key.len(), 16);
        let mode = std::fs::metadata(directory.join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Answering a's calls ends its turn; the lease says so.
    let (provider, thread_a, _, response) = &held[0];
    let mut answered = with_response(opening.clone(), response);
    answered.push(tool_result("call_1_1", "one"));
    answered.push(tool_result("call_1_2", "two"));
    let again = step(provider, answered, &["read", "write"]).await;
    assert_eq!(again.thread_use(), ThreadUse::Continued);
    drop(again);
    let leases = fake.leases();
    let lease_a = leases
        .iter()
        .find(|(_, lease)| lease.thread_id == thread_a.as_str())
        .unwrap();
    assert_eq!(lease_a.1.turn_id, None);

    let (_, thread_b, turn_b, _) = &held[1];
    let thread_b = thread_b.clone();
    let turn_b = turn_b.clone();
    drop(held);
    drop(pipe);
    let record = fake.released(2).await;
    no_violations(&record);
    assert_eq!(interrupted(&record), [(thread_b.as_str(), turn_b.as_str())]);
    fake.until("the leases are gone", || fake.leases().is_empty())
        .await;
}

/// The environment the crash child reads.
const CRASH_ENV: &str = "QUIP_PIPE_CRASH";

/// A Quip that crashes holding threads: a session thread with held calls,
/// whose turn stays open, and a thread started on a connection of its own
/// but not yet leased, as in the window between `thread/start` and the
/// lease (CP §14.2). Run by `the_sweep_releases_what_a_crashed_quip_left`
/// with [`CRASH_ENV`] naming the fake's layout; otherwise it does nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a child process of the_sweep_releases_what_a_crashed_quip_left"]
async fn crash_child() {
    let Ok(layout) = std::env::var(CRASH_ENV) else {
        return;
    };
    let (directory, root) = layout.split_once('\n').unwrap();
    let directory = std::path::Path::new(directory);
    let home = directory.join("home");
    let state = directory.join("state");
    let uid = rustix::process::geteuid().as_raw();
    let socket = socket::verify_in(&home, std::path::Path::new(root), uid).unwrap();
    let pipe = Arc::new(quip_models::wire::codex_pipe::CodexPipe::with_socket(
        &home,
        &state,
        socket.clone(),
        VERSION,
    ));
    let source = json!({"models": [{"slug": MODEL, "context_window": 272000}]});
    let catalog =
        quip_models::wire::codex_pipe::PureCatalog::build(source.to_string().as_bytes(), &[MODEL])
            .unwrap()
            .write(&state.join("catalog"))
            .unwrap();
    let mut settings = CodexPipeSettings::new(MODEL, PROVIDER, catalog.clone());
    settings.session = Some("chat-1".into());
    let provider = CodexPipeProvider::new(pipe, settings);
    let messages = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    let stream = step(&provider, messages, &["read", "write"]).await;
    assert!(stream.parked());

    let connection = Connection::connect_to(&socket, &home, ConnectOptions::new(VERSION))
        .await
        .unwrap();
    let neutral = state.join("neutral");
    let (started, route) = connection
        .thread_start(ThreadStart {
            model: MODEL.into(),
            model_provider: PROVIDER.into(),
            cwd: neutral,
            base_instructions: "You are Quip.".into(),
            service_tier: ServiceTier::Clear,
            tools: ToolNamespace::new([]).unwrap(),
            config: ThreadConfig {
                model_catalog: Some(catalog.path().to_owned()),
                custom_provider: Some(PROVIDER.into()),
                ..ThreadConfig::default()
            },
            raw_events: true,
        })
        .await
        .unwrap();
    println!(
        "held {} {} idle {}",
        stream.thread_id(),
        stream.turn_id(),
        started.thread_id
    );
    tokio::time::sleep(Duration::from_secs(60)).await;
    drop((route, connection, stream, provider));
}

/// After a crash, the busy thread stays loaded with its lease, while the
/// idle unleased one unloads as its connection closes (CP §14.2's crash
/// window, closing its assumption against the fake, which transcribes
/// Codex's idle unload). The sweep interrupts the busy thread with the
/// lease's turn, unsubscribes and deletes the lease.
#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_releases_what_a_crashed_quip_left() {
    let mut fake = Fake::start("tool_calls");
    let layout = format!(
        "{}\n{}",
        fake.home().parent().unwrap().display(),
        fake.root_path().display()
    );
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--ignored", "--nocapture"])
        .env(CRASH_ENV, layout)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let line = stdout
        .lines()
        .map_while(Result::ok)
        .find(|line| line.starts_with("held "))
        .expect("the child holds its threads");
    let words: Vec<&str> = line.split_whitespace().collect();
    let (busy, turn, idle) = (words[1], words[2], words[4]);
    child.kill().unwrap();
    child.wait().unwrap();

    let record = fake.record_when(|record| record["disconnects"] == 2).await;
    no_violations(&record);
    assert_eq!(loaded(&record), [busy], "the idle thread unloaded");
    assert!(!unsubscribed(&record).contains(&idle));
    let leases = fake.leases();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].1.thread_id, busy);
    assert_eq!(leases[0].1.turn_id.as_deref(), Some(turn));
    assert_ne!(leases[0].1.quip_pid, std::process::id());

    let pipe = fake.pipe();
    assert!(pipe.has_leftovers());
    let report = pipe.sweep().await.unwrap();
    assert_eq!(
        report,
        SweepReport {
            released: 1,
            kept: 0
        }
    );
    let record = fake.record();
    no_violations(&record);
    assert_eq!(interrupted(&record), [(busy, turn)]);
    assert_eq!(unsubscribed(&record), [busy]);
    assert!(loaded(&record).is_empty());
    assert_eq!(record["tool_answers"], json!([]));
    assert!(fake.leases().is_empty());
    assert!(!pipe.has_leftovers());
    // The dead owner's lock went with its last lease.
    let owners: Vec<_> = std::fs::read_dir(fake.state().join("leases/owners"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(owners.len(), 1, "only this pipe's");
}

/// A parked session unused for the idle TTL is released, and once nothing
/// lives the connection closes after its idle time (CP §4.1, §5.4).
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_session_is_released_after_its_ttl() {
    let mut fake = Fake::start("text");
    let options = PipeOptions {
        idle_ttl: Duration::from_millis(300),
        connection_idle: Duration::from_millis(300),
        ..PipeOptions::default()
    };
    let pipe = fake.pipe_with(options);
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), chat(&fake, "chat-1"));
    let first = step(&provider, opening(), &["read"]).await;
    assert!(first.parked());
    let thread = first.thread_id().clone();
    let history = with_response(opening(), first.result().unwrap());
    drop(first);
    assert_eq!(pipe.live_sessions(), 1);
    let record = fake.released(1).await;
    assert_eq!(unsubscribed(&record), [thread.as_str()]);
    assert_eq!(len(&record, "interrupts"), 0, "an idle thread has no turn");
    assert_eq!(pipe.live_sessions(), 0);
    fake.until("the lease is gone", || fake.leases().is_empty())
        .await;
    let record = fake.record_when(|record| record["disconnects"] == 1).await;
    no_violations(&record);

    // The chat's next step reconnects and starts fresh.
    let mut grown = history;
    grown.push(RequestMessage::user("again"));
    let next = step(&provider, grown, &["read"]).await;
    assert_eq!(next.thread_use(), ThreadUse::Fresh);
    assert_eq!(fake.record()["connections"], 2);
}

/// A connection opened only to sweep closes after the connection's idle
/// time like any other (CP §4.1), so a sweep at the daemon's start or from
/// doctor doesn't hold on to the user's daemon.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_opened_only_to_sweep_closes_when_idle() {
    let mut fake = Fake::start("text");
    let options = PipeOptions {
        connection_idle: Duration::from_millis(200),
        ..PipeOptions::default()
    };
    let pipe = fake.pipe_with(options);
    let report = pipe.sweep().await.unwrap();
    assert_eq!(report, SweepReport::default());
    let record = fake.record_when(|record| record["disconnects"] == 1).await;
    no_violations(&record);
    assert_eq!(record["connections"], 1);
    drop(pipe);
}

/// Over the live-thread cap, the least recently used idle session goes
/// first, then the oldest held one, whose turn is interrupted (CP §5.4).
/// When every live thread is busy, a step runs on a thread released when it
/// ends (CP §5.5).
#[tokio::test(flavor = "multi_thread")]
async fn the_live_thread_cap_releases_idle_sessions_first() {
    let mut fake = Fake::start("tool_calls");
    let options = PipeOptions {
        max_live_threads: 2,
        ..PipeOptions::default()
    };
    let pipe = fake.pipe_with(options);
    let base = fake.settings(PROVIDER);
    let provider = |key: &str| {
        let mut settings = base.clone();
        settings.session = Some(key.into());
        CodexPipeProvider::new(Arc::clone(&pipe), settings)
    };
    let ask = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    // a holds calls; b and c, without tools, end idle.
    let a = step(&provider("a"), ask.clone(), &["read", "write"]).await;
    assert_eq!(a.held_calls().len(), 2);
    let (thread_a, turn_a) = (a.thread_id().clone(), a.turn_id().clone());
    let b = step(&provider("b"), ask.clone(), &[]).await;
    assert!(b.held_calls().is_empty() && b.parked());
    let thread_b = b.thread_id().clone();
    assert_eq!(pipe.live_sessions(), 2);
    let c = step(&provider("c"), ask.clone(), &[]).await;
    let thread_c = c.thread_id().clone();
    drop((a, b, c));
    let record = fake
        .record_when(|record| unsubscribed(record) == [thread_b.as_str()])
        .await;
    assert_eq!(len(&record, "interrupts"), 0);
    assert_eq!(pipe.live_sessions(), 2);

    // d makes room by releasing c, the only idle one; e then releases the
    // held a, the oldest.
    let d = step(&provider("d"), ask.clone(), &["read"]).await;
    drop(d);
    let record = fake
        .record_when(|record| unsubscribed(record).contains(&thread_c.as_str()))
        .await;
    assert_eq!(len(&record, "interrupts"), 0);
    let e = step(&provider("e"), ask.clone(), &["read"]).await;
    drop(e);
    let record = fake
        .record_when(|record| unsubscribed(record).contains(&thread_a.as_str()))
        .await;
    assert_eq!(interrupted(&record), [(thread_a.as_str(), turn_a.as_str())]);
    assert_eq!(pipe.live_sessions(), 2);
    no_violations(&record);

    // Every live thread busy: f and g hold the two places while their
    // streams run, so h runs per step.
    drop(record);
    let started = fake.record()["threads_started"].as_u64().unwrap();
    let f = provider("f")
        .stream(request(ask.clone(), &[]))
        .await
        .unwrap();
    let g = provider("g")
        .stream(request(ask.clone(), &[]))
        .await
        .unwrap();
    let mut h = provider("h")
        .stream(request(ask.clone(), &[]))
        .await
        .unwrap();
    assert_eq!(f.thread_use(), ThreadUse::Fresh);
    assert_eq!(g.thread_use(), ThreadUse::Fresh);
    assert_eq!(h.thread_use(), ThreadUse::PerStep);
    let (_, error) = drain(&mut h).await;
    assert_eq!(error, None);
    assert!(!h.parked());
    let thread_h = h.thread_id().clone();
    drop(h);
    let record = fake
        .record_when(|record| unsubscribed(record).contains(&thread_h.as_str()))
        .await;
    assert_eq!(record["threads_started"], started + 3);
    drop((f, g));
}

/// With session threads off, or without a chat key, every step runs on a
/// fresh thread released, with its lease, when the step ends (CP §5.5).
#[tokio::test(flavor = "multi_thread")]
async fn per_step_mode_releases_each_thread_when_its_step_ends() {
    let mut fake = Fake::start("text");
    let off = PipeOptions {
        session_threads: false,
        ..PipeOptions::default()
    };
    let providers = [
        CodexPipeProvider::new(fake.pipe_with(off), chat(&fake, "chat-1")),
        fake.provider(fake.settings(PROVIDER)),
    ];
    let mut released = 0;
    for provider in &providers {
        for _ in 0..2 {
            let stream = step(provider, opening(), &["read"]).await;
            assert_eq!(stream.thread_use(), ThreadUse::PerStep);
            assert!(!stream.parked());
            drop(stream);
            released += 1;
            let record = fake.released(released).await;
            no_violations(&record);
            assert_eq!(provider.pipe().live_sessions(), 0);
            fake.until("the lease is gone", || fake.leases().is_empty())
                .await;
        }
    }
    let record = fake.record();
    assert_eq!(record["threads_started"], 4);
    assert_eq!(len(&record, "interrupts"), 0);
}

/// A lost connection ends every session: the next step reconnects, the
/// sweep on the new connection interrupts the held turn the lease names and
/// unsubscribes, and the step starts fresh (CP §5.2, §14.2).
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_ends_the_sessions_and_the_sweep_cleans_up() {
    let mut fake = Fake::start("tool_calls");
    let provider = fake.provider(chat(&fake, "chat-1"));
    let ask = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    let first = step(&provider, ask.clone(), &["read", "write"]).await;
    let (thread, turn) = (first.thread_id().clone(), first.turn_id().clone());
    let mut answered = with_response(ask, first.result().unwrap());
    drop(first);
    answered.push(tool_result("call_1_1", "one"));
    answered.push(tool_result("call_1_2", "two"));

    fake.drop_connections();
    let record = fake.record_when(|record| record["disconnects"] == 1).await;
    // A busy thread stays loaded when its subscriber goes.
    assert_eq!(loaded(&record), [thread.as_str()]);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let next = step(&provider, answered, &["read", "write"]).await;
    assert_eq!(next.thread_use(), ThreadUse::Fresh);
    assert_ne!(next.thread_id(), &thread);
    let record = fake.record();
    no_violations(&record);
    assert_eq!(record["connections"], 2);
    assert_eq!(interrupted(&record), [(thread.as_str(), turn.as_str())]);
    assert!(unsubscribed(&record).contains(&thread.as_str()));
    assert!(!loaded(&record).contains(&thread.as_str()));
    assert_eq!(record["tool_answers"], json!([]));
    assert_eq!(fake.leased_threads(), [next.thread_id().as_str()]);
}
