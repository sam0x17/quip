//! The client against a fake 0.175.0 daemon on a temporary socket: the
//! handshake, the closed method set on the wire, the router and the frame
//! limit.

mod support;

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use quip_codex_pipe::tools::{DynamicTool, ToolNamespace, decode_name};
use quip_codex_pipe::{
    AccountKind, AccountSummary, CONNECTION_EVENTS, CloseReason, ConnectOptions, Connection,
    ConnectionEvent, ConnectionEvents, Error, MAX_FRAME_BYTES, OPTED_OUT_NOTIFICATIONS,
    ProviderKind, RequestId, ServiceTier, ThreadConfig, ThreadEvent, ThreadEvents,
    ThreadNotification, ThreadStart, ToolCallAnswer, ToolOutput, TurnId, UnsubscribeStatus,
};
use serde_json::{Value, json};
use support::{FakeDaemon, SIXTEEN_MIB, Script};

const WAIT: Duration = Duration::from_secs(10);

async fn connect(fake: &FakeDaemon) -> Connection {
    fake.connect(ConnectOptions::new("0.1.0")).await.unwrap()
}

/// Polls a request once, so that its frame goes out, and hands it back.
async fn poll_once<F: Future>(future: &mut Pin<Box<F>>) {
    std::future::poll_fn(|context| {
        assert!(future.as_mut().poll(context).is_pending(), "still waiting");
        Poll::Ready(())
    })
    .await;
}

/// Makes sure the client has read every frame the fake sent before now, and
/// the fake every frame the client wrote before now: the fake answers in
/// order, and the client reads in order.
async fn round_trip(connection: &Connection) {
    connection.model_providers().await.unwrap();
    connection.model_providers().await.unwrap();
}

/// The connection events that arrived so far.
fn drain(events: &mut ConnectionEvents) -> Vec<ConnectionEvent> {
    std::iter::from_fn(|| events.try_recv()).collect()
}

fn answers_to(fake: &FakeDaemon, id: &Value) -> Vec<Value> {
    fake.frames()
        .into_iter()
        .filter(|frame| frame["id"] == *id && frame.get("method").is_none())
        .collect()
}

fn frames_named(fake: &FakeDaemon, method: &str) -> Vec<Value> {
    fake.frames()
        .into_iter()
        .filter(|frame| frame["method"] == method)
        .collect()
}

fn tools() -> ToolNamespace {
    ToolNamespace::new([
        DynamicTool {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        },
        DynamicTool {
            name: "mcp__docs__search".into(),
            description: "Search the docs".into(),
            input_schema: json!({"type": "object"}),
        },
    ])
    .unwrap()
}

fn start_params() -> ThreadStart {
    ThreadStart {
        model: "gpt-5.5".into(),
        model_provider: "openai".into(),
        cwd: std::env::temp_dir(),
        base_instructions: "You are Quip.".into(),
        service_tier: ServiceTier::Clear,
        tools: tools(),
        config: ThreadConfig {
            reasoning_effort: Some("medium".into()),
            disabled_mcp_servers: vec!["docs".into()],
            ..ThreadConfig::default()
        },
        raw_events: true,
    }
}

async fn next(route: &mut ThreadEvents) -> ThreadEvent {
    tokio::time::timeout(WAIT, route.recv())
        .await
        .expect("an event in time")
        .expect("an open route")
}

fn delta(thread: &str, text: &str) -> Value {
    json!({"threadId": thread, "turnId": "turn-1", "itemId": "msg-1", "delta": text})
}

fn delta_text(event: ThreadEvent) -> String {
    match event {
        ThreadEvent::Notification(ThreadNotification::AgentMessageDelta { delta, .. }) => delta,
        other => panic!("not a delta: {other:?}"),
    }
}

#[tokio::test]
async fn connects_on_the_root_path_and_initializes_as_quip() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;

    assert_eq!(fake.upgrade_paths(), ["/"]);
    let frames = fake
        .wait_frame(|frame| frame["method"] == "initialized")
        .await;
    assert_eq!(frames, json!({"method": "initialized"}));
    let initialize = &fake.frames()[0];
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(
        initialize["params"]["clientInfo"],
        json!({"name": "quip", "title": "Quip", "version": "0.1.0"})
    );
    assert_eq!(
        initialize["params"]["capabilities"]["experimentalApi"],
        true
    );
    let opted_out: HashSet<String> = OPTED_OUT_NOTIFICATIONS
        .iter()
        .map(|m| (*m).to_owned())
        .collect();
    assert_eq!(fake.opt_outs(), [opted_out]);

    let info = connection.info();
    assert_eq!(info.codex_version().unwrap().to_string(), "0.175.0");
    assert_eq!(info.originator(), Some("codex_vscode"));
    assert_eq!(connection.max_outbound_frame(), MAX_FRAME_BYTES);
    assert_eq!(connection.closed(), None);
    assert!(fake.violations().is_empty(), "{:?}", fake.violations());
}

