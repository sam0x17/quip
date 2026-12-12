//! What one pipe step sends (CP §4.2, §4.5, §6.1, §13): Quip's system prompt
//! as the thread's base instructions, Quip's tools as the `quip` dynamic-tool
//! namespace, and the history as raw Responses items, split into
//! `thread/inject_items` frames.
//!
//! The history is EP's Responses projection (`wire::responses::request`),
//! with the pipe's differences: the leading system messages become
//! `baseInstructions` instead of an `instructions` field, the tools are not
//! items, and each `function_call` carries `namespace: "quip"` and its tool
//! name as the pipe sends it ([`tools::encode_name`]). Later system messages
//! stay developer messages at their place. Images are fitted and calls
//! paired by [`super::encode`] before the history is injected.

use crate::{
    AssistantPart, CompletionRequest, ErrorKind, ModelError, RequestMessage, Result,
    wire::{
        ids::wire_tool_name,
        responses::request::{RequestPlan, build},
    },
};
use quip_codex_pipe::tools::{self, DynamicTool, NAMESPACE, ToolNamespace};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{self, Write};

/// The most bytes of items one `thread/inject_items` frame carries: half
/// the daemon's 16 MiB frame limit (CP §13).
pub const CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// The largest single history item the pipe sends. A larger one fails the
/// step with [`ITEM_TOO_LARGE`] before anything reaches the daemon (CP §13).
pub const MAX_ITEM_BYTES: usize = 12 * 1024 * 1024;

/// Room for the rest of an inject frame around its items: the id, the
/// method, the thread id and the brackets.
pub const INJECT_ENVELOPE_BYTES: usize = 1024;

/// EP's reason code for an item over [`MAX_ITEM_BYTES`].
pub const ITEM_TOO_LARGE: &str = "codex.pipe_item_too_large";

/// One step's thread contents.
#[derive(Clone, Debug)]
pub struct Projected {
    /// Quip's system prompt: the leading system messages, joined.
    pub base_instructions: String,
    /// The history, as raw Responses items.
    pub items: Vec<Value>,
    /// Quip's tools, as the `quip` namespace.
    pub tools: ToolNamespace,
    /// Whether the history replays at least one reasoning seal, which a bad
    /// request strips and retries without (CP §6.3).
    pub carries_seals: bool,
    /// The `seal_key` of each seal the history replays.
    pub seals: Vec<u64>,
}

