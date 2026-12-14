use super::sessions::rebound;
use super::*;
use quip_runtime::chat_setup::ModelChoice;

/// The daemon's idle limit for these tests, instead of 60 seconds.
const IDLE: Duration = Duration::from_secs(2);

/// A thinking flag, which a chat created again by a replay would not have.
fn setup() -> PreparedSetup {
    PreparedSetup {
        initial_id: None,
        models: ModelChoice {
            model: None,
            thinking: Some(ThinkingLevel::High),
            scope: None,
        },
        name: Some("rpc ephemeral".into()),
        tools: None,
        approve: None,
    }
}

fn tuning(keepalive: Duration) -> RpcTuning {
    RpcTuning {
        keepalive,
        general_idle: Duration::from_millis(300),
        // One record fills the event queue, so a host that stops reading
        // soon stops the event stream's long poll as well.
        event_records: 1,
        ..RpcTuning::default()
    }
}

fn session_id(ready: &Value) -> SessionId {
    assert_eq!(ready["session"]["ephemeral"], true, "{ready}");
    assert_eq!(ready["session"]["name"], "rpc ephemeral");
    ready["session"]["id"].as_str().unwrap().parse().unwrap()
}

/// Stops reading stdout for longer than the daemon keeps an idle connection,
/// after asking for records that fill the event queue and for responses
/// that wait behind them.
///
/// Rewinding the stream to the chat's start replays its journal while
/// stdout is stalled, so the event stream waits for room in its queue and
/// asks the daemon for nothing. The rewind drops the stream's long poll and
/// its connection, or the connection idles out with the general ones, so
/// only the control connection's keepalive can hold the chat.
async fn stall(host: &mut Host) {
    host.send_all(&[
        json!({"id": "rewind", "type": "subscribe", "after": 0, "journal": true}),
        json!({"id": "a", "type": "get_available_models"}),
        json!({"id": "b", "type": "get_state"}),
        json!({"id": "c", "type": "get_session_stats"}),
    ])
    .await;
    sleep(IDLE + Duration::from_secs(1)).await;
}

/// Reads stdout again through the end of the replay, checking that the
/// responses held back by the stall succeeded.
async fn resume(host: &mut Host) {
    let mut responses: HashMap<String, Value> = HashMap::new();
    let mut newest = 0;
    let replayed = |responses: &HashMap<String, Value>, newest: u64| {
        responses
            .get("rewind")
            .is_some_and(|rewind| data(rewind)["head"].as_u64().unwrap() <= newest)
    };
    while responses.len() < 4 || !replayed(&responses, newest) {
        let record = host.next().await;
        assert_ne!(record["reason"], "session_lost", "{record}");
        if record["type"] == "response" {
            responses.insert(record["id"].as_str().unwrap().to_owned(), record);
        } else if record["type"] == "journal_event" {
            newest = newest.max(record["seq"].as_u64().unwrap());
        }
    }
    for id in ["rewind", "a", "b", "c"] {
        data(&responses[id]);
    }
}

