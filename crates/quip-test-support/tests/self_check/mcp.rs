//! The MCP fakes: the stdio script speaks JSON-RPC line by line under each
//! POSIX shell, and the HTTP fake follows the protocol of its script.

use super::{Peer, shells};
use crate::http::{dechunk, roundtrip, split};
use quip_test_support::{
    ledger::EffectLedger,
    mcp::{
        CallBehavior, DISCOVER_VERSION, FakeMcpHttp, HttpCall, HttpScript, INITIALIZE_VERSION,
        StdioScript, UNAUTHORIZED_BODY,
    },
    script::{START_REFUSED, environment, pids},
};
use serde_json::{Value, json};
use std::{ffi::OsStr, net::SocketAddr, time::Duration};

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn notification(method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

fn call(id: u64, tool: &str) -> String {
    request(
        id,
        "tools/call",
        json!({"name": tool, "arguments": {"text": "it's \"quoted\""}}),
    )
}

/// The text of a call result's first content block.
fn text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text result: {reply}"))
}

fn initialize(peer: &mut Peer) -> Value {
    peer.send(&request(
        0,
        "initialize",
        json!({
            "protocolVersion": INITIALIZE_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "self-check", "version": "1"},
        }),
    ));
    peer.json()
}

#[test]
fn stdio_script_answers_json_rpc_and_records_each_call() {
    for shell in shells() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        let server = StdioScript::new("fixture")
            .tool("first", json!({"type": "object"}))
            .tool(
                "second",
                json!({"type": "object", "properties": {"x": {"type": "string"}}}),
            )
            .on_call("first", CallBehavior::Text("one".into()))
            .on_call(
                "first",
                CallBehavior::Result(json!({
                    "content": [{"type": "text", "text": "two"}],
                    "structuredContent": {"n": 2},
                })),
            )
            .on_call(
                "second",
                CallBehavior::withdraw(CallBehavior::notification_then(CallBehavior::Text(
                    "bye".into(),
                ))),
            )
            .ledger(path("calls"))
            .ledger_tag("LABEL")
            .pid_file(path("pids"))
            .env_dump(path("environment"))
            .notification_log(path("notifications"))
            .arg("an argument with 'quotes' and spaces")
            .require_env("LABEL", "chat one")
            .forbid_env("SECRET");
        let mut peer = Peer::spawn(
            shell,
            server.command(),
            directory.path(),
            &[("LABEL", "chat one")],
        );

        let reply = initialize(&mut peer);
        assert_eq!(reply["id"], 0, "{shell}");
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["result"]["protocolVersion"], INITIALIZE_VERSION);
        assert_eq!(reply["result"]["serverInfo"]["name"], "fixture");
        assert_eq!(
            reply["result"]["capabilities"]["tools"]["listChanged"],
            true
        );
        peer.send(&notification("notifications/initialized", json!({})));

        peer.send(&request(1, "tools/list", json!({})));
        let list = peer.json();
        assert_eq!(list["id"], 1);
        assert_eq!(
            list["result"]["tools"],
            json!([
                {"name": "first", "description": "Fixture tool", "inputSchema": {"type": "object"}},
                {
                    "name": "second",
                    "description": "Fixture tool",
                    "inputSchema": {"type": "object", "properties": {"x": {"type": "string"}}},
                },
            ])
        );

        peer.send(&call(2, "first"));
        let reply = peer.json();
        assert_eq!((reply["id"].clone(), text(&reply)), (json!(2), "one"));
        for id in [3, 4] {
            // The last behavior repeats.
            peer.send(&call(id, "first"));
            let reply = peer.json();
            assert_eq!((reply["id"].clone(), text(&reply)), (json!(id), "two"));
            assert_eq!(reply["result"]["structuredContent"], json!({"n": 2}));
        }

        peer.send(&call(5, "second"));
        assert_eq!(
            peer.json(),
            json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        );
        let reply = peer.json();
        assert_eq!((reply["id"].clone(), text(&reply)), (json!(5), "bye"));
        peer.send(&request(6, "tools/list", json!({})));
        let list = peer.json();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(list["result"]["tools"][0]["name"], "first");

        peer.send(&call(7, "missing"));
        let reply = peer.json();
        assert_eq!(
            (reply["id"].clone(), reply["error"]["code"].clone()),
            (json!(7), json!(-32602))
        );
        peer.send(&request(8, "resources/list", json!({})));
        let reply = peer.json();
        assert_eq!(
            (reply["id"].clone(), reply["error"]["code"].clone()),
            (json!(8), json!(-32601))
        );

        // A notification gets no reply: the next line answers the ping.
        peer.send(&notification(
            "notifications/cancelled",
            json!({"requestId": 9, "reason": "test"}),
        ));
        peer.send(&request(10, "ping", json!({})));
        assert_eq!(
            peer.json(),
            json!({"id": 10, "jsonrpc": "2.0", "result": {}})
        );

        let pid = peer.pid();
        assert!(peer.close().success(), "{shell}");
        assert_eq!(
            EffectLedger::new(path("calls")).entries(),
            [
                "first chat one",
                "first chat one",
                "first chat one",
                "second chat one",
                "missing chat one",
            ],
            "{shell}"
        );
        assert_eq!(pids(&path("pids")), [pid]);
        let variables = environment(&path("environment"));
        assert_eq!(
            variables
                .get(OsStr::new("LABEL"))
                .map(|value| value.as_os_str()),
            Some(OsStr::new("chat one"))
        );
        assert!(!variables.contains_key(OsStr::new("SECRET")));
        let notifications = std::fs::read_to_string(path("notifications")).unwrap();
        let methods: Vec<Value> = notifications
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["method"].clone())
            .collect();
        assert_eq!(
            methods,
            [
                json!("notifications/initialized"),
                json!("notifications/cancelled")
            ]
        );
    }
}

