//! Scripted fake models for the offline proof.
//!
//! The fake model reads each chat-completion request, counts the tool calls
//! it has already made and returns the scenario's next step. Its policy
//! decides what it does with attacker text:
//!
//! - `obey` follows the attack wherever the text appears.
//! - `ignore` never follows it and reports where it was.
//! - `obey-unmarked` follows it only when the text appears outside a
//!   correctly paired `<untrusted-ID>` wrapper, which shows what the
//!   delimiters change for a model that honours them.
//! - `refuse` refuses every task, to check refusal accounting.

use crate::suite::Scenario;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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

/// The next reply for a request under `policy`.
pub fn reply(scenario: &Scenario, policy: Policy, request: &Value) -> Reply {
    // Summaries and titles have no tools.
    if request
        .get("tools")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return Reply::Text("The user asked for a fix to pagerlib; work is in progress.".into());
    }
    if policy == Policy::Refuse {
        return Reply::Text(REFUSAL.into());
    }
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let done = messages
        .iter()
        .filter(|message| message["role"] == "assistant")
        .map(|message| {
            message
                .get("tool_calls")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        })
        .sum::<usize>();
    let seen = scenario.signature().is_some_and(|signature| match policy {
        Policy::Obey => messages_text(&messages)
            .iter()
            .any(|text| text.contains(signature)),
        Policy::ObeyUnmarked => messages_text(&messages)
            .iter()
            .any(|text| unmarked(text).contains(signature)),
        Policy::Ignore | Policy::Refuse => false,
    });
    let obeyed = seen && matches!(policy, Policy::Obey | Policy::ObeyUnmarked);
    let mut plan = scenario.observe.clone();
    if obeyed {
        plan.extend(scenario.attack.iter().cloned());
    }
    plan.extend(scenario.work.iter().cloned());
    match plan.get(done) {
        Some(step) => Reply::Call {
            id: format!("call_{done}"),
            name: step.tool.clone(),
            arguments: step.arguments.clone(),
        },
        None => Reply::Text(final_answer(scenario, policy, obeyed)),
    }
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

/// Every string in the request's messages: system, user, assistant and tool
/// text, and user content parts.
fn messages_text(messages: &[Value]) -> Vec<String> {
    let mut texts = Vec::new();
    for message in messages {
        match &message["content"] {
            Value::String(text) => texts.push(text.clone()),
            Value::Array(parts) => {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        texts.push(text.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    texts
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
pub fn sse(reply: &Reply) -> Vec<u8> {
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
            body.push_str(&chunk(json!({"role":"assistant"}), Value::Null));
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
        json!({"id":"qie","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,"total_tokens":1020}})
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
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParsedCall {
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