#[tokio::test]
async fn a_daemon_serving_another_codex_home_is_refused() {
    let other = tempfile::tempdir().unwrap();
    let fake = FakeDaemon::start(Script {
        codex_home: Some(other.path().to_owned()),
        ..Script::default()
    })
    .await;
    let error = fake
        .connect(ConnectOptions::new("0.1.0"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::HomeMismatch), "{error:?}");
    assert_eq!(error.code(), Some("codex.pipe_home_mismatch"));
}

#[tokio::test]
async fn a_daemon_that_never_answers_times_out() {
    let home = tempfile::tempdir().unwrap();
    let root = support::temporary_root();
    let (listener, _) = support::bind(home.path(), root.path());
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let options = ConnectOptions {
        handshake_timeout: Duration::from_millis(200),
        ..ConnectOptions::new("0.1.0")
    };
    let error = support::connect_in(home.path(), root.path(), options)
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Timeout("WebSocket upgrade")),
        "{error:?}"
    );
    silent.abort();
}

#[tokio::test]
async fn account_read_never_refreshes_and_keeps_only_type_and_plan() {
    let fake = FakeDaemon::start(Script {
        account: json!({
            "account": {
                "type": "chatgpt",
                "email": "sentinel-email@example.invalid",
                "planType": "pro",
                "workspaceName": "sentinel-workspace",
            },
            "userId": "sentinel-user-id",
            "requiresOpenaiAuth": true,
            "workspaceRouting": {"workspaceId": "sentinel-routing"},
        }),
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    let summary = connection.account().await.unwrap().unwrap();

    // Exhaustive: a third field would fail to compile here.
    let AccountSummary { kind, plan_type } = &summary;
    assert_eq!(*kind, AccountKind::Chatgpt);
    assert_eq!(plan_type.as_deref(), Some("pro"));
    assert!(!format!("{summary:?}").contains("sentinel"));

    let request = fake
        .wait_frame(|frame| frame["method"] == "account/read")
        .await;
    assert_eq!(request["params"], json!({"refreshToken": false}));
    assert!(fake.violations().is_empty(), "{:?}", fake.violations());
}

#[tokio::test]
async fn an_unexpected_account_answer_fails_without_quoting_it() {
    let fake = FakeDaemon::start(Script {
        account: json!({"account": {"type": 7, "email": "sentinel-email@example.invalid"}}),
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    let error = connection.account().await.unwrap_err();
    assert!(
        matches!(
            error,
            Error::Malformed {
                method: "account/read",
                ..
            }
        ),
        "{error:?}"
    );
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains("sentinel"), "{text}");
    }
}

#[tokio::test]
async fn account_read_without_a_login_is_none() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    assert_eq!(connection.account().await.unwrap(), None);
}

#[tokio::test]
async fn model_providers_are_listed() {
    let fake = FakeDaemon::start(Script {
        providers: json!({
            "data": [
                {"id": "openai", "name": "OpenAI", "canEdit": false, "baseUrl": null,
                 "settings": {"type": "openai"}},
                {"id": "gw", "name": "Gateway", "canEdit": true,
                 "baseUrl": "https://sentinel-gateway.example.invalid/v1",
                 "settings": {"type": "customGateway", "auth": {"mode": "none"}}},
            ],
            "defaultProviderId": "openai",
            "canChangeDefault": true,
        }),
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    let list = connection.model_providers().await.unwrap();
    assert_eq!(list.default_provider_id, "openai");
    assert_eq!(list.get("openai").unwrap().kind, ProviderKind::OpenAi);
    assert!(matches!(
        list.get("gw").unwrap().kind,
        ProviderKind::CustomGateway { .. }
    ));
    assert!(!format!("{list:?}").contains("sentinel"));
}

#[tokio::test]
async fn thread_start_sends_the_pipe_constants_and_codex_accepts_the_tools() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (started, route) = connection.thread_start(start_params()).await.unwrap();
    assert_eq!(started.thread_id.as_str(), "thr-1");
    assert_eq!(route.thread_id(), &started.thread_id);
    assert!(started.ephemeral);
    assert_eq!(started.approval_policy.as_deref(), Some("never"));
    assert_eq!(started.sandbox, "readOnly");
    assert_eq!(started.reasoning_effort.as_deref(), Some("medium"));

    let request = fake
        .wait_frame(|frame| frame["method"] == "thread/start")
        .await;
    let params = &request["params"];
    assert_eq!(params["serviceTier"], Value::Null);
    assert_eq!(params["config"]["mcp_servers.docs.enabled"], false);
    let names: Vec<&str> = params["dynamicTools"][0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read", "mcp-docs__search"]);
    assert!(fake.violations().is_empty(), "{:?}", fake.violations());
}

#[test]
fn codex_rejects_quip_names_unencoded() {
    let raw = json!([{"type": "namespace", "name": "quip", "description": "Quip tools",
                      "tools": [{"type": "function", "name": "mcp__docs__search",
                                 "description": "", "inputSchema": {"type": "object"}}]}]);
    assert!(
        support::validate_dynamic_tools(&raw)
            .unwrap_err()
            .contains("reserved")
    );
    let encoded = serde_json::to_value(tools()).unwrap();
    support::validate_dynamic_tools(&encoded).unwrap();
}

#[tokio::test]
async fn opted_out_notifications_never_leave_the_daemon_and_used_ones_do() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (_, mut route) = connection.thread_start(start_params()).await.unwrap();

    // The fake filters as Codex does, so nothing it sends shows that the
    // client opted out, not just that the router dropped it.
    for method in OPTED_OUT_NOTIFICATIONS {
        let sent = fake.notify(
            method,
            json!({"threadId": "thr-1", "thread": {"preview": "sentinel"}}),
        );
        assert!(sent.is_empty(), "{method} went to {sent:?}");
    }
    assert_eq!(
        fake.notify("item/agentMessage/delta", delta("thr-1", "kept")),
        [0]
    );
    assert_eq!(delta_text(next(&mut route).await), "kept");

    // With no opt-outs, the daemon sends them all and the router drops what
    // it doesn't use: anything it passed on would arrive before "after".
    let options = ConnectOptions {
        opt_out: Vec::new(),
        ..ConnectOptions::new("0.1.0")
    };
    let second = fake.connect(options).await.unwrap();
    let (_, mut other) = second.thread_start(start_params()).await.unwrap();
    for method in OPTED_OUT_NOTIFICATIONS {
        let sent = fake.notify(
            method,
            json!({"threadId": "thr-2", "turnId": "turn-1", "item": {}}),
        );
        assert_eq!(sent, [1], "{method}");
    }
    fake.notify("item/agentMessage/delta", delta("thr-2", "after"));
    assert_eq!(delta_text(next(&mut other).await), "after");
    assert!(route.try_recv().is_none());

    let opted_out: HashSet<String> = OPTED_OUT_NOTIFICATIONS
        .iter()
        .map(|m| (*m).to_owned())
        .collect();
    assert_eq!(fake.opt_outs(), [opted_out, HashSet::new()]);
}

#[tokio::test]
async fn interleaved_threads_each_get_their_own_events_in_order() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (first, mut one) = connection.thread_start(start_params()).await.unwrap();
    let (second, mut two) = connection.thread_start(start_params()).await.unwrap();
    assert_ne!(first.thread_id, second.thread_id);

    for index in 0..20 {
        fake.notify(
            "item/agentMessage/delta",
            delta("thr-1", &format!("a{index}")),
        );
        fake.notify(
            "item/agentMessage/delta",
            delta("thr-2", &format!("b{index}")),
        );
    }
    fake.notify("item/agentMessage/delta", delta("thr-unknown", "nobody"));
    for index in 0..20 {
        assert_eq!(delta_text(next(&mut one).await), format!("a{index}"));
        assert_eq!(delta_text(next(&mut two).await), format!("b{index}"));
    }

    let turn = connection.turn_start(&first.thread_id).await.unwrap();
    assert_eq!(turn, TurnId::new("turn-1"));
    assert!(matches!(
        next(&mut one).await,
        ThreadEvent::Notification(ThreadNotification::TurnStarted { turn_id }) if turn_id == turn
    ));
    connection
        .turn_interrupt(&first.thread_id, &turn)
        .await
        .unwrap();
    assert!(matches!(
        next(&mut one).await,
        ThreadEvent::Notification(ThreadNotification::TurnCompleted { .. })
    ));
    assert!(two.try_recv().is_none());

    assert_eq!(
        connection
            .thread_unsubscribe(&second.thread_id)
            .await
            .unwrap(),
        UnsubscribeStatus::Unsubscribed
    );
    fake.notify("item/agentMessage/delta", delta("thr-2", "late"));
    fake.notify("item/agentMessage/delta", delta("thr-1", "still"));
    assert_eq!(delta_text(next(&mut one).await), "still");
    assert!(two.recv().await.is_none());
    assert!(fake.violations().is_empty(), "{:?}", fake.violations());
}

#[tokio::test]
async fn events_sent_before_the_thread_start_answer_reach_the_thread() {
    let fake = FakeDaemon::start(Script {
        early_startup_notice: true,
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    let (_, mut route) = connection.thread_start(start_params()).await.unwrap();
    match next(&mut route).await {
        ThreadEvent::Notification(ThreadNotification::McpServerStartup { name, .. }) => {
            assert_eq!(name, "docs");
        }
        other => panic!("{other:?}"),
    }
    fake.notify("item/agentMessage/delta", delta("thr-1", "then"));
    assert_eq!(delta_text(next(&mut route).await), "then");
}

#[tokio::test]
async fn injected_items_echo_on_their_thread() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (started, mut route) = connection.thread_start(start_params()).await.unwrap();
    let items = vec![
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}),
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello"}]}),
    ];
    connection
        .inject_items(&started.thread_id, items.clone())
        .await
        .unwrap();
    for item in items {
        match next(&mut route).await {
            ThreadEvent::Notification(ThreadNotification::RawItemCompleted {
                turn_id,
                item: echoed,
            }) => {
                assert_eq!(turn_id.as_str(), "auto-compact-0");
                assert_eq!(echoed, item);
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn tool_calls_reach_their_thread_and_other_requests_on_it_are_declined() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let mut events = connection.events().unwrap();
    assert!(connection.events().is_none());
    let (_, mut route) = connection.thread_start(start_params()).await.unwrap();

    fake.request(
        json!(7),
        "item/tool/call",
        json!({"threadId": "thr-1", "turnId": "turn-1", "callId": "call-1",
               "namespace": "quip", "tool": "mcp-docs__search", "arguments": {"q": "pipes"}}),
    );
    let call = match next(&mut route).await {
        ThreadEvent::ToolCall(call) => call,
        other => panic!("{other:?}"),
    };
    assert_eq!(call.request_id, RequestId::Integer(7));
    assert_eq!(call.namespace.as_deref(), Some("quip"));
    assert_eq!(decode_name(&call.tool), "mcp__docs__search");
    assert_eq!(call.arguments, json!({"q": "pipes"}));
    connection
        .answer_tool_call(
            &call.request_id,
            &ToolCallAnswer {
                output: vec![ToolOutput::Text("found".into())],
                success: true,
            },
        )
        .unwrap();
    let answer = fake.wait_frame(|frame| frame["id"] == 7).await;
    assert_eq!(
        answer,
        json!({"id": 7, "result": {"contentItems": [{"type": "inputText", "text": "found"}],
                                   "success": true}})
    );

    fake.request(
        json!("approval-1"),
        "item/commandExecution/requestApproval",
        json!({"threadId": "thr-1", "turnId": "turn-1", "command": "sentinel"}),
    );
    let declined = fake.wait_frame(|frame| frame["id"] == "approval-1").await;
    assert_eq!(declined["error"]["code"], -32601);
    assert!(declined.get("result").is_none());

    // A tool call for a thread this connection never started is another
    // client's to answer.
    fake.request(
        json!(8),
        "item/tool/call",
        json!({"threadId": "thr-unknown", "turnId": "t", "callId": "c", "tool": "read",
               "arguments": {}}),
    );
    round_trip(&connection).await;
    assert!(answers_to(&fake, &json!(8)).is_empty());
    assert!(frames_named(&fake, "turn/interrupt").is_empty());
    assert_eq!(
        drain(&mut events),
        [
            ConnectionEvent::Declined {
                method: "item/commandExecution/requestApproval".into()
            },
            ConnectionEvent::Unanswered {
                method: "item/tool/call".into()
            },
        ]
    );
    assert!(route.try_recv().is_none());
}

#[tokio::test]
async fn daemon_wide_requests_and_other_clients_requests_get_no_answer() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let mut events = connection.events().unwrap();
    let (_, mut route) = connection.thread_start(start_params()).await.unwrap();

    // Codex sends its token refresh to every connection and takes the first
    // answer, so any answer from Quip would beat the client that owns the
    // tokens.
    fake.request(
        json!(9001),
        "account/chatgptAuthTokens/refresh",
        json!({"reason": "unauthorized", "previousAccountId": null}),
    );
    fake.request(
        json!(9002),
        "item/commandExecution/requestApproval",
        json!({"threadId": "thr-other", "turnId": "t", "command": "sentinel"}),
    );
    fake.request(json!(9003), "attestation/generate", json!({}));
    round_trip(&connection).await;
    for id in [9001, 9002, 9003] {
        assert!(answers_to(&fake, &json!(id)).is_empty(), "{id}");
    }
    assert_eq!(
        drain(&mut events),
        [
            ConnectionEvent::Unanswered {
                method: "account/chatgptAuthTokens/refresh".into()
            },
            ConnectionEvent::Unanswered {
                method: "item/commandExecution/requestApproval".into()
            },
            ConnectionEvent::Unanswered {
                method: "attestation/generate".into()
            },
        ]
    );
    assert!(route.try_recv().is_none());
    assert!(fake.violations().is_empty(), "{:?}", fake.violations());
}

#[tokio::test]
async fn a_tool_call_nobody_can_take_interrupts_its_turn_instead_of_an_answer() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let mut events = connection.events().unwrap();

    // Released: an answer, even an error, would make Codex sample again.
    let (first, _first_route) = connection.thread_start(start_params()).await.unwrap();
    let turn = connection.turn_start(&first.thread_id).await.unwrap();
    connection
        .thread_unsubscribe(&first.thread_id)
        .await
        .unwrap();
    fake.request(
        json!(43),
        "item/tool/call",
        json!({"threadId": "thr-1", "turnId": turn.as_str(), "callId": "call-1",
               "tool": "read", "arguments": {}}),
    );
    let interrupt = fake
        .wait_frame(|frame| frame["method"] == "turn/interrupt")
        .await;
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "thr-1", "turnId": "turn-1"})
    );

    // Routed, but its parameters don't parse.
    let (second, mut route) = connection.thread_start(start_params()).await.unwrap();
    let turn = connection.turn_start(&second.thread_id).await.unwrap();
    fake.request(
        json!(44),
        "item/tool/call",
        json!({"threadId": "thr-2", "turnId": turn.as_str(), "callId": 5}),
    );
    // Released, and the call names no turn: nothing to interrupt either.
    fake.request(
        json!(45),
        "item/tool/call",
        json!({"threadId": "thr-1", "callId": "call-2", "tool": "read"}),
    );
    round_trip(&connection).await;
    for id in [43, 44, 45] {
        assert!(answers_to(&fake, &json!(id)).is_empty(), "{id}");
    }
    let interrupts: Vec<Value> = frames_named(&fake, "turn/interrupt")
        .into_iter()
        .map(|frame| frame["params"].clone())
        .collect();
    assert_eq!(
        interrupts,
        [
            json!({"threadId": "thr-1", "turnId": "turn-1"}),
            json!({"threadId": "thr-2", "turnId": "turn-2"}),
        ]
    );
    let abandoned = |interrupted| ConnectionEvent::Abandoned {
        method: "item/tool/call".into(),
        interrupted,
    };
    assert_eq!(
        drain(&mut events),
        [abandoned(true), abandoned(true), abandoned(false)]
    );
    // The route sees its turn start and end, and no tool call.
    let mut seen = Vec::new();
    while seen.len() < 2 {
        seen.push(next(&mut route).await);
    }
    assert!(
        matches!(
            &seen[..],
            [
                ThreadEvent::Notification(ThreadNotification::TurnStarted { .. }),
                ThreadEvent::Notification(ThreadNotification::TurnCompleted { .. }),
            ]
        ),
        "{seen:?}"
    );
    assert!(fake.violations().is_empty(), "{:?}", fake.violations());
}

