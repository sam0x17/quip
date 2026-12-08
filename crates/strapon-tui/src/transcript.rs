//! Bounded transcript previews. The journal remains the full source of history.

use ratatui::{
    style::{Color, Modifier, Style},
    text::Line,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Write,
};
use strapon_types::{ContentBlock, ConversationNode, NodeId, NodePayload, Role, TextBlobKind};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MAX_NODES: usize = 200;
const MAX_WINDOW_BYTES: usize = 2 * 1024 * 1024;
const MAX_NODE_BYTES: usize = 16 * 1024;
const MAX_SCAN_BYTES: usize = 64 * 1024;
const MAX_BLOCKS: usize = 128;
const MAX_ROWS: usize = 4096;
const TRUNCATED: &str = "\n[Preview truncated; full content remains in saved history.]";
const HISTORY_NOTICE: &str = "[Earlier saved history is outside this view.]";
const ROW_NOTICE: &str = "[Earlier display rows omitted; saved history is unchanged.]";
const MESSAGE_TEXT: Color = Color::Rgb(222, 224, 225);
const USER_BACKGROUND: Color = Color::Rgb(33, 59, 73);
const THINKING_TEXT: Color = Color::Rgb(150, 160, 164);
const TOOL_PENDING_BACKGROUND: Color = Color::Rgb(52, 56, 58);
const TOOL_SUCCESS_BACKGROUND: Color = Color::Rgb(37, 65, 49);
const TOOL_ERROR_BACKGROUND: Color = Color::Rgb(91, 40, 42);
const TOOL_OUTPUT: Color = Color::Rgb(157, 165, 169);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Plain,
    Reasoning,
    Tool,
}

#[derive(Clone, Debug)]
struct Section {
    title: String,
    body: String,
    kind: Kind,
    color: Color,
    tool_call: Option<String>,
}

struct Entry {
    id: NodeId,
    role: Option<Role>,
    tool_result: Option<String>,
    tool_error: bool,
    sections: Vec<Section>,
    bytes: usize,
}

/// Stores sanitized previews of one history window, never the entire session.
pub(crate) struct Transcript {
    entries: VecDeque<Entry>,
    bytes: usize,
    earlier_history: bool,
    thinking: bool,
    tools: bool,
    cached_width: Option<u16>,
    cached_rows: Vec<Line<'static>>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            earlier_history: false,
            thinking: true,
            tools: false,
            cached_width: None,
            cached_rows: Vec::new(),
        }
    }
}

impl Transcript {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Nodes must be ordered from oldest to newest.
    pub(crate) fn replace(&mut self, nodes: &[ConversationNode]) {
        self.entries.clear();
        self.bytes = 0;
        let start = nodes.len().saturating_sub(MAX_NODES);
        self.earlier_history = start > 0 || nodes.first().is_some_and(|node| node.parent.is_some());
        self.cached_width = None;
        for node in &nodes[start..] {
            self.append(node);
        }
    }

    /// Immutable nodes already present in the window are ignored.
    pub(crate) fn append(&mut self, node: &ConversationNode) {
        if self.entries.iter().any(|entry| entry.id == node.id) {
            return;
        }
        if self.entries.is_empty() && node.parent.is_some() {
            self.earlier_history = true;
        }
        let entry = preview(node);
        self.bytes += entry.bytes;
        self.entries.push_back(entry);
        while self.entries.len() > MAX_NODES || self.bytes > MAX_WINDOW_BYTES {
            if let Some(entry) = self.entries.pop_front() {
                self.bytes -= entry.bytes;
                self.earlier_history = true;
            }
        }
        self.cached_width = None;
    }

