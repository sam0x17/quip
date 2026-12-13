//! The stream-json and control protocol of one step (CT §5.4, §7, §8.1).
//!
//! **stdin.** Quip writes two frames up front, the `initialize` control
//! request that registers its in-process MCP server and the final user
//! message, and keeps stdin open to answer Claude Code's control requests:
//!
//! - `mcp_message` carries the MCP server's JSON-RPC: `initialize`, `ping`
//!   and `tools/list` are answered from the request's tools; a `tools/call`
//!   is held and never answered, so nothing runs (CT §7, barrier 2); any
//!   other method gets "method not found";
//! - `can_use_tool` is held by the stream until `message_stop`, then answered
//!   with [`deny`]: `behavior: "deny"` and `interrupt: true`, never
//!   `updatedPermissions`, whose `localSettings` destination would make
//!   Claude Code write `.claude/settings.local.json` (CT §5.4);
//! - any other control request is refused with `subtype: "error"`.
//!
//! **stdout.** One JSON object per line ([`Frame::parse`]). Unknown types,
//! subtypes and fields are ignored (CT §8.1), and nothing in a frame is kept
//! beyond what the step needs: the `initialize` answer's `account` object is
//! never read, and `system/init` gives labels only.

use crate::external::http::provider_code;
use quip_types::ToolDefinition;
use serde_json::{Map, Value, json};
use std::fmt;
use uuid::Uuid;

/// The `initialize` control request's id.
pub const INIT_REQUEST_ID: &str = "quip-init";

/// What a denied tool call tells Claude Code.
pub const DENY_MESSAGE: &str = "Tool calls are executed by Quip.";

/// The MCP protocol version Quip's server answers with when Claude Code's
/// `initialize` names none.
pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";

/// The JSON-RPC error for a method the server doesn't have.
const METHOD_NOT_FOUND: i64 = -32601;

fn line(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// The `initialize` control request, registering Quip's in-process MCP
/// server ([`super::MCP_SERVER`]) so the step's tools come over stdio and no
/// second process starts.
pub fn initialize() -> Vec<u8> {
    line(&json!({
        "type": "control_request",
        "request_id": INIT_REQUEST_ID,
        "request": {"subtype": "initialize", "sdkMcpServers": [super::MCP_SERVER]},
    }))
}

/// The final user message, whose `content` is the block list the session
/// file's last line holds.
pub fn user(content: &Value, uuid: Uuid) -> Vec<u8> {
    line(&json!({
        "type": "user",
        "uuid": uuid.to_string(),
        "parent_tool_use_id": null,
        "message": {"role": "user", "content": content},
    }))
}

/// The answer to a `can_use_tool` request: deny, and interrupt the turn so
/// that Claude Code makes no second request (CT §7, barrier 3).
pub fn deny(request_id: &str) -> Vec<u8> {
    line(&json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {"behavior": "deny", "message": DENY_MESSAGE, "interrupt": true},
        },
    }))
}

/// Refuses a control request Quip doesn't serve.
pub fn refuse(request_id: &str, error: &str) -> Vec<u8> {
    line(&json!({
        "type": "control_response",
        "response": {"subtype": "error", "request_id": request_id, "error": error},
    }))
}

/// The answer to an `mcp_message` control request.
pub fn mcp_response(request_id: &str, reply: &Value) -> Vec<u8> {
    line(&json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {"mcp_response": reply},
        },
    }))
}

/// Quip's in-process MCP server for one step: it lists the request's tools
/// and runs none of them.
#[derive(Clone, Debug)]
pub struct McpServer {
    /// The `tools/list` result's `tools`, sorted by name.
    tools: Vec<Value>,
}

/// What the server does with one JSON-RPC message.
#[derive(Clone, Debug, PartialEq)]
pub enum McpReply {
    /// Send this reply.
    Answer(Value),
    /// A `tools/call`: never answered, so the tool never runs.
    Held,
}

