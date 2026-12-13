//! Turns through the session RPC against a daemon in this process: a
//! prompt's events before its answer, and queued messages reaching the turn
//! in order.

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
    assert_eq!(
        user_texts(bodies.last().unwrap()),
        ["Start", "Also check tests", "One more", "Then summarize"],
        "{bodies:#?}"
    );
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}
