//! What a listing shows for a Claude Code session, from its head and tail.
//!
//! Only these fields are deserialized from a line; everything else, including
//! the account identifiers on `session-owner` lines, is skipped unread.

use crate::{
    one_line,
    scan::{ScanLimits, ScanStats, scan_file},
};
use serde::Deserialize;
use std::{io, path::Path};

/// Titles and prompts are kept to this many characters.
pub const MAX_TITLE_CHARS: usize = 512;

/// Prompts that start with these are Claude Code harness text, not a request.
const HARNESS_PREFIXES: [&str; 4] = [
    "<command-name>",
    "<command-message>",
    "<local-command-stdout>",
    "<system-reminder>",
];

/// Where a title came from, in Claude Code's picker order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    CustomTitle,
    AiTitle,
    LastPrompt,
    Summary,
    FirstPrompt,
}

/// The listing fields of one session file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineSummary {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<(String, TitleSource)>,
    pub first_prompt: Option<String>,
    pub git_branch: Option<String>,
    pub entrypoint: Option<String>,
    pub version: Option<String>,
    /// The file holds at least one conversation line (user, assistant,
    /// system, attachment or progress).
    pub has_chain: bool,
    /// The first chain line is a sidechain: a subagent file, not a session.
    pub sidechain: bool,
    /// Lines that were not JSON objects.
    pub invalid_lines: u32,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    uuid: Option<String>,
    session_id: Option<String>,
    cwd: Option<String>,
    git_branch: Option<String>,
    entrypoint: Option<String>,
    version: Option<String>,
    is_sidechain: Option<bool>,
    is_meta: Option<bool>,
    is_compact_summary: Option<bool>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    last_prompt: Option<String>,
    summary: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Message {
    role: Option<String>,
    content: Option<serde_json::Value>,
}

/// Summarizes head lines (in order) then tail lines (in order). Later
/// metadata wins, the first prompt comes from the head, and the recorded cwd
/// is the first chain line's.
pub fn summarize_lines<'a>(
    head: impl IntoIterator<Item = &'a [u8]>,
    tail: impl IntoIterator<Item = &'a [u8]>,
) -> LineSummary {
    let mut summary = LineSummary::default();
    let mut custom = None;
    let mut ai = None;
    let mut last_prompt = None;
    let mut old_summary = None;
    let mut seen_chain = false;
    let mut tail_cwd = None;
    for (in_head, line) in head
        .into_iter()
        .map(|line| (true, line))
        .chain(tail.into_iter().map(|line| (false, line)))
    {
        let Ok(line) = serde_json::from_slice::<Line>(line) else {
            summary.invalid_lines += 1;
            continue;
        };
        let kind = line.kind.as_deref().unwrap_or_default();
        match kind {
            "custom-title" => custom = line.custom_title.or(custom),
            "ai-title" => ai = line.ai_title.or(ai),
            "last-prompt" => last_prompt = line.last_prompt.or(last_prompt),
            "summary" => old_summary = line.summary.or(old_summary),
            "user" | "assistant" | "system" | "attachment" | "progress" if line.uuid.is_some() => {
                if !seen_chain {
                    seen_chain = true;
                    summary.sidechain = line.is_sidechain == Some(true);
                }
                if summary.session_id.is_none() {
                    summary.session_id = line.session_id.clone();
                }
                if in_head && summary.cwd.is_none() {
                    summary.cwd = line.cwd.clone();
                } else if !in_head && line.cwd.is_some() {
                    tail_cwd = line.cwd.clone();
                }
                summary.git_branch = line
                    .git_branch
                    .clone()
                    .filter(|b| !b.is_empty())
                    .or(summary.git_branch);
                summary.entrypoint = line.entrypoint.clone().or(summary.entrypoint);
                summary.version = line.version.clone().or(summary.version);
                if in_head
                    && summary.first_prompt.is_none()
                    && kind == "user"
                    && line.is_meta != Some(true)
                    && line.is_compact_summary != Some(true)
                    && line.is_sidechain != Some(true)
                {
                    summary.first_prompt = line.message.and_then(prompt_text);
                }
            }
            _ => {}
        }
    }
    summary.has_chain = seen_chain;
    if summary.cwd.is_none() {
        summary.cwd = tail_cwd;
    }
    let clean =
        |text: String| Some(one_line(&text, MAX_TITLE_CHARS)).filter(|text| !text.is_empty());
    summary.title = custom
        .and_then(clean)
        .map(|title| (title, TitleSource::CustomTitle))
        .or_else(|| {
            ai.and_then(clean)
                .map(|title| (title, TitleSource::AiTitle))
        })
        .or_else(|| {
            last_prompt
                .and_then(clean)
                .map(|title| (title, TitleSource::LastPrompt))
        })
        .or_else(|| {
            old_summary
                .and_then(clean)
                .map(|title| (title, TitleSource::Summary))
        })
        .or_else(|| {
            summary
                .first_prompt
                .clone()
                .map(|title| (title, TitleSource::FirstPrompt))
        });
    summary
}

/// The text of a genuine user prompt, or `None` for tool results, images
/// only and harness text.
fn prompt_text(message: Message) -> Option<String> {
    if message.role.as_deref().is_some_and(|role| role != "user") {
        return None;
    }
    let text = match message.content? {
        serde_json::Value::String(text) => text,
        serde_json::Value::Array(blocks) => blocks.into_iter().find_map(|block| match block {
            serde_json::Value::Object(mut block)
                if block.get("type").and_then(serde_json::Value::as_str) == Some("text") =>
            {
                match block.remove("text") {
                    Some(serde_json::Value::String(text)) => Some(text),
                    _ => None,
                }
            }
            _ => None,
        })?,
        _ => return None,
    };
    let trimmed = text.trim_start();
    if HARNESS_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
    {
        return None;
    }
    Some(one_line(&text, MAX_TITLE_CHARS)).filter(|text| !text.is_empty())
}

/// A session file's listing fields with its size and modification time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeSessionSummary {
    pub size: u64,
    pub modified_ms: u64,
    pub lines: LineSummary,
    pub stats: ScanStats,
}

/// Reads the head and tail of one session file.
pub fn summarize(path: &Path) -> io::Result<ClaudeSessionSummary> {
    let scanned = scan_file(path, ScanLimits::default())?;
    let lines = summarize_lines(
        scanned.head.iter().map(Vec::as_slice),
        scanned.tail.iter().map(Vec::as_slice),
    );
    Ok(ClaudeSessionSummary {
        size: scanned.size,
        modified_ms: scanned.modified_ms,
        lines,
        stats: scanned.stats,
    })
}
