//! Reading a Codex rollout into the conversation Codex would resume.
//!
//! A rollout is one linear stream of records. The reader is permissive in the
//! same way as the Claude Code reader: lines that are not JSON objects, are
//! too long, or have an unknown type are skipped and counted. Reading takes
//! two passes. The first deserializes only what classifies a line (record and
//! payload type, role, turn events, prompt text) and never reads the account
//! and creator fields of `session_meta` or `base_instructions`. The second
//! parses the content of the lines that are converted.
//!
//! What the result holds:
//!
//! - The effective history after `thread_rolled_back` events: each drops the
//!   newest N user turns and everything after them. A user turn starts where
//!   Codex 0.175 says one does: at a user message that is not contextual
//!   ([`super::is_contextual_fragment`]) and not a compaction summary, at an
//!   agent message (a `response_item` or an older `inter_agent_communication`
//!   record), or at an assistant message that is an inter-agent message in
//!   JSON. Realtime end-of-call input never starts one.
//! - The summary of the latest `compacted` record whose summary is readable,
//!   and the earlier prompts as an index. A request that continues across
//!   the cut stays with its reply. A thread that starts from a
//!   checkpoint (a fork or a new context window) also indexes the prompts
//!   that checkpoint retains. A compaction whose summary is only encrypted is
//!   ignored, so the raw history before it stays.
//! - Genuine prompts (user messages that are neither harness context nor goal
//!   auto-continues), each marked with how an event confirmed it. A message
//!   is harness context when any of its text items is.
//! - The newest whole turns that fit the materialization window; older turns
//!   only as index lines.

use super::{
    GOAL_PREFIX, is_contextual_fragment, is_injected, request_text, summary::Git, summary::Source,
};
use crate::{
    de::lenient,
    lines::{
        self, IndexedPrompt, LineLimits, MAX_INDEX_CHARS, PriorSummary, ReadError, SourceLine,
        WindowLimits, sha256_hex,
    },
    one_line, parse_rfc3339_ms,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

/// The text Codex puts before a compaction summary, followed by a newline.
pub const SUMMARY_PREFIX: &str = "Another language model started to solve this problem and \
produced a summary of its thinking process. You also have access to the state of the tools that \
were used by that language model. Use this to build on the work that has already been done and \
avoid duplicating work. Here is the summary produced by the other language model, use the \
information in this summary to assist with your own analysis:";

/// User or developer messages starting with this were written by a transfer
/// tool to mark imported history; they are spliced out.
pub const IMPORTED_MARKER: &str = "<EXTERNAL SESSION IMPORTED>";

/// Limits and expectations for [`read`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadOptions {
    pub lines: LineLimits,
    pub window: WindowLimits,
    /// The thread id the file name says; a different `session_meta.id` is
    /// reported in [`ReadStats::thread_id_mismatch`].
    pub expected_thread_id: Option<String>,
}

/// A Codex rollout's effective history, ready to convert.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rollout {
    pub meta: Meta,
    /// Converted items, oldest first.
    pub items: Vec<Item>,
    /// Codex turns that items refer to by index.
    pub turns: Vec<TurnInfo>,
    /// The summary of the latest readable compaction.
    pub prior: Option<PriorSummary>,
    /// Prompts left behind by that compaction, oldest first.
    pub compacted: Vec<IndexedPrompt>,
    /// Turns older than the materialization window, oldest first.
    pub unmaterialized: Vec<IndexedPrompt>,
    /// Goal objectives from `thread_goal_updated`, oldest first, deduplicated.
    pub goals: Vec<String>,
    pub stats: ReadStats,
}

/// The listing fields of the first `session_meta` line, and the last model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub thread_id: Option<String>,
    pub cwd: Option<String>,
    pub originator: Option<String>,
    pub cli_version: Option<String>,
    pub model_provider: Option<String>,
    pub source: Option<String>,
    pub forked_from_id: Option<String>,
    pub git_branch: Option<String>,
    /// The last `turn_context` model.
    pub model: Option<String>,
    /// The thread was started by another thread.
    pub subagent: bool,
}

/// One Codex turn: `task_started` to `task_complete`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnInfo {
    pub turn_id: Option<String>,
    pub complete: bool,
    /// `turn_aborted.reason`, when the turn was aborted.
    pub aborted: Option<String>,
}

/// One converted item.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub line: SourceLine,
    pub timestamp_ms: Option<i64>,
    /// Index into [`Rollout::turns`]; `None` outside any turn.
    pub turn: Option<usize>,
    pub kind: ItemKind,
}