/// Projects `request` for the pipe. `plan` decides which reasoning seals are
/// replayed: those from this pipe endpoint and model only (CP §6.3).
pub fn project(request: &CompletionRequest, plan: &RequestPlan<'_>) -> Result<Projected> {
    let built = build(request, plan)?;
    let (carries_seals, seals) = (built.carries_seals, built.seals);
    let mut body = match built.body {
        Value::Object(body) => body,
        _ => unreachable!("a Responses body is an object"),
    };
    let base_instructions = match body.remove("instructions") {
        Some(Value::String(text)) => text,
        _ => String::new(),
    };
    let mut items = match body.remove("input") {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    namespace_calls(&mut items);
    let tools = ToolNamespace::new(request.tools.iter().map(|tool| DynamicTool {
        name: tool.name.clone(),
        description: tool.description.clone(),
        input_schema: tool.parameters.clone(),
    }))
    .map_err(|error| ModelError::new(ErrorKind::InvalidRequest, error.to_string()))?;
    Ok(Projected {
        base_instructions,
        items,
        tools,
        carries_seals,
        seals,
    })
}

/// A response's parts as the next step's history replays them: the items
/// [`project`] makes of an assistant message with `parts`. What a session
/// thread holds grows by these when a response completes (CP §5.1).
pub fn project_response(parts: &[AssistantPart], plan: &RequestPlan<'_>) -> Result<Vec<Value>> {
    let request = CompletionRequest {
        messages: vec![RequestMessage::Assistant {
            parts: parts.to_vec(),
        }],
        ..CompletionRequest::default()
    };
    let mut items = match build(&request, plan)?.body {
        Value::Object(mut body) => match body.remove("input") {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    namespace_calls(&mut items);
    Ok(items)
}

/// Gives each `function_call` the `quip` namespace and its tool name as the
/// pipe sends it.
fn namespace_calls(items: &mut [Value]) {
    for item in items {
        let Some(item) = item.as_object_mut() else {
            continue;
        };
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(history_name)
            .unwrap_or_default();
        item.insert("name".into(), Value::String(name));
        item.insert("namespace".into(), Value::String(NAMESPACE.into()));
    }
}

/// A tool name in history as the pipe sends it: the Responses history name
/// ([`wire_tool_name`]), then the pipe's encoding of an MCP name. A name the
/// pipe can't carry, such as an imported `mcp-…` or `mcp`, becomes `t_` and
/// the first 16 hex characters of its SHA-256, as an invalid name does.
pub fn history_name(name: &str) -> String {
    let wire = wire_tool_name(name);
    match tools::encode_name(&wire) {
        Ok(encoded) => encoded.into_owned(),
        Err(_) => {
            let digest = Sha256::digest(name.as_bytes());
            let mut hashed = String::from("t_");
            for byte in &digest[..8] {
                hashed.push_str(&format!("{byte:02x}"));
            }
            hashed
        }
    }
}

/// Each item's serialized size, as it appears in a frame.
pub fn measure(items: &[Value]) -> Vec<usize> {
    items
        .iter()
        .map(|item| {
            let mut counter = Counter(0);
            // Writing to a counter can't fail, and a `Value` always
            // serializes.
            let _ = serde_json::to_writer(&mut counter, item);
            counter.0
        })
        .collect()
}

/// Fails with [`ITEM_TOO_LARGE`] when an item is over `cap` bytes, naming
/// it by kind and size, never by content.
pub fn check_items(items: &[Value], sizes: &[usize], cap: usize) -> Result<()> {
    for (item, &size) in items.iter().zip(sizes) {
        if size > cap {
            return Err(item_too_large(item, size, cap));
        }
    }
    Ok(())
}

/// Splits `items` into inject frames in order: each frame's items take at
/// most `chunk_bytes`, or a single item does when it is larger on its own.
/// An item over `cap` fails with [`ITEM_TOO_LARGE`].
pub fn chunk(
    items: Vec<Value>,
    sizes: &[usize],
    chunk_bytes: usize,
    cap: usize,
) -> Result<Vec<Vec<Value>>> {
    check_items(&items, sizes, cap)?;
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut bytes = 0;
    for (item, &size) in items.into_iter().zip(sizes) {
        // A comma separates the item from the one before it.
        let added = size + usize::from(!current.is_empty());
        if !current.is_empty() && bytes + added > chunk_bytes {
            chunks.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += size + usize::from(!current.is_empty());
        current.push(item);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

/// The chunk size and item cap for a connection whose outbound frames may
/// take `max_frame` bytes: at most [`CHUNK_BYTES`] and [`MAX_ITEM_BYTES`],
/// and less when the daemon advertises a smaller limit.
pub fn limits_for(max_frame: usize) -> (usize, usize) {
    let room = max_frame.saturating_sub(INJECT_ENVELOPE_BYTES);
    (
        CHUNK_BYTES.min(max_frame / 2).max(1),
        MAX_ITEM_BYTES.min(room),
    )
}

fn item_too_large(item: &Value, size: usize, cap: usize) -> ModelError {
    let kind = item.get("type").and_then(Value::as_str);
    let role = item.get("role").and_then(Value::as_str);
    let label = match (kind, role) {
        (Some("message"), Some("user")) => "a user message",
        (Some("message"), Some("assistant")) => "an assistant message",
        (Some("message"), Some("developer")) => "a system note",
        (Some("function_call"), _) => "a tool call",
        (Some("function_call_output"), _) => "a tool result",
        (Some("reasoning"), _) => "a reasoning item",
        _ => "a history item",
    };
    let mib = |bytes: usize| bytes.div_ceil(1024 * 1024);
    ModelError {
        provider_code: Some(ITEM_TOO_LARGE.into()),
        ..ModelError::new(
            ErrorKind::LimitExceeded,
            format!(
                "{label} in this conversation takes {} MiB, more than the {} MiB the Codex pipe sends as one item",
                mib(size),
                mib(cap)
            ),
        )
    }
}

/// Counts the bytes written to it.
struct Counter(usize);

impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AssistantPart, RequestMessage, StreamLimits, ToolCall, external::http::EndpointKey,
    };
    use quip_types::ToolDefinition;
    use serde_json::json;
    use std::path::Path;

    fn plan<'a>(endpoint: &'a EndpointKey, limits: &'a StreamLimits) -> RequestPlan<'a> {
        RequestPlan {
            model: "gpt-test",
            endpoint,
            effort: Some("low"),
            summary: Some("auto"),
            verbosity: None,
            prompt_cache_key: Some("not-sent"),
            strip_seals: false,
            seals: None,
            images: true,
            limits,
        }
    }

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: format!("The {name} tool."),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    #[test]
    fn the_system_prompt_is_the_base_instructions_and_calls_are_namespaced() {
        let endpoint = EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw");
        let limits = StreamLimits::default();
        let request = CompletionRequest {
            messages: vec![
                RequestMessage::system("You are Quip."),
                RequestMessage::system("Be brief."),
                RequestMessage::user("hi"),
                RequestMessage::Assistant {
                    parts: vec![
                        AssistantPart::text("Searching."),
                        AssistantPart::tool_call(ToolCall {
                            id: "call_1".into(),
                            name: "mcp__docs__search".into(),
                            arguments: json!({"q": "x"}),
                        }),
                    ],
                },
                RequestMessage::Tool {
                    call_id: "call_1".into(),
                    content: "found".into(),
                    images: Vec::new(),
                    image_frame: None,
                },
                RequestMessage::system("A later note."),
            ],
            tools: vec![tool("read"), tool("mcp__docs__search")],
            ..CompletionRequest::default()
        };
        let projected = project(&request, &plan(&endpoint, &limits)).unwrap();
        assert_eq!(projected.base_instructions, "You are Quip.\n\nBe brief.");
        assert_eq!(
            Value::Array(projected.items),
            json!([
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "Searching."}]},
                {"type": "function_call", "call_id": "call_1", "name": "mcp-docs__search",
                 "arguments": "{\"q\":\"x\"}", "namespace": "quip"},
                {"type": "function_call_output", "call_id": "call_1", "output": "found"},
                {"type": "message", "role": "developer",
                 "content": [{"type": "input_text", "text": "A later note."}]},
            ])
        );
        let names: Vec<_> = projected
            .tools
            .tools()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(names, ["read", "mcp-docs__search"]);
    }

    /// What a session thread's mirror gains for a response is exactly what
    /// the next step's projection of the same history holds there.
    #[test]
    fn a_response_replays_as_the_next_steps_projection_holds_it() {
        let endpoint = EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw");
        let limits = StreamLimits::default();
        let plan = plan(&endpoint, &limits);
        let parts = vec![
            AssistantPart::thinking("unsealed, not replayed"),
            AssistantPart::text("Searching."),
            AssistantPart::tool_call(ToolCall {
                id: "call_1".into(),
                name: "mcp__docs__search".into(),
                arguments: json!({"q": "x"}),
            }),
        ];
        let replay = project_response(&parts, &plan).unwrap();
        let history = CompletionRequest {
            messages: vec![
                RequestMessage::system("You are Quip."),
                RequestMessage::user("hi"),
                RequestMessage::Assistant {
                    parts: parts.clone(),
                },
                RequestMessage::Tool {
                    call_id: "call_1".into(),
                    content: "found".into(),
                    images: Vec::new(),
                    image_frame: None,
                },
            ],
            tools: vec![tool("mcp__docs__search")],
            ..CompletionRequest::default()
        };
        let projected = project(&history, &plan).unwrap();
        assert_eq!(projected.items[1..3], replay[..]);
        assert_eq!(replay[1]["namespace"], "quip");
        assert_eq!(replay[1]["name"], "mcp-docs__search");
    }

    #[test]
    fn a_tool_set_codex_refuses_fails_before_anything_is_sent() {
        let endpoint = EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw");
        let limits = StreamLimits::default();
        let request = CompletionRequest {
            messages: vec![RequestMessage::user("hi")],
            tools: vec![tool("read"), tool("read")],
            ..CompletionRequest::default()
        };
        let error = project(&request, &plan(&endpoint, &limits)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains("twice"), "{}", error.message);
    }

    #[test]
    fn history_names_the_pipe_cant_carry_are_hashed() {
        assert_eq!(history_name("read"), "read");
        assert_eq!(history_name("mcp__a__b"), "mcp-a__b");
        assert_eq!(history_name("mcp__"), "mcp-");
        for name in ["mcp", "mcp-a", "has space"] {
            let hashed = history_name(name);
            assert!(hashed.starts_with("t_"), "{name}: {hashed}");
            assert_eq!(hashed.len(), 18, "{hashed}");
            assert!(tools::encode_name(&hashed).is_ok());
            assert_eq!(history_name(name), hashed, "stable");
        }
    }

    #[test]
    fn chunks_keep_order_and_stay_under_the_frame_budget() {
        let items: Vec<Value> = (0..10)
            .map(|index| json!({"type": "message", "role": "user", "text": "x".repeat(90 + index)}))
            .collect();
        let sizes = measure(&items);
        for (item, size) in items.iter().zip(&sizes) {
            assert_eq!(*size, serde_json::to_string(item).unwrap().len());
        }
        let chunks = chunk(items.clone(), &sizes, 400, 1_000).unwrap();
        assert!(chunks.len() > 1, "{}", chunks.len());
        for chunk in &chunks {
            let frame = serde_json::to_string(&Value::Array(chunk.clone())).unwrap();
            // The brackets are the only bytes besides the items and commas.
            assert!(frame.len() - 2 <= 400, "{}", frame.len());
        }
        assert_eq!(chunks.concat(), items);
        // Everything fits one frame when the budget allows.
        assert_eq!(
            chunk(items.clone(), &sizes, 1 << 20, 1 << 20)
                .unwrap()
                .len(),
            1
        );
        assert!(chunk(Vec::new(), &[], 400, 1_000).unwrap().is_empty());
    }

    #[test]
    fn an_item_over_the_budget_goes_alone_and_one_over_the_cap_fails() {
        let small = json!({"type": "message", "role": "user", "text": "a"});
        let large =
            json!({"type": "function_call_output", "call_id": "c", "output": "y".repeat(600)});
        let items = vec![small.clone(), large.clone(), small.clone()];
        let sizes = measure(&items);
        let chunks = chunk(items.clone(), &sizes, 400, 1_000).unwrap();
        assert_eq!(chunks, vec![vec![small.clone()], vec![large], vec![small]]);

        let error = chunk(items, &sizes, 400, 500).unwrap_err();
        assert_eq!(error.kind, ErrorKind::LimitExceeded);
        assert_eq!(error.provider_code.as_deref(), Some(ITEM_TOO_LARGE));
        assert!(
            error.message.starts_with("a tool result"),
            "{}",
            error.message
        );
        assert!(!error.message.contains("yyy"), "{}", error.message);
    }

    #[test]
    fn the_limits_follow_a_smaller_advertised_frame() {
        assert_eq!(limits_for(16 * 1024 * 1024), (CHUNK_BYTES, MAX_ITEM_BYTES));
        let (chunk_bytes, cap) = limits_for(4 * 1024 * 1024);
        assert_eq!(chunk_bytes, 2 * 1024 * 1024);
        assert_eq!(cap, 4 * 1024 * 1024 - INJECT_ENVELOPE_BYTES);
        assert_eq!(limits_for(0), (1, 0));
    }
}
