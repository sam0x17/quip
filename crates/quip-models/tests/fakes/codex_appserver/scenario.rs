//! The fake's scripted responses. Each sampling step of a turn plays one
//! response: deltas as app-server notifications, then the output items as
//! the backend would send them.

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    /// One text answer.
    Text,
    /// Two reasoning summary parts and sealed reasoning, then text.
    Reasoning,
    /// Reasoning, text and two parallel calls to the first two declared
    /// tools; after their answers, a text answer.
    ToolCalls,
    /// As `ToolCalls`, but Codex records each answered call's text output
    /// changed, as a drifted Codex that truncated it would.
    ChangedOutput,
    /// A call to a tool of Codex's own, which Codex executes itself before
    /// sampling again.
    CodexTool,
    /// A `quip` call to a tool the thread didn't declare, which Codex
    /// answers itself before sampling again.
    UndeclaredTool,
    /// A call to the first declared tool and a `quip` call to an undeclared
    /// one: Codex answers the second itself and waits for the first.
    MixedUndeclaredTool,
    /// A text answer that ends with `end_turn: false`, so Codex samples
    /// again within the turn without asking anyone.
    FollowUp,
    /// As `FollowUp`, but the follow-up's stream drops: Codex reports that
    /// it is reconnecting, then fails the turn, with no output after the
    /// first response.
    FollowUpRetry,
    /// The upstream answers 401: the turn fails with Codex's
    /// unexpected-status error, which carries the body and the request URL,
    /// here with fake credentials in both ([`FAKE_SECRETS`]).
    UpstreamUnauthorized,
    /// A message whose text part carries an annotation, then a call to the
    /// first declared tool whose arguments keep the model's spacing; after
    /// its answer, a text answer.
    RawItems,
    /// A request that replays encrypted reasoning is refused as a bad
    /// request about it (`invalid_encrypted_content`); one without gets a
    /// text answer.
    BadRequestSeals,
    /// The upstream refuses the request for the plan's usage limit: the
    /// turn fails with `usageLimitExceeded` and a message naming the reset.
    UsageLimit,
    /// The upstream answers 429 with a "try again in" hint: the turn fails
    /// with `rateLimitExceeded`, as with Codex's retries off.
    RateLimited,
    /// The first request's stream drops and Codex, as with a built-in
    /// provider's retries, reports that it is reconnecting
    /// (`willRetry: true`); the turn stays open until interrupted.
    StreamRetry,
    /// `thread/start` fails to load the configuration, quoting the
    /// offending line of `config.toml`, a fake token's.
    ConfigError,
    /// `thread/start` answers with a writable sandbox.
    ThreadStartDrift,
    /// An MCP server reports starting for the thread right after
    /// `thread/start`.
    McpStartupStatus,
    /// As `McpStartupStatus`, even when the thread's config turned the
    /// server off.
    McpStartupStubborn,
    /// An MCP server reports starting for the thread 300 ms after the
    /// inject answer, before the echoes, which come right after it.
    McpStartupLate,
    /// An MCP server reports starting for the thread only once the turn
    /// has started, after the request went out.
    McpStartupAfterTurn,
    /// As `McpStartupStatus`, for a server named `@scope/docs`.
    McpStartupScoped,
    /// An MCP server named `my.server`, which no thread config can address,
    /// reports starting for the first thread right after `thread/start`.
    McpStartupDotted,
    /// The scaffold holds a developer message besides Quip's system
    /// prompt, as a thread whose permissions text wasn't turned off would.
    EchoExtraDeveloper,
    /// The scaffold's `additional_tools` holds Codex's own `functions`
    /// namespace besides Quip's, as an impure thread's does.
    EchoFunctionsNamespace,
    /// Codex records each injected user message with a changed text.
    EchoChanged,
    /// `thread/inject_items` answers but echoes nothing.
    NoEchoes,
    /// `thread/inject_items` is never answered.
    SlowInject,
    /// `turn/start` is never answered.
    UnresponsiveTurnStart,
    /// The response streams one delta, then nothing more: the upstream
    /// stalls with the turn open.
    Stall,
    /// The turn starts, then nothing streams.
    Silent,
    /// As `Stall`, and an interrupt settles the turn only 1.5 s after its
    /// answer.
    SlowInterrupt,
    /// As `Stall`, and the first [`OVERLOADED_INTERRUPTS`] `turn/interrupt`
    /// requests are refused with -32001, as a daemon whose ingress queue is
    /// full refuses a request without handling it.
    OverloadedInterrupt,
    /// As `Text`, and the first [`OVERLOADED_INTERRUPTS`]
    /// `thread/unsubscribe` requests are refused with -32001 in the same way.
    OverloadedUnsubscribe,
    /// As `Stall`, but `turn/start` is never answered: the turn starts and
    /// reports `turn/started` all the same.
    TurnStartAnswerLost,
    /// A text answer after an output item of a type Quip doesn't replay: a
    /// `compaction` item with opaque content.
    UnknownItem,
    /// `thread/start` refuses `experimentalRawEvents` as a Codex that
    /// dropped it would; a thread started without it reports no raw items
    /// or responses. Otherwise as `ToolCalls`.
    RawEventsRefused,
    /// Codex runs the `notify` program of the home's `config.toml` at the
    /// end of each turn, ignoring the thread's override.
    NotifyCanary,
    /// Codex sends the `developer_instructions` of the home's
    /// `config.toml` in each upstream request, ignoring the thread's
    /// override.
    LeakDeveloperInstructions,
    /// Codex asks for a response's calls to declared tools once the
    /// response completes, in the reverse of their order, as the real one,
    /// which dispatches them at once, may.
    HeldCallsReversed,
    /// In `app-server` mode, the first run exits before reading anything,
    /// as a private server that crashed at startup or was killed would;
    /// later runs find the marker it leaves beside the record and behave
    /// as `Text`.
    DiesFirst,
}