#[tokio::test]
async fn the_keepalive_holds_an_ephemeral_chat_while_the_host_stops_reading() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, client) = fixture.start(&endpoint, Some(IDLE)).await;
    drop(client);
    let options = fixture.options(
        RpcSelection::New { ephemeral: true },
        setup(),
        tuning(Duration::from_millis(500)),
    );
    // A stdout pipe smaller than one response stalls the writer.
    let (mut host, ready) = fixture.rpc(options, 64).await;
    let id = session_id(&ready);
    let state = host.call(json!({"id": "first", "type": "get_state"})).await;
    assert_eq!(data(&state)["sessionId"], id.to_string());
    assert_eq!(data(&state)["ephemeral"], true);
    assert_eq!(data(&state)["thinkingLevel"], "high");

    stall(&mut host).await;
    resume(&mut host).await;
    // New connections bind by replay to the same chat, which the control
    // connection held. Had the daemon let it go, the replay would make it
    // again, and the process would report it unavailable, as in the next
    // test.
    let (state, records) = host
        .call_among_events(json!({"id": "after", "type": "get_state"}))
        .await;
    assert_eq!(data(&state)["sessionId"], id.to_string());
    assert_eq!(data(&state)["thinkingLevel"], "high");
    let (ping, more) = host
        .call_among_events(json!({"id": "ping", "type": "ping"}))
        .await;
    assert_eq!(data(&ping)["daemonPid"], std::process::id());
    for record in records.iter().chain(&more) {
        assert_ne!(record["reason"], "session_lost", "{record}");
    }

    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn without_a_keepalive_a_host_that_stops_reading_loses_the_ephemeral_chat() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, client) = fixture.start(&endpoint, Some(IDLE)).await;
    drop(client);
    // A keepalive slower than the daemon's idle limit lets the control
    // connection go while the event stream waits for room.
    let reserved = SessionId::new();
    let mut launch = setup();
    launch.initial_id = Some(reserved);
    let options = fixture.options(
        RpcSelection::New { ephemeral: true },
        launch,
        tuning(Duration::from_secs(60)),
    );
    let (mut host, ready) = fixture.rpc(options, 64).await;
    let id = session_id(&ready);
    assert_eq!(id, reserved);
    let state = host.call(json!({"id": "first", "type": "get_state"})).await;
    assert_eq!(data(&state)["sessionId"], id.to_string());

    stall(&mut host).await;
    // Every connection was closed, so the daemon let the chat go. Replaying
    // its creation makes it again, with a later creation time, which the
    // process recognises and lets go.
    let mut lost = false;
    let mut disconnected = false;
    let mut answered = 0;
    while answered < 4 || !lost {
        let record = host.next().await;
        match record["type"].as_str() {
            Some("response") => answered += 1,
            Some("resync") if record["reason"] == "session_lost" => lost = true,
            Some("connection_state") if record["state"] == "lost" => disconnected = true,
            _ => {}
        }
    }
    let (state, _) = host
        .call_among_events(json!({"id": "after", "type": "get_state"}))
        .await;
    failure(&state, "session_unavailable");
    // Commands that need no chat still reach the daemon.
    let (ping, _) = host
        .call_among_events(json!({"id": "ping", "type": "ping"}))
        .await;
    assert_eq!(data(&ping)["daemonPid"], std::process::id());

    // A new chat binds the process again, and the event stream follows it.
    let (response, mut records) = host
        .call_among_events(json!({"id": "new", "type": "new_session"}))
        .await;
    let second = rebound(&response, &records, true);
    assert_ne!(second, id);
    let (state, more) = host
        .call_among_events(json!({"id": "again", "type": "get_state"}))
        .await;
    assert_eq!(data(&state)["sessionId"], second.to_string());
    records.extend(more);
    let (rename, more) = host
        .call_among_events(json!({"id": "rename", "type": "set_session_name", "name": "found"}))
        .await;
    data(&rename);
    assert!(
        more.iter()
            .any(|record| record["type"] == "session_info_changed" && record["name"] == "found"),
        "{more:?}"
    );
    records.extend(more);
    for record in &records {
        assert_ne!(record["reason"], "session_lost", "{record}");
    }
    if disconnected {
        assert!(
            records
                .iter()
                .any(|record| record["type"] == "connection_state" && record["state"] == "restored"),
            "{records:?}"
        );
    }

    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}

#[tokio::test]
async fn the_event_streams_connection_holds_the_chat_without_a_keepalive() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, client) = fixture.start(&endpoint, Some(IDLE)).await;
    drop(client);
    // A keepalive slower than the daemon's idle limit lets the control
    // connection go; while the host reads, the event stream's long poll,
    // bound to the chat by replay, is never idle.
    let options = fixture.options(
        RpcSelection::New { ephemeral: true },
        setup(),
        tuning(Duration::from_secs(60)),
    );
    let (mut host, ready) = fixture.rpc(options, 1024 * 1024).await;
    let id = session_id(&ready);
    let state = host.call(json!({"id": "first", "type": "get_state"})).await;
    assert_eq!(data(&state)["sessionId"], id.to_string());

    // The control and general connections idle out. New ones bind by
    // replay to the same chat, which the daemon kept; had it let the chat
    // go, the replay would make it again, without the thinking level, and
    // the process would report it unavailable.
    sleep(IDLE + Duration::from_millis(1500)).await;
    let state = host.call(json!({"id": "after", "type": "get_state"})).await;
    assert_eq!(data(&state)["sessionId"], id.to_string());
    assert_eq!(data(&state)["thinkingLevel"], "high");
    let ping = host.call(json!({"id": "ping", "type": "ping"})).await;
    assert_eq!(data(&ping)["daemonPid"], std::process::id());

    assert_eq!(host.close().await, RpcExit::InputClosed);
    daemon.stop().await;
}