/// How an event confirmed a genuine prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    /// `event_msg item_completed` with a `UserMessage` of the same text.
    ItemCompleted,
    /// Legacy `event_msg user_message` with the same text.
    UserMessage,
    /// The file has confirmation events, but none matched this prompt.
    Mismatch,
    /// The file has no confirmation events; the prefix filter decided.
    PrefixOnly,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ItemKind {
    /// A genuine user request.
    Prompt {
        text: String,
        /// `input_image.image_url` values, usually `data:` URLs.
        image_urls: Vec<String>,
        confirmation: Confirmation,
    },
    /// A goal auto-continue message: a note, not a prompt.
    GoalContinue { text: String },
    Assistant {
        text: String,
        /// `commentary` or `final_answer`, when recorded.
        phase: Option<String>,
    },
    /// A message from another agent thread.
    AgentMessage { author: String, text: String },
    /// Readable reasoning summary or content; encrypted reasoning is dropped.
    Reasoning { text: String },
    FunctionCall {
        call_id: String,
        name: String,
        namespace: Option<String>,
        /// The JSON arguments as Codex recorded them: a string.
        arguments: String,
    },
    CustomToolCall {
        call_id: String,
        name: String,
        input: String,
    },
    LocalShellCall {
        call_id: Option<String>,
        action: Value,
    },
    /// `function_call_output` or `custom_tool_call_output`.
    ToolOutput {
        call_id: String,
        parts: Vec<OutputPart>,
        custom: bool,
    },
    /// A one-line note for a call with no result pair (web search, image
    /// generation, tool search).
    Note { text: String },
    /// A `turn_context` that changed the model or reasoning effort.
    Model {
        model: Option<String>,
        effort: Option<String>,
    },
    /// The last `token_count` of a turn.
    Usage(Usage),
    /// `turn_aborted`.
    Aborted { reason: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputPart {
    Text(String),
    Image { url: String },
    Unsupported { kind: String },
}

/// `token_count.info.last_token_usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
}

/// What the reader skipped or changed. None of it holds rollout text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadStats {
    pub lines: u32,
    pub blank_lines: u32,
    /// Lines that were not JSON objects.
    pub invalid_lines: u32,
    /// Lines over [`LineLimits::max_line_bytes`], skipped unread.
    pub oversized_lines: u32,
    /// The last line had no newline and did not parse: a live writer's.
    pub partial_last_line: bool,
    /// Lines with an unknown record or payload type.
    pub unknown_types: u32,
    /// Known lines that carry no conversation (events, world state, usage
    /// records, repeated turn contexts).
    pub metadata_lines: u32,
    /// Developer and system messages, injected context (user shell commands,
    /// subagent notifications and the rest of Codex's contextual fragments),
    /// compaction summaries recorded as user messages, tool declarations and
    /// transfer markers, spliced out.
    pub harness_items: u32,
    /// `thread_rolled_back` events applied.
    pub rollbacks: u32,
    /// Items those events removed.
    pub rolled_back_items: u32,
    /// Items before the latest readable compaction.
    pub compacted_items: u32,
    /// `compacted` records whose summary is not readable, ignored.
    pub encrypted_compactions: u32,
    /// Encrypted `compaction` response items, ignored.
    pub encrypted_items: u32,
    /// Reasoning items with no readable text, dropped.
    pub empty_reasoning: u32,
    /// Prompts that a confirmation event matched.
    pub confirmed_prompts: u32,
    /// Prompts no event matched in a file that has confirmation events.
    pub mismatched_prompts: u32,
    /// Confirmation events that matched no prompt.
    pub unmatched_confirmations: u32,
    /// `session_meta.id` differs from the expected thread id.
    pub thread_id_mismatch: bool,
}

/// What [`read`] reports as [`Meta::thread_id`] and [`Meta::cwd`], from
/// the first `session_meta` line, without reading further.
pub fn recorded_head(bytes: &[u8], limits: LineLimits) -> (Option<String>, Option<String>) {
    for line in lines::split(bytes).take(limits.max_lines) {
        if line.is_blank() || line.bytes.len() > limits.max_line_bytes {
            continue;
        }
        let parsed = line
            .bytes
            .iter()
            .find(|byte| !byte.is_ascii_whitespace())
            .filter(|byte| **byte == b'{')
            .and_then(|_| serde_json::from_slice::<Envelope>(line.bytes).ok());
        if let Some(envelope) = parsed
            && envelope.kind.as_deref() == Some("session_meta")
        {
            let payload = envelope.payload.unwrap_or_default();
            return (payload.id, payload.cwd);
        }
    }
    (None, None)
}

