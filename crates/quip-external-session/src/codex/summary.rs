//! What a listing shows for a Codex rollout, from its head and tail.
//!
//! The `session_meta` line is read through a struct with only the listing
//! fields; account and creator identifiers and `base_instructions` are skipped
//! unread.

use super::{is_injected, request_text};
use crate::{
    one_line,
    scan::{HEAD_BYTES, ScanLimits, ScanStats, TAIL_BYTES, scan_file},
};
use serde::Deserialize;
use std::{io, path::Path};

/// Titles and prompts are kept to this many characters.
pub const MAX_PROMPT_CHARS: usize = 512;

/// The first line can carry long base instructions, so the head read may
/// grow to this many bytes to finish it.
pub const MAX_FIRST_LINE_BYTES: usize = 1024 * 1024;

/// Codex puts base instructions, developer messages and environment context
/// before the first prompt, which typically starts 100 to 150 KiB in, so the
/// head window is larger than Claude Code's.
pub const CODEX_HEAD_BYTES: usize = 256 * 1024;

/// The listing fields of a rollout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RolloutSummary {
    /// `session_meta.id`.
    pub thread_id: Option<String>,
    pub cwd: Option<String>,
    pub originator: Option<String>,
    pub cli_version: Option<String>,
    pub model_provider: Option<String>,
    /// `cli`, `vscode`, `exec`, `mcp`, `subagent`, or a custom name.
    pub source: Option<String>,
    pub forked_from_id: Option<String>,
    pub git_branch: Option<String>,
    /// The last `turn_context` model seen.
    pub model: Option<String>,
    /// The first genuine prompt, preferring one confirmed by an event.
    pub first_prompt: Option<String>,
    /// The thread was started by another thread.
    pub subagent: bool,
    /// A `session_meta` line was found in the head.
    pub has_meta: bool,
    /// Lines that were not JSON objects.
    pub invalid_lines: u32,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Line {
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    // Not lenient: that would buffer the whole payload, base instructions
    // and account fields included, before picking fields out of it.
    payload: Option<Payload>,
}

/// The union of the payload fields a listing reads. Every other key,
/// including account and creator identifiers, is skipped unread.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Payload {
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    // session_meta
    #[serde(deserialize_with = "lenient")]
    id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    cwd: Option<String>,
    #[serde(deserialize_with = "lenient")]
    originator: Option<String>,
    #[serde(deserialize_with = "lenient")]
    cli_version: Option<String>,
    #[serde(deserialize_with = "lenient")]
    model_provider: Option<String>,
    #[serde(deserialize_with = "lenient")]
    source: Option<Source>,
    #[serde(deserialize_with = "lenient")]
    forked_from_id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    parent_thread_id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    git: Option<Git>,
    // turn_context
    #[serde(deserialize_with = "lenient")]
    model: Option<String>,
    // event_msg user_message
    #[serde(deserialize_with = "lenient")]
    message: Option<String>,
    // response_item message
    #[serde(deserialize_with = "lenient")]
    role: Option<String>,
    #[serde(deserialize_with = "lenient")]
    content: Option<Content>,
    // event_msg item_completed
    #[serde(deserialize_with = "lenient")]
    item: Option<Item>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Git {
    #[serde(deserialize_with = "lenient")]
    branch: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Item {
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    #[serde(deserialize_with = "lenient")]
    content: Option<Content>,
}

/// Message content: a string or a list of parts with optional `text`.
#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Part {
    #[serde(deserialize_with = "lenient")]
    text: Option<String>,
}

/// `SessionSource`: a string, or an object keyed by the variant.
#[derive(Deserialize)]
#[serde(untagged)]
enum Source {
    Name(String),
    Tagged(std::collections::BTreeMap<String, serde::de::IgnoredAny>),
}

impl Source {
    fn name(self) -> Option<String> {
        match self {
            Self::Name(name) => Some(name),
            Self::Tagged(map) => map.into_keys().next(),
        }
    }
}

/// Deserializes `T`, or `None` when the value has another shape, so one odd
/// field never hides the rest of a line.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Lenient<T> {
        Value(T),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Lenient::<T>::deserialize(deserializer)? {
        Lenient::Value(value) => Some(value),
        Lenient::Other(_) => None,
    })
}