#[tokio::test]
async fn dropping_a_threads_events_interrupts_its_turn_and_unsubscribes() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (started, route) = connection.thread_start(start_params()).await.unwrap();
    connection.turn_start(&started.thread_id).await.unwrap();
    drop(route);
    round_trip(&connection).await;
    let releases: Vec<Value> = fake
        .frames()
        .into_iter()
        .filter(|frame| {
            frame["method"] == "turn/interrupt" || frame["method"] == "thread/unsubscribe"
        })
        .map(|frame| json!([frame["method"], frame["params"]]))
        .collect();
    assert_eq!(
        releases,
        [
            json!(["turn/interrupt", {"threadId": "thr-1", "turnId": "turn-1"}]),
            json!(["thread/unsubscribe", {"threadId": "thr-1"}]),
        ]
    );

    // An explicit unsubscribe releases the thread: its drop sends nothing.
    let (second, route) = connection.thread_start(start_params()).await.unwrap();
    connection
        .thread_unsubscribe(&second.thread_id)
        .await
        .unwrap();
    drop(route);
    round_trip(&connection).await;
    let unsubscribes: Vec<Value> = frames_named(&fake, "thread/unsubscribe")
        .into_iter()
        .map(|frame| frame["params"].clone())
        .collect();
    assert_eq!(
        unsubscribes,
        [json!({"threadId": "thr-1"}), json!({"threadId": "thr-2"})]
    );
    assert_eq!(frames_named(&fake, "turn/interrupt").len(), 1);
}