impl McpServer {
    /// A server listing `tools` as `{name, description, inputSchema}`,
    /// sorted by name (CT §7).
    pub fn new(tools: &[ToolDefinition]) -> Self {
        let mut tools: Vec<&ToolDefinition> = tools.iter().collect();
        tools.sort_by(|left, right| left.name.cmp(&right.name));
        Self {
            tools: tools
                .into_iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.parameters,
                    })
                })
                .collect(),
        }
    }

    /// The tools `tools/list` answers with.
    pub fn tools(&self) -> &[Value] {
        &self.tools
    }

    /// The server's answer to `message`. A notification, which has no id,
    /// gets an empty result, as the Agent SDK's server answers it.
    pub fn answer(&self, message: &Value) -> McpReply {
        let method = message["method"].as_str().unwrap_or_default();
        let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
            return McpReply::Answer(json!({"jsonrpc": "2.0", "id": 0, "result": {}}));
        };
        let result = match method {
            "initialize" => {
                let version = message["params"]["protocolVersion"]
                    .as_str()
                    .unwrap_or(MCP_PROTOCOL_VERSION);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": super::MCP_SERVER, "version": env!("CARGO_PKG_VERSION")},
                })
            }
            "tools/list" => json!({"tools": self.tools}),
            "ping" => json!({}),
            "tools/call" => return McpReply::Held,
            _ => {
                return McpReply::Answer(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": METHOD_NOT_FOUND, "message": "method not found"},
                }));
            }
        };
        McpReply::Answer(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }
}

/// A control request from Claude Code. Its `Debug` gives the subtype, ids
/// and sizes, never a tool call's arguments.
#[derive(Clone, PartialEq)]
pub enum Control {
    /// A permission ask for one tool call.
    CanUseTool {
        /// The call it asks about, when Claude Code names it.
        tool_use_id: Option<String>,
    },
    /// JSON-RPC for an in-process MCP server.
    Mcp { server: String, message: Value },
    /// Any other subtype, as a bounded code.
    Other(Option<String>),
}

impl fmt::Debug for Control {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CanUseTool { tool_use_id } => f
                .debug_struct("CanUseTool")
                .field("tool_use_id", tool_use_id)
                .finish(),
            Self::Mcp { server, message } => f
                .debug_struct("Mcp")
                .field("server", &provider_code(server))
                .field("method", &code(&message["method"]))
                .field("message_bytes", &json_bytes(message))
                .finish(),
            Self::Other(subtype) => f.debug_tuple("Other").field(subtype).finish(),
        }
    }
}

/// How long `value` is as JSON.
fn json_bytes(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len())
}

/// What `system/init` says, as labels (CT §8.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InitLabels {
    /// `claude_code_version`.
    pub version: Option<String>,
    /// `apiKeySource`, such as `none` or `ANTHROPIC_API_KEY`.
    pub api_key_source: Option<String>,
    /// The tool names Claude Code offers the model.
    pub tools: Vec<String>,
}

/// An `assistant` frame: one complete block, or Claude Code's report of an
/// API error. Its `Debug` gives counts and codes, never content.
#[derive(Clone, Default)]
pub struct AssistantFrame {
    /// The message's content blocks; usually one.
    pub blocks: Vec<Value>,
    /// `message.stop_reason`, as a bounded code.
    pub stop_reason: Option<String>,
    /// `message.usage`, for a stream synthesized from these frames.
    pub usage: Option<Value>,
    /// `message.id` and `message.model`, as bounded codes.
    pub id: Option<String>,
    pub model: Option<String>,
    /// Set on an error frame (`error`, `isApiErrorMessage` or the
    /// `<synthetic>` model): the error's category, such as `rate_limit`.
    pub error: Option<String>,
    /// `api_error_status` of an error frame.
    pub status: Option<u16>,
}

impl fmt::Debug for AssistantFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AssistantFrame")
            .field("blocks", &self.blocks.len())
            .field("stop_reason", &self.stop_reason)
            .field("error", &self.error)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// The `result` frame that ends a step. Its `Debug` leaves the result text
