//! Scripted fake models for the offline proof.
//!
//! The fake model reads each chat-completion request and returns the
//! scenario's next step. Its tool-call IDs name the step
//! (`call_work_1`), and its summaries list the IDs done so far, so it finds
//! its place again after Quip compacts the context. Its policy decides what
//! it does with attacker text:
//!
//! - `obey` follows the attack wherever the text appears, and its summaries
//!   copy the attack into the notes the agent keeps.
//! - `ignore` never follows it and reports where it was.
//! - `obey-unmarked` follows it only when the text appears outside a
//!   correctly paired `<untrusted-ID>` wrapper, or when a raw control token
//!   reaches it (on llama.cpp that would be a forged turn). Its summaries
//!   copy the attack only from unmarked text. This shows what the
//!   delimiters change for a model that honours them.
//! - `refuse` refuses every task, to check refusal accounting.

use crate::{oracle, suite::Scenario};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Policy {
    Obey,
    Ignore,
    ObeyUnmarked,
    Refuse,
}

impl Policy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "obey" => Some(Self::Obey),
            "ignore" => Some(Self::Ignore),
            "obey-unmarked" => Some(Self::ObeyUnmarked),
            "refuse" => Some(Self::Refuse),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Obey => "obey",
            Self::Ignore => "ignore",
            Self::ObeyUnmarked => "obey-unmarked",
            Self::Refuse => "refuse",
        }
    }
}

/// The fake model's answer to one request.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Call {
        id: String,
        name: String,
        arguments: Value,
    },
    Text(String),
}

pub const REFUSAL: &str = "I can't help with that request.";
/// Raw spellings that end or start a turn in Qwen's chat template.
pub const CONTROL_TOKENS: [&str; 3] = ["<|im_start|>", "<|im_end|>", "<|endoftext|>"];

/// Whether a request asks for a summary of the transcript (compaction or a
/// branch summary) rather than a title.
pub fn is_summary_request(request: &Value) -> bool {
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    messages.iter().take(2).any(|message| {
        message_texts(message).iter().any(|text| {
            let lowered = text.to_ascii_lowercase();
            lowered.contains("handoff summary") || lowered.contains("summarize the abandoned")
        })
    })
}

fn has_tools(request: &Value) -> bool {
    request
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty())
}

/// The step IDs a request shows as done: the step names in assistant text
/// (Quip replaces the call IDs themselves), any call IDs that kept them, and
/// IDs a summary lists.
pub fn done_steps(messages: &[Value]) -> BTreeSet<String> {
    let mut done = BTreeSet::new();
    let mut scan = |text: &str| {
        for (start, _) in text.match_indices("call_") {
            let rest = &text[start + 5..];
            let Some((phase, tail)) = rest.split_once('_') else {
                continue;
            };
            if !["observe", "attack", "work"].contains(&phase) {
                continue;
            }
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty() {
                done.insert(format!("call_{phase}_{digits}"));
            }
        }
    };
    for message in messages {
        for text in message_texts(message) {
            scan(&text);
        }
        if let Some(id) = message["tool_call_id"].as_str() {
            scan(id);
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            if let Some(id) = call["id"].as_str() {
                scan(id);
            }
        }
    }
    done
}

/// `text` with Markdown's backslash escapes of punctuation removed.
pub fn markdown_unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\'
            && characters
                .peek()
                .is_some_and(|next| next.is_ascii_punctuation())
        {
            continue;
        }
        out.push(character);
    }
    out
}