/// Reads a rollout's bytes.
pub fn read(bytes: &[u8], options: &ReadOptions) -> Result<Rollout, ReadError> {
    let mut scan = Scan::default();
    scan.first_pass(bytes, options)?;
    let mut rollout = Rollout {
        meta: std::mem::take(&mut scan.meta),
        goals: std::mem::take(&mut scan.goals),
        ..Rollout::default()
    };
    scan.confirm();
    // The latest readable compaction cuts history.
    let mut visible = 0;
    for (position, head) in scan.history.iter().enumerate() {
        match &head.class {
            Class::Compacted {
                summary: Some(_), ..
            } => visible = position + 1,
            Class::Compacted { summary: None, .. } => scan.stats.encrypted_compactions += 1,
            _ => {}
        }
    }
    // A thread that starts from a checkpoint (a fork or a new window) has
    // its earlier prompts only in that checkpoint's replacement history.
    let inherited: Vec<IndexedPrompt> = scan
        .history
        .iter()
        .take_while(|head| !matches!(head.class, Class::Prompt { .. }))
        .find_map(|head| match &head.class {
            Class::Compacted { retained, .. } => Some(
                retained
                    .iter()
                    .map(|text| IndexedPrompt {
                        timestamp_ms: None,
                        text: text.to_string(),
                        tool_calls: 0,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default();
    rollout.compacted = inherited;
    if visible > 0 {
        let earlier = &scan.history[..visible - 1];
        scan.stats.compacted_items = count(earlier.len());
        rollout.compacted.extend(index_prompts(earlier));
        let boundary = &scan.history[visible - 1];
        if let Class::Compacted {
            summary: Some(text),
            ..
        } = &boundary.class
        {
            rollout.prior = Some(PriorSummary {
                text: text.clone(),
                timestamp_ms: boundary.timestamp_ms,
                line: boundary.source(),
            });
        }
    }
    // Count the original request against both window limits. Its earlier
    // replies and tool activity stay behind the checkpoint.
    let continued = scan.continued_request(visible);
    let kept: Vec<&Head> = continued
        .map(|position| &scan.history[position])
        .into_iter()
        .chain(
            scan.history[visible..]
                .iter()
                .filter(|head| !matches!(head.class, Class::Compacted { .. })),
        )
        .collect();
    let mut turns: Vec<std::ops::Range<usize>> = Vec::new();
    for (position, head) in kept.iter().enumerate() {
        if turns.is_empty() || matches!(head.class, Class::Prompt { .. }) {
            turns.push(position..position + 1);
        } else if let Some(turn) = turns.last_mut() {
            turn.end = position + 1;
        }
    }
    let sizes: Vec<(usize, u64)> = turns
        .iter()
        .map(|turn| {
            let size = kept[turn.clone()]
                .iter()
                .map(|head| head.bytes.len() as u64)
                .sum();
            (turn.len(), size)
        })
        .collect();
    let start = lines::window_start(&sizes, options.window);
    let first_kept = turns.get(start).map_or(kept.len(), |turn| turn.start);
    rollout.unmaterialized = index_prompts(kept[..first_kept].iter().copied());
    for head in &kept[first_kept..] {
        if let Some(kind) = convert(head, &mut scan.stats) {
            rollout.items.push(Item {
                line: head.source(),
                timestamp_ms: head.timestamp_ms,
                turn: head.turn,
                kind,
            });
        }
    }
    if let Some(position) = continued {
        if first_kept > 0 {
            // The window dropped the whole split turn. Index it once,
            // including calls on both sides of the cut.
            if let (Some(earlier), Some(dropped)) =
                (rollout.compacted.pop(), rollout.unmaterialized.first_mut())
            {
                dropped.tool_calls = dropped.tool_calls.saturating_add(earlier.tool_calls);
            }
        } else if rollout
            .items
            .first()
            .is_some_and(|item| item.line.number == scan.history[position].number)
        {
            rollout.compacted.pop();
        }
    }
    rollout.turns = std::mem::take(&mut scan.turns);
    rollout.stats = scan.stats;
    Ok(rollout)
}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// One classified line of the effective history.
#[derive(Clone, Debug)]
struct Head<'a> {
    number: u32,
    bytes: &'a [u8],
    timestamp_ms: Option<i64>,
    turn: Option<usize>,
    class: Class,
}

impl Head<'_> {
    fn source(&self) -> SourceLine {
        SourceLine {
            number: self.number,
            sha256: sha256_hex(self.bytes),
        }
    }
}

#[derive(Clone, Debug)]
enum Class {
    Prompt {
        /// Hash of the text without whitespace, for confirmation.
        hash: u64,
        /// The index line.
        index: Box<str>,
        confirmation: Confirmation,
    },
    Goal,
    /// Assistant and agent messages, reasoning and notes.
    Content,
    /// An older `inter_agent_communication` record.
    Mail,
    Call,
    Output,
    /// A changed model or effort.
    TurnContext,
    TokenCount,
    Aborted,
    /// A `compacted` record: its readable summary and the index lines of
    /// the genuine prompts its replacement history retains.
    Compacted {
        summary: Option<String>,
        retained: Vec<Box<str>>,
    },
}

/// The start of a user turn: the position in `history` where its first item
/// is or would be, and the Codex turn it came in.
#[derive(Clone, Copy, Debug)]
struct Boundary {
    position: usize,
    turn: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfirmKind {
    ItemCompleted,
    UserMessage,
}

#[derive(Default)]
struct Scan<'a> {
    meta: Meta,
    has_meta: bool,
    goals: Vec<String>,
    turns: Vec<TurnInfo>,
    current_turn: Option<usize>,
    history: Vec<Head<'a>>,
    /// Where each user turn starts, for rollbacks.
    boundaries: Vec<Boundary>,
    confirmations: Vec<(Option<usize>, u64, ConfirmKind)>,
    last_context: Option<(Option<String>, Option<String>)>,
    /// Position in `history` of the current turn's token count.
    turn_usage: Option<(Option<usize>, usize)>,
    stats: ReadStats,
}

impl<'a> Scan<'a> {
    fn first_pass(&mut self, bytes: &'a [u8], options: &ReadOptions) -> Result<(), ReadError> {
        let limits = options.lines;
        for line in lines::split(bytes) {
            if line.number as usize > limits.max_lines {
                return Err(ReadError::TooManyLines {
                    limit: limits.max_lines,
                });
            }
            self.stats.lines = line.number;
            if line.is_blank() {
                self.stats.blank_lines += 1;
                continue;
            }
            if line.bytes.len() > limits.max_line_bytes {
                self.stats.oversized_lines += 1;
                continue;
            }
            let parsed = line
                .bytes
                .iter()
                .find(|byte| !byte.is_ascii_whitespace())
                .filter(|byte| **byte == b'{')
                .and_then(|_| serde_json::from_slice::<Envelope>(line.bytes).ok());
            let Some(envelope) = parsed else {
                if line.terminated {
                    self.stats.invalid_lines += 1;
                } else {
                    self.stats.partial_last_line = true;
                }
                continue;
            };
            let timestamp_ms = envelope.timestamp.as_deref().and_then(parse_rfc3339_ms);
            let payload = envelope.payload.unwrap_or_default();
            let head = |class| Head {
                number: line.number,
                bytes: line.bytes,
                timestamp_ms,
                turn: None,
                class,
            };
            match envelope.kind.as_deref() {
                Some("session_meta") => self.meta(payload),
                Some("response_item") => {
                    let end_input = envelope
                        .metadata
                        .is_some_and(|metadata| metadata.realtime_session_end_input == Some(true));
                    let (class, boundary) = self.response_item(payload);
                    if boundary && !end_input {
                        self.boundary();
                    }
                    if let Some(class) = class {
                        self.push(head(class));
                    }
                }
                Some("inter_agent_communication") => {
                    self.boundary();
                    self.push(head(Class::Mail));
                }
                Some("event_msg") => self.event(payload, head(Class::Aborted)),
                Some("turn_context") => {
                    let context = (payload.model.clone(), payload.effort.clone());
                    if payload.model.is_some() {
                        self.meta.model = payload.model;
                    }
                    if self.last_context.as_ref() == Some(&context) {
                        self.stats.metadata_lines += 1;
                    } else {
                        self.last_context = Some(context);
                        self.push(head(Class::TurnContext));
                    }
                }
                Some("compacted") => {
                    let summary = compaction_summary(&payload);
                    let retained = retained_prompts(&payload);
                    self.push(head(Class::Compacted { summary, retained }));
                }
                Some(
                    "world_state"
                    | "token_usage_record"
                    | "inter_agent_communication_metadata"
                    | "thread_settings_applied",
                ) => self.stats.metadata_lines += 1,
                _ => self.stats.unknown_types += 1,
            }
        }
        if let Some(expected) = &options.expected_thread_id
            && self.meta.thread_id.as_ref() != Some(expected)
        {
            self.stats.thread_id_mismatch = true;
        }
        Ok(())
    }

    /// A checkpoint can fall inside a task. Only carry a genuine request
    /// across it when that same task produced more visible work before the
    /// next turn boundary. Two missing task markers prove nothing.
    fn continued_request(&self, visible: usize) -> Option<usize> {
        let turn = self.history[visible.checked_sub(1)?].turn?;
        let split = self.boundaries.partition_point(|b| b.position < visible);
        let position = self.history[..visible]
            .iter()
            .rposition(|head| matches!(head.class, Class::Prompt { .. }))?;
        // The last indexed prompt must itself be the last boundary. Mail,
        // automatic turns and realtime end input can make these differ.
        if self.boundaries[..split].last()?.position != position
            || self.history[position].turn != Some(turn)
        {
            return None;
        }
        let end = self
            .boundaries
            .get(split)
            .map_or(self.history.len(), |next| next.position);
        for head in &self.history[visible..end] {
            if head.turn != Some(turn) {
                break;
            }
            match head.class {
                Class::Call | Class::Output => return Some(position),
                // Encrypted reasoning alone does not open a turn.
                Class::Content if convert(head, &mut ReadStats::default()).is_some() => {
                    return Some(position);
                }
                Class::Prompt { .. } | Class::Goal | Class::Mail | Class::Aborted => break,
                _ => {}
            }
        }
        None
    }

    /// Marks a user turn starting at the next item.
    fn boundary(&mut self) {
        self.boundaries.push(Boundary {
            position: self.history.len(),
            turn: self.current_turn,
        });
    }

    fn push(&mut self, mut head: Head<'a>) {
        head.turn = self.current_turn;
        if matches!(head.class, Class::TokenCount) {
            // Only a turn's last token count is kept.
            if let Some((turn, position)) = self.turn_usage
                && turn == head.turn
                && position < self.history.len()
                && matches!(self.history[position].class, Class::TokenCount)
            {
                self.history.remove(position);
                self.stats.metadata_lines += 1;
                // A turn that starts at the removed item now starts at what
                // followed it, at the same position.
                for boundary in self.boundaries.iter_mut().rev() {
                    if boundary.position <= position {
                        break;
                    }
                    boundary.position -= 1;
                }
            }
            self.turn_usage = Some((head.turn, self.history.len()));
        }
        self.history.push(head);
    }

    fn meta(&mut self, payload: Payload) {
        if self.has_meta {
            self.stats.metadata_lines += 1;
            return;
        }
        self.has_meta = true;
        let meta = &mut self.meta;
        meta.thread_id = payload.id;
        meta.cwd = payload.cwd;
        meta.originator = payload.originator;
        meta.cli_version = payload.cli_version;
        meta.model_provider = payload.model_provider;
        meta.source = payload.source.and_then(Source::name);
        meta.forked_from_id = payload.forked_from_id;
        meta.git_branch = payload
            .git
            .and_then(|git| git.branch)
            .filter(|branch| !branch.is_empty());
        meta.subagent =
            meta.source.as_deref() == Some("subagent") || payload.parent_thread_id.is_some();
    }

    /// The item's class, if it is kept, and whether a user turn starts at it.
    fn response_item(&mut self, payload: Payload) -> (Option<Class>, bool) {
        let class = match payload.kind.as_deref() {
            Some("message") => match payload.role.as_deref() {
                Some("user") => {
                    let content = payload.content;
                    let contextual = content.as_ref().is_some_and(|content| {
                        content.any_text(is_contextual_fragment)
                            || content.any_text(is_summary_message)
                    });
                    let (text, images) = content.map(Content::text).unwrap_or_default();
                    let trimmed = text.trim_start();
                    if trimmed.starts_with(GOAL_PREFIX) {
                        return (Some(Class::Goal), !contextual);
                    } else if contextual
                        || is_injected(&text)
                        || trimmed.starts_with(IMPORTED_MARKER)
                        || (text.trim().is_empty() && images == 0)
                    {
                        // Older harness prefixes and transfer markers still
                        // start a turn in Codex; contextual fragments do not.
                        self.stats.harness_items += 1;
                        return (None, !contextual);
                    } else {
                        return (
                            Some(Class::Prompt {
                                hash: normalized_hash(&text),
                                index: one_line(request_text(&text), MAX_INDEX_CHARS).into(),
                                confirmation: Confirmation::PrefixOnly,
                            }),
                            true,
                        );
                    }
                }
                Some("assistant") => {
                    let mail = payload.content.as_ref().is_some_and(Content::is_mail);
                    return (Some(Class::Content), mail);
                }
                _ => {
                    self.stats.harness_items += 1;
                    return (None, false);
                }
            },
            Some("agent_message") => return (Some(Class::Content), true),
            Some("reasoning" | "web_search_call" | "image_generation_call") => Class::Content,
            Some("tool_search_call" | "tool_search_output") => Class::Content,
            Some("function_call" | "custom_tool_call" | "local_shell_call") => Class::Call,
            Some("function_call_output" | "custom_tool_call_output") => Class::Output,
            Some("compaction" | "compaction_summary" | "context_compaction") => {
                self.stats.encrypted_items += 1;
                return (None, false);
            }
            Some("additional_tools") => {
                self.stats.harness_items += 1;
                return (None, false);
            }
            Some("configuration_update" | "compaction_trigger") => {
                self.stats.metadata_lines += 1;
                return (None, false);
            }
            _ => {
                self.stats.unknown_types += 1;
                return (None, false);
            }
        };
        (Some(class), false)
    }

    fn event(&mut self, payload: Payload, aborted: Head<'a>) {
        match payload.kind.as_deref() {
            Some("task_started" | "turn_started") => {
                self.turns.push(TurnInfo {
                    turn_id: payload.turn_id,
                    ..TurnInfo::default()
                });
                self.current_turn = Some(self.turns.len() - 1);
                self.stats.metadata_lines += 1;
            }
            Some("task_complete" | "turn_complete") => {
                if let Some(turn) = self.current_turn.take() {
                    self.turns[turn].complete = true;
                }
                self.stats.metadata_lines += 1;
            }
            Some("turn_aborted") => {
                if let Some(turn) = self.current_turn {
                    self.turns[turn].aborted = Some(
                        payload
                            .reason
                            .clone()
                            .unwrap_or_else(|| "unknown".to_owned()),
                    );
                }
                self.push(aborted);
                self.current_turn = None;
            }
            Some("user_message") => {
                if let Some(message) = &payload.message {
                    self.confirmations.push((
                        self.current_turn,
                        normalized_hash(message),
                        ConfirmKind::UserMessage,
                    ));
                }
                self.stats.metadata_lines += 1;
            }
            Some("item_completed") => {
                if let Some(item) = payload.item
                    && item.kind.as_deref() == Some("UserMessage")
                {
                    let (text, _) = item.content.map(Content::text).unwrap_or_default();
                    self.confirmations.push((
                        self.current_turn,
                        normalized_hash(&text),
                        ConfirmKind::ItemCompleted,
                    ));
                }
                self.stats.metadata_lines += 1;
            }
            Some("token_count") => {
                if payload.info.is_some() {
                    self.push(Head {
                        class: Class::TokenCount,
                        ..aborted
                    });
                } else {
                    self.stats.metadata_lines += 1;
                }
            }
            Some("thread_rolled_back") => {
                self.stats.rollbacks += 1;
                let turns = usize::try_from(payload.num_turns.unwrap_or(0)).unwrap_or(usize::MAX);
                let drop = turns.min(self.boundaries.len());
                if drop > 0 {
                    let keep = self.boundaries.len() - drop;
                    let Boundary {
                        position: cut,
                        turn,
                    } = self.boundaries[keep];
                    // Events confirming the dropped prompts go with them.
                    if let Some(first) = turn {
                        self.confirmations
                            .retain(|(turn, _, _)| turn.is_none_or(|turn| turn < first));
                    }
                    let cut = cut.min(self.history.len());
                    self.stats.rolled_back_items += count(self.history.len() - cut);
                    self.history.truncate(cut);
                    self.boundaries.truncate(keep);
                    if self.turn_usage.is_some_and(|(_, at)| at >= cut) {
                        self.turn_usage = None;
                    }
                }
            }
            Some("thread_goal_updated") => {
                if let Some(objective) = payload
                    .goal
                    .and_then(|goal| goal.objective)
                    .map(|objective| objective.trim().to_owned())
                    .filter(|objective| !objective.is_empty())
                    && !self.goals.contains(&objective)
                {
                    self.goals.push(objective);
                }
                self.stats.metadata_lines += 1;
            }
            Some(_) => self.stats.metadata_lines += 1,
            None => self.stats.unknown_types += 1,
        }
    }

    /// Marks each prompt with the event that confirmed it, matching text
    /// within its Codex turn first and then the neighbouring turns.
    fn confirm(&mut self) {
        let any = !self.confirmations.is_empty();
        let mut open: HashMap<(Option<usize>, u64), Vec<ConfirmKind>> = HashMap::new();
        for (turn, hash, kind) in &self.confirmations {
            open.entry((*turn, *hash)).or_default().push(*kind);
        }
        for head in &mut self.history {
            let Class::Prompt {
                hash, confirmation, ..
            } = &mut head.class
            else {
                continue;
            };
            let turns = [
                head.turn,
                head.turn.and_then(|turn| turn.checked_sub(1)),
                head.turn.map(|turn| turn + 1),
            ];
            let mut found = None;
            for turn in turns.into_iter().enumerate().filter_map(|(at, turn)| {
                // `None` (outside any turn) is only tried once.
                (at == 0 || turn.is_some()).then_some(turn)
            }) {
                if let Some(kinds) = open.get_mut(&(turn, *hash))
                    && !kinds.is_empty()
                {
                    let kind = if kinds.contains(&ConfirmKind::ItemCompleted) {
                        ConfirmKind::ItemCompleted
                    } else {
                        ConfirmKind::UserMessage
                    };
                    // One event of each kind confirms one prompt.
                    for each in [ConfirmKind::ItemCompleted, ConfirmKind::UserMessage] {
                        if let Some(at) = kinds.iter().position(|k| *k == each) {
                            kinds.remove(at);
                        }
                    }
                    found = Some(kind);
                    break;
                }
            }
            *confirmation = match found {
                Some(ConfirmKind::ItemCompleted) => Confirmation::ItemCompleted,
                Some(ConfirmKind::UserMessage) => Confirmation::UserMessage,
                None if any => Confirmation::Mismatch,
                None => Confirmation::PrefixOnly,
            };
            match found {
                Some(_) => self.stats.confirmed_prompts += 1,
                None if any => self.stats.mismatched_prompts += 1,
                None => {}
            }
        }
        self.stats.unmatched_confirmations = count(open.values().map(Vec::len).sum());
    }
}

/// The index lines of prompts in `heads`, with the tool calls of each turn.
fn index_prompts<'h, 'a: 'h>(heads: impl IntoIterator<Item = &'h Head<'a>>) -> Vec<IndexedPrompt> {
    let mut prompts: Vec<IndexedPrompt> = Vec::new();
    for head in heads {
        match &head.class {
            Class::Prompt { index, .. } => prompts.push(IndexedPrompt {
                timestamp_ms: head.timestamp_ms,
                text: index.to_string(),
                tool_calls: 0,
            }),
            Class::Call => {
                if let Some(prompt) = prompts.last_mut() {
                    prompt.tool_calls = prompt.tool_calls.saturating_add(1);
                }
            }
            _ => {}
        }
    }
    prompts
}

/// FNV-1a over the text's non-whitespace characters, so that prompts and
/// events joined with different separators still match.
fn normalized_hash(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut buffer = [0_u8; 4];
    for ch in text.chars().filter(|ch| !ch.is_whitespace()) {
        for byte in ch.encode_utf8(&mut buffer).bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// The summary of a `compacted` record: `message` without Codex's prefix,
/// else a summary message in `replacement_history`.
fn compaction_summary(payload: &Payload) -> Option<String> {
    let strip = |text: &str| -> String {
        text.strip_prefix(SUMMARY_PREFIX)
            .map_or(text, |rest| rest.strip_prefix('\n').unwrap_or(rest))
            .trim()
            .to_owned()
    };
    if let Some(message) = &payload.message {
        let text = strip(message);
        if !text.is_empty() {
            return Some(text);
        }
    }
    let history = payload.replacement_history.as_ref()?;
    let summaries: Vec<String> = history
        .iter()
        .filter(|item| {
            item.kind.as_deref() == Some("message") && item.role.as_deref() == Some("user")
        })
        .filter_map(|item| {
            let (text, _) = item.content.clone().map(Content::text).unwrap_or_default();
            text.starts_with(SUMMARY_PREFIX).then(|| strip(&text))
        })
        .filter(|text| !text.is_empty())
        .collect();
    (!summaries.is_empty()).then(|| summaries.join("\n\n"))
}

/// Index lines of the genuine prompts in a `compacted` replacement history.
fn retained_prompts(payload: &Payload) -> Vec<Box<str>> {
    let Some(history) = &payload.replacement_history else {
        return Vec::new();
    };
    history
        .iter()
        .filter(|item| {
            item.kind.as_deref() == Some("message") && item.role.as_deref() == Some("user")
        })
        .filter_map(|item| {
            let contextual = item
                .content
                .as_ref()
                .is_some_and(|content| content.any_text(is_contextual_fragment));
            let (text, _) = item.content.clone().map(Content::text).unwrap_or_default();
            let trimmed = text.trim_start();
            let genuine = !text.starts_with(SUMMARY_PREFIX)
                && !contextual
                && !is_injected(&text)
                && !trimmed.starts_with(IMPORTED_MARKER)
                && !trimmed.is_empty();
            genuine.then(|| one_line(request_text(&text), MAX_INDEX_CHARS).into())
        })
        .collect()
}

/// Converts one kept line, parsing its full payload.
fn convert(head: &Head<'_>, stats: &mut ReadStats) -> Option<ItemKind> {
    let line: FullLine = serde_json::from_slice(head.bytes).ok()?;
    let payload = line.payload;
    let text_of = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
    match &head.class {
        Class::Prompt { confirmation, .. } => {
            let (text, image_urls) = message_parts(&payload);
            Some(ItemKind::Prompt {
                text,
                image_urls,
                confirmation: *confirmation,
            })
        }
        Class::Goal => Some(ItemKind::GoalContinue {
            text: message_parts(&payload).0,
        }),
        Class::Content => content(&payload, stats),
        Class::Mail => {
            let text = match text_of("content").filter(|text| !text.is_empty()) {
                Some(text) => text,
                None if payload.get("encrypted_content").is_some() => {
                    "[encrypted message]".to_owned()
                }
                None => String::new(),
            };
            Some(ItemKind::AgentMessage {
                author: text_of("author").unwrap_or_default(),
                text,
            })
        }
        Class::Call => match payload.get("type").and_then(Value::as_str)? {
            "function_call" => Some(ItemKind::FunctionCall {
                call_id: text_of("call_id").unwrap_or_default(),
                name: text_of("name").unwrap_or_default(),
                namespace: text_of("namespace"),
                arguments: match payload.get("arguments") {
                    Some(Value::String(arguments)) => arguments.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                },
            }),
            "custom_tool_call" => Some(ItemKind::CustomToolCall {
                call_id: text_of("call_id").unwrap_or_default(),
                name: text_of("name").unwrap_or_default(),
                input: text_of("input").unwrap_or_default(),
            }),
            _ => Some(ItemKind::LocalShellCall {
                call_id: text_of("call_id"),
                action: payload.get("action").cloned().unwrap_or(Value::Null),
            }),
        },
        Class::Output => Some(ItemKind::ToolOutput {
            call_id: text_of("call_id").unwrap_or_default(),
            parts: output_parts(payload.get("output").unwrap_or(&Value::Null), 0),
            custom: payload.get("type").and_then(Value::as_str) == Some("custom_tool_call_output"),
        }),
        Class::TurnContext => Some(ItemKind::Model {
            model: text_of("model"),
            effort: text_of("effort"),
        }),
        Class::TokenCount => {
            let usage = payload.get("info")?.get("last_token_usage")?;
            serde_json::from_value(usage.clone())
                .ok()
                .map(ItemKind::Usage)
        }
        Class::Aborted => Some(ItemKind::Aborted {
            reason: text_of("reason"),
        }),
        Class::Compacted { .. } => None,
    }
}

fn content(payload: &Value, stats: &mut ReadStats) -> Option<ItemKind> {
    let text_of = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
    match payload.get("type").and_then(Value::as_str)? {
        "message" => {
            let text = message_parts(payload).0;
            // An inter-agent message is a message from another agent, not
            // the assistant's text.
            if let Some(mail) = inter_agent_mail(payload) {
                return Some(ItemKind::AgentMessage {
                    author: mail.author,
                    text: mail.content,
                });
            }
            Some(ItemKind::Assistant {
                text,
                phase: text_of("phase"),
            })
        }
        "agent_message" => Some(ItemKind::AgentMessage {
            author: text_of("author").unwrap_or_default(),
            text: message_parts(payload).0,
        }),
        "reasoning" => {
            let texts = |key: &str| -> Vec<String> {
                payload
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .filter(|text| !text.trim().is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let mut parts = texts("summary");
            if parts.is_empty() {
                parts = texts("content");
            }
            if parts.is_empty() {
                stats.empty_reasoning += 1;
                return None;
            }
            Some(ItemKind::Reasoning {
                text: parts.join("\n\n"),
            })
        }
        "web_search_call" => {
            let action = payload.get("action");
            let field = |key: &str| {
                action
                    .and_then(|action| action.get(key))
                    .and_then(Value::as_str)
                    .map(|text| one_line(text, 200))
            };
            let text = if let Some(query) = field("query") {
                format!("[web search: {query}]")
            } else if let Some(url) = field("url") {
                format!("[web search: opened {url}]")
            } else {
                "[web search]".to_owned()
            };
            Some(ItemKind::Note { text })
        }
        "image_generation_call" => Some(ItemKind::Note {
            text: match text_of("revised_prompt") {
                Some(prompt) => format!("[image generation: {}]", one_line(&prompt, 200)),
                None => "[image generation]".to_owned(),
            },
        }),
        "tool_search_call" => Some(ItemKind::Note {
            text: "[tool search]".to_owned(),
        }),
        "tool_search_output" => Some(ItemKind::Note {
            text: format!(
                "[tool search found {} tools]",
                payload
                    .get("tools")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len)
            ),
        }),
        _ => None,
    }
}

/// A message's text parts joined as Codex joins them, and its image URLs.
fn message_parts(payload: &Value) -> (String, Vec<String>) {
    let mut text = String::new();
    let mut images = Vec::new();
    match payload.get("content") {
        Some(Value::String(content)) => text.push_str(content),
        Some(Value::Array(parts)) => {
            for part in parts {
                if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                    text.push_str(part_text);
                } else if let Some(url) = part.get("image_url").and_then(Value::as_str) {
                    images.push(url.to_owned());
                }
            }
        }
        _ => {}
    }
    (text, images)
}

/// Tool output: a string, a list of content parts, or (older rollouts) an
/// object holding either under `content`.
fn output_parts(output: &Value, depth: u8) -> Vec<OutputPart> {
    match output {
        Value::String(text) => vec![OutputPart::Text(text.clone())],
        Value::Array(parts) => parts
            .iter()
            .map(|part| {
                let kind = part
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    OutputPart::Text(text.to_owned())
                } else if let Some(url) = part.get("image_url").and_then(Value::as_str) {
                    OutputPart::Image {
                        url: url.to_owned(),
                    }
                } else {
                    OutputPart::Unsupported {
                        kind: kind.to_owned(),
                    }
                }
            })
            .collect(),
        Value::Object(object) if depth == 0 => match object.get("content") {
            Some(content) => output_parts(content, 1),
            None => vec![OutputPart::Unsupported {
                kind: "object".to_owned(),
            }],
        },
        Value::Null => Vec::new(),
        _ => vec![OutputPart::Unsupported {
            kind: "value".to_owned(),
        }],
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Envelope {
    #[serde(deserialize_with = "lenient")]
    timestamp: Option<String>,
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    // Not lenient: that would buffer the whole payload, base instructions and
    // account fields included, before picking fields out of it.
    payload: Option<Payload>,
    #[serde(deserialize_with = "lenient")]
    metadata: Option<LineMetadata>,
}

/// Codex's harness metadata on a `response_item` line.
#[derive(Deserialize, Default)]
#[serde(default)]
struct LineMetadata {
    #[serde(deserialize_with = "lenient")]
    realtime_session_end_input: Option<bool>,
}

/// The union of the payload fields the first pass reads. Every other key,
/// including account and creator identifiers and tool output, is skipped.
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
    #[serde(deserialize_with = "lenient")]
    effort: Option<String>,
    // response_item message
    #[serde(deserialize_with = "lenient")]
    role: Option<String>,
    #[serde(deserialize_with = "lenient")]
    content: Option<Content>,
    // event_msg
    #[serde(deserialize_with = "lenient")]
    message: Option<String>,
    #[serde(deserialize_with = "lenient")]
    item: Option<EventItem>,
    #[serde(deserialize_with = "lenient")]
    turn_id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    reason: Option<String>,
    #[serde(deserialize_with = "lenient")]
    num_turns: Option<u64>,
    #[serde(deserialize_with = "lenient")]
    goal: Option<Goal>,
    #[serde(deserialize_with = "lenient")]
    info: Option<TokenInfo>,
    // compacted
    #[serde(deserialize_with = "lenient")]
    replacement_history: Option<Vec<ReplacementItem>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EventItem {
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    #[serde(deserialize_with = "lenient")]
    content: Option<Content>,
}

/// `token_count.info`, which is `null` before the first response.
#[derive(Deserialize)]
struct TokenInfo {}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Goal {
    #[serde(deserialize_with = "lenient")]
    objective: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReplacementItem {
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    #[serde(deserialize_with = "lenient")]
    role: Option<String>,
    #[serde(deserialize_with = "lenient")]
    content: Option<Content>,
}

/// Whether a text is a compaction summary Codex recorded as a user message.
fn is_summary_message(text: &str) -> bool {
    text.strip_prefix(SUMMARY_PREFIX)
        .is_some_and(|rest| rest.starts_with('\n'))
}

/// The fields of Codex's `InterAgentCommunication` that decide whether a
/// message is one.
#[derive(Deserialize)]
struct InterAgent {
    author: String,
    #[allow(dead_code)]
    recipient: String,
    content: String,
    #[allow(dead_code)]
    trigger_turn: bool,
}

/// An assistant message whose content is one text part holding an
/// inter-agent message in JSON.
fn inter_agent_mail(payload: &Value) -> Option<InterAgent> {
    match payload.get("content")?.as_array()?.as_slice() {
        [part] => serde_json::from_str(part.get("text")?.as_str()?).ok(),
        _ => None,
    }
}

/// Message content: a string or a list of parts.
#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
struct Part {
    #[serde(deserialize_with = "lenient")]
    text: Option<String>,
    // Skipped unread: usually a large `data:` URL.
    image_url: Option<serde::de::IgnoredAny>,
}

impl Content {
    /// Whether any text part satisfies `test`.
    fn any_text(&self, test: impl Fn(&str) -> bool) -> bool {
        match self {
            Self::Text(text) => test(text),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|part| part.text.as_deref())
                .any(test),
        }
    }

    /// Whether the content is one text part holding an inter-agent message
    /// in JSON, which starts a user turn in Codex.
    fn is_mail(&self) -> bool {
        match self {
            Self::Parts(parts) => match parts.as_slice() {
                [part] => part
                    .text
                    .as_deref()
                    .is_some_and(|text| serde_json::from_str::<InterAgent>(text).is_ok()),
                _ => false,
            },
            Self::Text(_) => false,
        }
    }

    /// The text parts joined as Codex joins them, and the image count.
    fn text(self) -> (String, usize) {
        match self {
            Self::Text(text) => (text, 0),
            Self::Parts(parts) => {
                let mut text = String::new();
                let mut images = 0;
                for part in parts {
                    if let Some(part_text) = part.text {
                        text.push_str(&part_text);
                    } else if part.image_url.is_some() {
                        images += 1;
                    }
                }
                (text, images)
            }
        }
    }
}

#[derive(Deserialize)]
struct FullLine {
    #[serde(default)]
    payload: Value,
}
