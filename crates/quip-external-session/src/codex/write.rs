//! Rendering a Codex rollout from typed turns.
//!
//! [`render`] is pure in the same way as [`crate::claude::write::render`]:
//! the provider id, `cli_version`, creation time and local offset are all
//! inputs, and the same header and turns always give the same bytes. It
//! writes the legacy event shapes Codex lists, reads and resumes: each turn
//! is `task_started`, a `user_message` event and a user `response_item`,
//! then the turn's items, then `task_complete`. It never writes
//! `turn_context`, `reasoning`, `compacted` or `token_count` lines.
//!
//! Every line is stamped `created_at_ms` plus its ordinal (from 1) in
//! milliseconds, in UTC. The file name and date directories use local time
//! ([`rollout_path`]).

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use super::filename::{date_dir, rollout_file_name};
use crate::LocalDateTime;
use crate::civil::format_rfc3339_ms;

/// The `session_meta` line's inputs and the times every line is stamped
/// from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolloutHeader {
    pub thread_id: Uuid,
    /// The absolute folder the thread runs in.
    pub cwd: String,
    /// `codex --version`, or a placeholder when unknown.
    pub cli_version: String,
    /// The provider id Codex resumes with: it must be configured there.
    pub model_provider: String,
    pub originator: String,
    /// Milliseconds after the Unix epoch.
    pub created_at_ms: i64,
    /// The writer's offset east of UTC, for the file name and directories.
    pub utc_offset_seconds: i32,
}

/// One turn: a prompt and what followed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// `task_started.turn_id`, unique in the rollout.
    pub turn_id: String,
    /// Written as a `user_message` event and a user message item. The first
    /// is the picker's preview.
    pub prompt: String,
    pub items: Vec<TurnItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnItem {
    /// An assistant message item plus an `agent_message` event.
    Assistant(String),
    /// A `function_call` item. `arguments` is the JSON text Codex records.
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    /// A `function_call_output` item answering an earlier call of the turn.
    FunctionCallOutput { call_id: String, output: String },
}

/// A rendered rollout, ready for [`crate::fs::create_new`] at
/// [`rollout_path`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedRollout {
    pub bytes: Vec<u8>,
    pub thread_id: Uuid,
    /// `rollout-YYYY-MM-DDTHH-MM-SS-<thread id>.jsonl`, in local time.
    pub file_name: String,
    /// `YYYY/MM/DD` below `sessions/`, in local time.
    pub date_dir: PathBuf,
    pub lines: usize,
    /// `response_item` lines: what Codex counts against its item limit.
    pub response_items: usize,
}

/// Why turns cannot be written. Indexes count from 0; none of the variants
/// holds transcript content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError {
    NoTurns,
    /// The header's folder is empty or not absolute.
    CwdNotAbsolute,
    /// The header's provider, version or originator is empty.
    EmptyHeaderField,
    /// A turn id that does not match `^[A-Za-z0-9_-]{1,128}$`.
    BadTurnId {
        turn: usize,
    },
    DuplicateTurnId {
        turn: usize,
    },
    /// A prompt that is empty or only whitespace.
    EmptyPrompt {
        turn: usize,
    },
    /// Assistant text that is empty or only whitespace.
    EmptyText {
        turn: usize,
        item: usize,
    },
    /// A call id that does not match `^[A-Za-z0-9_-]{1,128}$`.
    BadCallId {
        turn: usize,
        item: usize,
    },
    DuplicateCallId {
        turn: usize,
        item: usize,
    },
    EmptyToolName {
        turn: usize,
        item: usize,
    },
    /// An output that answers no earlier, unanswered call of its turn.
    OutputWithoutCall {
        turn: usize,
        item: usize,
    },
    /// A call that its turn never answers.
    UnansweredCall {
        turn: usize,
        item: usize,
    },
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NoTurns => f.write_str("the rollout has no turns"),
            Self::CwdNotAbsolute => f.write_str("the rollout folder is not an absolute path"),
            Self::EmptyHeaderField => {
                f.write_str("the rollout's provider, version or originator is empty")
            }
            Self::BadTurnId { turn } => write!(
                f,
                "turn {turn}: a turn id must be 1 to 128 letters, digits, '_' or '-'"
            ),
            Self::DuplicateTurnId { turn } => write!(f, "turn {turn}: the turn id is used twice"),
            Self::EmptyPrompt { turn } => write!(f, "turn {turn}: empty prompt"),
            Self::EmptyText { turn, item } => write!(f, "turn {turn}, item {item}: empty text"),
            Self::BadCallId { turn, item } => write!(
                f,
                "turn {turn}, item {item}: a call id must be 1 to 128 letters, digits, '_' or '-'"
            ),
            Self::DuplicateCallId { turn, item } => {
                write!(f, "turn {turn}, item {item}: the call id is used twice")
            }
            Self::EmptyToolName { turn, item } => {
                write!(f, "turn {turn}, item {item}: a tool call has no name")
            }
            Self::OutputWithoutCall { turn, item } => write!(
                f,
                "turn {turn}, item {item}: an output answers no earlier call of its turn"
            ),
            Self::UnansweredCall { turn, item } => {
                write!(
                    f,
                    "turn {turn}, item {item}: the turn never answers this call"
                )
            }
        }
    }
}