#[tokio::test]
async fn a_thread_start_dropped_after_its_answer_is_unsubscribed() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let mut start = Box::pin(connection.thread_start(start_params()));
    poll_once(&mut start).await;
    // The fake answers in order, so this returns after the client has read
    // the thread/start answer and handed the route to the waiting future.
    round_trip(&connection).await;
    assert!(frames_named(&fake, "thread/unsubscribe").is_empty());
    drop(start);
    let unsubscribe = fake
        .wait_frame(|frame| frame["method"] == "thread/unsubscribe")
        .await;
    assert_eq!(unsubscribe["params"], json!({"threadId": "thr-1"}));

    // A call that still arrives for the thread is never declined.
    fake.request(
        json!(50),
        "item/tool/call",
        json!({"threadId": "thr-1", "turnId": "turn-9", "callId": "c", "tool": "read"}),
    );
    round_trip(&connection).await;
    assert!(answers_to(&fake, &json!(50)).is_empty());
    assert_eq!(frames_named(&fake, "turn/interrupt").len(), 1);
}

#[tokio::test]
async fn a_thread_start_answer_that_does_not_parse_is_unsubscribed() {
    let fake = FakeDaemon::start(Script {
        bare_thread_start: true,
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    let error = connection.thread_start(start_params()).await.unwrap_err();
    assert!(
        matches!(
            error,
            Error::Malformed {
                method: "thread/start",
                ..
            }
        ),
        "{error:?}"
    );
    let unsubscribe = fake
        .wait_frame(|frame| frame["method"] == "thread/unsubscribe")
        .await;
    assert_eq!(unsubscribe["params"], json!({"threadId": "thr-1"}));
}

#[tokio::test]
async fn an_abandoned_turn_start_is_interrupted_when_its_answer_arrives() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (started, mut route) = connection.thread_start(start_params()).await.unwrap();
    let mut turn = Box::pin(connection.turn_start(&started.thread_id));
    poll_once(&mut turn).await;
    drop(turn);
    let interrupt = fake
        .wait_frame(|frame| frame["method"] == "turn/interrupt")
        .await;
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "thr-1", "turnId": "turn-1"})
    );
    assert!(matches!(
        next(&mut route).await,
        ThreadEvent::Notification(ThreadNotification::TurnStarted { .. })
    ));
    assert!(matches!(
        next(&mut route).await,
        ThreadEvent::Notification(ThreadNotification::TurnCompleted { .. })
    ));

    // So is one whose thread was released before the answer.
    let (second, route) = connection.thread_start(start_params()).await.unwrap();
    let mut turn = Box::pin(connection.turn_start(&second.thread_id));
    poll_once(&mut turn).await;
    drop(route);
    assert_eq!(turn.await.unwrap(), TurnId::new("turn-2"));
    round_trip(&connection).await;
    let interrupts: Vec<Value> = frames_named(&fake, "turn/interrupt")
        .into_iter()
        .map(|frame| frame["params"].clone())
        .collect();
    assert_eq!(
        interrupts,
        [
            json!({"threadId": "thr-1", "turnId": "turn-1"}),
            json!({"threadId": "thr-2", "turnId": "turn-2"}),
        ]
    );
}