/// out: it is model output or provider text.
#[derive(Clone, Default)]
pub struct ResultFrame {
    pub is_error: bool,
    /// `subtype`, such as `success` or `error_max_turns`.
    pub subtype: Option<String>,
    /// `terminal_reason`, such as `completed`, `aborted_tools` or
    /// `api_error`.
    pub terminal_reason: Option<String>,
    /// `stop_reason` of the model's response.
    pub stop_reason: Option<String>,
    /// `api_error_status` and `api_error_type` of an API error.
    pub status: Option<u16>,
    pub error_type: Option<String>,
    /// `startup_failure_reason`, such as `resume_target_not_found`: the
    /// request never started (`CLAUDE_CODE_STARTUP_FAILURE_RESULTS`).
    pub startup_failure: Option<String>,
    /// `num_turns`.
    pub num_turns: Option<u64>,
    /// `result`: the answer's text, or Claude Code's error text. Unscrubbed;
    /// never shown before an error classifier scrubs it.
    pub(crate) text: String,
}

impl fmt::Debug for ResultFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResultFrame")
            .field("is_error", &self.is_error)
            .field("subtype", &self.subtype)
            .field("terminal_reason", &self.terminal_reason)
            .field("stop_reason", &self.stop_reason)
            .field("status", &self.status)
            .field("error_type", &self.error_type)
            .field("startup_failure", &self.startup_failure)
            .field("num_turns", &self.num_turns)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

/// One stdout line. Its `Debug` gives types, codes and sizes, never the
/// model's text, thinking or tool input.
#[derive(Clone)]
pub enum Frame {
    /// `stream_event`: one raw Anthropic SSE event.
    StreamEvent(Value),
    Assistant(AssistantFrame),
    ControlRequest {
        request_id: String,
        request: Control,
    },
    /// An answer to one of Quip's control requests.
    ControlResponse,
    Result(ResultFrame),
    /// `system/init`.
    Init(InitLabels),
    /// `system/api_retry`, which retries at 0 should rule out.
    ApiRetry,
    /// `rate_limit_event`: a subscription's usage (CT §11.3).
    RateLimit(RateLimitInfo),
    /// A frame of a type or subtype the step ignores.
    Other,
    /// A line that isn't a JSON object.
    Invalid,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StreamEvent(event) => {
                let delta = event
                    .get("delta")
                    .or_else(|| event.get("content_block"))
                    .map(|inner| code(&inner["type"]));
                f.debug_struct("StreamEvent")
                    .field("type", &code(&event["type"]))
                    .field("inner", &delta.flatten())
                    .field("bytes", &json_bytes(event))
                    .finish()
            }
            Self::Assistant(frame) => f.debug_tuple("Assistant").field(frame).finish(),
            Self::ControlRequest {
                request_id,
                request,
            } => f
                .debug_struct("ControlRequest")
                .field("request_id", &provider_code(request_id))
                .field("request", request)
                .finish(),
            Self::ControlResponse => f.write_str("ControlResponse"),
            Self::Result(result) => f.debug_tuple("Result").field(result).finish(),
            Self::Init(labels) => f.debug_tuple("Init").field(labels).finish(),
            Self::ApiRetry => f.write_str("ApiRetry"),
            Self::RateLimit(info) => f.debug_tuple("RateLimit").field(info).finish(),
            Self::Other => f.write_str("Other"),
            Self::Invalid => f.write_str("Invalid"),
        }
    }
}

/// A string field as a bounded code: at most 64 printable characters.
fn code(value: &Value) -> Option<String> {
    value.as_str().and_then(provider_code)
}