#[test]
fn stdio_script_refuses_to_start_without_its_arguments_and_environment() {
    for shell in shells() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("pids");
        let server = StdioScript::new("fixture")
            .arg("expected")
            .require_env("NEEDED", "yes")
            .forbid_env("SECRET")
            .pid_file(&pid_file)
            .env_dump(directory.path().join("environment"));
        let refused = |environment: &[(&str, &str)], command: (_, _)| {
            let mut peer = Peer::spawn(shell, command, directory.path(), environment);
            let status = peer.wait();
            assert_eq!(
                status.code(),
                Some(START_REFUSED),
                "{shell}: {environment:?}"
            );
        };
        refused(&[], server.command());
        refused(&[("NEEDED", "no")], server.command());
        refused(&[("NEEDED", "yes"), ("SECRET", "")], server.command());
        let (executable, mut args) = server.command();
        args.push("extra".into());
        refused(&[("NEEDED", "yes")], (executable, args));
        // The PID and environment are recorded before the checks.
        assert_eq!(pids(&pid_file).len(), 4);
        assert!(
            environment(&directory.path().join("environment")).contains_key(OsStr::new("NEEDED"))
        );

        let mut peer = Peer::spawn(
            shell,
            server.command(),
            directory.path(),
            &[("NEEDED", "yes")],
        );
        peer.send(&request(1, "ping", json!({})));
        assert_eq!(peer.json()["id"], 1);
        assert!(peer.close().success());
    }
}

