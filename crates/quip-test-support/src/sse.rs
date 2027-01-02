//! OpenAI chat-completions stream builders shared by every provider fake.
//!
//! The `String` builders return one server-sent event each; the `Reply`
//! builders return whole scripted responses for [`crate::http::FakeHttp`] or
//! [`crate::provider::FakeProvider`].

use crate::http::{Body, Reply, WireFault};
use serde_json::{Value, json};

/// One event carrying `data` as JSON.
pub fn event(data: &Value) -> String {
    format!("data: {data}\n\n")
}

/// One streaming choice with this delta and finish reason (`null` while the
/// message continues).
pub fn delta(delta: Value, finish: Value) -> String {
    event(&json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}))
}

/// Visible text.
pub fn text(text: &str) -> String {
    delta(json!({"content": text}), Value::Null)
}

/// Reasoning text.
pub fn thinking(text: &str) -> String {
    delta(json!({"reasoning_content": text}), Value::Null)
}

/// A complete tool call in one fragment, without a finish reason.
pub fn tool_call(id: &str, name: &str, arguments: Value) -> String {
    delta(
        json!({"tool_calls": [{
            "index": 0,
            "id": id,
            "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()},
        }]}),
        Value::Null,
    )
}

/// Token usage without a choice, as servers send it after the finish reason.
pub fn usage(input: u64, output: u64) -> String {
    event(&json!({"choices": [], "usage": {"prompt_tokens": input, "completion_tokens": output}}))
}

/// An empty delta with a finish reason (`stop`, `tool_calls`, `length`).
pub fn finish(reason: &str) -> String {
    delta(json!({}), json!(reason))
}

/// The end-of-stream marker.
pub fn done() -> String {
    "data: [DONE]\n\n".into()
}

/// A complete text answer.
pub fn answer(text: &str) -> Reply {
    Reply::sse(vec![delta(json!({"content": text}), json!("stop")), done()])
}

/// A parent reply with visible text before its first tool call.
pub fn reply_then_tool(id: &str, name: &str, arguments: Value) -> Reply {
    Reply::sse(vec![
        text("Checking."),
        tool_call(id, name, arguments),
        finish("tool_calls"),
        done(),
    ])
}

/// A complete response that calls one tool without text.
pub fn tool(id: &str, name: &str, arguments: Value) -> Reply {
    Reply::sse(vec![
        delta(
            json!({"tool_calls": [{
                "index": 0,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            }]}),
            json!("tool_calls"),
        ),
        done(),
    ])
}

/// HTTP 400 `context_length_exceeded`, which clients classify as a context
/// overflow.
pub fn context_overflow() -> Reply {
    Reply::json(
        400,
        json!({"error": {"code": "context_length_exceeded", "message": "Fixture context capacity exceeded"}}),
    )
}

/// HTTP 500 `prefill_memory_aborted`, oMLX's refusal to admit a prefill,
/// which clients classify as memory admission.
pub fn memory_admission() -> Reply {
    Reply::json(
        500,
        json!({"error": {"code": "prefill_memory_aborted", "message": "Fixture memory guard refused the prefill"}}),
    )
}

/// HTTP 503 from a backend that is briefly unavailable.
pub fn transient_503() -> Reply {
    Reply::json(
        503,
        json!({"error": {"type": "server_error", "message": "Fixture backend is temporarily unavailable"}}),
    )
}

/// Visible text `visible`, then a complete event whose data is not JSON.
pub fn malformed_json_chunk() -> Reply {
    Reply::sse(vec![
        text("visible"),
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\n\n".into(),
    ])
}

/// A complete answer `text` whose bytes are cut inside every multi-byte
/// character, each part sent as its own chunk. Panics if `text` is ASCII.
pub fn utf8_split_across_chunks(text: &str) -> Reply {
    let stream = [delta(json!({"content": text}), json!("stop")), done()].concat();
    let mut pieces = Vec::new();
    let mut start = 0;
    for (index, character) in stream.char_indices() {
        if character.len_utf8() > 1 {
            pieces.push(stream.as_bytes()[start..index + 1].to_vec());
            start = index + 1;
        }
    }
    assert!(
        !pieces.is_empty(),
        "utf8_split_across_chunks needs a non-ASCII character in {text:?}"
    );
    pieces.push(stream.as_bytes()[start..].to_vec());
    Reply::new(200, Body::Chunks(pieces))
}

/// A complete answer `Completed.` followed by a second end-of-stream marker.
pub fn duplicate_done() -> Reply {
    Reply::sse(vec![
        delta(json!({"content": "Completed."}), json!("stop")),
        done(),
        done(),
    ])
}

/// Visible text `Working`, then a `bash` call (`call_partial`) whose JSON
/// arguments stop mid-value, with no finish reason, then `fault`.
pub fn partial_tool_then(fault: WireFault) -> Reply {
    Reply::sse(vec![
        text("Working"),
        delta(
            json!({"tool_calls": [{
                "index": 0,
                "id": "call_partial",
                "type": "function",
                "function": {"name": "bash", "arguments": "{\"command\":\"ech"},
            }]}),
            Value::Null,
        ),
    ])
    .with_fault(fault)
}