impl std::error::Error for WriteError {}

/// A thread id: a UUIDv7 carrying `created_at_ms`, its other bits taken
/// from `seed` (a digest of something unique, such as a command id).
pub fn thread_id(created_at_ms: i64, seed: &[u8; 32]) -> Uuid {
    let mut random = [0_u8; 10];
    random.copy_from_slice(&seed[..10]);
    let millis = u64::try_from(created_at_ms).unwrap_or(0);
    uuid::Builder::from_unix_timestamp_millis(millis, &random).into_uuid()
}

/// The thread id of an export created at `created_at_ms`, derived from `key`
/// (such as a command id) so that repeating the export renders the same
/// bytes: its random bits come from `sha256("codex-thread" ‖ key)`.
pub fn derived_thread_id(created_at_ms: i64, key: &[u8]) -> Uuid {
    let seed: [u8; 32] = Sha256::new()
        .chain_update(b"codex-thread")
        .chain_update(key)
        .finalize()
        .into();
    thread_id(created_at_ms, &seed)
}

/// `<home>/sessions/YYYY/MM/DD/rollout-YYYY-MM-DDTHH-MM-SS-<thread id>.jsonl`
/// for a thread created at `created_at_ms` by a writer `utc_offset_seconds`
/// east of UTC.
pub fn rollout_path(
    home: &Path,
    created_at_ms: i64,
    utc_offset_seconds: i32,
    thread_id: &Uuid,
) -> PathBuf {
    let local = LocalDateTime::from_unix_ms(created_at_ms, utc_offset_seconds);
    super::sessions_root(home)
        .join(date_dir(&local))
        .join(rollout_file_name(
            created_at_ms,
            utc_offset_seconds,
            &thread_id.to_string(),
        ))
}

fn is_valid_id(id: &str) -> bool {
    crate::claude::write::is_valid_id(id)
}

/// Validates the turns and renders the rollout.
pub fn render(header: &RolloutHeader, turns: &[Turn]) -> Result<RenderedRollout, WriteError> {
    validate(header, turns)?;
    let thread = header.thread_id.to_string();
    let started_at = header.created_at_ms.div_euclid(1000);
    let mut writer = Writer {
        bytes: Vec::new(),
        lines: 0,
        response_items: 0,
        created_at_ms: header.created_at_ms,
    };
    writer.line(
        "session_meta",
        &SessionMeta {
            id: &thread,
            timestamp: format_rfc3339_ms(header.created_at_ms.saturating_add(1)),
            cwd: &header.cwd,
            originator: &header.originator,
            cli_version: &header.cli_version,
            source: "cli",
            model_provider: &header.model_provider,
            base_instructions: None,
            history_mode: "legacy",
        },
    );
    for turn in turns {
        writer.line(
            "event_msg",
            &Event::TaskStarted {
                turn_id: &turn.turn_id,
                started_at,
                model_context_window: None,
                collaboration_mode_kind: "default",
            },
        );
        writer.line(
            "event_msg",
            &Event::UserMessage {
                message: &turn.prompt,
                local_images: [],
                local_audio: [],
                text_elements: [],
            },
        );
        writer.line(
            "response_item",
            &Item::Message {
                role: "user",
                content: [Part::InputText { text: &turn.prompt }],
            },
        );
        let mut last_agent_message = None;
        for item in &turn.items {
            match item {
                TurnItem::Assistant(text) => {
                    writer.line(
                        "response_item",
                        &Item::Message {
                            role: "assistant",
                            content: [Part::OutputText { text }],
                        },
                    );
                    writer.line(
                        "event_msg",
                        &Event::AgentMessage {
                            message: text,
                            phase: None,
                            memory_citation: None,
                        },
                    );
                    last_agent_message = Some(text.as_str());
                }
                TurnItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                } => writer.line(
                    "response_item",
                    &Item::FunctionCall {
                        name,
                        arguments,
                        call_id,
                    },
                ),
                TurnItem::FunctionCallOutput { call_id, output } => writer.line(
                    "response_item",
                    &Item::FunctionCallOutput { call_id, output },
                ),
            }
        }
        writer.line(
            "event_msg",
            &Event::TaskComplete {
                turn_id: &turn.turn_id,
                last_agent_message,
                started_at,
                completed_at: started_at,
            },
        );
    }
    let local = LocalDateTime::from_unix_ms(header.created_at_ms, header.utc_offset_seconds);
    Ok(RenderedRollout {
        bytes: writer.bytes,
        thread_id: header.thread_id,
        file_name: rollout_file_name(header.created_at_ms, header.utc_offset_seconds, &thread),
        date_dir: date_dir(&local),
        lines: writer.lines,
        response_items: writer.response_items,
    })
}