    pub(crate) fn set_visibility(&mut self, thinking: bool, tools: bool) {
        if self.thinking != thinking || self.tools != tools {
            self.thinking = thinking;
            self.tools = tools;
            self.cached_width = None;
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn oldest_id(&self) -> Option<NodeId> {
        self.entries.front().map(|entry| entry.id)
    }

    #[cfg(test)]
    pub(crate) fn latest_id(&self) -> Option<NodeId> {
        self.entries.back().map(|entry| entry.id)
    }

    /// Rewrapping occurs only when the window, visibility, or width changes.
    pub(crate) fn rows(&mut self, width: u16) -> &[Line<'static>] {
        let width = width.max(1);
        if self.cached_width != Some(width) {
            let mut rows = Rows::default();
            let results: BTreeMap<_, _> = self
                .entries
                .iter()
                .filter_map(|entry| entry.tool_result.as_deref().map(|id| (id, entry)))
                .collect();
            let mut shown_results = BTreeSet::new();
            if self.earlier_history {
                rows.wrapped(HISTORY_NOTICE, width, Style::default().fg(Color::DarkGray));
            }
            for entry in &self.entries {
                if entry
                    .tool_result
                    .as_deref()
                    .is_some_and(|id| shown_results.contains(id))
                {
                    continue;
                }
                let user_style = Style::default().fg(MESSAGE_TEXT).bg(USER_BACKGROUND);
                let user_message = entry.role == Some(Role::User) && !entry.sections.is_empty();
                if user_message {
                    rows.push(Line::styled(" ".repeat(usize::from(width)), user_style));
                }
                for section in &entry.sections {
                    if let Some(call_id) = section.tool_call.as_deref() {
                        let result = results.get(call_id).copied();
                        if result.is_some() {
                            shown_results.insert(call_id);
                        }
                        rows.tool(&section.title, result, width, self.tools);
                        continue;
                    }
                    let shown = match section.kind {
                        Kind::Plain => true,
                        Kind::Reasoning => self.thinking,
                        Kind::Tool => self.tools,
                    };
                    if section.kind == Kind::Reasoning {
                        let text = if shown {
                            section.body.trim()
                        } else if section.title.is_empty() {
                            ""
                        } else {
                            "Thinking..."
                        };
                        if !text.is_empty() {
                            rows.message(
                                text,
                                width,
                                Style::default()
                                    .fg(THINKING_TEXT)
                                    .add_modifier(Modifier::ITALIC),
                                false,
                            );
                        }
                        continue;
                    }
                    if !section.title.is_empty() {
                        let title = if shown {
                            section.title.clone()
                        } else {
                            format!("{} [collapsed]", section.title)
                        };
                        rows.wrapped(
                            &title,
                            width,
                            Style::default()
                                .fg(section.color)
                                .add_modifier(Modifier::BOLD),
                        );
                    }
                    if shown && !section.body.is_empty() {
                        match entry.role {
                            Some(Role::User) => {
                                rows.message(&section.body, width, user_style, true);
                            }
                            Some(Role::Assistant) => {
                                let body = section.body.trim();
                                if !body.is_empty() {
                                    rows.message(
                                        body,
                                        width,
                                        Style::default().fg(section.color),
                                        false,
                                    );
                                }
                            }
                            _ => rows.wrapped(
                                &section.body,
                                width,
                                Style::default().fg(section.color),
                            ),
                        }
                    }
                }
                if user_message {
                    rows.push(Line::styled(" ".repeat(usize::from(width)), user_style));
                }
                if !entry.sections.is_empty() {
                    rows.push(Line::raw(""));
                }
            }
            self.cached_rows = rows.finish(width);
            self.cached_width = Some(width);
        }
        &self.cached_rows
    }
}

#[derive(Default)]
struct Rows {
    rows: VecDeque<Line<'static>>,
    omitted: bool,
}

impl Rows {
    fn push(&mut self, line: Line<'static>) {
        self.rows.push_back(line);
        if self.rows.len() > MAX_ROWS {
            self.rows.pop_front();
            self.omitted = true;
        }
    }

    fn wrapped(&mut self, text: &str, width: u16, style: Style) {
        self.wrapped_padded(text, usize::from(width), 0, style, false);
    }

    fn message(&mut self, text: &str, width: u16, style: Style, fill: bool) {
        let width = usize::from(width);
        self.wrapped_padded(text, width, usize::from(width >= 4), style, fill);
    }

    fn tool(&mut self, title: &str, result: Option<&Entry>, width: u16, expanded: bool) {
        let background = match result {
            Some(entry) if entry.tool_error => TOOL_ERROR_BACKGROUND,
            Some(_) => TOOL_SUCCESS_BACKGROUND,
            None => TOOL_PENDING_BACKGROUND,
        };
        let style = Style::default().fg(MESSAGE_TEXT).bg(background);
        self.push(Line::styled(" ".repeat(usize::from(width)), style));
        self.message(title, width, style.add_modifier(Modifier::BOLD), true);
        if expanded
            && let Some(result) = result
            && result
                .sections
                .iter()
                .any(|section| !section.body.trim().is_empty())
        {
            self.push(Line::styled(" ".repeat(usize::from(width)), style));
            for section in &result.sections {
                let body = section.body.trim();
                if !body.is_empty() {
                    self.message(body, width, style.fg(TOOL_OUTPUT), true);
                }
            }
        }
        self.push(Line::styled(" ".repeat(usize::from(width)), style));
    }

    fn wrapped_padded(&mut self, text: &str, width: usize, pad: usize, style: Style, fill: bool) {
        let content_width = width - pad * 2;
        let mut emit = |body: &str, columns: usize| {
            let mut line = String::with_capacity(body.len() + width);
            line.push_str(&" ".repeat(pad));
            line.push_str(body);
            if fill {
                line.push_str(&" ".repeat(width.saturating_sub(columns + pad)));
            }
            self.push(Line::styled(line, style));
        };
        for logical in text.split('\n') {
            let mut line = String::new();
            let mut columns = 0;
            for grapheme in logical.graphemes(true) {
                let grapheme_width = grapheme.width();
                if columns > 0 && columns + grapheme_width > content_width {
                    emit(&line, columns);
                    line.clear();
                    columns = 0;
                }
                if grapheme_width > content_width {
                    // A two-column grapheme cannot fit in a one-column terminal.
                    line.push('\u{fffd}');
                    columns += 1;
                } else {
                    line.push_str(grapheme);
                    columns += grapheme_width;
                }
            }
            emit(&line, columns);
        }
    }

    fn finish(mut self, width: u16) -> Vec<Line<'static>> {
        if self.omitted {
            // One row keeps the cache bound stable even on very narrow terminals.
            // The terminal will clip the notice to its available columns.
            if self.rows.len() == MAX_ROWS {
                self.rows.pop_front();
            }
            let notice = clip_columns(ROW_NOTICE, usize::from(width));
            self.rows
                .push_front(Line::styled(notice, Style::default().fg(Color::DarkGray)));
        }
        self.rows.into_iter().collect()
    }
}

fn clip_columns(text: &str, width: usize) -> String {
    let mut output = String::new();
    let mut columns = 0;
    for grapheme in text.graphemes(true) {
        if columns + grapheme.width() > width {
            break;
        }
        output.push_str(grapheme);
        columns += grapheme.width();
    }
    output
}

struct Builder {
    sections: Vec<Section>,
    bytes: usize,
    scan_remaining: usize,
    reasoning_remaining: usize,
    reasoning_scan_remaining: usize,
    omitted: bool,
}

impl Builder {
    fn new() -> Self {
        Self {
            sections: Vec::new(),
            bytes: 0,
            scan_remaining: MAX_SCAN_BYTES,
            reasoning_remaining: 4 * 1024,
            reasoning_scan_remaining: 16 * 1024,
            omitted: false,
        }
    }

