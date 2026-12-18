//! Inert history from an Antigravity ACP v1 `session/load` replay.
//!
//! The client collects only rendered conversation text and the final state of
//! each tool. Raw arguments, raw output, opaque message and call identifiers,
//! thoughts, file contents behind links and application metadata stay out of
//! the transfer. The daemon validates the canonical JSONL again before use.

use crate::lines::{self, SourceLine, WindowLimits};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fmt, path::Path};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayError {
    Invalid,
    MixedSession,
    Unsupported,
    Incomplete,
    Limit,
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "Invalid Antigravity history.",
            Self::MixedSession => "Antigravity sent history from a different session.",
            Self::Unsupported => "Antigravity sent a history update this version cannot import.",
            Self::Incomplete => "Antigravity did not return a complete conversation.",
            Self::Limit => "The Antigravity history exceeds Quip's import limits.",
        })
    }
}

impl std::error::Error for ReplayError {}

use ReplayError::{Incomplete, Invalid, Limit, MixedSession, Unsupported};

/// ACP may report intermediate states, but only terminal calls travel
/// in the transfer.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    #[serde(skip)]
    Running,
    Completed,
    Failed,
}

/// One complete message or a tool with its final result, in replay order.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    User(Text),
    Assistant(Text),
    Tool {
        name: String,
        missing_input: bool,
        status: ToolStatus,
        output: Text,
    },
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub text: String,
    pub omitted: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    antigravity_replay: u8,
    session_id: String,
    cwd: String,
    entries: usize,
    redactions: u32,
}

/// Session IDs also have to fit the external import bundle header.
fn valid_identity(id: &str, cwd: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && Path::new(cwd).is_absolute()
        && cwd.len() <= 16_384
        && !cwd.chars().any(char::is_control)
}

/// A verified import. Source line numbers refer to the canonical JSONL,
/// independent of how the agent chunked its response.
pub struct Transcript {
    pub session_id: String,
    pub cwd: String,
    pub turns: u64,
    pub redactions: u32,
    pub entries: Vec<(SourceLine, Record)>,
}

/// At most one import window, counting both the call and its receipt.
/// Reject oversized replays instead of silently dropping older turns.
#[derive(Default)]
struct Window {
    nodes: usize,
    turns: u64,
}