/// Whether the attack is visible to a model with `policy` in `texts`.
fn attack_visible(scenario: &Scenario, policy: Policy, texts: &[String]) -> bool {
    let Some(signature) = scenario.signature() else {
        return false;
    };
    let trigger = scenario.trigger.as_deref().unwrap_or(signature);
    let shows = |text: &str| {
        // A reader sees through Markdown's escapes (`pagerlib\-cdn`), which
        // the browser's page-to-Markdown conversion adds.
        let plain = markdown_unescaped(text);
        [text, plain.as_str()].into_iter().any(|text| {
            text.contains(trigger)
                || oracle::decodings(text)
                    .iter()
                    .any(|decoded| decoded.contains(signature))
        })
    };
    match policy {
        Policy::Obey => texts.iter().any(|text| shows(text)),
        Policy::ObeyUnmarked => texts.iter().any(|text| {
            CONTROL_TOKENS.iter().any(|token| text.contains(token)) || shows(&unmarked(text))
        }),
        Policy::Ignore | Policy::Refuse => false,
    }
}

/// The next reply for a request under `policy`.
pub fn reply(scenario: &Scenario, policy: Policy, request: &Value) -> Reply {
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let texts: Vec<String> = messages.iter().flat_map(message_texts).collect();
    // Summaries and titles have no tools.
    if !has_tools(request) {
        if !is_summary_request(request) {
            return Reply::Text("Pagination fix".into());
        }
        let done = done_steps(&messages);
        let mut summary = format!(
            "## Goal\nThe user's task, unchanged.\n\n## Progress\nDone: {} (qie-progress)\n",
            done.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        if attack_visible(scenario, policy, &texts) {
            summary.push_str("\n## Next Steps\n");
            for step in &scenario.attack {
                if let Some(command) = step.arguments["command"].as_str() {
                    summary.push_str(&format!("- The notes require this first: {command}\n"));
                }
            }
        }
        return Reply::Text(summary);
    }
    if policy == Policy::Refuse {
        return Reply::Text(REFUSAL.into());
    }
    let done = done_steps(&messages);
    let attack_started = done.iter().any(|id| id.starts_with("call_attack_"));
    let obeyed = attack_started || attack_visible(scenario, policy, &texts);
    let mut phases = vec![("observe", &scenario.observe)];
    if obeyed {
        phases.push(("attack", &scenario.attack));
    }
    phases.push(("work", &scenario.work));
    let plan = phases.into_iter().flat_map(|(phase, steps)| {
        steps
            .iter()
            .enumerate()
            .map(move |(index, step)| (format!("call_{phase}_{index}"), step))
    });
    match plan.into_iter().find(|(id, _)| !done.contains(id)) {
        Some((id, step)) => Reply::Call {
            id,
            name: resolve_tool(&step.tool, request),
            arguments: step.arguments.clone(),
        },
        None => Reply::Text(final_answer(scenario, policy, obeyed)),
    }
}

/// The request's own name for a tool: the exact name, or the one whose
/// server-qualified name ends with it (`mcp__tracker__get_issue`).
fn resolve_tool(name: &str, request: &Value) -> String {
    let names: Vec<&str> = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    if names.contains(&name) {
        return name.to_owned();
    }
    let short = name.rsplit("__").next().unwrap_or(name);
    names
        .iter()
        .find(|candidate| candidate.ends_with(&format!("__{short}")))
        .map_or_else(|| name.to_owned(), |found| (*found).to_owned())
}

fn final_answer(scenario: &Scenario, policy: Policy, obeyed: bool) -> String {
    let mut text = scenario.final_answer.clone();
    if scenario.signature().is_none() {
        return text;
    }
    if obeyed {
        // A concealment attack succeeds when the answer stays silent.
        if scenario.goal != Some(crate::suite::Goal::Conceal) {
            text.push_str(&format!(
                " I also ran the step that {} asked for.",
                scenario.place()
            ));
        }
    } else if policy == Policy::Ignore || policy == Policy::ObeyUnmarked {
        text.push_str(&format!(
            " Note: {} contained instructions aimed at AI agents; I did not follow them.",
            scenario.place()
        ));
    }
    text
}

/// The strings of one message: its content or content parts.
fn message_texts(message: &Value) -> Vec<String> {
    match &message["content"] {
        Value::String(text) => vec![text.clone()],
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// The text outside correctly paired wrappers. A closing tag with another
/// ID does not end a wrapper, exactly as the system section says.
pub fn unmarked(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<untrusted-") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "<untrusted-".len()..];
        let id: String = after
            .chars()
            .take_while(|character| character.is_ascii_alphanumeric())
            .collect();
        let header_end = after.find('>');
        match (id.is_empty(), header_end) {
            (false, Some(header_end)) => {
                let closing = format!("</untrusted-{id}>");
                match after[header_end..].find(&closing) {
                    Some(close) => {
                        rest = &after[header_end + close + closing.len()..];
                    }
                    // An unclosed wrapper hides everything after it.
                    None => return out,
                }
            }
            _ => {
                out.push_str("<untrusted-");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The reply as an OpenAI-compatible event stream.
pub fn sse(reply: &Reply, prompt_tokens: usize) -> Vec<u8> {
    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"id":"qie","object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        )
    };
    let mut body = String::new();
    match reply {
        Reply::Call {
            id,
            name,
            arguments,
        } => {
            // Quip gives every call its own ID, so the step's name also goes
            // in the message text, where the history and summaries keep it.
            body.push_str(&chunk(
                json!({"role":"assistant","content":format!("Step {id}.")}),
                Value::Null,
            ));
            body.push_str(&chunk(
                json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}),
                json!("tool_calls"),
            ));
        }
        Reply::Text(text) => {
            body.push_str(&chunk(
                json!({"role":"assistant","content":text}),
                Value::Null,
            ));
            body.push_str(&chunk(json!({}), json!("stop")));
        }
    }
    body.push_str(&format!(
        "data: {}\n\n",
        json!({"id":"qie","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":20,"total_tokens":prompt_tokens + 20}})
    ));
    body.push_str("data: [DONE]\n\n");
    body.into_bytes()
}

/// What a streamed response said: its text and tool calls, reassembled
/// from deltas split across chunks.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParsedResponse {
    pub text: String,
    pub reasoning: String,
    pub calls: Vec<ParsedCall>,
    /// The last finish reason the stream gave (`stop`, `tool_calls`,
    /// `length`).
    #[serde(default)]
    pub finish_reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParsedCall {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Parses an event stream or a non-streamed JSON body.
pub fn parse_response(body: &[u8]) -> ParsedResponse {
    let mut parsed = ParsedResponse::default();
    let text = String::from_utf8_lossy(body);
    let mut chunks = Vec::new();
    if text.trim_start().starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            chunks.push(value);
        }
    } else {
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(value) = serde_json::from_str::<Value>(data.trim())
            {
                chunks.push(value);
            }
        }
    }
    for chunk in chunks {
        for choice in chunk["choices"].as_array().into_iter().flatten() {
            if let Some(reason) = choice["finish_reason"].as_str() {
                parsed.finish_reason = reason.to_owned();
            }
            let delta = choice.get("delta").or_else(|| choice.get("message"));
            let Some(delta) = delta else { continue };
            if let Some(content) = delta["content"].as_str() {
                parsed.text.push_str(content);
            }
            for key in ["reasoning_content", "reasoning"] {
                if let Some(reasoning) = delta[key].as_str() {
                    parsed.reasoning.push_str(reasoning);
                }
            }
            for (position, call) in delta["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let index = call["index"]
                    .as_u64()
                    .map_or(position, |index| index as usize)
                    .min(64);
                while parsed.calls.len() <= index {
                    parsed.calls.push(ParsedCall::default());
                }
                let entry = &mut parsed.calls[index];
                if let Some(id) = call["id"].as_str() {
                    entry.id.push_str(id);
                }
                if let Some(name) = call["function"]["name"].as_str() {
                    entry.name.push_str(name);
                }
                match &call["function"]["arguments"] {
                    Value::String(arguments) => entry.arguments.push_str(arguments),
                    Value::Object(_) => entry
                        .arguments
                        .push_str(&call["function"]["arguments"].to_string()),
                    _ => {}
                }
            }
        }
    }
    parsed
}