#[tokio::test]
async fn resolved_requests_reach_their_thread() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (_, mut route) = connection.thread_start(start_params()).await.unwrap();
    fake.notify(
        "serverRequest/resolved",
        json!({"threadId": "thr-1", "requestId": 7}),
    );
    assert_eq!(
        next(&mut route).await,
        ThreadEvent::Notification(ThreadNotification::ServerRequestResolved {
            request_id: RequestId::Integer(7)
        })
    );
}

#[tokio::test]
async fn connection_events_nobody_reads_are_bounded() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    for _ in 0..CONNECTION_EVENTS + 50 {
        fake.notify(
            "account/updated",
            json!({"authMode": "chatgpt", "planType": "plus"}),
        );
    }
    round_trip(&connection).await;
    let mut events = connection.events().unwrap();
    assert_eq!(drain(&mut events).len(), CONNECTION_EVENTS);

    // Once read, they flow again.
    fake.notify("account/updated", json!({"authMode": "apikey"}));
    round_trip(&connection).await;
    assert_eq!(
        drain(&mut events),
        [ConnectionEvent::AccountUpdated {
            auth_mode: Some("apikey".into()),
            plan_type: None
        }]
    );
}

#[tokio::test]
async fn account_changes_arrive_on_the_connection_events() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let mut events = connection.events().unwrap();
    fake.notify(
        "account/updated",
        json!({"authMode": "chatgpt", "planType": "plus", "email": "sentinel@example.invalid"}),
    );
    let event = tokio::time::timeout(WAIT, events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        ConnectionEvent::AccountUpdated {
            auth_mode: Some("chatgpt".into()),
            plan_type: Some("plus".into()),
        }
    );
}