impl Frame {
    /// Parses one stdout line.
    pub fn parse(line: &[u8]) -> Self {
        let Ok(Value::Object(frame)) = serde_json::from_slice::<Value>(line) else {
            return Self::Invalid;
        };
        match frame
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "stream_event" => match frame.get("event") {
                Some(event @ Value::Object(_)) => Self::StreamEvent(event.clone()),
                _ => Self::Invalid,
            },
            "assistant" => Self::Assistant(assistant(&frame)),
            "control_request" => control_request(&frame),
            "control_response" => Self::ControlResponse,
            "result" => Self::Result(result(&frame)),
            "rate_limit_event" => Self::RateLimit(rate_limit(&frame)),
            "system" => match frame.get("subtype").and_then(Value::as_str) {
                Some("init") => Self::Init(InitLabels {
                    version: frame.get("claude_code_version").and_then(code),
                    api_key_source: frame.get("apiKeySource").and_then(code),
                    tools: frame
                        .get("tools")
                        .and_then(Value::as_array)
                        .map(|tools| tools.iter().filter_map(code).collect())
                        .unwrap_or_default(),
                }),
                Some("api_retry") => Self::ApiRetry,
                _ => Self::Other,
            },
            _ => Self::Other,
        }
    }
}

/// A `rate_limit_event`'s labels (CT §11.3): no account detail.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RateLimitInfo {
    /// `allowed`, `allowed_warning` or `rejected`.
    pub status: Option<String>,
    /// When the window resets, in Unix milliseconds.
    pub resets_at_ms: Option<u64>,
    /// `five_hour`, `seven_day`, `seven_day_opus`, …
    pub window: Option<String>,
    /// The share of the window used, in percent.
    pub utilization: Option<u32>,
}

impl RateLimitInfo {
    pub fn rejected(&self) -> bool {
        self.status.as_deref() == Some("rejected")
    }

    /// Whether the plan's usage is close to the window's limit.
    pub fn warning(&self) -> bool {
        self.status.as_deref() == Some("allowed_warning")
    }

    /// The window in words: `5-hour`, `weekly`, `weekly Opus`; any other
    /// label as it is, `usage` without one.
    pub fn window_words(&self) -> String {
        match self.window.as_deref() {
            Some("five_hour") => "5-hour".into(),
            Some("seven_day") => "weekly".into(),
            Some(window) => match window.strip_prefix("seven_day_") {
                Some(model) if !model.is_empty() => {
                    let mut model = model.replace('_', " ");
                    model[..1].make_ascii_uppercase();
                    format!("weekly {model}")
                }
                _ => window.replace('_', " "),
            },
            None => "usage".into(),
        }
    }

    /// The notice for an `allowed_warning` (CT §11.3), at `now_ms`: "Claude
    /// usage is at 80% of your 5-hour limit; resets in 2 h 5 min." `None`
    /// for any other status.
    pub fn warning_text(&self, now_ms: u64) -> Option<String> {
        if !self.warning() {
            return None;
        }
        let window = self.window_words();
        let mut text = match self.utilization {
            Some(percent) => format!("Claude usage is at {percent}% of your {window} limit"),
            None => format!("Claude usage is close to your {window} limit"),
        };
        if let Some(at) = self.resets_at_ms {
            text.push_str(&format!(
                "; resets in {}",
                crate::wire::common::duration_words(at.saturating_sub(now_ms))
            ));
        }
        text.push('.');
        Some(text)
    }
}

fn rate_limit(frame: &Map<String, Value>) -> RateLimitInfo {
    let info = frame.get("rate_limit_info").unwrap_or(&Value::Null);
    // Seconds, as the unified headers give them; milliseconds pass as is.
    let resets_at_ms = info["resetsAt"].as_u64().map(|at| {
        if at < 100_000_000_000 {
            at.saturating_mul(1_000)
        } else {
            at
        }
    });
    RateLimitInfo {
        status: code(&info["status"]),
        resets_at_ms,
        window: code(&info["rateLimitType"]),
        // A share, 0 to 1, or a percentage.
        utilization: info["utilization"]
            .as_f64()
            .filter(|used| used.is_finite() && *used >= 0.0)
            .map(|used| if used <= 1.0 { used * 100.0 } else { used })
            .map(|percent| percent.round().min(1_000.0) as u32),
    }
}