fn validate(header: &RolloutHeader, turns: &[Turn]) -> Result<(), WriteError> {
    if header.cwd.is_empty() || !header.cwd.starts_with('/') {
        return Err(WriteError::CwdNotAbsolute);
    }
    if header.model_provider.trim().is_empty()
        || header.cli_version.trim().is_empty()
        || header.originator.trim().is_empty()
    {
        return Err(WriteError::EmptyHeaderField);
    }
    if turns.is_empty() {
        return Err(WriteError::NoTurns);
    }
    let mut turn_ids = BTreeSet::new();
    let mut call_ids = BTreeSet::new();
    for (turn, entry) in turns.iter().enumerate() {
        if !is_valid_id(&entry.turn_id) {
            return Err(WriteError::BadTurnId { turn });
        }
        if !turn_ids.insert(entry.turn_id.as_str()) {
            return Err(WriteError::DuplicateTurnId { turn });
        }
        if entry.prompt.trim().is_empty() {
            return Err(WriteError::EmptyPrompt { turn });
        }
        let mut open: Vec<(usize, &str)> = Vec::new();
        for (item, content) in entry.items.iter().enumerate() {
            match content {
                TurnItem::Assistant(text) => {
                    if text.trim().is_empty() {
                        return Err(WriteError::EmptyText { turn, item });
                    }
                }
                TurnItem::FunctionCall { call_id, name, .. } => {
                    if !is_valid_id(call_id) {
                        return Err(WriteError::BadCallId { turn, item });
                    }
                    if !call_ids.insert(call_id.as_str()) {
                        return Err(WriteError::DuplicateCallId { turn, item });
                    }
                    if name.is_empty() {
                        return Err(WriteError::EmptyToolName { turn, item });
                    }
                    open.push((item, call_id));
                }
                TurnItem::FunctionCallOutput { call_id, .. } => {
                    match open.iter().position(|(_, id)| id == call_id) {
                        Some(position) => {
                            open.remove(position);
                        }
                        None => return Err(WriteError::OutputWithoutCall { turn, item }),
                    }
                }
            }
        }
        if let Some((item, _)) = open.first() {
            return Err(WriteError::UnansweredCall { turn, item: *item });
        }
    }
    Ok(())
}

struct Writer {
    bytes: Vec<u8>,
    lines: usize,
    response_items: usize,
    created_at_ms: i64,
}

impl Writer {
    fn line<T: Serialize>(&mut self, kind: &'static str, payload: &T) {
        self.lines += 1;
        if kind == "response_item" {
            self.response_items += 1;
        }
        let line = Line {
            timestamp: format_rfc3339_ms(self.created_at_ms.saturating_add(self.lines as i64)),
            kind,
            payload,
        };
        // Serializing these structs cannot fail: every key is a string and
        // every value is plain data.
        serde_json::to_writer(&mut self.bytes, &line).expect("rollout line serializes");
        self.bytes.push(b'\n');
    }
}

#[derive(Serialize)]
struct Line<'a, T> {
    timestamp: String,
    #[serde(rename = "type")]
    kind: &'static str,
    payload: &'a T,
}

#[derive(Serialize)]
struct SessionMeta<'a> {
    id: &'a str,
    timestamp: String,
    cwd: &'a str,
    originator: &'a str,
    cli_version: &'a str,
    source: &'static str,
    model_provider: &'a str,
    base_instructions: Option<&'a str>,
    history_mode: &'static str,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event<'a> {
    TaskStarted {
        turn_id: &'a str,
        started_at: i64,
        model_context_window: Option<u64>,
        collaboration_mode_kind: &'static str,
    },
    UserMessage {
        message: &'a str,
        local_images: [(); 0],
        local_audio: [(); 0],
        text_elements: [(); 0],
    },
    AgentMessage {
        message: &'a str,
        phase: Option<&'a str>,
        memory_citation: Option<&'a str>,
    },
    TaskComplete {
        turn_id: &'a str,
        last_agent_message: Option<&'a str>,
        started_at: i64,
        completed_at: i64,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Item<'a> {
    Message {
        role: &'static str,
        content: [Part<'a>; 1],
    },
    FunctionCall {
        name: &'a str,
        arguments: &'a str,
        call_id: &'a str,
    },
    FunctionCallOutput {
        call_id: &'a str,
        output: &'a str,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part<'a> {
    InputText { text: &'a str },
    OutputText { text: &'a str },
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