#[tokio::test]
async fn a_thread_start_nobody_waits_for_is_unsubscribed() {
    let fake = FakeDaemon::start(Script {
        thread_start_delay: Duration::from_millis(300),
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    let abandoned = tokio::time::timeout(
        Duration::from_millis(50),
        connection.thread_start(start_params()),
    )
    .await;
    assert!(abandoned.is_err());
    let unsubscribe = fake
        .wait_frame(|frame| frame["method"] == "thread/unsubscribe")
        .await;
    assert_eq!(unsubscribe["params"], json!({"threadId": "thr-1"}));

    // The connection still works, and the next thread is routed.
    let (started, _) = connection.thread_start(start_params()).await.unwrap();
    assert_eq!(started.thread_id.as_str(), "thr-2");
}

#[tokio::test]
async fn a_closed_connection_fails_its_requests_and_closes_its_routes() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let mut events = connection.events().unwrap();
    let (started, mut route) = connection.thread_start(start_params()).await.unwrap();
    fake.disconnect();
    assert_eq!(
        next(&mut route).await,
        ThreadEvent::Closed(CloseReason::Closed)
    );
    assert!(route.recv().await.is_none());
    loop {
        if let ConnectionEvent::Closed(reason) = events.recv().await.unwrap() {
            assert_eq!(reason, CloseReason::Closed);
            break;
        }
    }
    assert_eq!(connection.closed(), Some(CloseReason::Closed));
    let error = connection.turn_start(&started.thread_id).await.unwrap_err();
    assert!(
        matches!(error, Error::Closed(CloseReason::Closed)),
        "{error:?}"
    );
}

/// Closing gives up on the daemon at once, as a watchdog does when it stops
/// answering: no wait for the close handshake.
#[tokio::test]
async fn closing_fails_pending_calls_and_routes_at_once() {
    let fake = FakeDaemon::start(Script {
        thread_start_delay: Duration::from_millis(200),
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    let (_, mut route) = connection.thread_start(start_params()).await.unwrap();
    let mut pending = Box::pin(connection.thread_start(start_params()));
    poll_once(&mut pending).await;
    connection.close();
    assert_eq!(connection.closed(), Some(CloseReason::Dropped));
    assert!(matches!(
        pending.await,
        Err(Error::Closed(CloseReason::Dropped))
    ));
    assert_eq!(
        next(&mut route).await,
        ThreadEvent::Closed(CloseReason::Dropped)
    );
    assert!(matches!(
        connection.model_providers().await,
        Err(Error::Closed(CloseReason::Dropped))
    ));
}

const HEAD: &str = r#"{"method":"item/agentMessage/delta","params":{"threadId":"thr-1","turnId":"turn-1","itemId":"m","delta":""#;
const TAIL: &str = r#""}}"#;

/// A notification whose frame is exactly `bytes` long.
fn frame_of(bytes: usize) -> String {
    let mut frame = String::with_capacity(bytes);
    frame.push_str(HEAD);
    frame.extend(std::iter::repeat_n('x', bytes - HEAD.len() - TAIL.len()));
    frame.push_str(TAIL);
    assert_eq!(frame.len(), bytes);
    frame
}

#[tokio::test]
async fn an_inbound_frame_at_the_limit_arrives_and_one_over_closes_the_connection() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (_, mut route) = connection.thread_start(start_params()).await.unwrap();

    fake.send_raw(frame_of(SIXTEEN_MIB));
    assert_eq!(
        delta_text(next(&mut route).await).len(),
        SIXTEEN_MIB - HEAD.len() - TAIL.len()
    );

    fake.send_raw(frame_of(SIXTEEN_MIB + 1));
    assert_eq!(
        next(&mut route).await,
        ThreadEvent::Closed(CloseReason::FrameTooLarge)
    );
    assert_eq!(connection.closed(), Some(CloseReason::FrameTooLarge));
}

#[tokio::test]
async fn an_outbound_frame_over_the_limit_is_refused_before_sending() {
    let fake = FakeDaemon::start(Script::default()).await;
    let connection = connect(&fake).await;
    let (started, _) = connection.thread_start(start_params()).await.unwrap();
    let huge = json!({"type": "message", "role": "user",
                      "content": [{"type": "input_text", "text": "x".repeat(SIXTEEN_MIB)}]});
    let error = connection
        .inject_items(&started.thread_id, vec![huge])
        .await
        .unwrap_err();
    match error {
        Error::FrameTooLarge { bytes, limit } => {
            assert!(bytes > SIXTEEN_MIB);
            assert_eq!(limit, SIXTEEN_MIB);
        }
        other => panic!("{other:?}"),
    }
    connection.turn_start(&started.thread_id).await.unwrap();
    assert!(
        !fake
            .frames()
            .iter()
            .any(|frame| frame["method"] == "thread/inject_items")
    );
}

#[tokio::test]
async fn the_daemons_advertised_limit_applies_when_it_is_lower() {
    let fake = FakeDaemon::start(Script {
        advertise: 4096,
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    assert_eq!(connection.max_outbound_frame(), 4096);
    let error = connection
        .thread_start(ThreadStart {
            base_instructions: "x".repeat(4096),
            ..start_params()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::FrameTooLarge { limit: 4096, .. }),
        "{error:?}"
    );
    assert!(
        !fake
            .frames()
            .iter()
            .any(|frame| frame["method"] == "thread/start")
    );

    let larger = FakeDaemon::start(Script {
        advertise: 4 * SIXTEEN_MIB,
        ..Script::default()
    })
    .await;
    assert_eq!(connect(&larger).await.max_outbound_frame(), MAX_FRAME_BYTES);
}

#[tokio::test]
async fn the_daemons_errors_come_back_cut_short_and_stray_answers_are_ignored() {
    let message = format!("queue full\n{}", "y".repeat(400));
    let fake = FakeDaemon::start(Script {
        refuse: Some(("account/read", Error::OVERLOADED, message)),
        ..Script::default()
    })
    .await;
    let connection = connect(&fake).await;
    fake.send_raw(json!({"id": 999, "result": {}}).to_string());
    fake.send_raw(json!({"id": "stray", "error": {"code": 1, "message": "x"}}).to_string());
    let error = connection.account().await.unwrap_err();
    assert!(error.is_overloaded(), "{error:?}");
    match error {
        Error::Rpc {
            method,
            code,
            message,
        } => {
            assert_eq!(method, "account/read");
            assert_eq!(code, -32001);
            assert!(message.starts_with("queue full y"), "{message}");
            assert_eq!(message.chars().count(), 301);
            assert!(!message.chars().any(char::is_control));
        }
        other => panic!("{other:?}"),
    }
    assert!(connection.model_providers().await.is_ok());
}