    fn remaining(&self) -> usize {
        (MAX_NODE_BYTES - TRUNCATED.len()).saturating_sub(self.bytes)
    }

    fn section(&mut self, title: &str, body: &str, kind: Kind, color: Color) {
        self.limited_section(title, body, kind, color, (usize::MAX, MAX_SCAN_BYTES));
    }

    fn limited_section(
        &mut self,
        title: &str,
        body: &str,
        kind: Kind,
        color: Color,
        limits: (usize, usize),
    ) {
        if self.remaining() < 64 || self.scan_remaining == 0 {
            self.omitted = true;
            return;
        }
        let initial_scan = self.scan_remaining.min(limits.1);
        let mut scan = initial_scan;
        let (title, title_cut) = sanitize(title, self.remaining().min(256), &mut scan);
        self.bytes += title.len();
        let (body, body_cut) = sanitize(body, self.remaining().min(limits.0), &mut scan);
        self.scan_remaining -= initial_scan - scan;
        self.bytes += body.len();
        self.omitted |= title_cut || body_cut;
        self.sections.push(Section {
            title,
            body,
            kind,
            color,
            tool_call: None,
        });
    }

    fn reasoning(&mut self, title: &str, body: &str, reserved: usize, tail_reserve: usize) {
        if self.reasoning_remaining <= title.len() || self.reasoning_scan_remaining == 0 {
            self.omitted = true;
            return;
        }
        let before = self.bytes;
        let scan_before = self.scan_remaining;
        let available = self
            .reasoning_remaining
            .saturating_sub(title.len() + tail_reserve)
            .min(self.remaining().saturating_sub(reserved + title.len()));
        self.limited_section(
            title,
            body,
            Kind::Reasoning,
            Color::DarkGray,
            (available, self.reasoning_scan_remaining.min(8 * 1024)),
        );
        self.reasoning_remaining = self.reasoning_remaining.saturating_sub(self.bytes - before);
        self.reasoning_scan_remaining = self
            .reasoning_scan_remaining
            .saturating_sub(scan_before - self.scan_remaining);
    }

