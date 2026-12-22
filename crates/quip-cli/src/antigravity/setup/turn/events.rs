//! Stream safe, complete lines only. Keep uncertain text and interleaved
//! messages together for redaction at the end of the turn.

use super::{Permission, Result, UNCERTAIN};
use crate::antigravity::unsafe_character;
use quip_secrets::KnownSecrets;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolState {
    Pending,
    Running,
    Completed,
    Failed,
}

pub enum Event {
    Lines(String),
    TextProgress { bytes: usize },
    ContentOmitted,
    Tool { number: usize, state: ToolState },
    Usage { used: u64, size: u64 },
    SettingsChanged,
    Permission(Permission),
    PermissionWithheld,
}

struct Tool {
    number: usize,
    state: ToolState,
    title: Option<String>,
}

// Only a reference or progress update can rely on a previous title. Even
// a new field we don't recognize could change the action or its target.
fn reference_only(call: &Value) -> bool {
    call.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, value)| {
            (key == "title" && value.is_null())
                || matches!(
                    key.as_str(),
                    "sessionUpdate" | "sessionId" | "toolCallId" | "status"
                )
        })
    })
}

pub(super) struct Updates<'a> {
    secrets: &'a KnownSecrets,
    tools: HashMap<String, Tool>,
    order: HashMap<String, usize>,
    messages: Vec<String>,
    bytes: usize,
    stream_from: Option<usize>,
}

pub(super) fn identifier(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .ok_or_else(|| UNCERTAIN.into())
}

impl<'a> Updates<'a> {
    pub(super) fn new(secrets: &'a KnownSecrets) -> Self {
        Self {
            secrets,
            tools: HashMap::new(),
            order: HashMap::new(),
            messages: Vec::new(),
            bytes: 0,
            stream_from: Some(0),
        }
    }

    /// Incomplete, redacted or multiline labels cannot describe an approval.
    pub(super) fn label(&self, value: &Value) -> Option<String> {
        let text = value.as_str()?;
        if text.len() > 512
            || text.is_empty()
            || text.trim() != text
            || text.chars().any(unsafe_character)
            || self.secrets.redact_generated(text) != text
            || self.secrets.redact_cut(text) != text
        {
            return None;
        }
        Some(text.to_owned())
    }

    pub(super) fn settings_changed(&mut self) {
        for tool in self.tools.values_mut() {
            tool.title = None;
        }
    }

    pub(super) fn request_title(&mut self, call: &Value) -> Option<String> {
        let id = identifier(&call["toolCallId"]).ok()?;
        // Consume a prior description once. A newer question can itself
        // supply changed inputs and must not leave the old title available.
        let prior = if let Some(tool) = self.tools.get_mut(id) {
            if matches!(tool.state, ToolState::Completed | ToolState::Failed) {
                return None;
            }
            tool.title.take()
        } else {
            None
        };
        let status = &call["status"];
        if !(status.is_null() || status == "pending" || status == "in_progress") {
            return None;
        }
        if reference_only(call) {
            return prior;
        }
        self.label(&call["title"])
    }