#[test]
fn stdio_script_faults_corrupt_or_end_the_stream_as_scripted() {
    for shell in shells() {
        let directory = tempfile::tempdir().unwrap();
        let server = StdioScript::new("fixture")
            .tool("hang", json!({"type": "object"}))
            .tool("not_json", json!({"type": "object"}))
            .tool("large", json!({"type": "object"}))
            .tool("truncated", json!({"type": "object"}))
            .tool("exit", json!({"type": "object"}))
            .tool("stall", json!({"type": "object"}))
            .on_call("hang", CallBehavior::Hang)
            .on_call("not_json", CallBehavior::NonJson)
            .on_call("large", CallBehavior::Oversized(1_100_000))
            .on_call("truncated", CallBehavior::TruncatedLine)
            .on_call("exit", CallBehavior::Exit(4))
            .on_call("stall", CallBehavior::Stall);
        let start = || {
            let mut peer = Peer::spawn(shell, server.command(), directory.path(), &[]);
            assert_eq!(initialize(&mut peer)["id"], 0);
            peer
        };

        let mut peer = start();
        peer.send(&call(1, "hang"));
        assert!(peer.quiet_for(Duration::from_millis(200)), "{shell}");
        peer.send(&call(2, "not_json"));
        assert_eq!(peer.line(), b"this is not JSON\n");
        peer.send(&call(3, "large"));
        let reply = peer.json();
        assert_eq!(reply["id"], 3);
        assert!(text(&reply).len() >= 1_100_000);
        assert!(text(&reply).bytes().all(|byte| byte == b'x'));
        // Hang kept reading, so the end of input still ends the server.
        assert!(peer.close().success(), "{shell}");

        let mut peer = start();
        peer.send(&call(4, "truncated"));
        let line = peer.line();
        assert!(line.starts_with(br#"{"id":4,"jsonrpc":"2.0","#), "{line:?}");
        assert_ne!(line.last(), Some(&b'\n'));
        assert!(serde_json::from_slice::<Value>(&line).is_err());
        assert!(peer.ended());
        assert!(peer.wait().success(), "{shell}");

        let mut peer = start();
        peer.send(&call(5, "exit"));
        assert!(peer.ended());
        assert_eq!(peer.wait().code(), Some(4), "{shell}");

        let mut peer = start();
        peer.send(&call(6, "stall"));
        peer.send(&request(7, "ping", json!({})));
        assert!(peer.quiet_for(Duration::from_millis(300)), "{shell}");
        drop(peer.stdin.take());
        assert!(peer.quiet_for(Duration::from_millis(100)));
        // Only a signal ends a stalled server; the guard sends it on drop.
        assert!(peer.running(), "{shell}");

        let mut peer = Peer::spawn(
            shell,
            StdioScript::new("fixture").stall_handshake().command(),
            directory.path(),
            &[],
        );
        peer.send(&request(
            0,
            "initialize",
            json!({"protocolVersion": INITIALIZE_VERSION}),
        ));
        assert!(peer.quiet_for(Duration::from_millis(200)), "{shell}");
        peer.send(&request(1, "ping", json!({})));
        assert_eq!(peer.json()["id"], 1);
    }
}

/// An HTTP response's status, head and decoded body.
struct Response {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "{} is not JSON ({error}): {}",
                self.head,
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

async fn exchange(
    address: SocketAddr,
    method: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    let mut request = format!("{method} /mcp HTTP/1.1\r\nHost: fixture\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let (response, _) = roundtrip(address, request.as_bytes()).await;
    let (head, body) = split(&response);
    let status = head[9..12].parse().unwrap();
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let (body, complete) = dechunk(&body);
        assert!(complete);
        body
    } else {
        body
    };
    Response { status, head, body }
}

const ACCEPT: (&str, &str) = ("Accept", "application/json, text/event-stream");

#[tokio::test]
async fn http_fake_discovers_pages_and_answers_calls_without_sessions() {
    let server = FakeMcpHttp::start(
        HttpScript::new("fixture")
            .tool("streamed", json!({"type": "object"}))
            .tool("plain", json!({"type": "object"}))
            .page_size(1)
            .require_bearer("token")
            .on_call(
                "streamed",
                HttpCall::Sse(
                    json!({"content": [{"type": "text", "text": "SSE reply"}], "isError": true}),
                ),
            )
            .on_call("plain", HttpCall::Status(503)),
    )
    .await;
    let address = server.http().address();
    assert_eq!(server.url(), format!("http://{address}/mcp"));
    let auth = ("Authorization", "Bearer token");
    let headers = |method: &'static str| {
        [
            ACCEPT,
            auth,
            ("MCP-Protocol-Version", DISCOVER_VERSION),
            ("Mcp-Method", method),
        ]
    };

    let discovered = exchange(
        address,
        "POST",
        &[ACCEPT, auth],
        &request(1, "server/discover", json!({})),
    )
    .await;
    assert_eq!(discovered.status, 200);
    let discovered = discovered.json();
    assert_eq!(discovered["id"], 1);
    assert_eq!(
        discovered["result"]["supportedVersions"],
        json!([DISCOVER_VERSION])
    );
    assert_eq!(discovered["result"]["resultType"], "complete");

    let first = exchange(
        address,
        "POST",
        &headers("tools/list"),
        &request(2, "tools/list", json!({})),
    )
    .await
    .json();
    assert_eq!(first["result"]["tools"][0]["name"], "streamed");
    assert_eq!(first["result"]["resultType"], "complete");
    let cursor = first["result"]["nextCursor"].as_str().unwrap();
    let second = exchange(
        address,
        "POST",
        &headers("tools/list"),
        &request(3, "tools/list", json!({"cursor": cursor})),
    )
    .await
    .json();
    assert_eq!(second["result"]["tools"][0]["name"], "plain");
    assert!(second["result"].get("nextCursor").is_none());

    let streamed = exchange(
        address,
        "POST",
        &headers("tools/call"),
        &request(
            4,
            "tools/call",
            json!({"name": "streamed", "arguments": {"input": "x"}}),
        ),
    )
    .await;
    assert!(
        streamed.head.contains("Content-Type: text/event-stream"),
        "{}",
        streamed.head
    );
    let events = String::from_utf8(streamed.body).unwrap();
    let (keepalive, message) = events.split_once("event: message\ndata: ").unwrap();
    assert_eq!(keepalive, ": keepalive\n\n");
    let message: Value = serde_json::from_str(message.trim_end()).unwrap();
    assert_eq!(message["id"], 4);
    assert_eq!(message["result"]["resultType"], "complete");
    assert_eq!(message["result"]["isError"], true);
    let failed = exchange(
        address,
        "POST",
        &headers("tools/call"),
        &request(5, "tools/call", json!({"name": "plain"})),
    )
    .await;
    assert_eq!(failed.status, 503);

    let accepted = exchange(
        address,
        "POST",
        &headers("notifications/cancelled"),
        &notification("notifications/cancelled", json!({"requestId": 5})),
    )
    .await;
    assert_eq!(accepted.status, 202);
    assert_eq!(
        exchange(address, "GET", &[ACCEPT, auth], "").await.status,
        405
    );
    let refused = exchange(
        address,
        "POST",
        &[ACCEPT],
        &request(6, "tools/list", json!({})),
    )
    .await;
    assert_eq!(refused.status, 401);
    assert_eq!(refused.body, UNAUTHORIZED_BODY.as_bytes());

    assert_eq!(
        server.methods(),
        [
            "server/discover",
            "tools/list",
            "tools/list",
            "tools/call",
            "tools/call",
            "notifications/cancelled",
        ]
    );
    assert_eq!(server.calls()[0]["arguments"], json!({"input": "x"}));
    let headers = server.authorizations();
    assert_eq!(headers.len(), 8);
    assert!(
        headers[..7]
            .iter()
            .all(|header| header.as_deref() == Some("Bearer token"))
    );
    assert_eq!(headers[7], None);
    assert_eq!(server.finish().await.len(), 8);

    // A request without the per-request headers fails finish.
    let server = FakeMcpHttp::start(HttpScript::new("fixture")).await;
    let missing = exchange(
        server.http().address(),
        "POST",
        &[ACCEPT, ("MCP-Protocol-Version", DISCOVER_VERSION)],
        &request(1, "tools/list", json!({})),
    )
    .await;
    assert_eq!(missing.status, 400);
    let error = server.try_finish().await.unwrap_err();
    assert!(
        error.contains("tools/list carries Mcp-Method \"\""),
        "{error}"
    );
}

/// Only `Authorization: Bearer <token>` passes `require_bearer`: a bare
/// token, another scheme, an empty bearer or another token gets the `401`,
/// and each header is recorded as sent.
#[tokio::test]
async fn http_fake_requires_the_bearer_scheme_and_records_headers_verbatim() {
    let server = FakeMcpHttp::start(HttpScript::new("fixture").require_bearer("token")).await;
    let address = server.http().address();
    let discover = request(1, "server/discover", json!({}));
    let refused = [
        "token",
        "Basic token",
        "Bearer ",
        "Bearer other",
        "Bearer token extra",
    ];
    for value in refused {
        let reply = exchange(
            address,
            "POST",
            &[ACCEPT, ("Authorization", value)],
            &discover,
        )
        .await;
        assert_eq!(reply.status, 401, "{value:?}");
        assert_eq!(reply.body, UNAUTHORIZED_BODY.as_bytes());
    }
    let accepted = exchange(
        address,
        "POST",
        &[ACCEPT, ("Authorization", "Bearer token")],
        &discover,
    )
    .await;
    assert_eq!(accepted.status, 200);
    let headers = server.authorizations();
    let sent: Vec<_> = refused.iter().chain(["Bearer token"].iter()).collect();
    assert_eq!(headers.len(), sent.len());
    for (header, value) in headers.iter().zip(sent) {
        // A header value's surrounding whitespace is not part of it.
        assert_eq!(header.as_deref(), Some(value.trim_end()));
    }
    // Only the accepted request reached the protocol.
    assert_eq!(server.methods(), ["server/discover"]);
    server.finish().await;
}

#[tokio::test]
async fn http_fake_issues_sessions_and_expires_one_on_request() {
    let server = FakeMcpHttp::start(
        HttpScript::new("fixture")
            .legacy_sessions()
            .tool("touch", json!({"type": "object"}))
            .on_call("touch", HttpCall::ExpireSession)
            .on_call(
                "touch",
                HttpCall::Json(json!({"content": [{"type": "text", "text": "done"}]})),
            ),
    )
    .await;
    let address = server.http().address();
    let initialize = request(
        1,
        "initialize",
        json!({"protocolVersion": INITIALIZE_VERSION, "capabilities": {}}),
    );

    let discovered = exchange(
        address,
        "POST",
        &[ACCEPT],
        &request(0, "server/discover", json!({})),
    )
    .await;
    assert_eq!(discovered.json()["error"]["code"], -32601);
    let started = exchange(address, "POST", &[ACCEPT], &initialize).await;
    assert!(
        started.head.contains("Mcp-Session-Id: session-1\r\n"),
        "{}",
        started.head
    );
    assert_eq!(
        started.json()["result"]["protocolVersion"],
        INITIALIZE_VERSION
    );
    let in_session = |session: &'static str| {
        [
            ACCEPT,
            ("Mcp-Session-Id", session),
            ("MCP-Protocol-Version", INITIALIZE_VERSION),
        ]
    };
    assert_eq!(
        exchange(
            address,
            "POST",
            &in_session("session-1"),
            &notification("notifications/initialized", json!({}))
        )
        .await
        .status,
        202
    );
    let list = exchange(
        address,
        "POST",
        &in_session("session-1"),
        &request(2, "tools/list", json!({})),
    )
    .await
    .json();
    assert_eq!(list["result"]["tools"][0]["name"], "touch");
    // Legacy results carry no resultType.
    assert!(list["result"].get("resultType").is_none());

    let call = request(3, "tools/call", json!({"name": "touch"}));
    assert_eq!(
        exchange(address, "POST", &in_session("session-1"), &call)
            .await
            .status,
        404
    );
    assert_eq!(
        exchange(address, "POST", &in_session("session-1"), &call)
            .await
            .status,
        404
    );
    let restarted = exchange(address, "POST", &[ACCEPT], &initialize).await;
    assert!(restarted.head.contains("Mcp-Session-Id: session-2\r\n"));
    let done = exchange(address, "POST", &in_session("session-2"), &call)
        .await
        .json();
    assert_eq!(done["result"]["content"][0]["text"], "done");
    assert_eq!(
        server.methods(),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call",
            "tools/call",
            "initialize",
            "tools/call",
        ]
    );
    // The call refused as expired never reached the tool.
    assert_eq!(server.calls().len(), 2);
    server.finish().await;

    let server = FakeMcpHttp::start(HttpScript::new("fixture").legacy_sessions()).await;
    let address = server.http().address();
    let unknown = exchange(
        address,
        "POST",
        &in_session("session-9"),
        &request(1, "tools/list", json!({})),
    )
    .await;
    assert_eq!(unknown.status, 400);
    let old = exchange(
        address,
        "POST",
        &[ACCEPT],
        &request(2, "initialize", json!({"protocolVersion": "2024-11-05"})),
    )
    .await;
    assert_eq!(old.status, 400);
    let error = server.try_finish().await.unwrap_err();
    assert!(
        error.contains("tools/list names no live session: \"session-9\""),
        "{error}"
    );
    assert!(
        error.contains("initialize asked for \"2024-11-05\""),
        "{error}"
    );
}