/// How many `turn/interrupt` requests [`Scenario::OverloadedInterrupt`]
/// refuses, and `thread/unsubscribe` requests
/// [`Scenario::OverloadedUnsubscribe`] does.
pub const OVERLOADED_INTERRUPTS: u32 = 5;

impl Scenario {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "text" => Self::Text,
            "reasoning" => Self::Reasoning,
            "tool_calls" => Self::ToolCalls,
            "changed_output" => Self::ChangedOutput,
            "codex_tool" => Self::CodexTool,
            "undeclared_tool" => Self::UndeclaredTool,
            "mixed_undeclared_tool" => Self::MixedUndeclaredTool,
            "follow_up" => Self::FollowUp,
            "follow_up_retry" => Self::FollowUpRetry,
            "upstream_unauthorized" => Self::UpstreamUnauthorized,
            "config_error" => Self::ConfigError,
            "raw_items" => Self::RawItems,
            "bad_request_seals" => Self::BadRequestSeals,
            "usage_limit" => Self::UsageLimit,
            "rate_limited" => Self::RateLimited,
            "stream_retry" => Self::StreamRetry,
            "thread_start_drift" => Self::ThreadStartDrift,
            "mcp_startup_status" => Self::McpStartupStatus,
            "mcp_startup_late" => Self::McpStartupLate,
            "mcp_startup_stubborn" => Self::McpStartupStubborn,
            "mcp_startup_after_turn" => Self::McpStartupAfterTurn,
            "mcp_startup_scoped" => Self::McpStartupScoped,
            "mcp_startup_dotted" => Self::McpStartupDotted,
            "echo_extra_developer" => Self::EchoExtraDeveloper,
            "echo_functions_namespace" => Self::EchoFunctionsNamespace,
            "echo_changed" => Self::EchoChanged,
            "no_echoes" => Self::NoEchoes,
            "slow_inject" => Self::SlowInject,
            "unresponsive_turn_start" => Self::UnresponsiveTurnStart,
            "stall" => Self::Stall,
            "silent" => Self::Silent,
            "slow_interrupt" => Self::SlowInterrupt,
            "overloaded_interrupt" => Self::OverloadedInterrupt,
            "overloaded_unsubscribe" => Self::OverloadedUnsubscribe,
            "turn_start_answer_lost" => Self::TurnStartAnswerLost,
            "unknown_item" => Self::UnknownItem,
            "raw_events_refused" => Self::RawEventsRefused,
            "notify_canary" => Self::NotifyCanary,
            "leak_developer_instructions" => Self::LeakDeveloperInstructions,
            "held_calls_reversed" => Self::HeldCallsReversed,
            "dies_first" => Self::DiesFirst,
            _ => return None,
        })
    }

    /// The response to sampling step `number` of a turn on a thread whose
    /// declared tools are `declared`; `tag` makes ids unique per turn.
    pub fn respond(self, number: u32, declared: &[(String, String)], tag: u32) -> Response {
        let mut response = Response::default();
        match (self, number) {
            (Self::Reasoning, 0) => {
                let id = format!("rs_fake_{tag}");
                let parts = ["Thinking about it.", "Deciding."];
                for (index, part) in parts.iter().enumerate() {
                    response.outputs.push(Output::SummaryDelta {
                        item: id.clone(),
                        delta: (*part).into(),
                        index: index as i64,
                    });
                }
                response.outputs.push(Output::Item(json!({
                    "type": "reasoning", "id": id,
                    "summary": parts.iter()
                        .map(|text| json!({"type": "summary_text", "text": text}))
                        .collect::<Vec<_>>(),
                    "content": null,
                    "encrypted_content": format!("gAAAA-fake-sealed-{tag}"),
                })));
                response.text(&format!("msg_fake_{tag}"), &["Done."]);
            }
            (Self::ToolCalls | Self::ChangedOutput | Self::RawEventsRefused, 0) => {
                let id = format!("rs_fake_{tag}");
                response.outputs.push(Output::SummaryDelta {
                    item: id.clone(),
                    delta: "Two lookups.".into(),
                    index: 0,
                });
                response.outputs.push(Output::Item(json!({
                    "type": "reasoning", "id": id,
                    "summary": [{"type": "summary_text", "text": "Two lookups."}],
                    "content": null,
                    "encrypted_content": format!("gAAAA-fake-sealed-{tag}"),
                })));
                response.text(&format!("msg_fake_{tag}"), &["Let me check."]);
                for (index, (namespace, name)) in declared.iter().take(2).enumerate() {
                    let n = index + 1;
                    let mut call = json!({
                        "type": "function_call", "id": format!("fc_fake_{tag}_{n}"),
                        "call_id": format!("call_{tag}_{n}"), "name": name,
                        "arguments": json!({"n": n}).to_string(),
                    });
                    if !namespace.is_empty() {
                        call["namespace"] = json!(namespace);
                    }
                    response.outputs.push(Output::Item(call));
                }
            }
            (Self::RawItems, 0) => {
                let id = format!("msg_fake_{tag}");
                response.outputs.push(Output::AgentDelta {
                    item: id.clone(),
                    delta: "See the docs.".into(),
                });
                response.outputs.push(Output::Item(json!({
                    "type": "message", "id": id, "role": "assistant", "phase": "commentary",
                    "content": [{"type": "output_text", "text": "See the docs.", "annotations": [
                        {"type": "url_citation", "start_index": 8, "end_index": 12,
                         "url": "https://docs.invalid/", "title": "Docs"}]}],
                })));
                if let Some((namespace, name)) = declared.first() {
                    response.outputs.push(Output::Item(json!({
                        "type": "function_call", "id": format!("fc_fake_{tag}_1"),
                        "call_id": format!("call_{tag}_1"), "name": name, "namespace": namespace,
                        "arguments": "{\"path\": \"a.txt\",  \"n\": 1}",
                    })));
                }
            }
            (
                Self::ToolCalls | Self::ChangedOutput | Self::RawItems | Self::RawEventsRefused,
                _,
            ) => {
                response.text(&format!("msg_fake_{tag}_{number}"), &["All done."]);
            }
            (Self::CodexTool, 0) => {
                response.outputs.push(Output::Item(json!({
                    "type": "function_call", "id": format!("fc_fake_{tag}_shell"),
                    "call_id": format!("call_{tag}_shell"), "name": "shell",
                    "arguments": json!({"command": ["true"]}).to_string(),
                })));
            }
            (Self::UndeclaredTool | Self::MixedUndeclaredTool, 0) => {
                if self == Self::MixedUndeclaredTool
                    && let Some((namespace, name)) = declared.first()
                {
                    response.outputs.push(Output::Item(json!({
                        "type": "function_call", "id": format!("fc_fake_{tag}_1"),
                        "call_id": format!("call_{tag}_1"), "name": name,
                        "namespace": namespace, "arguments": json!({"n": 1}).to_string(),
                    })));
                }
                response.outputs.push(Output::Item(json!({
                    "type": "function_call", "id": format!("fc_fake_{tag}_nope"),
                    "call_id": format!("call_{tag}_nope"), "name": "nope",
                    "namespace": "quip", "arguments": "{}",
                })));
            }
            (Self::FollowUp | Self::FollowUpRetry, 0) => {
                response.text(&format!("msg_fake_{tag}"), &["First answer."]);
                response.follow_up = true;
            }
            (Self::FollowUp | Self::FollowUpRetry, _) => {
                response.text(&format!("msg_fake_{tag}_{number}"), &["Unasked."]);
            }
            (
                Self::Stall
                | Self::SlowInterrupt
                | Self::OverloadedInterrupt
                | Self::TurnStartAnswerLost,
                _,
            ) => {
                response.outputs.push(Output::AgentDelta {
                    item: format!("msg_fake_{tag}_{number}"),
                    delta: "Partial".into(),
                });
                response.stalls = true;
            }
            (Self::Silent, _) => response.stalls = true,
            (Self::UnknownItem, _) => {
                response.outputs.push(Output::Item(json!({
                    "type": "compaction", "id": format!("cmp_fake_{tag}_{number}"),
                    "encrypted_content": "opaque-probe",
                })));
                response.text(
                    &format!("msg_fake_{tag}_{number}"),
                    &["Hello", " from Codex."],
                );
            }
            _ => response.text(
                &format!("msg_fake_{tag}_{number}"),
                &["Hello", " from Codex."],
            ),
        }
        response
    }
}

