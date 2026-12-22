//! Turns through the session RPC against a daemon in this process: a
//! prompt's events before its answer, queued messages reaching the turn in
//! order, `abort` during a reply and a prompt that starts over after it,
//! SIGINT, and the queue kept by an abort, taken back by `clear_queue`, with
//! the paused turn continued by `resume_run`.

use super::events::{chunked, delta, finish, kinds};
use super::*;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

async fn saved_chat(fixture: &Fixture, client: &mut Client) -> (Session, Host) {
    let session = fixture.session(client, "rpc turns").await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (host, _) = fixture.rpc(options, 1024 * 1024).await;
    (session, host)
}

/// The records up to and including the first that `last` accepts.
async fn through(host: &mut Host, last: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut records = Vec::new();
    loop {
        let record = host.next().await;
        let done = last(&record);
        records.push(record);
        if done {
            return records;
        }
    }
}

fn response(id: &str) -> impl Fn(&Value) -> bool + '_ {
    move |record| record["type"] == "response" && record["id"] == id
}

fn settled(record: &Value) -> bool {
    record["type"] == "agent_settled"
}

/// The text the user messages of a model request say, in order.
fn user_texts(body: &Value) -> Vec<String> {
    let mut body = body.clone();
    quip_test_support::http::check_request_clock(&mut body);
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            content => content
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect(),
        })
        .collect()
}

/// Whether the model endpoint stays without a request for a moment.
async fn no_request(listener: &TcpListener) -> bool {
    tokio::time::timeout(Duration::from_millis(400), listener.accept())
        .await
        .is_err()
}

#[tokio::test]
async fn a_prompt_starts_a_turn_whose_first_events_come_before_its_answer() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (_session, mut host) = saved_chat(&fixture, &mut client).await;

    host.send_all(&[json!({"id": "say", "type": "prompt", "message": "Say hello"})])
        .await;
    let (mut stream, body) = requested(&listener).await;
    assert_eq!(user_texts(&body), ["Say hello"]);
    chunked(&mut stream, &delta(json!({"content": "Hel"}), Value::Null)).await;
    let mut records = through(&mut host, |record| {
        record["assistantMessageEvent"]["type"] == "text_delta"
    })
    .await;
    finish(&mut stream, "lo there").await;
    records.extend(through(&mut host, settled).await);
    let answer = records
        .iter()
        .position(response("say"))
        .expect("the prompt is answered");
    let started = &records[answer];
    assert_eq!(data(started)["disposition"], "started", "{started}");
    assert!(data(started)["runId"].is_string(), "{started}");
    assert!(started["commandId"].is_string(), "{started}");
    // The turn's start and the user's message come first.
    let before = kinds(&records[..answer]);
    assert_eq!(
        &before[..4],
        ["agent_start", "turn_start", "message_start", "message_end"],
        "{records:#?}"
    );
    assert_eq!(records[3]["message"]["role"], "user");
    let last = started["events"]["last"].as_u64().unwrap();
    assert!(
        records[answer + 1..]
            .iter()
            .filter_map(|record| record["seq"].as_u64())
            .all(|seq| seq > last),
        "events up to the answer's come before it: {records:#?}"
    );
    let deltas: String = records
        .iter()
        .filter(|record| record["assistantMessageEvent"]["type"] == "text_delta")
        .map(|record| record["assistantMessageEvent"]["delta"].as_str().unwrap())
        .collect();
    assert_eq!(deltas, "Hello there");
    let settled = records.last().unwrap();
    assert_eq!(settled["aborted"], false, "{settled}");

    let state = host.call(json!({"id": "state", "type": "get_state"})).await;
    assert_eq!(data(&state)["isStreaming"], false);
    assert_eq!(data(&state)["runState"], Value::Null, "the turn completed");
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

/// A model endpoint that answers every request with `ok`, the first only
/// once `go` fires, keeping each request's body until it is stopped.
fn model(
    listener: TcpListener,
    go: oneshot::Receiver<()>,
) -> (Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = bodies.clone();
    let serving = tokio::spawn(async move {
        let mut go = Some(go);
        loop {
            let (mut stream, body) = requested(&listener).await;
            kept.lock().unwrap().push(body);
            if let Some(go) = go.take() {
                let _ = go.await;
            }
            reply(&mut stream, "ok").await;
        }
    });
    (bodies, serving)
}