    pub(super) fn update(&mut self, update: &Value, publish: &mut impl FnMut(Event)) -> Result<()> {
        match update["sessionUpdate"].as_str().ok_or(UNCERTAIN)? {
            "agent_message_chunk" => {
                let block = &update["content"];
                let annotations = &block["annotations"];
                if !annotations.is_null() && !annotations.is_object() {
                    return Err(UNCERTAIN.into());
                }
                let audience = &annotations["audience"];
                let public = audience.is_null()
                    || audience.as_array().is_some_and(|roles| {
                        roles.iter().any(|r| r == "user")
                            && roles.iter().all(|r| r == "user" || r == "assistant")
                    });
                if block["type"].as_str().ok_or(UNCERTAIN)? != "text" || !public {
                    publish(Event::ContentOmitted);
                    return Ok(());
                }
                let text = block["text"].as_str().ok_or(UNCERTAIN)?;
                // An intervening message must not break secret matching
                // across two chunks of the same message.
                let id = match &update["messageId"] {
                    Value::Null => "",
                    value => identifier(value)?,
                };
                let old = self.bytes;
                self.bytes += text.len();
                if self.bytes > 2 * 1024 * 1024 {
                    return Err(UNCERTAIN.into());
                }
                let index = if let Some(&index) = self.order.get(id) {
                    index
                } else {
                    if self.messages.len() >= 256 {
                        return Err(UNCERTAIN.into());
                    }
                    let index = self.messages.len();
                    self.messages.push(String::new());
                    self.order.insert(id.to_owned(), index);
                    index
                };
                self.messages[index].push_str(text);
                // Only the first message has a stable position. Later
                // chunks can still extend it past intervening messages.
                if index == 0
                    && let Some(start) = self.stream_from
                    && let Some(newline) = text.rfind('\n')
                {
                    let end = self.messages[0].len() - text.len() + newline + 1;
                    let lines = &self.messages[0][start..end];
                    if !lines.chars().any(|ch| ch != '\n' && unsafe_character(ch))
                        && self.secrets.can_stream_lines(lines)
                    {
                        publish(Event::Lines(lines.to_owned()));
                        self.stream_from = Some(end);
                    } else {
                        self.stream_from = None;
                    }
                }
                if !text.is_empty() && (old == 0 || old / 4096 < self.bytes / 4096) {
                    publish(Event::TextProgress { bytes: self.bytes });
                }
            }
            "tool_call" | "tool_call_update" => {
                let id = identifier(&update["toolCallId"])?;
                if update["sessionUpdate"] == "tool_call" {
                    if self.tools.len() >= 1024
                        || self.tools.contains_key(id)
                        || !update["title"].is_string()
                    {
                        return Err(UNCERTAIN.into());
                    }
                    self.tools.insert(
                        id.to_owned(),
                        Tool {
                            number: self.tools.len() + 1,
                            state: ToolState::Pending,
                            title: None,
                        },
                    );
                }
                let heading = self.label(&update["title"]);
                let tool = self.tools.get_mut(id).ok_or(UNCERTAIN)?;
                if !reference_only(update) {
                    tool.title = heading;
                }
                let state = &mut tool.state;
                let next = match &update["status"] {
                    Value::Null => *state,
                    s if s == "pending" => ToolState::Pending,
                    s if s == "in_progress" => ToolState::Running,
                    s if s == "completed" => ToolState::Completed,
                    s if s == "failed" => ToolState::Failed,
                    _ => return Err(UNCERTAIN.into()),
                };
                if matches!(state, ToolState::Completed | ToolState::Failed) && *state != next {
                    return Err(UNCERTAIN.into());
                }
                *state = next;
                publish(Event::Tool {
                    number: tool.number,
                    state: next,
                });
            }
            "usage_update" => {
                let used = update["used"].as_u64().ok_or(UNCERTAIN)?;
                let size = update["size"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or(UNCERTAIN)?;
                publish(Event::Usage { used, size });
            }
            // No raw arguments, thought text, command output or linked content.
            "agent_thought_chunk"
            | "user_message_chunk"
            | "available_commands_update"
            | "session_info_update"
            | "notice"
            | "plan"
            | "plan_update"
            | "plan_removed" => {}
            _ => return Err(UNCERTAIN.into()),
        }
        Ok(())
    }

    pub(super) fn finish(self) -> String {
        let reply = self.messages.concat();
        let redacted = self.secrets.redact_generated(&reply);
        let plain: String = redacted
            .chars()
            .filter(|&ch| ch == '\n' || !unsafe_character(ch))
            .collect();
        // Removing controls can reassemble a token. Check the visible text too.
        let checked = self.secrets.redact_generated(&plain);
        let text = self.secrets.redact_cut(&checked);
        if text.len() > 2 * 1024 * 1024 || text.chars().any(|ch| ch != '\n' && unsafe_character(ch))
        {
            return "[Antigravity reply withheld]".into();
        }
        text.into_owned()
    }
}