    fn content(&mut self, blocks: &[ContentBlock], kind: Kind, color: Color, interrupted: bool) {
        let mut pending_calls = blocks
            .iter()
            .take(MAX_BLOCKS)
            .filter(|block| matches!(block, ContentBlock::ToolCall { .. }))
            .count();
        for block in blocks.iter().take(MAX_BLOCKS) {
            if self.remaining() < 64 || self.scan_remaining == 0 {
                self.omitted = true;
                break;
            }
            // Retain request metadata even when a preceding answer is large.
            let reserved = pending_calls.min(8) * 256;
            let scan_limit = self
                .scan_remaining
                .saturating_sub(pending_calls.min(8) * 512);
            match block {
                ContentBlock::Text { text } => self.limited_section(
                    "",
                    text,
                    kind,
                    color,
                    (self.remaining().saturating_sub(reserved), scan_limit),
                ),
                ContentBlock::TextBlob {
                    source,
                    preview,
                    kind: blob_kind,
                } => {
                    let reference = format!(
                        "[Full saved text: {} bytes; blob {}]",
                        source.byte_length,
                        fragment(&source.sha256)
                    );
                    if *blob_kind == TextBlobKind::Thinking {
                        self.reasoning(
                            "Reasoning",
                            preview,
                            reserved + reference.len(),
                            reference.len(),
                        );
                        self.reasoning("", &reference, reserved, 0);
                    } else {
                        self.limited_section(
                            "",
                            preview,
                            kind,
                            color,
                            (
                                self.remaining().saturating_sub(reserved + reference.len()),
                                scan_limit,
                            ),
                        );
                        self.section("", &reference, kind, color);
                    }
                }
                ContentBlock::Thinking { text } => {
                    self.reasoning("Reasoning", text, reserved, 0);
                }
                ContentBlock::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    pending_calls = pending_calls.saturating_sub(1);
                    if !interrupted {
                        let count = self.sections.len();
                        self.section(&tool_title(name, arguments), "", Kind::Tool, MESSAGE_TEXT);
                        if self.sections.len() > count && call_id.len() <= 1024 {
                            self.sections[count].tool_call = Some(call_id.clone());
                        }
                        continue;
                    }
                    let title = format!(
                        "Unexecuted tool fragment: {} [{}]",
                        fragment(name),
                        fragment(call_id)
                    );
                    let body_limit = self
                        .remaining()
                        .saturating_sub(pending_calls.min(8) * 256 + title.len().min(256))
                        .min(8 * 1024);
                    let (json, cut) = json_preview(arguments, body_limit);
                    self.omitted |= cut;
                    self.limited_section(
                        &title,
                        &json,
                        Kind::Tool,
                        Color::Yellow,
                        (
                            body_limit,
                            self.scan_remaining
                                .saturating_sub(pending_calls.min(8) * 512),
                        ),
                    );
                }
                ContentBlock::Image { source } => {
                    let body = format!(
                        "[Image: {}, {} bytes, blob {}]",
                        fragment(&source.media_type),
                        source.byte_length,
                        fragment(&source.sha256)
                    );
                    self.section("", &body, kind, color);
                }
                ContentBlock::Resource {
                    source,
                    description,
                } => {
                    let body = format!(
                        "[Resource: {}; {}, {} bytes; blob {}]",
                        fragment(description),
                        fragment(&source.media_type),
                        source.byte_length,
                        fragment(&source.sha256)
                    );
                    self.section("", &body, kind, color);
                }
                ContentBlock::Skill {
                    name,
                    source_path,
                    source,
                } => {
                    let body = format!(
                        "Loaded skill: {}\nSource: {}\n[Saved body: {} bytes; blob {}]",
                        fragment(name),
                        fragment(source_path),
                        source.byte_length,
                        fragment(&source.sha256)
                    );
                    self.section("", &body, kind, color);
                }
            }
        }
        self.omitted |= blocks.len() > MAX_BLOCKS;
    }

    fn finish(mut self, id: NodeId, role: Option<Role>) -> Entry {
        if self.omitted {
            self.sections.push(Section {
                title: String::new(),
                body: TRUNCATED.trim_start_matches('\n').into(),
                kind: Kind::Plain,
                color: Color::DarkGray,
                tool_call: None,
            });
            self.bytes += TRUNCATED.len();
        }
        Entry {
            id,
            role,
            tool_result: None,
            tool_error: false,
            sections: self.sections,
            bytes: self.bytes,
        }
    }
}

