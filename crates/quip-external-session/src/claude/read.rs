//! Reading a Claude Code session file into the conversation on its head
//! branch.
//!
//! The format is internal to Claude Code and changes between releases, so the
//! reader is permissive: a line that is not JSON, is too long, or has an
//! unknown `type` is skipped and counted. Reading takes two passes over the
//! bytes. The first deserializes only the fields that link the tree (no tool
//! output, no account identifiers) and picks the head branch. The second
//! parses the content of the entries that are converted.
//!
//! What the result holds:
//!
//! - The path from the root, or from the latest compact boundary, to the head
//!   leaf that Claude Code itself would resume: the last-written leaf that is
//!   not a sidechain, team or meta entry. `last-prompt.leafUuid` breaks a tie
//!   between leaves written in the same millisecond.
//! - Harness entries (attachments, progress, `isMeta` users and `system`
//!   entries other than the compact boundary) spliced out and counted. Their
//!   children are re-parented to the nearest kept entry.
//! - Assistant entries that share `message.id` merged into one, and the
//!   results of parallel tool calls, which fork the tree, placed after that
//!   message in call order.
//! - The summary after the latest compact boundary, and the prompts before
//!   it (reached through `logicalParentUuid`) as an index.
//! - The newest whole turns that fit the materialization window; older turns
//!   only as index lines.

use super::is_harness_text;
use crate::{
    de::lenient,
    lines::{self, LineLimits, ReadError, WindowLimits, sha256_hex},
    one_line, parse_rfc3339_ms,
};
use serde::{Deserialize, Deserializer, de};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
};

pub use crate::lines::{IndexedPrompt, MAX_INDEX_CHARS, PriorSummary, SourceLine};

/// Tool names whose calls delegate to a subagent transcript.
pub const AGENT_TOOL_NAMES: [&str; 2] = ["Agent", "Task"];

/// Limits for [`read`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadOptions {
    pub lines: LineLimits,
    pub window: WindowLimits,
}

/// A Claude Code session's head branch, ready to convert.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transcript {
    pub session_id: Option<String>,
    /// The first chain line's `cwd`, as listing reports it.
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub version: Option<String>,
    pub entrypoint: Option<String>,
    /// The latest `custom-title`, else the latest `ai-title`.
    pub title: Option<String>,
    /// The head leaf's `uuid`.
    pub head: Option<String>,
    /// The file is a subagent transcript: its first chain line is a sidechain.
    pub sidechain: bool,
    /// The converted entries, oldest first, on one linear branch.
    pub entries: Vec<Entry>,
    /// The summary written at the latest compact boundary on the branch.
    pub prior: Option<PriorSummary>,
    /// Prompts before the latest compact boundary, oldest first.
    pub compacted: Vec<IndexedPrompt>,
    /// Turns older than the materialization window, oldest first.
    pub unmaterialized: Vec<IndexedPrompt>,
    pub stats: ReadStats,
}

