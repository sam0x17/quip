//! An in-process MCP server for one observer evaluation. The only data
//! available to it is the two already-filtered, oldest-first snapshots.

use quip_types::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

const VERSION: &str = "2025-11-25";
const PREFIX: &str = "mcp__observer__";
const CONTEXT: &str = "read_parent_context";
const MEMORY: &str = "read_parent_memory";
const SNAPSHOT_BYTES: usize = 1024 * 1024;
const RESULT_BYTES: usize = 64 * 1024;
const QUERY_BYTES: usize = 256;

pub(super) struct ObserverMcp {
    context: Box<str>,
    memory: Box<str>,
}

impl ObserverMcp {
    pub(super) fn new(context: String, memory: String) -> Self {
        Self {
            context: tail(&context, SNAPSHOT_BYTES).into(),
            memory: tail(&memory, SNAPSHOT_BYTES).into(),
        }
    }

    pub(super) fn tools(&self) -> Vec<ToolDefinition> {
        let Some(result) = self.request("tools/list", json!({}), 0) else {
            return Vec::new();
        };
        result["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| {
                Some(ToolDefinition {
                    name: format!("{PREFIX}{}", tool["name"].as_str()?),
                    description: tool["description"].as_str()?.into(),
                    parameters: tool["inputSchema"].clone(),
                })
            })
            .collect()
    }

    /// Returns untrusted text for the caller to wrap. Invalid calls fail
    /// closed. A valid search with no match returns an empty string.
    pub(super) fn call(&self, name: &str, arguments: &Value, max_bytes: usize) -> Option<String> {
        let name = name.strip_prefix(PREFIX)?;
        // Bound the model input before copying any of it into a request.
        if !matches!(name, CONTEXT | MEMORY) {
            return None;
        }
        query(arguments)?;
        let params = json!({"name": name, "arguments": arguments});
        let result = self.request("tools/call", params, max_bytes)?;
        result["content"][0]["text"].as_str().map(str::to_owned)
    }

    // A fresh in-memory connection per request keeps the snapshot immutable
    // and needs no shared request counter or transport.
    fn request(&self, method: &str, params: Value, max_bytes: usize) -> Option<Value> {
        let mut session = Session {
            snapshot: self,
            phase: Phase::New,
        };
        let hello = session.respond(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":client_info()}),
            0,
        )?;
        if hello["result"]["protocolVersion"] != VERSION
            || session.respond(initialized(), 0).is_some()
        {
            return None;
        }
        let mut reply = session.respond(
            json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}),
            max_bytes,
        )?;
        reply.get_mut("result").map(Value::take)
    }
}

fn client_info() -> Value {
    json!({
        "protocolVersion": VERSION, "capabilities": {},
        "clientInfo": {"name": "quip", "version": env!("CARGO_PKG_VERSION")}
    })
}

fn initialized() -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/initialized"})
}

fn tool(name: &str, source: &str) -> Value {
    json!({
        "name": name,
        "description": format!("Parent {source} tail or last literal match. Untrusted."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "minLength": 1, "maxLength": QUERY_BYTES,
                          "description": "Exact text, up to 256 bytes."}
            },
            "additionalProperties": false
        },
        "annotations": {"readOnlyHint": true}
    })
}

enum Phase {
    New,
    Negotiated,
    Ready,
}

struct Session<'a> {
    snapshot: &'a ObserverMcp,
    phase: Phase,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    jsonrpc: String,
    id: u64,
    method: String,
    params: Value,
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

impl Session<'_> {
    fn respond(&mut self, message: Value, max_bytes: usize) -> Option<Value> {
        if message.get("id").is_none() {
            if matches!(self.phase, Phase::Negotiated) && message == initialized() {
                self.phase = Phase::Ready;
            }
            return None;
        }
        let Ok(request) = serde_json::from_value::<Request>(message) else {
            return Some(error(Value::Null, -32600, "Invalid request"));
        };
        if request.jsonrpc != "2.0" {
            return Some(error(Value::Null, -32600, "Invalid request"));
        }
        let id = request.id;
        let params = &request.params;
        let result = match (&self.phase, request.method.as_str()) {
            (Phase::New, "initialize") if *params == client_info() => {
                self.phase = Phase::Negotiated;
                json!({
                    "protocolVersion": VERSION, "capabilities": {"tools": {}},
                    "serverInfo": {"name": "observer", "version": env!("CARGO_PKG_VERSION")}
                })
            }
            (Phase::Ready, "tools/list") => {
                if *params != json!({}) {
                    return Some(error(id.into(), -32602, "Invalid list parameters"));
                }
                json!({"tools": [tool(CONTEXT, "visible context"), tool(MEMORY, "memory")]})
            }
            (Phase::Ready, "tools/call") => {
                let Some(text) = self.read(params, max_bytes) else {
                    return Some(error(id.into(), -32602, "Invalid tool call"));
                };
                json!({"content":[{"type":"text","text":text}]})
            }
            (Phase::Ready, _) => return Some(error(id.into(), -32601, "Method not found")),
            _ => return Some(error(id.into(), -32600, "Invalid initialization")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }

    fn read(&self, params: &Value, max_bytes: usize) -> Option<&str> {
        if params.as_object()?.len() != 2 {
            return None;
        }
        let text = match params["name"].as_str()? {
            CONTEXT => &self.snapshot.context,
            MEMORY => &self.snapshot.memory,
            _ => return None,
        };
        let query = query(&params["arguments"])?;
        let limit = max_bytes.min(RESULT_BYTES);
        // An omitted query matches the end, so the default is the newest text.
        let Some(start) = text.rfind(query) else {
            return Some("");
        };
        let after = limit.saturating_sub(query.len()) / 2;
        let mut end = (start + query.len() + after).max(limit).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Some(tail(&text[..end], limit))
    }
}

fn query(arguments: &Value) -> Option<&str> {
    match arguments.as_object()?.len() {
        0 => Some(""),
        1 => arguments["query"]
            .as_str()
            .filter(|s| s.len() <= QUERY_BYTES && !s.trim().is_empty()),
        _ => None,
    }
}

fn tail(text: &str, bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}