fn preview(node: &ConversationNode) -> Entry {
    let mut builder = Builder::new();
    let mut role = None;
    match &node.payload {
        NodePayload::Message(message) => {
            role = Some(message.role);
            let (title, kind, color) = match message.role {
                Role::User | Role::Assistant => (String::new(), Kind::Plain, MESSAGE_TEXT),
                Role::Tool => (
                    format!(
                        "Tool result [{}]",
                        fragment(message.tool_call_id.as_deref().unwrap_or("unknown call"))
                    ),
                    Kind::Tool,
                    Color::Yellow,
                ),
                Role::System => (String::new(), Kind::Plain, Color::DarkGray),
            };
            if !title.is_empty() {
                builder.section(&title, "", kind, color);
            }
            if message.role != Role::System {
                builder.content(&message.content, kind, color, false);
            }
        }
        NodePayload::InterruptedAssistant {
            content,
            reason,
            partial_response,
            ..
        } => {
            builder.section(
                "Interrupted assistant output (not executed)",
                reason,
                Kind::Plain,
                Color::Red,
            );
            builder.content(content, Kind::Plain, Color::White, true);
            if !partial_response.is_null() {
                builder.section(
                    "",
                    "Incomplete provider details remain in saved history.",
                    Kind::Plain,
                    Color::DarkGray,
                );
            }
        }
        NodePayload::SystemPatch(_) | NodePayload::ContextEdit { .. } => {}
        NodePayload::Compaction { summary, .. } => {
            builder.section("Context compacted", summary, Kind::Plain, Color::DarkGray);
        }
        NodePayload::BranchSummary { summary, .. } => {
            builder.section("Branch summary", summary, Kind::Plain, Color::DarkGray);
        }
        NodePayload::CustomMessage {
            kind,
            content,
            display,
        } => {
            if *display {
                builder.section(&fragment(kind), "", Kind::Plain, Color::Magenta);
                builder.content(content, Kind::Plain, Color::White, false);
            }
        }
        NodePayload::ImportedMetadata(_) => {}
        NodePayload::ImportedOpaque { source_format, .. } => builder.section(
            "Imported entry",
            &format!(
                "Unsupported {} payload remains in saved history.",
                fragment(source_format)
            ),
            Kind::Plain,
            Color::DarkGray,
        ),
    }
    let mut entry = builder.finish(node.id, role);
    if let NodePayload::Message(message) = &node.payload
        && message.role == Role::Tool
    {
        entry.tool_result = message
            .tool_call_id
            .as_ref()
            .filter(|id| id.len() <= 1024)
            .cloned();
        entry.tool_error = matches!(message.content.first(), Some(ContentBlock::Text { text }) if text == "Tool reported an error:\n");
    }
    entry
}

fn tool_title(name: &str, arguments: &serde_json::Value) -> String {
    let argument = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    if name == "bash" {
        return argument("command")
            .map(|command| format!("$ {}", fragment(command)))
            .unwrap_or_else(|| "bash".into());
    }
    let target = match name {
        "grep" | "find" => argument("pattern"),
        _ => argument("path"),
    };
    let name = fragment(name);
    target.map_or_else(
        || name.clone(),
        |target| format!("{name} {}", fragment(target)),
    )
}

fn fragment(text: &str) -> String {
    let mut scan = 1024;
    let (text, _) = sanitize(text, 160, &mut scan);
    text.replace('\n', " ")
}

/// Sanitize untrusted terminal content, with bounded input scanning and output.
/// Newlines survive; tabs become four spaces. ANSI control sequences are removed.
pub(crate) fn safe_text(text: &str) -> String {
    let mut scan = MAX_SCAN_BYTES;
    let (mut output, truncated) = sanitize(text, MAX_NODE_BYTES, &mut scan);
    if truncated {
        let mut end = output.len().min(MAX_NODE_BYTES - TRUNCATED.len());
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
        output.push_str(TRUNCATED);
    }
    output
}

/// Wrap a bounded transient preview using the same terminal-safe path as history.
pub(crate) fn wrap_preview(text: &str, width: u16) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut rows = Rows::default();
    rows.wrapped(&safe_text(text), width, Style::default().fg(Color::White));
    rows.finish(width)
}

#[derive(Clone, Copy)]
enum Escape {
    Normal,
    Start,
    Csi,
    String { osc: bool, escaped: bool },
}