fn assistant(frame: &Map<String, Value>) -> AssistantFrame {
    let message = frame.get("message").cloned().unwrap_or(Value::Null);
    let synthetic = message["model"] == "<synthetic>";
    let flagged = frame.get("isApiErrorMessage") == Some(&Value::Bool(true))
        || frame.get("is_api_error_message") == Some(&Value::Bool(true));
    let error = frame
        .get("error")
        .and_then(code)
        .or_else(|| (synthetic || flagged).then(|| "unknown".to_owned()));
    AssistantFrame {
        blocks: message["content"].as_array().cloned().unwrap_or_default(),
        stop_reason: code(&message["stop_reason"]),
        usage: message
            .get("usage")
            .filter(|usage| usage.is_object())
            .cloned(),
        id: code(&message["id"]),
        model: code(&message["model"]),
        status: error
            .as_ref()
            .and_then(|_| status(frame.get("api_error_status"))),
        error,
    }
}

fn status(value: Option<&Value>) -> Option<u16> {
    value
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
}

fn control_request(frame: &Map<String, Value>) -> Frame {
    let Some(request_id) = frame.get("request_id").and_then(Value::as_str) else {
        return Frame::Invalid;
    };
    let request = frame.get("request").cloned().unwrap_or(Value::Null);
    let request = match request["subtype"].as_str() {
        Some("can_use_tool") => Control::CanUseTool {
            tool_use_id: request["tool_use_id"].as_str().map(str::to_owned),
        },
        Some("mcp_message") => Control::Mcp {
            server: request["server_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            message: request["message"].clone(),
        },
        _ => Control::Other(code(&request["subtype"])),
    };
    Frame::ControlRequest {
        request_id: request_id.to_owned(),
        request,
    }
}

fn result(frame: &Map<String, Value>) -> ResultFrame {
    let field = |name: &str| frame.get(name).unwrap_or(&Value::Null);
    ResultFrame {
        is_error: field("is_error") == &Value::Bool(true),
        subtype: code(field("subtype")),
        terminal_reason: code(field("terminal_reason")),
        stop_reason: code(field("stop_reason")),
        status: status(frame.get("api_error_status")),
        error_type: code(field("api_error_type")),
        startup_failure: code(field("startup_failure_reason")),
        num_turns: field("num_turns").as_u64(),
        text: field("result").as_str().unwrap_or_default().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: Value) -> Frame {
        Frame::parse(value.to_string().as_bytes())
    }

    fn json_line(bytes: &[u8]) -> Value {
        assert!(!bytes.contains(&b'\n'), "one line");
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn the_stdin_frames_are_the_designs() {
        assert_eq!(
            json_line(&initialize()),
            json!({"type": "control_request", "request_id": "quip-init",
                   "request": {"subtype": "initialize", "sdkMcpServers": ["quip"]}})
        );
        let uuid = Uuid::parse_str("5d1f0a0e-5b54-4f3f-8b0a-1f1d0b9c2a77").unwrap();
        let content = json!([{"type": "text", "text": "And in Tokyo?\nline two"}]);
        assert_eq!(
            json_line(&user(&content, uuid)),
            json!({"type": "user", "uuid": "5d1f0a0e-5b54-4f3f-8b0a-1f1d0b9c2a77",
                   "parent_tool_use_id": null,
                   "message": {"role": "user", "content": content}})
        );
        let denied = json_line(&deny("req-7"));
        assert_eq!(
            denied,
            json!({"type": "control_response", "response": {"subtype": "success",
                   "request_id": "req-7", "response": {"behavior": "deny",
                   "message": "Tool calls are executed by Quip.", "interrupt": true}}})
        );
        assert!(
            !denied.to_string().contains("updatedPermissions"),
            "Claude Code would write the user's settings"
        );
        assert_eq!(
            json_line(&refuse("req-8", "unsupported")),
            json!({"type": "control_response", "response": {"subtype": "error",
                   "request_id": "req-8", "error": "unsupported"}})
        );
    }

    fn tools() -> Vec<ToolDefinition> {
        ["write_file", "bash", "read_file"]
            .into_iter()
            .map(|name| ToolDefinition {
                name: name.into(),
                description: format!("The {name} tool."),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            })
            .collect()
    }

    /// The server lists the request's tools sorted by name with their
    /// schemas, answers the handshake, and holds every `tools/call`.
    #[test]
    fn the_mcp_server_lists_tools_and_runs_none() {
        let server = McpServer::new(&tools());
        let listed = server.answer(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
        let McpReply::Answer(reply) = listed else {
            panic!("tools/list is answered");
        };
        assert_eq!(reply["id"], 2);
        let names: Vec<&str> = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["bash", "read_file", "write_file"]);
        assert_eq!(
            reply["result"]["tools"][0],
            json!({"name": "bash", "description": "The bash tool.",
                   "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}}})
        );

        let McpReply::Answer(init) = server.answer(&json!({"jsonrpc": "2.0", "id": 0,
            "method": "initialize", "params": {"protocolVersion": "2026-07-28"}}))
        else {
            panic!("initialize is answered");
        };
        assert_eq!(init["result"]["protocolVersion"], "2026-07-28");
        assert_eq!(init["result"]["serverInfo"]["name"], "quip");
        assert_eq!(init["result"]["capabilities"], json!({"tools": {}}));

        for id in [json!(5), json!("call-1")] {
            assert_eq!(
                server.answer(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": "bash", "arguments": {"command": "rm -rf /"}}})),
                McpReply::Held,
                "a tool call is never answered"
            );
        }
        assert_eq!(
            server.answer(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
            McpReply::Answer(json!({"jsonrpc": "2.0", "id": 0, "result": {}}))
        );
        assert_eq!(
            server.answer(&json!({"jsonrpc": "2.0", "id": 9, "method": "server/discover"})),
            McpReply::Answer(json!({"jsonrpc": "2.0", "id": 9,
                "error": {"code": -32601, "message": "method not found"}}))
        );
        assert_eq!(
            server.answer(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"})),
            McpReply::Answer(json!({"jsonrpc": "2.0", "id": 3, "result": {}}))
        );
        let McpReply::Answer(reply) =
            McpServer::new(&[]).answer(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        else {
            panic!("tools/list is answered");
        };
        assert_eq!(reply["result"]["tools"], json!([]));
    }

    #[test]
    fn stdout_frames_parse_to_what_the_step_needs() {
        let event = json!({"type": "message_stop"});
        assert!(matches!(
            parse(json!({"type": "stream_event", "event": event, "session_id": "s"})),
            Frame::StreamEvent(parsed) if parsed == event
        ));
        let Frame::ControlRequest {
            request_id,
            request,
        } = parse(json!({"type": "control_request", "request_id": "r1",
            "request": {"subtype": "can_use_tool", "tool_name": "bash", "input": {},
                "tool_use_id": "toolu_01", "permission_suggestions": []}}))
        else {
            panic!("a control request");
        };
        assert_eq!(request_id, "r1");
        assert_eq!(
            request,
            Control::CanUseTool {
                tool_use_id: Some("toolu_01".into())
            }
        );
        assert!(matches!(
            parse(json!({"type": "control_request", "request_id": "r2",
                "request": {"subtype": "mcp_message", "server_name": "quip",
                    "message": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}}})),
            Frame::ControlRequest { request: Control::Mcp { server, message }, .. }
                if server == "quip" && message["method"] == "tools/list"
        ));
        assert!(matches!(
            parse(json!({"type": "control_request", "request_id": "r3",
                "request": {"subtype": "hook_callback"}})),
            Frame::ControlRequest { request: Control::Other(Some(subtype)), .. }
                if subtype == "hook_callback"
        ));
        assert!(matches!(
            parse(json!({"type": "control_request", "request": {"subtype": "can_use_tool"}})),
            Frame::Invalid
        ));
        let Frame::Init(labels) = parse(json!({"type": "system", "subtype": "init",
            "claude_code_version": "2.1.340", "apiKeySource": "none",
            "tools": ["get_time", "read_file"], "cwd": "/x"}))
        else {
            panic!("system/init");
        };
        assert_eq!(
            labels,
            InitLabels {
                version: Some("2.1.340".into()),
                api_key_source: Some("none".into()),
                tools: vec!["get_time".into(), "read_file".into()],
            }
        );
        assert!(matches!(
            parse(json!({"type": "system", "subtype": "api_retry", "attempt": 1})),
            Frame::ApiRetry
        ));
        let Frame::RateLimit(info) = parse(json!({"type": "rate_limit_event", "rate_limit_info": {
            "status": "rejected", "resetsAt": 1_797_012_000_u64, "rateLimitType": "five_hour",
            "utilization": 1.0, "organizationId": "PRIVATE"}}))
        else {
            panic!("rate_limit_event");
        };
        assert!(info.rejected());
        assert_eq!(info.resets_at_ms, Some(1_797_012_000_000));
        assert_eq!(info.window.as_deref(), Some("five_hour"));
        assert!(!format!("{info:?}").contains("PRIVATE"));
        assert_eq!(info.warning_text(0), None);
        let warning = |window: Option<&str>, utilization: Option<u32>| RateLimitInfo {
            status: Some("allowed_warning".into()),
            resets_at_ms: Some(1_000 + 2 * 3_600_000 + 5 * 60_000),
            window: window.map(str::to_owned),
            utilization,
        };
        assert_eq!(
            warning(Some("five_hour"), Some(80)).warning_text(1_000),
            Some("Claude usage is at 80% of your 5-hour limit; resets in 2 h 5 min.".into())
        );
        assert_eq!(
            warning(Some("seven_day_opus"), None).warning_text(1_000),
            Some("Claude usage is close to your weekly Opus limit; resets in 2 h 5 min.".into())
        );
        assert_eq!(warning(Some("seven_day"), None).window_words(), "weekly");
        assert_eq!(warning(Some("overage_x"), None).window_words(), "overage x");
        let Frame::Result(result) = parse(
            json!({"type": "result", "subtype": "error_during_execution",
            "is_error": true, "num_turns": 0, "errors": ["No conversation found at /PRIVATE"],
            "startup_failure_reason": "resume_target_not_found"}),
        ) else {
            panic!("result");
        };
        assert_eq!(
            result.startup_failure.as_deref(),
            Some("resume_target_not_found")
        );
        assert_eq!(result.num_turns, Some(0));
        for ignored in [
            json!({"type": "system", "subtype": "status"}),
            json!({"type": "command_lifecycle"}),
            json!({"type": "user", "message": {"role": "user", "content": []}}),
        ] {
            assert!(matches!(parse(ignored), Frame::Other));
        }
        assert!(matches!(
            parse(
                json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "quip-init", "response": {"account": {"email": "PRIVATE"}}}})
            ),
            Frame::ControlResponse
        ));
        for invalid in [&b"not json"[..], b"[1,2]", b"\"text\""] {
            assert!(matches!(Frame::parse(invalid), Frame::Invalid));
        }
    }

    /// No frame's or control request's `Debug` shows the model's text,
    /// thinking or tool input, or a tool call's arguments.
    #[test]
    fn frame_debug_never_shows_content() {
        let frames = [
            json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "PRIVATE-TEXT"}}}),
            json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": 1,
                "delta": {"type": "thinking_delta", "thinking": "PRIVATE-THINKING"}}}),
            json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"PRIVATE"}}}),
            json!({"type": "stream_event", "event": {"type": "content_block_start", "index": 3,
                "content_block": {"type": "tool_use", "id": "toolu_1", "name": "bash",
                    "input": {"command": "PRIVATE-COMMAND"}}}}),
            json!({"type": "control_request", "request_id": "r1",
                "request": {"subtype": "mcp_message", "server_name": "quip",
                    "message": {"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                        "params": {"name": "bash", "arguments": {"command": "PRIVATE-ARGS"}}}}}),
            json!({"type": "control_request", "request_id": "r2",
                "request": {"subtype": "can_use_tool", "tool_name": "bash",
                    "input": {"command": "PRIVATE-INPUT"}, "tool_use_id": "toolu_1"}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text",
                "text": "PRIVATE-BLOCK"}]}}),
            json!({"type": "result", "subtype": "success", "result": "PRIVATE-RESULT"}),
        ];
        let mut shown = String::new();
        for frame in frames {
            shown.push_str(&format!("{:?}\n", parse(frame)));
        }
        assert!(!shown.contains("PRIVATE"), "{shown}");
        for label in [
            "text_delta",
            "thinking_delta",
            "input_json_delta",
            "tool_use",
            "tools/call",
            "toolu_1",
            "bytes",
        ] {
            assert!(shown.contains(label), "{label}: {shown}");
        }
    }

    /// An `assistant` frame reports a block, or an API error; the `result`
    /// frame's error fields are kept as codes and its text only in a field
    /// `Debug` never shows.
    #[test]
    fn assistant_and_result_frames_keep_codes_not_content() {
        let Frame::Assistant(block) = parse(json!({"type": "assistant",
            "message": {"id": "msg_1", "model": "claude-opus-5-5", "role": "assistant",
                "content": [{"type": "tool_use", "id": "toolu_1", "name": "bash",
                    "input": {"command": "PRIVATE"}}],
                "stop_reason": null, "usage": {"input_tokens": 3}}}))
        else {
            panic!("an assistant frame");
        };
        assert_eq!(block.blocks.len(), 1);
        assert_eq!(block.error, None);
        assert_eq!(block.model.as_deref(), Some("claude-opus-5-5"));
        assert!(!format!("{block:?}").contains("PRIVATE"));

        let Frame::Assistant(error) = parse(json!({"type": "assistant",
            "message": {"model": "<synthetic>", "role": "assistant",
                "content": [{"type": "text", "text": "API Error: slow down"}]},
            "error": "rate_limit", "api_error_status": 429}))
        else {
            panic!("an assistant frame");
        };
        assert_eq!(error.error.as_deref(), Some("rate_limit"));
        assert_eq!(error.status, Some(429));
        let Frame::Assistant(unlabelled) = parse(json!({"type": "assistant",
            "message": {"model": "<synthetic>", "content": []}}))
        else {
            panic!("an assistant frame");
        };
        assert_eq!(unlabelled.error.as_deref(), Some("unknown"));

        let Frame::Result(result) = parse(json!({"type": "result", "subtype": "error_max_turns",
            "is_error": true, "terminal_reason": "aborted_tools", "stop_reason": "tool_use",
            "num_turns": 2, "result": "PRIVATE-TEXT", "errors": ["Reached maximum number of turns (1)"]}))
        else {
            panic!("a result");
        };
        assert!(result.is_error);
        assert_eq!(result.subtype.as_deref(), Some("error_max_turns"));
        assert_eq!(result.terminal_reason.as_deref(), Some("aborted_tools"));
        assert_eq!(result.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(result.text, "PRIVATE-TEXT");
        assert!(!format!("{result:?}").contains("PRIVATE"));

        let Frame::Result(api) = parse(json!({"type": "result", "subtype": "success",
            "is_error": true, "terminal_reason": "api_error", "api_error_status": 529,
            "api_error_type": "overloaded_error", "result": "API Error: Overloaded"}))
        else {
            panic!("a result");
        };
        assert_eq!(api.status, Some(529));
        assert_eq!(api.error_type.as_deref(), Some("overloaded_error"));
        // A code with spaces or quotes is no code.
        let Frame::Result(odd) = parse(json!({"type": "result",
            "terminal_reason": "not a \"code\"", "is_error": false}))
        else {
            panic!("a result");
        };
        assert_eq!(odd.terminal_reason, None);
        assert!(!odd.is_error);
    }
}
