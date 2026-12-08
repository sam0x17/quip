use super::string;
use crate::context::{
    BRANCH_PREFIX, BRANCH_SUFFIX, COMPACTION_PREFIX, COMPACTION_SUFFIX, system::OrderedValues,
};
use serde_json::{Map, Value, json};

pub(super) fn to_llm(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .filter_map(|message| {
            let text = match string(message, "role")? {
                "system" | "user" | "assistant" | "toolResult" => return Some(message.clone()),
                "custom" => {
                    let content = &message["content"];
                    let content = if content.is_string() {
                        json!([{"type":"text", "text":content}])
                    } else {
                        content.clone()
                    };
                    return Some(user_message(content, message));
                }
                "branchSummary" => format!(
                    "{BRANCH_PREFIX}{}{BRANCH_SUFFIX}",
                    string(message, "summary").unwrap_or_default()
                ),
                "compactionSummary" => format!(
                    "{COMPACTION_PREFIX}{}{COMPACTION_SUFFIX}",
                    string(message, "summary").unwrap_or_default()
                ),
                "bashExecution" => {
                    if message["excludeFromContext"].as_bool() == Some(true) {
                        return None;
                    }
                    bash_text(message)
                }
                _ => return None,
            };
            Some(user_message(json!([{"type":"text", "text":text}]), message))
        })
        .collect()
}

fn user_message(content: Value, original: &Value) -> Value {
    let mut message = json!({"role":"user", "content":content});
    if let Some(timestamp) = original.get("timestamp") {
        message["timestamp"] = timestamp.clone();
    }
    message
}

fn bash_text(message: &Value) -> String {
    let mut text = format!("Ran `{}`\n", string(message, "command").unwrap_or_default());
    match string(message, "output").filter(|output| !output.is_empty()) {
        Some(output) => text.push_str(&format!("```\n{output}\n```")),
        None => text.push_str("(no output)"),
    }
    if message["cancelled"].as_bool() == Some(true) {
        text.push_str("\n\n(command cancelled)");
    } else if let Some(code) = message
        .get("exitCode")
        .filter(|value| !value.is_null() && value.as_i64() != Some(0))
    {
        text.push_str(&format!("\n\nCommand exited with code {code}"));
    }
    if message["truncated"].as_bool() == Some(true) {
        let note = if let Some(path) =
            string(message, "fullOutputPath").filter(|value| !value.is_empty())
        {
            format!("Output truncated. Full output: {path}")
        } else if let Some(error) =
            string(message, "fullOutputError").filter(|value| !value.is_empty())
        {
            format!("Output truncated. Could not save the full output: {error}")
        } else {
            "Output truncated".into()
        };
        text.push_str(&format!("\n\n[{note}]"));
    }
    text
}

pub(super) fn system_state(messages: &[Value]) -> (Option<Value>, Vec<Value>, String) {
    let mut content = Vec::new();
    let mut sections = OrderedValues::<Value>::default();
    let mut tools = OrderedValues::<Value>::default();
    let mut timestamp = None;
    for message in messages
        .iter()
        .filter(|message| string(message, "role") == Some("system"))
    {
        if timestamp.is_none() {
            timestamp = message.get("timestamp").cloned();
        }
        let text = content_text(&message["content"]);
        if !text.is_empty() {
            content.push(text);
        }
        for (name, value) in object_entries(&message["sections"]) {
            sections.patch(name, if value.is_null() { None } else { Some(value) });
        }
        for tool in message["toolsRemoved"].as_array().into_iter().flatten() {
            if let Some(name) = string(tool, "name") {
                tools.patch(name, None);
            }
        }
        for tool in message["toolsAdded"].as_array().into_iter().flatten() {
            if let Some(name) = string(tool, "name") {
                tools.patch(name, Some(tool));
            }
        }
    }
    let tools: Vec<_> = tools
        .into_entries()
        .into_iter()
        .map(|(_, tool)| tool)
        .collect();
    let sections = sections.into_entries();
    if timestamp.is_none() && tools.is_empty() {
        return (None, tools, String::new());
    }
    let mut message = json!({"role":"system", "content":content.join("\n\n")});
    if !sections.is_empty() {
        message["sections"] = Value::Object(sections.into_iter().collect::<Map<_, _>>());
    }
    if !tools.is_empty() {
        message["toolsAdded"] = Value::Array(tools.clone());
    }
    message["timestamp"] = timestamp
        .filter(|value| !value.is_null())
        .unwrap_or(json!(0));
    let mut parts = vec![content_text(&message["content"])];
    parts.extend(
        object_entries(&message["sections"])
            .into_iter()
            .filter_map(|(_, value)| value.as_str().map(str::to_owned)),
    );
    let prompt = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (Some(message), tools, prompt)
}

fn content_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.into();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| string(block, "type") == Some("text"))
        .filter_map(|block| string(block, "text"))
        .collect::<Vec<_>>()
        .join("\n")
}

// JavaScript enumerates canonical array-index object keys before other keys.
// Keep that behavior for imported section names, without sorting ordinary names.
fn object_entries(value: &Value) -> Vec<(&str, &Value)> {
    let mut entries: Vec<_> = value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.as_str(), value))
        .collect();
    entries.sort_by_key(|(name, _)| {
        name.parse::<u32>()
            .ok()
            .filter(|index| *index != u32::MAX && index.to_string() == *name)
            .map_or((1u8, 0u32), |index| (0, index))
    });
    entries
}