fn sanitize(text: &str, limit: usize, scan_remaining: &mut usize) -> (String, bool) {
    let mut output = String::new();
    let mut state = Escape::Normal;
    for character in text.chars() {
        let size = character.len_utf8();
        if size > *scan_remaining {
            return (output, true);
        }
        *scan_remaining -= size;
        match state {
            Escape::Start => {
                state = match character {
                    '[' => Escape::Csi,
                    ']' => Escape::String {
                        osc: true,
                        escaped: false,
                    },
                    'P' | 'X' | '^' | '_' => Escape::String {
                        osc: false,
                        escaped: false,
                    },
                    '\u{1b}' => Escape::Start,
                    _ => Escape::Normal,
                };
                continue;
            }
            Escape::Csi => {
                if ('@'..='~').contains(&character) {
                    state = Escape::Normal;
                } else if character == '\u{1b}' {
                    state = Escape::Start;
                }
                continue;
            }
            Escape::String { osc, escaped } => {
                if (osc && character == '\u{07}')
                    || character == '\u{9c}'
                    || (escaped && character == '\\')
                {
                    state = Escape::Normal;
                } else {
                    state = Escape::String {
                        osc,
                        escaped: character == '\u{1b}',
                    };
                }
                continue;
            }
            Escape::Normal => {}
        }
        match character {
            '\u{1b}' => state = Escape::Start,
            '\u{9b}' => state = Escape::Csi,
            '\u{9d}' => {
                state = Escape::String {
                    osc: true,
                    escaped: false,
                };
            }
            '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => {
                state = Escape::String {
                    osc: false,
                    escaped: false,
                };
            }
            '\t' => {
                if output.len().saturating_add(4) > limit {
                    return (output, true);
                }
                output.push_str("    ");
            }
            '\n' | '\u{2028}' | '\u{2029}' => {
                if output.len() == limit {
                    return (output, true);
                }
                output.push('\n');
            }
            c if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') => {}
            c => {
                if output.len().saturating_add(size) > limit {
                    return (output, true);
                }
                output.push(c);
            }
        }
    }
    (output, false)
}