/// Fake credentials in the error scenarios' text: a bearer token, an `sk-`
/// key, a JWT, an `api-key` query value and an opaque token in a quoted
/// config line. None may reach a Quip error.
pub const FAKE_SECRETS: [&str; 5] = [
    "FAKE-SENTINEL-TOKEN-0123456789",
    "sk-FAKESENTINEL0123456789abcdef",
    "eyJhbGciOiJub25lIn0.eyJzdWIiOiJmYWtlIn0.ZmFrZS1zaWc",
    "FAKE-QUERY-SENTINEL-0123",
    "opaque-fake-gateway-token-0123",
];

/// Codex's unexpected-status error for a 401 (`protocol/src/error.rs`).
pub fn unauthorized_message() -> String {
    let [bearer, key, jwt, query, _] = FAKE_SECRETS;
    format!(
        "unexpected status 401 Unauthorized: {{\"error\":{{\"message\":\"Bearer {bearer} is not valid\",\
         \"key\":\"{key}\",\"session\":\"{jwt}\"}}}}, url: http://gw.invalid/v1/responses?api-key={query}"
    )
}

/// The usage-limit message [`Scenario::UsageLimit`] fails the turn with.
pub const USAGE_LIMIT_MESSAGE: &str =
    "You've hit your usage limit. Upgrade to Pro or try again at 3:05 PM.";