/// Summarizes head lines (in order) then tail lines (in order).
pub fn summarize_lines<'a>(
    head: impl IntoIterator<Item = &'a [u8]>,
    tail: impl IntoIterator<Item = &'a [u8]>,
) -> RolloutSummary {
    let mut summary = RolloutSummary::default();
    let mut confirmed = None;
    let mut unconfirmed = None;
    for (in_head, line) in head
        .into_iter()
        .map(|line| (true, line))
        .chain(tail.into_iter().map(|line| (false, line)))
    {
        let Ok(line) = serde_json::from_slice::<Line>(line) else {
            summary.invalid_lines += 1;
            continue;
        };
        let Some(payload) = line.payload else {
            continue;
        };
        match (line.kind.as_deref(), payload.kind.as_deref()) {
            (Some("session_meta"), _) if in_head && !summary.has_meta => {
                apply_meta(&mut summary, payload)
            }
            (Some("turn_context"), _) => {
                if payload.model.is_some() {
                    summary.model = payload.model;
                }
            }
            (Some("event_msg"), Some("user_message")) if in_head && confirmed.is_none() => {
                confirmed = payload.message.as_deref().and_then(prompt);
            }
            (Some("event_msg"), Some("item_completed")) if in_head && confirmed.is_none() => {
                if let Some(item) = payload.item
                    && item.kind.as_deref() == Some("UserMessage")
                {
                    confirmed = item.content.and_then(text_of).as_deref().and_then(prompt);
                }
            }
            (Some("response_item"), Some("message"))
                if in_head && unconfirmed.is_none() && payload.role.as_deref() == Some("user") =>
            {
                unconfirmed = payload
                    .content
                    .and_then(text_of)
                    .as_deref()
                    .and_then(prompt);
            }
            _ => {}
        }
    }
    summary.first_prompt = confirmed.or(unconfirmed);
    summary
}

fn apply_meta(summary: &mut RolloutSummary, meta: Payload) {
    summary.has_meta = true;
    summary.thread_id = meta.id;
    summary.cwd = meta.cwd;
    summary.originator = meta.originator;
    summary.cli_version = meta.cli_version;
    summary.model_provider = meta.model_provider;
    summary.source = meta.source.and_then(Source::name);
    summary.forked_from_id = meta.forked_from_id;
    summary.git_branch = meta
        .git
        .and_then(|git| git.branch)
        .filter(|branch| !branch.is_empty());
    summary.subagent =
        summary.source.as_deref() == Some("subagent") || meta.parent_thread_id.is_some();
}

/// The text parts of message content, joined.
fn text_of(content: Content) -> Option<String> {
    match content {
        Content::Text(text) => Some(text),
        Content::Parts(parts) => {
            let texts: Vec<String> = parts.into_iter().filter_map(|part| part.text).collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
    }
}

fn prompt(text: &str) -> Option<String> {
    if is_injected(text) {
        return None;
    }
    Some(one_line(request_text(text), MAX_PROMPT_CHARS)).filter(|text| !text.is_empty())
}

/// A rollout's listing fields with its size and modification time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexRolloutSummary {
    pub size: u64,
    pub modified_ms: u64,
    pub summary: RolloutSummary,
    pub stats: ScanStats,
}

/// Reads the head and tail of one uncompressed rollout.
pub fn summarize(path: &Path) -> io::Result<CodexRolloutSummary> {
    let scanned = scan_file(
        path,
        ScanLimits {
            head: CODEX_HEAD_BYTES,
            tail: TAIL_BYTES,
            first_line: MAX_FIRST_LINE_BYTES,
        },
    )?;
    let summary = summarize_lines(
        scanned.head.iter().map(Vec::as_slice),
        scanned.tail.iter().map(Vec::as_slice),
    );
    Ok(CodexRolloutSummary {
        size: scanned.size,
        modified_ms: scanned.modified_ms,
        summary,
        stats: scanned.stats,
    })
}

/// Reads only the first line, which says where the thread was recorded and
/// whether it is a subagent. Listing uses it to skip threads cheaply.
pub fn read_meta(path: &Path) -> io::Result<RolloutSummary> {
    let scanned = scan_file(
        path,
        ScanLimits {
            head: HEAD_BYTES,
            tail: 0,
            first_line: MAX_FIRST_LINE_BYTES,
        },
    )?;
    Ok(summarize_lines(
        scanned.head.first().map(Vec::as_slice),
        std::iter::empty(),
    ))
}