fn json_preview(value: &serde_json::Value, limit: usize) -> (String, bool) {
    struct Prefix {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl Write for Prefix {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let count = self.limit.saturating_sub(self.bytes.len()).min(bytes.len());
            self.bytes.extend_from_slice(&bytes[..count]);
            if count < bytes.len() {
                return Err(std::io::Error::other("preview limit"));
            }
            Ok(count)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut prefix = Prefix {
        bytes: Vec::new(),
        limit,
    };
    let truncated = serde_json::to_writer(&mut prefix, value).is_err();
    (
        String::from_utf8_lossy(&prefix.bytes).into_owned(),
        truncated,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use strapon_types::{BlobRef, BranchId, Message, RunId, SessionId, SystemPatch};

    fn node(payload: NodePayload) -> ConversationNode {
        ConversationNode {
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload,
            created_at: 1,
        }
    }

    fn lines(transcript: &mut Transcript, width: u16) -> String {
        transcript
            .rows(width)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn terminal_controls_and_complete_escape_sequences_never_reach_the_screen() {
        let raw = "hello\x1b[31m red\x1b[0m\x1b]8;;https://bad.invalid\x07link\x1b]8;;\x1b\\\x1bPprivate payload\x1b\\\0\r\x7f\u{009b}2J\u{009d}title\u{009c}\u{202e} safe\n\tend";
        assert_eq!(safe_text(raw), "hello redlink safe\n    end");
        assert!(safe_text(raw).chars().all(|c| !c.is_control() || c == '\n'));
        let mut transcript = Transcript::new();
        transcript.append(&node(NodePayload::Message(Message::text(
            Role::Assistant,
            raw,
        ))));
        let rendered = lines(&mut transcript, 80);
        assert!(rendered.contains("hello redlink safe"));
        assert!(!rendered.contains("private payload"));
        assert!(!rendered.contains("bad.invalid"));
    }

    #[test]
    fn graphemes_wrap_without_splitting_and_all_rows_fit() {
        let text = "界e\u{301}👩‍💻ab\nshort";
        let mut transcript = Transcript::new();
        transcript.append(&node(NodePayload::Message(Message::text(Role::User, text))));
        for width in [1, 2, 3, 8] {
            let rows = transcript.rows(width);
            assert!(rows.iter().all(|row| row.width() <= usize::from(width)));
            if width >= 2 {
                assert!(rows.iter().any(|row| row.to_string().contains("e\u{301}")));
                assert!(rows.iter().any(|row| row.to_string().contains("👩‍💻")));
            }
        }
    }

    #[test]
    fn reasoning_and_tool_bodies_collapse_without_hiding_their_presence() {
        let mut assistant = Message::text(Role::Assistant, "final text");
        assistant.content.insert(
            0,
            ContentBlock::Thinking {
                text: "private reasoning body".into(),
            },
        );
        assistant.content.push(ContentBlock::ToolCall {
            call_id: "call-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"requested-file"}),
        });
        let mut tool = Message::text(Role::Tool, "tool output body");
        tool.tool_call_id = Some("call-1".into());
        let mut transcript = Transcript::new();
        transcript.replace(&[
            node(NodePayload::Message(assistant)),
            node(NodePayload::Message(tool)),
        ]);
        transcript.set_visibility(false, false);
        let collapsed = lines(&mut transcript, 120);
        assert!(collapsed.contains("Thinking..."));
        assert!(collapsed.contains("read requested-file"));
        assert!(!collapsed.contains("Tool result"));
        assert!(!collapsed.contains("private reasoning body"));
        assert!(!collapsed.contains("tool output body"));
        assert!(collapsed.contains("final text"));
        transcript.set_visibility(true, true);
        let expanded = lines(&mut transcript, 120);
        assert!(expanded.contains("private reasoning body"));
        assert!(expanded.contains("requested-file"));
        assert!(expanded.contains("tool output body"));
    }

    #[test]
    fn pi_chat_rows_omit_role_headings_and_internal_prompt_patches() {
        let mut transcript = Transcript::new();
        transcript.replace(&[
            node(NodePayload::SystemPatch(SystemPatch {
                text: Some("internal configuration".into()),
                ..SystemPatch::default()
            })),
            node(NodePayload::Message(Message::text(Role::User, "Hello"))),
            node(NodePayload::Message(Message::text(Role::Assistant, "Hi"))),
        ]);
        let rows = transcript.rows(12);
        assert_eq!(
            rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "            ",
                " Hello      ",
                "            ",
                "",
                " Hi",
                ""
            ],
        );
        assert_eq!(rows[1].style.bg, Some(USER_BACKGROUND));
        assert_eq!(rows[4].style.bg, None);
    }

    #[test]
    fn long_reasoning_cannot_hide_the_answer_or_later_tool_requests() {
        for reasoning in [
            "r".repeat(32 * 1024),
            format!("\x1b]{}", "x".repeat(MAX_SCAN_BYTES)),
        ] {
            let mut assistant = Message::text(Role::Assistant, "THE ANSWER");
            assistant.content.insert(
                0,
                ContentBlock::Thinking {
                    text: reasoning.clone(),
                },
            );
            assistant
                .content
                .insert(0, ContentBlock::Thinking { text: reasoning });
            assistant.content.push(ContentBlock::ToolCall {
                call_id: "call-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path":"next"}),
            });
            let mut transcript = Transcript::new();
            transcript.append(&node(NodePayload::Message(assistant)));
            for thinking in [false, true] {
                transcript.set_visibility(thinking, true);
                let output = lines(&mut transcript, 80);
                assert!(output.contains("THE ANSWER"));
                assert!(output.contains("read next"));
                assert!(transcript.entries[0].bytes <= MAX_NODE_BYTES);
            }
        }
        let mut assistant = Message::text(Role::Assistant, "a".repeat(32 * 1024));
        assistant.content.push(ContentBlock::ToolCall {
            call_id: "call-2".into(),
            name: "write".into(),
            arguments: serde_json::json!({"path":"next"}),
        });
        let mut transcript = Transcript::new();
        transcript.append(&node(NodePayload::Message(assistant)));
        assert!(lines(&mut transcript, 80).contains("write next"));
        let mut assistant = Message::text(
            Role::Assistant,
            format!("\x1b]{}", "x".repeat(MAX_SCAN_BYTES * 2)),
        );
        assistant.content.push(ContentBlock::ToolCall {
            call_id: "call-3".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"next"}),
        });
        let mut transcript = Transcript::new();
        transcript.append(&node(NodePayload::Message(assistant)));
        assert!(lines(&mut transcript, 80).contains("read next"));
    }

    #[test]
    fn transient_preview_wraps_safely_and_stays_bounded() {
        let rows = wrap_preview("界e\u{301}\x1b[31m safe", 3);
        assert!(rows.iter().all(|row| row.width() <= 3));
        assert!(rows.iter().any(|row| row.to_string().contains("e\u{301}")));
        assert!(rows.iter().all(|row| !row.to_string().contains('\x1b')));
        assert!(wrap_preview(&"x".repeat(128 * 1024), 1).len() <= MAX_ROWS);
    }

    #[test]
    fn interrupted_payload_is_diagnostic_and_hidden_custom_messages_stay_hidden() {
        let mut transcript = Transcript::new();
        transcript.replace(&[
            node(NodePayload::InterruptedAssistant {
                run_id: RunId::new(),
                content: vec![
                    ContentBlock::text("partial response"),
                    ContentBlock::ToolCall {
                        call_id: "incomplete".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({"path":"not-executed"}),
                    },
                ],
                model: None,
                usage: None,
                reason: "stream ended".into(),
                partial_response: serde_json::json!({"raw_tool_argument":"secret fragment"}),
            }),
            node(NodePayload::CustomMessage {
                kind: "hidden".into(),
                content: vec![ContentBlock::text("hidden payload")],
                display: false,
            }),
            node(NodePayload::Compaction {
                summary: "retained summary".into(),
                first_kept: None,
                source_revision: 1,
                system_checkpoint: SystemPatch::default(),
            }),
        ]);
        let output = lines(&mut transcript, 120);
        assert!(output.contains("Interrupted assistant output (not executed)"));
        assert!(output.contains("Unexecuted tool fragment: write"));
        assert!(!output.contains("Tool request: write"));
        assert!(!output.contains("secret fragment"));
        assert!(!output.contains("hidden payload"));
        assert!(output.contains("Context compacted\nretained summary"));
    }

    #[test]
    fn skill_and_large_text_references_render_metadata_without_expanding_bodies() {
        let reference = BlobRef {
            sha256: "b".repeat(64),
            byte_length: 1_000_000,
            media_type: "text/plain".into(),
        };
        let mut message = Message::text(Role::Assistant, "visible response");
        message.content.extend([
            ContentBlock::TextBlob {
                source: reference.clone(),
                preview: "saved reasoning preview".into(),
                kind: TextBlobKind::Thinking,
            },
            ContentBlock::Skill {
                name: "fix-slop".into(),
                source_path: "/skills/\x1b[31mfix-slop/SKILL.md".into(),
                source: reference,
            },
        ]);
        let mut transcript = Transcript::new();
        transcript.append(&node(NodePayload::Message(message)));
        transcript.set_visibility(false, false);
        let hidden = lines(&mut transcript, 120);
        assert!(!hidden.contains("saved reasoning preview"));
        assert!(hidden.contains("Loaded skill: fix-slop"));
        assert!(hidden.contains("Source: /skills/fix-slop/SKILL.md"));
        assert!(hidden.len() < 1024);
        transcript.set_visibility(true, true);
        let shown = lines(&mut transcript, 120);
        assert!(shown.contains("saved reasoning preview"));
        assert!(shown.contains("Full saved text: 1000000 bytes"));
    }

    #[test]
    fn node_and_row_limits_preserve_latest_content_and_explain_omissions() {
        let mut transcript = Transcript::new();
        let huge = "x".repeat(32 * 1024);
        let mut latest = None;
        for i in 0..MAX_NODES + 30 {
            let entry = node(NodePayload::Message(Message::text(
                Role::Assistant,
                format!("{i} {huge}"),
            )));
            latest = Some(entry.id);
            transcript.append(&entry);
        }
        assert!(transcript.len() <= MAX_NODES);
        assert!(transcript.bytes <= MAX_WINDOW_BYTES);
        assert!(
            transcript
                .entries
                .iter()
                .all(|entry| entry.bytes <= MAX_NODE_BYTES)
        );
        assert_eq!(transcript.latest_id(), latest);
        let rows = transcript.rows(1);
        assert!(rows.len() <= MAX_ROWS);
        assert_eq!(rows[0].to_string(), "[");
        let output = lines(&mut transcript, 120);
        assert!(output.contains("Preview truncated; full content remains in saved history."));
        assert!(!transcript.is_empty());
    }

    #[test]
    fn replacing_and_replayed_append_preserve_ids_and_invalidate_cached_rows() {
        let first = node(NodePayload::Message(Message::text(Role::User, "first")));
        let mut second = node(NodePayload::Message(Message::text(
            Role::Assistant,
            "second",
        )));
        second.parent = Some(first.id);
        let mut transcript = Transcript::new();
        transcript.replace(&[first.clone(), second.clone()]);
        assert_eq!(transcript.oldest_id(), Some(first.id));
        assert_eq!(transcript.latest_id(), Some(second.id));
        let cached = transcript.rows(80).as_ptr();
        assert_eq!(cached, transcript.rows(80).as_ptr());
        transcript.append(&second);
        assert_eq!(transcript.len(), 2);
        assert_eq!(cached, transcript.rows(80).as_ptr());
        transcript.replace(&[second]);
        assert!(lines(&mut transcript, 80).contains(HISTORY_NOTICE));
        transcript.replace(&[]);
        assert!(transcript.is_empty());
        assert!(transcript.rows(80).is_empty());
    }

    #[test]
    fn sanitizer_has_bounded_work_even_when_escape_payload_produces_no_text() {
        let input = format!("\x1b]0;{}\x07after", "x".repeat(MAX_SCAN_BYTES * 10));
        let output = safe_text(&input);
        assert_eq!(output, TRUNCATED);
        assert!(safe_text(&"界".repeat(MAX_NODE_BYTES)).len() <= MAX_NODE_BYTES);
        let (json, truncated) = json_preview(&serde_json::json!({"large":"界".repeat(10000)}), 101);
        assert!(truncated);
        assert!(json.len() <= 103); // Lossy UTF-8 may replace an incomplete scalar.
    }
}