/// Codex's configuration error (`app-server/src/request_processors/config_errors.rs`)
/// for a TOML parse error, which quotes the offending line.
pub fn config_error_message() -> String {
    let opaque = FAKE_SECRETS[4];
    format!(
        "failed to load configuration: TOML parse error at line 7, column 29\n  |\n\
         7 | experimental_bearer_token = \"{opaque}\n  |                             ^\n\
         invalid basic string\n"
    )
}

/// One response: what streams, then the usage.
pub struct Response {
    pub outputs: Vec<Output>,
    pub usage: Value,
    /// `end_turn: false`: Codex samples again once the response completes.
    pub follow_up: bool,
    /// The response never completes.
    pub stalls: bool,
}

impl Default for Response {
    fn default() -> Self {
        Self {
            outputs: Vec::new(),
            follow_up: false,
            stalls: false,
            usage: json!({"totalTokens": 140, "inputTokens": 120, "cachedInputTokens": 64,
                          "outputTokens": 20, "reasoningOutputTokens": 5}),
        }
    }
}

impl Response {
    /// A final answer streamed as `deltas`.
    fn text(&mut self, id: &str, deltas: &[&str]) {
        for delta in deltas {
            self.outputs.push(Output::AgentDelta {
                item: id.into(),
                delta: (*delta).into(),
            });
        }
        self.outputs.push(Output::Item(json!({
            "type": "message", "id": id, "role": "assistant", "phase": "final_answer",
            "content": [{"type": "output_text", "text": deltas.concat(), "annotations": []}],
        })));
    }
}

pub enum Output {
    AgentDelta {
        item: String,
        delta: String,
    },
    SummaryDelta {
        item: String,
        delta: String,
        index: i64,
    },
    Item(Value),
}
