use super::*;

const READ_CONTEXT: &str = "mcp__observer__read_parent_context";
const READ_MEMORY: &str = "mcp__observer__read_parent_memory";

#[test]
fn discovery_and_reads_are_scoped_to_one_snapshot() {
    let memory = r#"{"method":"tools/call","params":{"name":"write"}}"#;
    let server = ObserverMcp::new("visible".into(), memory.into());
    let tools = server.tools();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].name, READ_CONTEXT);
    assert_eq!(tools[1].name, READ_MEMORY);
    for tool in tools {
        assert_eq!(tool.parameters["additionalProperties"], false);
        assert!(tool.parameters["properties"]["query"].is_object());
    }
    let read = |name| server.call(name, &json!({}), 512).unwrap();
    assert_eq!(read(READ_MEMORY), memory);
    assert_eq!(read(READ_CONTEXT), "visible");
    let other = ObserverMcp::new("other".into(), String::new());
    assert_eq!(other.call(READ_MEMORY, &json!({}), 512).unwrap(), "");
    assert_eq!(read(READ_CONTEXT), "visible");
}

#[test]
fn rejects_unknown_names_and_malformed_or_scope_changing_arguments() {
    let server = ObserverMcp::new("visible".into(), "memory".into());
    for name in [
        CONTEXT,
        "mcp__other__read_parent_context",
        "mcp__observer__write_parent_memory",
        "mcp__observer__read_parent_memory__other",
    ] {
        assert_eq!(server.call(name, &json!({}), 512), None);
    }
    for args in [
        Value::Null,
        json!([]),
        json!("text"),
        json!({"session_id":"other"}),
        json!({"query":"visible","path":"other"}),
        json!({"query":null}),
        json!({"query":3}),
        json!({"query":{"scope":"all"}}),
        json!({"query":"   "}),
        json!({"query":"é".repeat(QUERY_BYTES / 2 + 1)}),
    ] {
        assert_eq!(server.call(READ_CONTEXT, &args, 512), None);
    }
}

#[test]
fn literal_search_and_tail_preserve_utf8_within_both_limits() {
    let context = format!("old{}ab.*cd.......é.*é.....🦀", "x".repeat(SNAPSHOT_BYTES));
    let server = ObserverMcp::new(context, "y".repeat(SNAPSHOT_BYTES + 1));
    assert!(server.context.len() <= SNAPSHOT_BYTES);
    assert_eq!(server.memory.len(), SNAPSHOT_BYTES);
    let read = |args, limit| server.call(READ_CONTEXT, &args, limit).unwrap();
    assert_eq!(read(json!({"query":"old"}), 16), "");
    assert_eq!(read(json!({"query":".*"}), 6), "é.*é");
    assert_eq!(read(json!({}), 0), "");
    assert_eq!(read(json!({}), 3), "");
    assert_eq!(read(json!({}), 4), "🦀");
    assert_eq!(read(json!({}), usize::MAX).len(), RESULT_BYTES);
}

#[test]
fn rpc_requires_initialization_and_rejects_extra_fields() {
    let snapshot = ObserverMcp::new("visible".into(), "memory".into());
    let mut session = Session {
        snapshot: &snapshot,
        phase: Phase::New,
    };
    let mut call = json!({
        "jsonrpc":"2.0","id":7,"method":"tools/call",
        "params":{"name":CONTEXT,"arguments":{}}
    });
    let denied = |reply: Value| {
        assert!(reply.get("error").is_some());
        assert!(reply.get("result").is_none());
    };
    assert!(session.respond(initialized(), 0).is_none());
    denied(session.respond(call.clone(), 16).unwrap());
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":client_info()});
    let reply = session.respond(hello, 0).unwrap();
    assert_eq!(reply["result"]["capabilities"], json!({"tools":{}}));
    denied(session.respond(call.clone(), 16).unwrap());
    assert!(session.respond(initialized(), 0).is_none());
    let reply = session.respond(call.clone(), 16).unwrap();
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["result"]["content"][0]["text"], "visible");
    let mut scoped = call.clone();
    scoped["params"]["session"] = json!("other");
    denied(session.respond(scoped, 16).unwrap());
    call["scope"] = json!("other");
    denied(session.respond(call, 16).unwrap());
}
