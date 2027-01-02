//! Exercise the session wire with a local scripted model. Keep the provider
//! blocked at explicit barriers so cancellation and queueing are reproducible.
use super::*;
use quip_runtime::{RetryPolicy, Settings, SettingsBaseline, SettingsStore};
use quip_test_support::rpc_fixture;

async fn through(host: &mut Host, records: &mut Vec<Value>, last: impl Fn(&Value) -> bool) {
    loop {
        let record = host.next().await;
        let done = last(&record);
        records.push(record);
        if done {
            break;
        }
    }
}

fn response(id: &str) -> impl Fn(&Value) -> bool + '_ {
    move |record| record["type"] == "response" && record["id"] == id
}

fn separate_follow_ups(fixture: &Fixture) -> SettingsBaseline {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let saved = Settings {
        follow_up_mode: QueueMode::OneAtATime,
        ..Settings::default()
    };
    let snapshot = store.initialize(saved).unwrap();
    let effective = snapshot.settings.clone();
    SettingsBaseline::new(store, Some(snapshot), effective)
}

#[tokio::test]
async fn a_read_only_host_acknowledges_only_the_active_queue_modes() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let settings = separate_follow_ups(&fixture);
    let (daemon, mut client) = fixture
        .start_configured(&endpoint, None, RetryPolicy::DISABLED, Some(settings))
        .await;
    let session = fixture.session(&mut client, "read-only").await;
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    for (command, current, other) in [
        ("set_follow_up_mode", "one-at-a-time", "all"),
        ("set_steering_mode", "all", "one-at-a-time"),
    ] {
        let change = host
            .call(json!({"id": "change", "type": command, "mode": other}))
            .await;
        failure(&change, "unsupported");
        let same = host
            .call(json!({"id": "same", "type": command, "mode": current}))
            .await;
        assert_eq!(same["success"], true, "{same}");
        assert!(same.get("data").is_none());
    }
    let state = host.call(json!({"id": "state", "type": "get_state"})).await;
    assert_eq!(data(&state)["followUpMode"], "one-at-a-time");
    assert_eq!(data(&state)["steeringMode"], "all");
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

async fn run(fixture: &Fixture, name: &str) -> Vec<Value> {
    let (listener, endpoint) = listener().await;
    // The reference capture gives the steering message and the follow-up
    // separate replies. Select that policy explicitly for the comparison.
    let settings = (name == "steer-followup").then(|| separate_follow_ups(fixture));
    let (daemon, mut client) = fixture
        .start_configured(&endpoint, None, RetryPolicy::DISABLED, settings)
        .await;
    let session = fixture.session(&mut client, "wire").await;
    fs::write(fixture.cwd.join("sample.txt"), "fixture text\n").unwrap();
    let options = fixture.options(
        RpcSelection::Existing(session.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (mut host, _) = fixture.rpc(options, 1024 * 1024).await;
    let mut records = Vec::new();
    let settled = |record: &Value| record["type"] == "agent_settled";
    let commands = rpc_fixture::inputs(name);
    if name == "errors" {
        host.send_all(&commands[..1]).await;
        records.push(host.next().await);
        host.send_line(commands[1].as_str().unwrap()).await;
        records.push(host.next().await);
    } else if name == "cancel-matrix" {
        host.send_all(&commands[..3]).await;
        for _ in &commands[..3] {
            records.push(host.next().await);
        }
        // A cancelled request becomes completed after its response.
        host.send_all(&commands[3..]).await;
        records.push(host.next().await);
    } else {
        host.send_all(&commands[..1]).await;
        let mut stream = request(&listener).await;
        through(&mut host, &mut records, response("prompt")).await;
        match name {
            "abort" | "abort-then-prompt" => {
                host.send_all(&commands[1..2]).await;
                through(&mut host, &mut records, response("abort")).await;
                if name == "abort-then-prompt" {
                    host.send_all(&commands[2..]).await;
                    reply(&mut request(&listener).await, "hello").await;
                    through(&mut host, &mut records, settled).await;
                }
            }
            "basic-prompt" | "tool-turn" | "steer-followup" => {
                if name == "steer-followup" {
                    for command in &commands[1..] {
                        let id = command["id"].as_str().unwrap();
                        host.send_all(std::slice::from_ref(command)).await;
                        through(&mut host, &mut records, response(id)).await;
                    }
                }
                if name == "tool-turn" {
                    let tool = json!({"tool_calls":[{"index":0,"id":"read_1","type":"function","function":{
                        "name": "read", "arguments": json!({"path":"sample.txt"}).to_string()
                    }}]});
                    let body = quip_test_support::sse::text("I'll read the sample.")
                        + &events::delta(tool, json!("tool_calls"))
                        + "data: [DONE]\n\n";
                    let data = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    bounded(stream.write_all(data.as_bytes())).await.unwrap();
                    bounded(stream.shutdown()).await.unwrap();
                    stream = request(&listener).await;
                }
                reply(&mut stream, "hello").await;
                if name == "steer-followup" {
                    for _ in 0..2 {
                        reply(&mut request(&listener).await, "hello").await;
                    }
                }
                through(&mut host, &mut records, settled).await;
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
    records
}

#[tokio::test]
async fn scripted_session_shapes() {
    for name in [
        "basic-prompt",
        "errors",
        "cancel-matrix",
        "abort",
        "abort-then-prompt",
        "steer-followup",
        "tool-turn",
    ] {
        let records = run(&Fixture::new(), name).await;
        rpc_fixture::verify(name, &records);
        if name != "cancel-matrix" {
            rpc_fixture::compare(name, &records);
        }
    }
}