#[tokio::test]
async fn steering_then_follow_up_messages_reach_the_working_turn_in_order() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (_session, mut host) = saved_chat(&fixture, &mut client).await;
    let (go, held) = oneshot::channel();
    let (bodies, serving) = model(listener, held);

    let (started, _) = host
        .call_among_events(json!({"id": "start", "type": "prompt", "message": "Start"}))
        .await;
    assert_eq!(data(&started)["disposition"], "started");
    bounded(async {
        while bodies.lock().unwrap().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    // While the turn works, a prompt must say how to queue.
    let (busy, _) = host
        .call_among_events(json!({"id": "busy", "type": "prompt", "message": "Wait"}))
        .await;
    assert_eq!(
        failure(&busy, "conflict"),
        "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
    );
    let mut queued = Vec::new();
    let mut records = Vec::new();
    for command in [
        json!({"id": "later", "type": "follow_up", "message": "Then summarize"}),
        json!({"id": "steer", "type": "steer", "message": "Also check tests"}),
        json!({"id": "more", "type": "prompt", "message": "One more", "streamingBehavior": "steer"}),
    ] {
        let (answer, before) = host.call_among_events(command).await;
        assert_eq!(data(&answer)["disposition"], "queued", "{answer}");
        assert!(data(&answer)["queuedId"].is_string(), "{answer}");
        queued.push(answer);
        records.extend(before);
    }
    let updates: Vec<_> = records
        .iter()
        .filter(|record| record["type"] == "queue_update")
        .collect();
    assert_eq!(
        updates
            .last()
            .map(|update| (&update["steering"], &update["followUp"])),
        Some((
            &json!(["Also check tests", "One more"]),
            &json!(["Then summarize"])
        )),
        "{records:#?}"
    );
    let (queue, _) = host
        .call_among_events(json!({"id": "queue", "type": "get_queue"}))
        .await;
    assert_eq!(
        data(&queue),
        &json!({"steering": ["Also check tests", "One more"], "followUp": ["Then summarize"]})
    );

    go.send(()).unwrap();
    through(&mut host, settled).await;
    serving.abort();
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:#?}");
    assert_eq!(
        user_texts(bodies.last().unwrap()),
        ["Start", "Also check tests", "One more", "Then summarize"],
        "{bodies:#?}"
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

/// Starts a turn whose reply streams its first words and stays open.
async fn streaming(host: &mut Host, listener: &TcpListener, id: &str) -> (TcpStream, Value) {
    host.send_all(&[json!({"id": id, "type": "prompt", "message": "Write a long story"})])
        .await;
    let (mut stream, _) = requested(listener).await;
    chunked(&mut stream, &delta(json!({"content": "Once"}), Value::Null)).await;
    let records = through(host, |record| {
        record["assistantMessageEvent"]["type"] == "text_delta"
    })
    .await;
    let started = records
        .iter()
        .find(|record| response(id)(record))
        .expect("the prompt is answered before its reply streams")
        .clone();
    (stream, started)
}

#[tokio::test]
async fn abort_pauses_the_turn_after_its_stop_is_written_and_a_prompt_starts_over() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (_session, mut host) = saved_chat(&fixture, &mut client).await;
    let (_stream, started) = streaming(&mut host, &listener, "story").await;
    let run_id = data(&started)["runId"].clone();

    host.send_all(&[json!({"id": "abort", "type": "abort"})])
        .await;
    let records = through(&mut host, response("abort")).await;
    let aborted = records.last().unwrap();
    assert_eq!(
        data(aborted),
        &json!({"runId": run_id, "state": "paused"}),
        "{aborted}"
    );
    let kinds = kinds(&records);
    let end = kinds.iter().position(|kind| kind == "agent_end").unwrap();
    assert_eq!(kinds[end + 1], "agent_settled", "{records:#?}");
    assert_eq!(records[end + 1]["aborted"], true);
    assert!(
        no_request(&listener).await,
        "nothing more is sent to the model"
    );
    // Abort with nothing working answers at once.
    let again = host.call(json!({"id": "again", "type": "abort"})).await;
    assert_eq!(data(&again), &json!({}));

    // A prompt now starts a new turn in place of the paused one.
    host.send_all(&[json!({"id": "over", "type": "prompt", "message": "Start over"})])
        .await;
    let (mut stream, body) = requested(&listener).await;
    assert_eq!(user_texts(&body).last().unwrap(), "Start over");
    reply(&mut stream, "Fresh start").await;
    let records = through(&mut host, settled).await;
    let over = records
        .iter()
        .find(|record| response("over")(record))
        .expect("the prompt is answered");
    assert_eq!(data(over)["disposition"], "started", "{over}");
    assert_ne!(data(over)["runId"], run_id);
    let ServerResult::Run(old) = ask(
        &mut client,
        ClientAction::GetRun {
            run_id: serde_json::from_value(run_id).unwrap(),
        },
    )
    .await
    else {
        panic!("expected the run");
    };
    assert_eq!(
        old.state,
        RunState::Cancelled,
        "the paused turn was replaced"
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn sigint_aborts_the_turn_and_the_process_keeps_serving() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (_session, mut host) = saved_chat(&fixture, &mut client).await;
    let (_stream, _) = streaming(&mut host, &listener, "story").await;

    host.signals.send(RpcSignal::Interrupt).await.unwrap();
    let records = through(&mut host, settled).await;
    assert_eq!(records.last().unwrap()["aborted"], true, "{records:#?}");
    let pong = host.call(json!({"id": "ping", "type": "ping"})).await;
    assert_eq!(pong["success"], true);
    let state = host.call(json!({"id": "state", "type": "get_state"})).await;
    assert_eq!(data(&state)["runState"], "paused");
    assert!(no_request(&listener).await);
    // With nothing working, SIGINT exits.
    assert_eq!(
        host.signal(RpcSignal::Interrupt).await,
        RpcExit::Interrupted
    );
    daemon.stop().await;
}

#[tokio::test]
async fn abort_keeps_the_queue_which_clear_queue_takes_and_resume_run_goes_on() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (_session, mut host) = saved_chat(&fixture, &mut client).await;
    let (_stream, started) = streaming(&mut host, &listener, "story").await;
    let run_id = data(&started)["runId"].clone();
    let (queued, _) = host
        .call_among_events(json!({"id": "later", "type": "follow_up", "message": "Then stop"}))
        .await;
    assert_eq!(data(&queued)["disposition"], "queued");

    host.send_all(&[json!({"id": "abort", "type": "abort"})])
        .await;
    let aborted = through(&mut host, response("abort")).await;
    assert_eq!(data(aborted.last().unwrap())["state"], "paused");
    // A paused turn takes no queued message.
    let (steer, _) = host
        .call_among_events(json!({"id": "steer", "type": "steer", "message": "Hurry"}))
        .await;
    assert_eq!(
        failure(&steer, "not_running"),
        "No turn is running; send prompt instead."
    );
    let (queue, _) = host
        .call_among_events(json!({"id": "queue", "type": "get_queue"}))
        .await;
    assert_eq!(data(&queue)["followUp"], json!(["Then stop"]));
    let (cleared, records) = host
        .call_among_events(json!({"id": "clear", "type": "clear_queue"}))
        .await;
    assert_eq!(
        data(&cleared),
        &json!({"steering": [], "followUp": ["Then stop"]})
    );
    assert!(cleared["commandId"].is_string(), "{cleared}");
    assert!(
        records
            .iter()
            .any(|record| record["type"] == "queue_update"),
        "{records:#?}"
    );

    let (resumed, _) = host
        .call_among_events(json!({"id": "resume", "type": "resume_run"}))
        .await;
    assert_eq!(data(&resumed), &json!({"runId": run_id}));
    let (mut stream, _) = requested(&listener).await;
    reply(&mut stream, "The end.").await;
    let records = through(&mut host, settled).await;
    assert_eq!(records.last().unwrap()["aborted"], false, "{records:#?}");
    let (again, _) = host
        .call_among_events(json!({"id": "again", "type": "resume_run"}))
        .await;
    assert_eq!(
        failure(&again, "not_running"),
        "No unfinished turn to resume."
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

/// Send an actual HTTP failure through the model client. A new request
/// after the scheduled delay should belong to the original prompt.
async fn rate_limit(listener: &TcpListener) {
    let (mut stream, body) = requested(listener).await;
    assert_eq!(user_texts(&body), ["Try once more"]);
    let error = r#"{"error":{"message":"capacity busy","type":"rate_limit_error"}}"#;
    let header = format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
        error.len()
    );
    bounded(stream.write_all(header.as_bytes())).await.unwrap();
    bounded(stream.shutdown()).await.unwrap();
}

async fn retry_fixture(delay_ms: u64) -> (Fixture, TcpListener, Daemon, Host, Vec<Value>) {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let policy = quip_runtime::RetryPolicy {
        base_delay_ms: delay_ms,
        max_delay_ms: delay_ms,
        ..quip_runtime::RetryPolicy::BASELINE
    };
    let (daemon, mut client) = fixture.start_with_retry(&endpoint, None, policy).await;
    let (_, mut host) = saved_chat(&fixture, &mut client).await;
    host.send_all(&quip_test_support::rpc_fixture::inputs("retry"))
        .await;
    rate_limit(&listener).await;
    let records = through(&mut host, |record| record["type"] == "auto_retry_start").await;
    let retry = records.last().unwrap();
    assert_eq!(retry["attempt"], 1);
    assert!(retry["maxAttempts"].as_u64().unwrap() >= 1);
    assert!(retry["delayMs"].as_u64().unwrap() > 0);
    assert!(retry["errorMessage"].is_string());
    let end = records
        .iter()
        .find(|record| record["type"] == "agent_end")
        .unwrap();
    assert_eq!(end["willRetry"], true);
    assert!(!records.iter().any(settled));
    (fixture, listener, daemon, host, records)
}

#[tokio::test]
async fn an_http_429_then_success_retries_the_prompt_and_settles_once() {
    let (_fixture, listener, daemon, mut host, mut records) = retry_fixture(50).await;
    let (mut stream, body) = requested(&listener).await;
    assert_eq!(user_texts(&body), ["Try once more"]);
    reply(&mut stream, "Recovered").await;
    records.extend(through(&mut host, settled).await);
    quip_test_support::rpc_fixture::verify("retry", &records);
    let lifecycle = kinds(&records)
        .into_iter()
        .filter(|kind| kind.starts_with("agent_") || kind.starts_with("auto_retry_"))
        .collect::<Vec<_>>();
    assert_eq!(
        lifecycle,
        [
            "agent_start",
            "agent_end",
            "auto_retry_start",
            "agent_start",
            "auto_retry_end",
            "agent_end",
            "agent_settled"
        ]
    );
    let end = records
        .iter()
        .find(|record| record["type"] == "auto_retry_end")
        .unwrap();
    assert_eq!(end["success"], true);
    assert_eq!(end["attempt"], 1);
    let ping = host.call(json!({"id":"check","type":"ping"})).await;
    assert_eq!(ping["success"], true);
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn abort_retry_cancels_a_real_backoff_and_leaves_the_next_prompt_alone() {
    let (_fixture, listener, daemon, mut host, mut records) = retry_fixture(30_000).await;
    let (response, events) = host
        .call_among_events(json!({"id":"cancel","type":"abort_retry"}))
        .await;
    assert_eq!(response["success"], true, "{response}");
    records.extend(events);
    if !records.iter().any(settled) {
        records.extend(through(&mut host, settled).await);
    }
    let ends = records
        .iter()
        .filter(|record| record["type"] == "auto_retry_end")
        .collect::<Vec<_>>();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["attempt"], 1);
    assert_eq!(ends[0]["success"], false);
    assert_eq!(ends[0]["finalError"], "Retry cancelled");
    assert_eq!(records.iter().filter(|record| settled(record)).count(), 1);
    host.send_all(&[json!({"id":"next","type":"prompt","message":"New turn"})])
        .await;
    let (mut stream, body) = requested(&listener).await;
    assert_eq!(user_texts(&body).last().unwrap(), "New turn");
    let (response, _) = host
        .call_among_events(json!({"id":"noop","type":"abort_retry"}))
        .await;
    assert_eq!(response["success"], true);
    reply(&mut stream, "Done").await;
    let next = through(&mut host, settled).await;
    assert_eq!(next.last().unwrap()["aborted"], false);
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}
