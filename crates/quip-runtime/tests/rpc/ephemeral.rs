use super::*;
use quip_runtime::chat_setup::ModelChoice;

/// The daemon's idle limit for these tests, instead of 60 seconds.
const IDLE: Duration = Duration::from_secs(2);

/// A thinking flag, which a chat created again by a replay would not have.
fn setup() -> PreparedSetup {
    PreparedSetup {
        models: ModelChoice {
            model: None,
            thinking: Some(PiThinkingLevel::High),
        },
        name: Some("rpc ephemeral".into()),
    }
}

fn tuning(keepalive: Duration) -> RpcTuning {
    RpcTuning {
        keepalive,
        general_idle: Duration::from_millis(300),
        ..RpcTuning::default()
    }
}

fn session_id(ready: &Value) -> SessionId {
    assert_eq!(ready["session"]["ephemeral"], true, "{ready}");
    assert_eq!(ready["session"]["name"], "rpc ephemeral");
    ready["session"]["id"].as_str().unwrap().parse().unwrap()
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

    // Responses wait for a host that reads nothing for longer than the
    // daemon keeps an idle connection.
    host.send_all(&[
        json!({"id": "a", "type": "get_available_models"}),
        json!({"id": "b", "type": "get_state"}),
        json!({"id": "c", "type": "get_session_stats"}),
    ])
    .await;
    sleep(IDLE + Duration::from_secs(1)).await;
    let stalled = host.responses(3).await;
    for id in ["a", "b", "c"] {
        data(&stalled[id][0]);
    }

    // The general connections idled out; new ones bind by replay to the same
    // chat, which the control connection held. Had the daemon let it go, the
    // replay would make it again, and the process would report it
    // unavailable, as in the next test.
    let state = host.call(json!({"id": "after", "type": "get_state"})).await;
    assert_eq!(data(&state)["sessionId"], id.to_string());
    assert_eq!(data(&state)["thinkingLevel"], "high");
    let ping = host.call(json!({"id": "ping", "type": "ping"})).await;
    assert_eq!(data(&ping)["daemonPid"], std::process::id());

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
    // connection go; the event stream's long poll, bound to the chat by
    // replay, is never idle.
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