impl Window {
    fn include(&mut self, record: &Record) -> Result<(), ReplayError> {
        self.nodes += 1;
        match record {
            Record::User(_) => self.turns += 1,
            Record::Assistant(_) if self.turns == 0 => return Err(Incomplete),
            Record::Assistant(_) => {}
            Record::Tool { name, .. } => {
                if self.turns == 0 {
                    return Err(Incomplete);
                }
                if !valid_name(name) {
                    return Err(Invalid);
                }
                self.nodes += 1;
            }
        }
        if self.nodes > WindowLimits::default().max_entries {
            return Err(Limit);
        }
        Ok(())
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Only JSONL that the client writer could have produced. Re-encoding
/// excludes duplicate keys, extra fields and alternative encodings.
pub fn decode(bytes: &[u8]) -> Result<Transcript, ReplayError> {
    fn parse<T: serde::de::DeserializeOwned + Serialize>(
        line: &lines::Line<'_>,
    ) -> Result<T, ReplayError> {
        if line.bytes.len() > lines::MAX_LINE_BYTES {
            return Err(Limit);
        }
        let value: T = serde_json::from_slice(line.bytes).map_err(|_| Invalid)?;
        if serde_json::to_vec(&value).map_err(|_| Invalid)? != line.bytes {
            return Err(Invalid);
        }
        Ok(value)
    }
    if bytes.len() as u64 > WindowLimits::default().max_bytes {
        return Err(Limit);
    }
    if !bytes.ends_with(b"\n") || bytes.contains(&b'\r') {
        return Err(Incomplete);
    }
    let mut lines = lines::split(bytes);
    let header: Header = parse(&lines.next().ok_or(Incomplete)?)?;
    if header.antigravity_replay != 1 || !valid_identity(&header.session_id, &header.cwd) {
        return Err(Invalid);
    }
    let mut entries = Vec::new();
    let mut window = Window::default();
    for line in lines {
        let record = parse(&line)?;
        window.include(&record)?;
        record.check()?;
        entries.push((SourceLine::of(&line), record));
    }
    if entries.is_empty()
        || header.entries != entries.len()
        || header.redactions as usize > window.nodes
    {
        return Err(Incomplete);
    }
    Ok(Transcript {
        session_id: header.session_id,
        cwd: header.cwd,
        entries,
        turns: window.turns,
        redactions: header.redactions,
    })
}

impl Record {
    fn check(&self) -> Result<(), ReplayError> {
        let text = match self {
            Self::Tool {
                status: ToolStatus::Running,
                ..
            } => return Err(Incomplete),
            Self::Tool { output, .. } => output,
            Self::User(message) | Self::Assistant(message) => {
                if message.text.trim().is_empty() {
                    return Err(Incomplete);
                }
                message
            }
        };
        if text.omitted > 0 && text.omitted as usize > text.text.matches(OMITTED).count() {
            return Err(Invalid);
        }
        Ok(())
    }
}

/// Feed the params of matching `session/update` notifications only during
/// the load. Call `finish` only after a successful `session/load` response.
pub struct Replay {
    header: Header,
    records: Vec<Record>,
    window: Window,
    messages: BTreeMap<String, (u64, usize)>,
    tools: BTreeMap<String, usize>,
    anonymous: bool,
    events: usize,
    remaining: usize,
    failed: bool,
}

impl Replay {
    pub fn new(session_id: &str, cwd: &str) -> Result<Self, ReplayError> {
        if !valid_identity(session_id, cwd) {
            return Err(Invalid);
        }
        Ok(Self {
            header: Header {
                antigravity_replay: 1,
                session_id: session_id.to_owned(),
                cwd: cwd.to_owned(),
                entries: 0,
                redactions: 0,
            },
            records: Vec::new(),
            window: Window::default(),
            messages: BTreeMap::new(),
            tools: BTreeMap::new(),
            anonymous: false,
            events: 0,
            remaining: WindowLimits::default().max_bytes as usize,
            failed: false,
        })
    }

    /// An error invalidates the entire replay, even if the caller continues.
    pub fn push(&mut self, params: &Value) -> Result<(), ReplayError> {
        if self.failed {
            return Err(Incomplete);
        }
        self.failed = true;
        self.events += 1;
        if self.events > lines::MAX_LINES {
            return Err(Limit);
        }
        if required(&params["sessionId"])? != self.header.session_id {
            return Err(MixedSession);
        }
        let update = &params["update"];
        match required(&update["sessionUpdate"])? {
            "user_message_chunk" => self.message(update, true)?,
            "agent_message_chunk" => self.message(update, false)?,
            "tool_call" => self.tool(update, true)?,
            "tool_call_update" => self.tool(update, false)?,
            "agent_thought_chunk"
            | "available_commands_update"
            | "current_mode_update"
            | "config_option_update"
            | "usage_update"
            | "session_info_update"
            | "notice"
            | "plan"
            | "plan_update"
            | "plan_removed" => {}
            // In particular, this client did not negotiate compaction or
            // subagent streams. Skipping those could change the history.
            _ => return Err(Unsupported),
        }
        self.failed = false;
        Ok(())
    }

    fn add(&mut self, record: Record) -> Result<usize, ReplayError> {
        self.window.include(&record)?;
        self.records.push(record);
        Ok(self.records.len() - 1)
    }

    fn message(&mut self, update: &Value, user: bool) -> Result<(), ReplayError> {
        let id = identifier(&update["messageId"])?;
        // IDs are session scoped. Append chunks by ID, keeping the order in
        // which messages first appeared. Never move text across a new turn.
        let existing = match id {
            Some(id) => match self.messages.get(id) {
                Some(&(turn, index)) => {
                    if turn != self.window.turns || (user && index + 1 != self.records.len()) {
                        return Err(Invalid);
                    }
                    Some(index)
                }
                None => None,
            },
            None if self.anonymous => self.records.len().checked_sub(1).filter(|&i| {
                matches!(
                    (&self.records[i], user),
                    (Record::User(_), true) | (Record::Assistant(_), false)
                )
            }),
            None => None,
        };
        let index = if let Some(index) = existing {
            index
        } else {
            let index = self.add(if user {
                Record::User(Text::default())
            } else {
                Record::Assistant(Text::default())
            })?;
            if let Some(id) = id {
                charge(&mut self.remaining, id.len())?;
                self.messages.insert(id.into(), (self.window.turns, index));
            }
            index
        };
        self.anonymous = id.is_none();
        let text = match (&mut self.records[index], user) {
            (Record::User(text), true) | (Record::Assistant(text), false) => text,
            _ => return Err(Invalid),
        };
        text.block(&update["content"], &mut self.remaining)
    }

    fn tool(&mut self, update: &Value, start: bool) -> Result<(), ReplayError> {
        let id = identifier(&update["toolCallId"])?.ok_or(Invalid)?;
        let index = match (start, self.tools.get(id)) {
            (true, None) => {
                required(&update["title"])?;
                let index = self.add(Record::Tool {
                    name: "antigravity_tool".into(),
                    missing_input: false,
                    status: ToolStatus::Running,
                    output: Text::default(),
                })?;
                charge(&mut self.remaining, id.len())?;
                self.tools.insert(id.into(), index);
                self.anonymous = false;
                index
            }
            (false, Some(&i)) => i,
            _ => return Err(Invalid),
        };
        let Record::Tool {
            name,
            missing_input,
            status,
            output,
        } = &mut self.records[index]
        else {
            return Err(Invalid);
        };
        if !update["name"].is_null() {
            let new = required(&update["name"])?;
            *name = if valid_name(new) {
                new
            } else {
                "antigravity_tool"
            }
            .into();
        }
        *missing_input |= !update["rawInput"].is_null();
        if !update["status"].is_null() {
            *status = match required(&update["status"])? {
                "pending" | "in_progress" if *status == ToolStatus::Running => ToolStatus::Running,
                "completed" if *status != ToolStatus::Failed => ToolStatus::Completed,
                "failed" if *status != ToolStatus::Completed => ToolStatus::Failed,
                _ => return Err(Invalid),
            };
        }
        // In ACP, changing content replaces the entire collection. Omission
        // and null leave the previous value alone.
        if !update["content"].is_null() {
            *output = Text::default();
            for item in update["content"].as_array().ok_or(Invalid)? {
                if !output.text.is_empty() {
                    output.append("\n", &mut self.remaining)?;
                }
                match required(&item["type"])? {
                    "content" => output.block(&item["content"], &mut self.remaining)?,
                    _ => output.omit(&mut self.remaining)?,
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<u8>, ReplayError> {
        self.finish_with(|_| None)
    }

    /// Redact after assembling complete messages. A secret can straddle
    /// two chunks. The same filtered bytes go to preview and commit.
    pub fn finish_with(
        mut self,
        mut redact: impl FnMut(&str) -> Option<String>,
    ) -> Result<Vec<u8>, ReplayError> {
        if self.failed || self.records.is_empty() {
            return Err(Incomplete);
        }
        for record in &mut self.records {
            let text = match record {
                Record::User(text) | Record::Assistant(text) => text,
                Record::Tool { name, output, .. } => {
                    if redact(name).is_some() {
                        *name = "redacted_tool".into();
                        self.header.redactions += 1;
                    }
                    output
                }
            };
            if let Some(replacement) = redact(&text.text) {
                text.text = replacement;
                self.header.redactions += 1;
            }
        }
        self.header.entries = self.records.len();
        let mut bytes = Vec::new();
        serde_json::to_writer(&mut bytes, &self.header).map_err(|_| Invalid)?;
        bytes.push(b'\n');
        for record in self.records {
            record.check()?;
            let start = bytes.len();
            serde_json::to_writer(&mut bytes, &record).map_err(|_| Invalid)?;
            if bytes.len() - start > lines::MAX_LINE_BYTES {
                return Err(Limit);
            }
            bytes.push(b'\n');
            if bytes.len() as u64 > WindowLimits::default().max_bytes {
                return Err(Limit);
            }
        }
        Ok(bytes)
    }
}

fn required(value: &Value) -> Result<&str, ReplayError> {
    value.as_str().ok_or(Invalid)
}

fn identifier(value: &Value) -> Result<Option<&str>, ReplayError> {
    if value.is_null() {
        return Ok(None);
    }
    let id = required(value)?;
    if id.is_empty() || id.len() > lines::MAX_LINE_BYTES {
        return Err(Invalid);
    }
    Ok(Some(id))
}

fn charge(remaining: &mut usize, bytes: usize) -> Result<(), ReplayError> {
    *remaining = remaining.checked_sub(bytes).ok_or(Limit)?;
    Ok(())
}

const OMITTED: &str = "[Content omitted from Antigravity history.]";

impl Text {
    fn block(&mut self, block: &Value, remaining: &mut usize) -> Result<(), ReplayError> {
        let kind = required(&block["type"])?;
        let annotations = &block["annotations"];
        if !annotations.is_null() && !annotations.is_object() {
            return Err(Invalid);
        }
        let audience = &annotations["audience"];
        if !audience.is_null() {
            let roles = audience.as_array().ok_or(Invalid)?;
            if !roles.iter().any(|role| role == "user")
                || !roles.iter().any(|role| role == "assistant")
            {
                return self.omit(remaining);
            }
        }
        if kind != "text" {
            return self.omit(remaining);
        }
        self.append(required(&block["text"])?, remaining)
    }

    fn omit(&mut self, remaining: &mut usize) -> Result<(), ReplayError> {
        self.omitted += 1;
        self.append(OMITTED, remaining)
    }

    fn append(&mut self, value: &str, remaining: &mut usize) -> Result<(), ReplayError> {
        if self.text.len().saturating_add(value.len()) > lines::MAX_LINE_BYTES {
            return Err(Limit);
        }
        charge(remaining, value.len())?;
        self.text.push_str(value);
        Ok(())
    }
}
