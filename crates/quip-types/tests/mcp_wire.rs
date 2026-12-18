use quip_types::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fmt::Debug;

fn round_trip<T: serde::Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) -> Value {
    let wire = serde_json::to_value(value).unwrap();
    assert_eq!(&serde_json::from_value::<T>(wire.clone()).unwrap(), value);
    wire
}

fn frame_bytes(result: ServerResult) -> usize {
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        result: Ok(result),
    };
    // The frame limit includes the terminating newline.
    serde_json::to_vec(&response).unwrap().len() + 1
}

fn server(name: &str, state: McpConnectionState, tools: Vec<McpToolView>) -> McpServerView {
    McpServerView {
        server: McpServerRef::Configured(name.into()),
        name: name.into(),
        scope: McpServerScope::Global,
        source: "/home/user/.quip/settings.toml".into(),
        override_source: None,
        transport: Some(McpTransport::Stdio),
        target: format!("/usr/local/bin/{name}-server --stdio"),
        enabled: true,
        state,
        attempt: 3,
        tools,
        tools_omitted: 0,
    }
}

#[test]
fn the_mcp_controls_bump_the_local_protocol() {
    // The MCP controls took version 8, the next number above main's 7,
    // which added environment bindings. Version 9, for the Claude and Codex
    // effort choice, 10, for the transports' notices, 11, for saved tool
    // selections and the environment pause cause, 12, for system sections
    // stored as blobs and for reads of the nodes after a shown one, the
    // picker's cards and the chat `quip continue` opens, and 13, for explicit
    // local 1M windows, 14 for anonymous chats, 15 for queued text
    // 16 for timer waits and 17 for Antigravity transfer keep them.
    assert_eq!(PROTOCOL_VERSION, 17);
}

#[test]
fn mcp_requests_and_views_keep_their_wire_tags() {
    let session_id = SessionId::new();
    let actions = [
        (
            McpSessionAction::View {
                connect: true,
                keepalive: false,
            },
            json!({"action": "view", "connect": true, "keepalive": false}),
        ),
        (
            McpSessionAction::Reconnect {
                server: McpServerRef::Configured("notes".into()),
                expected_attempt: Some(7),
            },
            json!({
                "action": "reconnect",
                "server": {"type": "configured", "name": "notes"},
                "expected_attempt": 7,
            }),
        ),
        (
            McpSessionAction::Reconnect {
                server: McpServerRef::Lightpanda,
                expected_attempt: None,
            },
            json!({
                "action": "reconnect",
                "server": {"type": "lightpanda"},
                "expected_attempt": null,
            }),
        ),
        (
            McpSessionAction::Sync {
                server: McpServerRef::Lightpanda,
            },
            json!({"action": "sync", "server": {"type": "lightpanda"}}),
        ),
    ];
    for (action, expected) in actions {
        assert_eq!(round_trip(&action), expected);
        let request = ClientAction::Mcp(Box::new(McpSessionRequest { session_id, action }));
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(
            wire,
            json!({"type": "mcp", "data": {"session_id": session_id, "action": expected}})
        );
        let ClientAction::Mcp(decoded) = serde_json::from_value(wire).unwrap() else {
            panic!("expected an MCP request");
        };
        assert_eq!(decoded.session_id, session_id);
    }

    let states = [
        (McpConnectionState::Disabled, json!({"state": "disabled"})),
        (McpConnectionState::Starting, json!({"state": "starting"})),
        (
            McpConnectionState::Connecting,
            json!({"state": "connecting"}),
        ),
        (McpConnectionState::Connected, json!({"state": "connected"})),
        (
            McpConnectionState::Disconnected,
            json!({"state": "disconnected"}),
        ),
        (
            McpConnectionState::Failed {
                error: "MCP request timed out".into(),
            },
            json!({"state": "failed", "detail": {"error": "MCP request timed out"}}),
        ),
        (
            McpConnectionState::Unavailable {
                reason: "MCP servers are available only to unrestricted root chats.".into(),
            },
            json!({
                "state": "unavailable",
                "detail": {"reason": "MCP servers are available only to unrestricted root chats."},
            }),
        ),
    ];
    for (state, expected) in states {
        assert_eq!(round_trip(&state), expected);
    }
    for (scope, expected) in [
        (McpServerScope::Global, "global"),
        (McpServerScope::Project, "project"),
        (
            McpServerScope::GlobalWithProjectOverride,
            "global_with_project_override",
        ),
    ] {
        assert_eq!(round_trip(&scope), json!(expected));
    }

    let mut lightpanda = server("lightpanda", McpConnectionState::Connected, Vec::new());
    lightpanda.server = McpServerRef::Lightpanda;
    lightpanda.transport = None;
    let view = McpSessionView {
        session_id,
        settings_path: "/home/user/.quip/settings.toml".into(),
        notices: vec!["config: mcp.servers.broken: missing executable".into()],
        restriction: None,
        servers: vec![
            server(
                "notes",
                McpConnectionState::Connected,
                vec![McpToolView {
                    name: "write_note".into(),
                    description: "Save a note".into(),
                }],
            ),
            lightpanda,
        ],
    };
    let result = ServerResult::McpSession(Box::new(view.clone()));
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["type"], "mcp_session");
    assert_eq!(wire["data"]["servers"][0]["transport"], "stdio");
    assert_eq!(
        wire["data"]["servers"][1]["server"],
        json!({"type": "lightpanda"})
    );
    let ServerResult::McpSession(decoded) = serde_json::from_value(wire).unwrap() else {
        panic!("expected an MCP view");
    };
    assert_eq!(*decoded, view);
}

#[test]
fn a_full_view_fits_one_frame() {
    // The view budget leaves room for the response envelope.
    const { assert!(MAX_MCP_VIEW_BYTES * 2 < MAX_FRAME_BYTES) };

    // Sixteen configured servers and Lightpanda, each listing its maximum
    // number of tools with full-length descriptions and long paths, fit a
    // frame even before the view budget trims them.
    let tools = (0..MAX_MCP_VIEW_TOOLS)
        .map(|index| McpToolView {
            name: format!("{index:0>64}"),
            description: "d".repeat(MAX_MCP_TOOL_DESCRIPTION_BYTES),
        })
        .collect::<Vec<_>>();
    let long = "p".repeat(4096);
    let servers = (0..17)
        .map(|index| {
            let mut row = server(
                &format!("server-{index}"),
                McpConnectionState::Failed {
                    error: "e".repeat(4096),
                },
                tools.clone(),
            );
            row.source = long.clone();
            row.override_source = Some(long.clone());
            row.target = long.clone();
            row.tools_omitted = u32::MAX;
            row
        })
        .collect();
    let view = McpSessionView {
        session_id: SessionId::new(),
        settings_path: long.clone(),
        notices: vec![format!("config: {long}")],
        restriction: Some(long.clone()),
        servers,
    };
    let bytes = frame_bytes(ServerResult::McpSession(Box::new(view)));
    assert!(bytes > MAX_MCP_VIEW_BYTES, "{bytes}");
    assert!(bytes <= MAX_FRAME_BYTES, "{bytes}");
}