/// One converted entry. Merged assistant entries list every source line.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub uuid: String,
    /// The previous converted entry's `uuid`: the nearest kept ancestor.
    pub parent_uuid: Option<String>,
    pub lines: Vec<SourceLine>,
    pub timestamp_ms: Option<i64>,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    User {
        blocks: Vec<UserBlock>,
        /// A genuine request: text or images that are not harness text, not
        /// only tool results.
        prompt: bool,
    },
    Assistant {
        message_id: Option<String>,
        model: Option<String>,
        blocks: Vec<AssistantBlock>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum UserBlock {
    Text(String),
    Image(ImageSource),
    Document(ImageSource),
    ToolResult {
        tool_use_id: String,
        content: Vec<ResultBlock>,
        is_error: bool,
    },
    Unsupported {
        kind: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ResultBlock {
    Text(String),
    Image(ImageSource),
    Unsupported { kind: String },
}

/// Where an image or document's bytes are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageSource {
    Base64 {
        media_type: String,
        data: String,
    },
    /// A remote URL. Quip never fetches it.
    Url,
    Unsupported {
        kind: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum AssistantBlock {
    Text(String),
    /// The text may be empty: Claude Code usually stores only the signature.
    Thinking(String),
    RedactedThinking,
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// A server-side tool such as web search, which has no client result.
    ServerTool {
        name: String,
        input: Value,
    },
    Unsupported {
        kind: String,
    },
}

/// What the reader skipped or changed. None of it holds transcript text.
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
    /// Lines with an unknown `type`.
    pub unknown_types: u32,
    /// Known lines that carry no conversation (titles, file history, cost,
    /// account and request records).
    pub metadata_lines: u32,
    /// Conversation lines without a `uuid`.
    pub unlinked_lines: u32,
    /// Lines that repeat an earlier `uuid`; the later one is used.
    pub duplicate_uuids: u32,
    /// The branch stopped at a missing parent or a cycle.
    pub broken_links: u32,
    /// Subagent (sidechain) entries in this file.
    pub sidechain_entries: u32,
    /// Harness entries spliced out of the branch.
    pub harness_spliced: u32,
    /// Leaves on other branches, not converted.
    pub other_branches: u32,
    /// Assistant entries folded into an earlier one with the same id.
    pub merged_entries: u32,
    /// Parallel tool results recovered from sibling forks.
    pub recovered_results: u32,
    /// Entries before the latest compact boundary.
    pub compacted_entries: u32,
    /// Subagent calls on the branch; their transcripts are not read.
    pub agent_calls: u32,
}

/// What [`read`] reports as [`Transcript::cwd`]: the first chain line's
/// folder. Stops at that line, so a client can report the folder without
/// reading the whole file.
pub fn recorded_cwd(bytes: &[u8], limits: LineLimits) -> Option<String> {
    for line in lines::split(bytes).take(limits.max_lines) {
        if line.is_blank() || line.bytes.len() > limits.max_line_bytes {
            continue;
        }
        let object = line.bytes.trim_ascii_start().first() == Some(&b'{');
        let Some(envelope) = object
            .then(|| serde_json::from_slice::<Envelope>(line.bytes).ok())
            .flatten()
        else {
            continue;
        };
        let chain = matches!(
            envelope.kind.as_deref(),
            Some("user" | "assistant" | "system" | "attachment" | "progress")
        );
        if chain
            && envelope
                .uuid
                .as_deref()
                .is_some_and(|uuid| !uuid.is_empty())
        {
            return envelope.cwd;
        }
    }
    None
}

/// Reads a session file's bytes.
pub fn read(bytes: &[u8], options: &ReadOptions) -> Result<Transcript, ReadError> {
    let mut scan = Scan::default();
    scan.first_pass(bytes, options.lines)?;
    let mut transcript = Transcript {
        session_id: scan.session_id.take(),
        cwd: scan.cwd.take(),
        git_branch: None,
        version: None,
        entrypoint: scan.entrypoint.take(),
        title: scan.custom_title.take().or(scan.ai_title.take()),
        sidechain: scan.first_sidechain,
        ..Transcript::default()
    };
    let Some(head) = scan.head() else {
        transcript.stats = scan.stats;
        return Ok(transcript);
    };
    let path = scan.path_to(head);
    let boundary = path
        .iter()
        .rposition(|&index| scan.nodes[index].kind == Kind::CompactBoundary);
    let mut visible: &[usize] = &path;
    let mut compacted: BTreeSet<usize> = BTreeSet::new();
    if let Some(at) = boundary {
        let mut earlier: Vec<usize> = path[..at].to_vec();
        if earlier.is_empty()
            && let Some(logical) = scan.nodes[path[at]].logical_parent.clone()
        {
            earlier = scan.logical_history(&logical);
        }
        scan.stats.compacted_entries = u32::try_from(earlier.len()).unwrap_or(u32::MAX);
        compacted.extend(earlier.iter().copied());
        transcript.compacted = scan.index_prompts(&earlier);
        visible = &path[at + 1..];
        if let Some(position) = visible
            .iter()
            .position(|&index| scan.nodes[index].compact_summary)
        {
            let node = &scan.nodes[visible[position]];
            let line = scan.line(bytes, visible[position]);
            if let Some(text) = parse_full(line).and_then(|full| full.message?.content_text()) {
                transcript.prior = Some(PriorSummary {
                    text,
                    timestamp_ms: node.timestamp_ms,
                    line: SourceLine {
                        number: node.number,
                        sha256: sha256_hex(line),
                    },
                });
            }
        }
    }
    let kept: Vec<usize> = visible
        .iter()
        .copied()
        .filter(|&index| {
            let node = &scan.nodes[index];
            // The compact summary became `prior`; it is not harness.
            let harness = node.is_harness() && !node.compact_summary;
            if harness {
                scan.stats.harness_spliced += 1;
            }
            !node.is_harness()
        })
        .collect();
    // Turns open at genuine prompts; anything before the first is a preamble.
    let mut turns: Vec<std::ops::Range<usize>> = Vec::new();
    for (position, &index) in kept.iter().enumerate() {
        if turns.is_empty() || scan.nodes[index].prompt {
            turns.push(position..position + 1);
        } else if let Some(turn) = turns.last_mut() {
            turn.end = position + 1;
        }
    }
    let sizes: Vec<(usize, u64)> = turns
        .iter()
        .map(|turn| {
            let bytes = kept[turn.clone()]
                .iter()
                .map(|&index| u64::from(scan.nodes[index].len))
                .sum();
            (turn.len(), bytes)
        })
        .collect();
    let start = lines::window_start(&sizes, options.window);
    let first_kept = turns.get(start).map_or(kept.len(), |turn| turn.start);
    transcript.unmaterialized = scan.index_prompts(&kept[..first_kept]);
    transcript.head = scan.uuid_text(bytes, head);
    let on_path: BTreeSet<usize> = path.iter().copied().collect();
    transcript.entries = scan.convert(bytes, &kept[first_kept..], &on_path);
    for entry in &transcript.entries {
        if let Body::Assistant { blocks, .. } = &entry.body {
            scan.stats.agent_calls += blocks
                .iter()
                .filter(|block| {
                    matches!(block, AssistantBlock::ToolUse { name, .. }
                        if AGENT_TOOL_NAMES.contains(&name.as_str()))
                })
                .count() as u32;
        }
    }
    // Blocks of a message on the conversation, and results of its calls,
    // fork the tree without being another branch.
    let mut message_ids: BTreeSet<&str> = BTreeSet::new();
    for &index in on_path.iter().chain(&compacted) {
        if let Some(id) = &scan.nodes[index].message_id {
            message_ids.insert(id);
        }
    }
    let mut calls: BTreeSet<&str> = BTreeSet::new();
    for (index, node) in scan.nodes.iter().enumerate() {
        let accounted = on_path.contains(&index)
            || compacted.contains(&index)
            || node
                .message_id
                .as_deref()
                .is_some_and(|id| message_ids.contains(id));
        if accounted {
            calls.extend(node.calls.iter().map(|call| &**call));
        }
    }
    let mut other_leaves = scan.candidate_leaves();
    other_leaves.retain(|leaf| {
        let node = &scan.nodes[*leaf];
        let sibling = node
            .message_id
            .as_deref()
            .is_some_and(|id| message_ids.contains(id));
        let result_fork = node.results_only
            && !node.results.is_empty()
            && node.results.iter().all(|id| calls.contains(&**id));
        !on_path.contains(leaf)
            && !scan.recovered.contains(leaf)
            && !compacted.contains(leaf)
            && !node.sidechain
            && !sibling
            && !result_fork
    });
    scan.stats.other_branches = u32::try_from(other_leaves.len()).unwrap_or(u32::MAX);
    for &index in &path {
        let node = &scan.nodes[index];
        if let Some(branch) = &node.git_branch {
            transcript.git_branch = Some(branch.clone());
        }
        if let Some(version) = &node.version {
            transcript.version = Some(version.clone());
        }
    }
    transcript.stats = scan.stats;
    Ok(transcript)
}

/// A tree key: a UUID as 128 bits, or any other id as text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Uuid(u128),
    Text(Box<str>),
}

impl Key {
    fn new(text: &str) -> Self {
        match uuid::Uuid::try_parse(text) {
            Ok(uuid) if text.len() == 36 => Self::Uuid(uuid.as_u128()),
            _ => Self::Text(text.into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    User,
    Assistant,
    CompactBoundary,
    System,
    Attachment,
    Progress,
}

/// What the first pass keeps of one conversation line.
#[derive(Clone, Debug)]
struct Node {
    number: u32,
    offset: usize,
    len: u32,
    kind: Kind,
    uuid: Key,
    parent: Option<Key>,
    logical_parent: Option<Key>,
    sidechain: bool,
    meta: bool,
    team: bool,
    compact_summary: bool,
    message_id: Option<Box<str>>,
    calls: Vec<Box<str>>,
    results: Vec<Box<str>>,
    /// Holds tool results and nothing else.
    results_only: bool,
    prompt: bool,
    prompt_text: Option<Box<str>>,
    timestamp_ms: Option<i64>,
    git_branch: Option<String>,
    version: Option<String>,
}

impl Node {
    fn is_harness(&self) -> bool {
        match self.kind {
            Kind::User => self.meta || self.compact_summary,
            Kind::Assistant => false,
            Kind::CompactBoundary | Kind::System | Kind::Attachment | Kind::Progress => true,
        }
    }

    fn is_message(&self) -> bool {
        matches!(self.kind, Kind::User | Kind::Assistant)
    }
}

#[derive(Default)]
struct Scan {
    nodes: Vec<Node>,
    by_key: HashMap<Key, usize>,
    children: Vec<Vec<usize>>,
    session_id: Option<String>,
    cwd: Option<String>,
    entrypoint: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    leaf_hint: Option<Key>,
    first_sidechain: bool,
    seen_chain: bool,
    recovered: BTreeSet<usize>,
    stats: ReadStats,
}

const METADATA_TYPES: [&str; 21] = [
    "custom-title",
    "ai-title",
    "last-prompt",
    "summary",
    "tag",
    "agent-name",
    "mode",
    "permission-mode",
    "atis-latch",
    "queue-operation",
    "session-owner",
    "file-history-snapshot",
    "file-history-delta",
    "tools-used",
    "cost-state",
    "content-replacement",
    "continued-in",
    "api-request-route",
    "api-request-shape",
    "api-request-blob",
    "api-request",
];

impl Scan {
    fn first_pass(&mut self, bytes: &[u8], limits: LineLimits) -> Result<(), ReadError> {
        let mut count = 0_usize;
        for line in lines::split(bytes) {
            count += 1;
            if count > limits.max_lines {
                return Err(ReadError::TooManyLines {
                    limit: limits.max_lines,
                });
            }
            self.stats.lines = self.stats.lines.saturating_add(1);
            if line.is_blank() {
                self.stats.blank_lines += 1;
                continue;
            }
            if line.bytes.len() > limits.max_line_bytes {
                self.stats.oversized_lines += 1;
                continue;
            }
            let object = line.bytes.trim_ascii_start().first() == Some(&b'{');
            let Some(envelope) = object
                .then(|| serde_json::from_slice::<Envelope>(line.bytes).ok())
                .flatten()
            else {
                if line.terminated {
                    self.stats.invalid_lines += 1;
                } else {
                    self.stats.partial_last_line = true;
                }
                continue;
            };
            self.take(line, envelope);
        }
        self.children = vec![Vec::new(); self.nodes.len()];
        for index in 0..self.nodes.len() {
            if let Some(parent) = self.parent_of(index) {
                self.children[parent].push(index);
            }
        }
        Ok(())
    }

    fn take(&mut self, line: lines::Line<'_>, envelope: Envelope) {
        let kind = match envelope.kind.as_deref() {
            Some("user") => Kind::User,
            Some("assistant") => Kind::Assistant,
            Some("system") if envelope.subtype.as_deref() == Some("compact_boundary") => {
                Kind::CompactBoundary
            }
            Some("system") => Kind::System,
            Some("attachment") => Kind::Attachment,
            Some("progress") => Kind::Progress,
            Some(other) => {
                match other {
                    "custom-title" => {
                        self.custom_title = envelope.custom_title.or(self.custom_title.take())
                    }
                    "ai-title" => self.ai_title = envelope.ai_title.or(self.ai_title.take()),
                    "last-prompt" => {
                        if let Some(leaf) = envelope.leaf_uuid {
                            self.leaf_hint = Some(Key::new(&leaf));
                        }
                    }
                    _ => {}
                }
                if METADATA_TYPES.contains(&other) {
                    self.stats.metadata_lines += 1;
                } else {
                    self.stats.unknown_types += 1;
                }
                return;
            }
            None => {
                self.stats.unknown_types += 1;
                return;
            }
        };
        let Some(uuid) = envelope.uuid.filter(|uuid| !uuid.is_empty()) else {
            self.stats.unlinked_lines += 1;
            return;
        };
        let sidechain = envelope.is_sidechain == Some(true);
        if !self.seen_chain {
            self.seen_chain = true;
            self.first_sidechain = sidechain;
            self.cwd = envelope.cwd.clone();
        }
        if self.session_id.is_none() {
            self.session_id = envelope.session_id.clone();
        }
        if self.entrypoint.is_none() {
            self.entrypoint = envelope.entrypoint.clone();
        }
        if sidechain {
            self.stats.sidechain_entries += 1;
        }
        let message = envelope.message.unwrap_or_default();
        let content = message.content.unwrap_or_default();
        let has_results = !content.results.is_empty();
        let has_other = content.texts > 0
            || content.harness_texts > 0
            || content.images > 0
            || content.other > 0;
        let meta = envelope.is_meta == Some(true);
        let compact_summary = envelope.is_compact_summary == Some(true);
        let prompt_text = content
            .first_text
            .as_deref()
            .map(|text| one_line(text, MAX_INDEX_CHARS).into_boxed_str())
            .filter(|text| !text.is_empty());
        let prompt = kind == Kind::User
            && !meta
            && !compact_summary
            && !sidechain
            && message.role.as_deref().is_none_or(|role| role == "user")
            && (prompt_text.is_some() || content.images > 0);
        let key = Key::new(&uuid);
        let node = Node {
            number: line.number,
            offset: line.offset,
            len: u32::try_from(line.bytes.len()).unwrap_or(u32::MAX),
            kind,
            uuid: key.clone(),
            parent: envelope
                .parent_uuid
                .filter(|parent| !parent.is_empty())
                .map(|parent| Key::new(&parent)),
            logical_parent: envelope
                .logical_parent_uuid
                .filter(|parent| !parent.is_empty())
                .map(|parent| Key::new(&parent)),
            sidechain,
            meta,
            team: envelope.team_name.is_some_and(|team| !team.is_empty()),
            compact_summary,
            message_id: message.id.map(String::into_boxed_str),
            calls: content.calls,
            results: content.results,
            results_only: has_results && !has_other,
            prompt,
            prompt_text,
            timestamp_ms: envelope.timestamp.as_deref().and_then(parse_rfc3339_ms),
            git_branch: envelope.git_branch.filter(|branch| !branch.is_empty()),
            version: envelope.version.filter(|version| !version.is_empty()),
        };
        let index = self.nodes.len();
        self.nodes.push(node);
        if self.by_key.insert(key, index).is_some() {
            self.stats.duplicate_uuids += 1;
        }
    }

    fn resolve(&self, key: &Key) -> Option<usize> {
        self.by_key.get(key).copied()
    }

    /// A node's parent, if it resolves to a different, current node.
    fn parent_of(&self, index: usize) -> Option<usize> {
        let node = &self.nodes[index];
        if self.resolve(&node.uuid) != Some(index) {
            // An earlier line with a repeated uuid: superseded.
            return None;
        }
        node.parent
            .as_ref()
            .and_then(|parent| self.resolve(parent))
            .filter(|&parent| parent != index)
    }

    /// Walks back from `index` to the nearest user or assistant entry.
    fn message_at_or_above(&self, mut index: usize) -> Option<usize> {
        for _ in 0..=self.nodes.len() {
            if self.nodes[index].is_message() {
                return Some(index);
            }
            index = self.parent_of(index)?;
        }
        None
    }

    /// Leaves by Claude Code's rule, before the preference filter.
    fn candidate_leaves(&self) -> Vec<usize> {
        let mut leaves: Vec<usize> = (0..self.nodes.len())
            .filter(|&index| {
                let sidechain = self.nodes[index].sidechain;
                // A subagent's entries hanging off a main entry do not make
                // it an interior node of the main conversation.
                self.resolve(&self.nodes[index].uuid) == Some(index)
                    && self.children[index]
                        .iter()
                        .all(|&child| self.nodes[child].sidechain != sidechain)
            })
            .filter_map(|index| self.message_at_or_above(index))
            .collect();
        leaves.sort_unstable();
        leaves.dedup();
        leaves
    }

    fn head(&self) -> Option<usize> {
        let leaves = self.candidate_leaves();
        let preferred: Vec<usize> = leaves
            .iter()
            .copied()
            .filter(|&index| {
                let node = &self.nodes[index];
                !node.sidechain && !node.team && !node.meta
            })
            .collect();
        let pool = if preferred.is_empty() {
            &leaves
        } else {
            &preferred
        };
        let head = *pool.iter().max_by_key(|&&index| self.nodes[index].number)?;
        let hinted = self
            .leaf_hint
            .as_ref()
            .and_then(|key| self.resolve(key))
            .and_then(|index| self.message_at_or_above(index))
            .filter(|index| pool.contains(index) && *index != head);
        Some(match hinted {
            Some(hint)
                if self.nodes[hint].timestamp_ms.is_some()
                    && self.nodes[hint].timestamp_ms == self.nodes[head].timestamp_ms =>
            {
                hint
            }
            _ => head,
        })
    }

    /// The chain from the root to `head`, oldest first.
    fn path_to(&mut self, head: usize) -> Vec<usize> {
        let mut path = vec![head];
        let mut seen = BTreeSet::from([head]);
        let mut current = head;
        loop {
            let node = &self.nodes[current];
            let Some(parent_key) = node.parent.as_ref() else {
                break;
            };
            match self.resolve(parent_key) {
                Some(parent) if seen.insert(parent) => {
                    path.push(parent);
                    current = parent;
                }
                _ => {
                    self.stats.broken_links += 1;
                    break;
                }
            }
        }
        path.reverse();
        path
    }

    /// Pre-compaction history reachable from a boundary's logical parent,
    /// through any earlier boundaries, oldest first.
    fn logical_history(&mut self, start: &Key) -> Vec<usize> {
        let mut segments = Vec::new();
        let mut next = self.resolve(start);
        let mut seen = BTreeSet::new();
        while let Some(leaf) = next {
            if !seen.insert(leaf) {
                break;
            }
            let chain = self.path_to(leaf);
            next = None;
            let mut segment = chain;
            if let Some(&root) = segment.first()
                && self.nodes[root].kind == Kind::CompactBoundary
            {
                next = self.nodes[root]
                    .logical_parent
                    .clone()
                    .and_then(|key| self.resolve(&key));
                segment.remove(0);
            }
            segments.push(segment);
        }
        segments.reverse();
        segments.concat()
    }

    fn line<'a>(&self, bytes: &'a [u8], index: usize) -> &'a [u8] {
        let node = &self.nodes[index];
        &bytes[node.offset..node.offset + node.len as usize]
    }

    fn uuid_text(&self, bytes: &[u8], index: usize) -> Option<String> {
        parse_full(self.line(bytes, index)).and_then(|full| full.uuid)
    }

    /// Index lines for the prompts among `entries`, with each turn's tool
    /// call count.
    fn index_prompts(&self, entries: &[usize]) -> Vec<IndexedPrompt> {
        let mut prompts: Vec<IndexedPrompt> = Vec::new();
        for &index in entries {
            let node = &self.nodes[index];
            if node.prompt {
                prompts.push(IndexedPrompt {
                    timestamp_ms: node.timestamp_ms,
                    text: node
                        .prompt_text
                        .as_deref()
                        .map_or_else(|| "[image]".to_owned(), str::to_owned),
                    tool_calls: 0,
                });
            } else if node.kind == Kind::Assistant
                && let Some(last) = prompts.last_mut()
            {
                last.tool_calls = last
                    .tool_calls
                    .saturating_add(u32::try_from(node.calls.len()).unwrap_or(u32::MAX));
            }
        }
        prompts
    }

    /// Second pass: parses the kept entries, merges assistant entries that
    /// share a message id and places parallel tool results after their call.
    fn convert(&mut self, bytes: &[u8], kept: &[usize], on_path: &BTreeSet<usize>) -> Vec<Entry> {
        let mut entries: Vec<Entry> = Vec::with_capacity(kept.len());
        let mut position = 0;
        while position < kept.len() {
            let index = kept[position];
            position += 1;
            let node = &self.nodes[index];
            let Some(message_id) = node
                .message_id
                .clone()
                .filter(|_| node.kind == Kind::Assistant)
            else {
                if let Some(entry) = self.entry(bytes, &[index]) {
                    entries.push(entry);
                }
                continue;
            };
            let mut merged = vec![index];
            let mut results = Vec::new();
            let mut calls: Vec<Box<str>> = node.calls.clone();
            while let Some(&next) = kept.get(position) {
                let candidate = &self.nodes[next];
                if candidate.kind == Kind::Assistant
                    && candidate.message_id.as_deref() == Some(&*message_id)
                {
                    calls.extend(candidate.calls.iter().cloned());
                    merged.push(next);
                    position += 1;
                } else if candidate.kind == Kind::User
                    && candidate.results_only
                    && candidate
                        .results
                        .iter()
                        .all(|id| calls.iter().any(|call| call == id))
                {
                    results.push(next);
                    position += 1;
                } else {
                    break;
                }
            }
            self.stats.merged_entries += u32::try_from(merged.len() - 1).unwrap_or(u32::MAX);
            // Results of parallel calls fork off the call's own entry.
            let answered: BTreeSet<&str> = results
                .iter()
                .flat_map(|&result| self.nodes[result].results.iter().map(|id| &**id))
                .collect();
            let mut recovered = Vec::new();
            for &source in &merged {
                for descendant in self.result_forks(source, on_path) {
                    let node = &self.nodes[descendant];
                    if node
                        .results
                        .iter()
                        .any(|id| !answered.contains(&**id) && calls.iter().any(|call| call == id))
                        && !recovered.contains(&descendant)
                    {
                        recovered.push(descendant);
                    }
                }
            }
            self.stats.recovered_results += u32::try_from(recovered.len()).unwrap_or(u32::MAX);
            self.recovered.extend(recovered.iter().copied());
            results.extend(recovered);
            // Place result entries in call order, each once.
            let order = |result: &usize| {
                self.nodes[*result]
                    .results
                    .iter()
                    .filter_map(|id| calls.iter().position(|call| call == id))
                    .min()
                    .unwrap_or(usize::MAX)
            };
            results.sort_by_key(|result| (order(result), self.nodes[*result].number));
            if let Some(entry) = self.entry(bytes, &merged) {
                entries.push(entry);
            }
            for result in results {
                if let Some(entry) = self.entry(bytes, &[result]) {
                    entries.push(entry);
                }
            }
        }
        let mut previous: Option<String> = None;
        for entry in &mut entries {
            entry.parent_uuid = previous.replace(entry.uuid.clone());
        }
        entries
    }

    /// Off-branch user entries below `source` that hold tool results,
    /// looking through harness entries.
    fn result_forks(&self, source: usize, on_path: &BTreeSet<usize>) -> Vec<usize> {
        let mut found = Vec::new();
        let mut stack: Vec<(usize, u8)> = self.children[source].iter().map(|&c| (c, 0)).collect();
        while let Some((index, depth)) = stack.pop() {
            if on_path.contains(&index) {
                continue;
            }
            let node = &self.nodes[index];
            if node.kind == Kind::User && !node.results.is_empty() && !node.sidechain {
                found.push(index);
            } else if node.is_harness() && depth < 8 {
                stack.extend(self.children[index].iter().map(|&c| (c, depth + 1)));
            }
        }
        found.sort_unstable();
        found
    }

    /// Parses entries (several when merged) into one converted entry.
    fn entry(&self, bytes: &[u8], sources: &[usize]) -> Option<Entry> {
        let first = sources[0];
        let node = &self.nodes[first];
        let mut uuid = None;
        let mut message_id = None;
        let mut model = None;
        let mut user_blocks = Vec::new();
        let mut assistant_blocks = Vec::new();
        let mut lines = Vec::with_capacity(sources.len());
        for &source in sources {
            let line = self.line(bytes, source);
            lines.push(SourceLine {
                number: self.nodes[source].number,
                sha256: sha256_hex(line),
            });
            let Some(full) = parse_full(line) else {
                continue;
            };
            if uuid.is_none() {
                uuid = full.uuid.clone();
            }
            let Some(message) = full.message else {
                continue;
            };
            message_id = message_id.or(message.id.clone());
            if message
                .model
                .as_deref()
                .is_some_and(|model| !model.is_empty())
            {
                model = message.model.clone();
            }
            match node.kind {
                Kind::User => user_blocks.extend(message.user_blocks()),
                _ => assistant_blocks.extend(message.assistant_blocks()),
            }
        }
        Some(Entry {
            uuid: uuid?,
            parent_uuid: None,
            lines,
            timestamp_ms: node.timestamp_ms,
            body: match node.kind {
                Kind::User => Body::User {
                    blocks: user_blocks,
                    prompt: node.prompt,
                },
                _ => Body::Assistant {
                    message_id,
                    model,
                    blocks: assistant_blocks,
                },
            },
        })
    }
}

/// The first pass's view of a line: links, flags and content shape only.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Envelope {
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    #[serde(deserialize_with = "lenient")]
    subtype: Option<String>,
    #[serde(deserialize_with = "lenient")]
    uuid: Option<String>,
    #[serde(deserialize_with = "lenient")]
    parent_uuid: Option<String>,
    #[serde(deserialize_with = "lenient")]
    logical_parent_uuid: Option<String>,
    #[serde(deserialize_with = "lenient")]
    is_sidechain: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    is_meta: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    is_compact_summary: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    team_name: Option<String>,
    #[serde(deserialize_with = "lenient")]
    timestamp: Option<String>,
    #[serde(deserialize_with = "lenient")]
    session_id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    cwd: Option<String>,
    #[serde(deserialize_with = "lenient")]
    git_branch: Option<String>,
    #[serde(deserialize_with = "lenient")]
    version: Option<String>,
    #[serde(deserialize_with = "lenient")]
    entrypoint: Option<String>,
    #[serde(deserialize_with = "lenient")]
    custom_title: Option<String>,
    #[serde(deserialize_with = "lenient")]
    ai_title: Option<String>,
    #[serde(deserialize_with = "lenient")]
    leaf_uuid: Option<String>,
    // Not lenient: that would buffer the whole message, tool output included.
    message: Option<MessageHead>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MessageHead {
    #[serde(deserialize_with = "lenient")]
    id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    role: Option<String>,
    content: Option<ContentHead>,
}

/// The shape of message content, without tool output.
#[derive(Default)]
struct ContentHead {
    /// The first text block that is not harness text.
    first_text: Option<String>,
    texts: u32,
    harness_texts: u32,
    images: u32,
    other: u32,
    calls: Vec<Box<str>>,
    results: Vec<Box<str>>,
}

impl ContentHead {
    fn text(&mut self, text: String) {
        if is_harness_text(&text) {
            self.harness_texts += 1;
        } else {
            self.texts += 1;
            if self.first_text.is_none() && !text.trim().is_empty() {
                self.first_text = Some(text);
            }
        }
    }
}

impl<'de> Deserialize<'de> for ContentHead {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = ContentHead;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("message content")
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<ContentHead, E> {
                let mut head = ContentHead::default();
                head.text(prefix(text));
                Ok(head)
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<ContentHead, A::Error> {
                let mut head = ContentHead::default();
                while let Some(block) = seq.next_element::<BlockHead>()? {
                    match block.kind.as_deref() {
                        Some("text") => head.text(block.text.unwrap_or_default()),
                        Some("image" | "document") => head.images += 1,
                        Some("tool_use") => head
                            .calls
                            .push(block.id.unwrap_or_default().into_boxed_str()),
                        Some("tool_result") => head
                            .results
                            .push(block.tool_use_id.unwrap_or_default().into_boxed_str()),
                        _ => head.other += 1,
                    }
                }
                Ok(head)
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<ContentHead, A::Error> {
                while map
                    .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(ContentHead::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<ContentHead, E> {
                Ok(ContentHead::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<ContentHead, E> {
                Ok(ContentHead::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<ContentHead, E> {
                Ok(ContentHead::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<ContentHead, E> {
                Ok(ContentHead::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<ContentHead, E> {
                Ok(ContentHead::default())
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Enough of a prompt to classify and index it.
fn prefix(text: &str) -> String {
    let mut end = text.len().min(4 * MAX_INDEX_CHARS);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[derive(Default)]
struct BlockHead {
    kind: Option<String>,
    text: Option<String>,
    id: Option<String>,
    tool_use_id: Option<String>,
}

impl<'de> Deserialize<'de> for BlockHead {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = BlockHead;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a content block")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<BlockHead, A::Error> {
                let mut block = BlockHead::default();
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match &*key {
                        "type" => block.kind = map.next_value::<StringOrSkip>()?.0,
                        "text" => {
                            block.text = map.next_value::<StringOrSkip>()?.0.map(|t| prefix(&t))
                        }
                        "id" => block.id = map.next_value::<StringOrSkip>()?.0,
                        "tool_use_id" => block.tool_use_id = map.next_value::<StringOrSkip>()?.0,
                        _ => {
                            map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(block)
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<BlockHead, A::Error> {
                while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                Ok(BlockHead::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<BlockHead, E> {
                Ok(BlockHead::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<BlockHead, E> {
                Ok(BlockHead::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<BlockHead, E> {
                Ok(BlockHead::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<BlockHead, E> {
                Ok(BlockHead::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<BlockHead, E> {
                Ok(BlockHead::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<BlockHead, E> {
                Ok(BlockHead::default())
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// A string, or `None` for any other value, which is skipped unbuffered.
struct StringOrSkip(Option<String>);

impl<'de> Deserialize<'de> for StringOrSkip {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = StringOrSkip;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<StringOrSkip, E> {
                Ok(StringOrSkip(Some(text.to_owned())))
            }
            fn visit_string<E: de::Error>(self, text: String) -> Result<StringOrSkip, E> {
                Ok(StringOrSkip(Some(text)))
            }
            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<StringOrSkip, A::Error> {
                while map
                    .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(StringOrSkip(None))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<StringOrSkip, A::Error> {
                while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                Ok(StringOrSkip(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<StringOrSkip, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<StringOrSkip, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<StringOrSkip, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<StringOrSkip, E> {
                Ok(StringOrSkip(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<StringOrSkip, E> {
                Ok(StringOrSkip(None))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// The second pass's view of a line.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FullLine {
    #[serde(default, deserialize_with = "lenient")]
    uuid: Option<String>,
    #[serde(default)]
    message: Option<FullMessage>,
}

#[derive(Deserialize)]
struct FullMessage {
    #[serde(default, deserialize_with = "lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    model: Option<String>,
    #[serde(default)]
    content: Value,
}

fn parse_full(line: &[u8]) -> Option<FullLine> {
    serde_json::from_slice(line).ok()
}

fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn kind_of(block: &Value) -> String {
    block
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .chars()
        .take(64)
        .collect()
}

fn image_source(block: &Value) -> ImageSource {
    let source = block.get("source").unwrap_or(&Value::Null);
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => match (string(source, "media_type"), string(source, "data")) {
            (Some(media_type), Some(data)) => ImageSource::Base64 { media_type, data },
            _ => ImageSource::Unsupported {
                kind: "base64".into(),
            },
        },
        Some("url") => ImageSource::Url,
        Some(other) => ImageSource::Unsupported {
            kind: other.chars().take(64).collect(),
        },
        None => ImageSource::Unsupported {
            kind: "missing".into(),
        },
    }
}

impl FullMessage {
    fn content_text(self) -> Option<String> {
        match self.content {
            Value::String(text) => Some(text),
            Value::Array(blocks) => {
                let texts: Vec<String> = blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|block| string(block, "text"))
                    .collect();
                (!texts.is_empty()).then(|| texts.join("\n\n"))
            }
            _ => None,
        }
    }

    fn user_blocks(&self) -> Vec<UserBlock> {
        match &self.content {
            Value::String(text) => vec![UserBlock::Text(text.clone())],
            Value::Array(blocks) => blocks
                .iter()
                .map(|block| match block.get("type").and_then(Value::as_str) {
                    Some("text") => match string(block, "text") {
                        Some(text) => UserBlock::Text(text),
                        None => UserBlock::Unsupported {
                            kind: "text".into(),
                        },
                    },
                    Some("image") => UserBlock::Image(image_source(block)),
                    Some("document") => UserBlock::Document(image_source(block)),
                    Some("tool_result") => UserBlock::ToolResult {
                        tool_use_id: string(block, "tool_use_id").unwrap_or_default(),
                        content: result_blocks(block.get("content").unwrap_or(&Value::Null)),
                        is_error: block.get("is_error").and_then(Value::as_bool) == Some(true),
                    },
                    _ => UserBlock::Unsupported {
                        kind: kind_of(block),
                    },
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    fn assistant_blocks(&self) -> Vec<AssistantBlock> {
        match &self.content {
            Value::String(text) => vec![AssistantBlock::Text(text.clone())],
            Value::Array(blocks) => blocks
                .iter()
                .map(|block| match block.get("type").and_then(Value::as_str) {
                    Some("text") => match string(block, "text") {
                        Some(text) => AssistantBlock::Text(text),
                        None => AssistantBlock::Unsupported {
                            kind: "text".into(),
                        },
                    },
                    Some("thinking") => {
                        AssistantBlock::Thinking(string(block, "thinking").unwrap_or_default())
                    }
                    Some("redacted_thinking") => AssistantBlock::RedactedThinking,
                    Some("tool_use") => AssistantBlock::ToolUse {
                        id: string(block, "id").unwrap_or_default(),
                        name: string(block, "name").unwrap_or_default(),
                        input: block.get("input").cloned().unwrap_or(Value::Null),
                    },
                    Some("server_tool_use") => AssistantBlock::ServerTool {
                        name: string(block, "name").unwrap_or_default(),
                        input: block.get("input").cloned().unwrap_or(Value::Null),
                    },
                    _ => AssistantBlock::Unsupported {
                        kind: kind_of(block),
                    },
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

fn result_blocks(content: &Value) -> Vec<ResultBlock> {
    match content {
        Value::Null => Vec::new(),
        Value::String(text) => vec![ResultBlock::Text(text.clone())],
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| match block.get("type").and_then(Value::as_str) {
                Some("text") => match string(block, "text") {
                    Some(text) => ResultBlock::Text(text),
                    None => ResultBlock::Unsupported {
                        kind: "text".into(),
                    },
                },
                Some("image") => ResultBlock::Image(image_source(block)),
                _ => ResultBlock::Unsupported {
                    kind: kind_of(block),
                },
            })
            .collect(),
        other => vec![ResultBlock::Text(other.to_string())],
    }
}
