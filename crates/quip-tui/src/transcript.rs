//! Bounded transcript previews. The journal remains the full source of history.

mod session;
mod shell;
mod tool;

use crate::markdown::{MarkdownOptions, render_markdown};

use quip_types::{
    AgentMailOrigin, ContentBlock, ConversationNode, MailKind, NodeId, NodePayload, Role,
    TextBlobKind,
};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
};
use tool::{call_details, render_tool, tool_argument_preview};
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

const MUTED: Style = Style::new().add_modifier(Modifier::DIM);
const THINKING: Style = MUTED.add_modifier(Modifier::ITALIC);
const ACCENT: Style = Style::new().fg(Color::Magenta);
const WARNING: Style = Style::new().fg(Color::Yellow);
const ERROR: Style = Style::new().fg(Color::Red);

/// Styles shared by journal entries and the live preview. Default styles use
/// Pi's ANSI palette fallback when the terminal cannot report its colors.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TranscriptTheme {
    pub(crate) user: Style,
    pub(crate) custom: Style,
    pub(crate) tool_pending: Style,
    pub(crate) tool_success: Style,
    pub(crate) tool_error: Style,
    pub(crate) thinking: Style,
    pub(crate) tool_output: Style,
    pub(crate) tool_title: Style,
    pub(crate) accent: Style,
    pub(crate) error: Style,
    pub(crate) warning: Style,
}

impl Default for TranscriptTheme {
    fn default() -> Self {
        Self {
            user: Style::new(),
            custom: Style::new(),
            tool_pending: Style::new(),
            tool_success: Style::new(),
            tool_error: Style::new(),
            thinking: THINKING,
            tool_output: MUTED,
            tool_title: Style::new().add_modifier(Modifier::BOLD),
            accent: ACCENT,
            error: ERROR,
            warning: WARNING,
        }
    }
}

#[derive(Debug)]
enum Kind {
    Plain,
    Markdown,
    Reasoning,
    Skill,
    Tool(ToolPreview),
}

#[derive(Debug)]
struct Section {
    title: String,
    body: String,
    kind: Kind,
    color: Color,
}

#[derive(Debug)]
struct ToolPreview {
    id: Option<String>,
    detail: String,
    range: String,
}

/// `Failed` holds a failed model attempt's sanitized diagnostic; the entry is
/// drawn as Pi draws an assistant message whose `stopReason` is `"error"`.
enum EntryKind {
    User,
    Assistant,
    Failed(String),
    Diagnostic,
    Custom { collapsed: Option<&'static str> },
    Tool { id: Option<String>, failed: bool },
    Shell(shell::Card),
}

struct Entry {
    id: NodeId,
    kind: EntryKind,
    sections: Vec<Section>,
    bytes: usize,
}

struct Notice {
    after: Option<NodeId>,
    content: NoticeContent,
}

enum NoticeContent {
    Session(session::SessionInfo),
    Text(String),
    Status(String),
    Error(String),
    Panel(Panel),
    /// Whether the fullscreen keys apply.
    Hotkeys(bool),
}

/// A declarative extension panel, shown like Pi's custom message card.
struct Panel {
    label: String,
    title: String,
    lines: Vec<String>,
}

/// Stores sanitized previews of one history window, never the entire session.
pub(crate) struct Transcript {
    entries: VecDeque<Entry>,
    notices: VecDeque<Notice>,
    bytes: usize,
    earlier_history: bool,
    thinking: bool,
    tools: bool,
    theme: TranscriptTheme,
    cached_width: Option<u16>,
    cached_rows: Vec<Line<'static>>,
    cached_prompts: Vec<usize>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            notices: VecDeque::new(),
            bytes: 0,
            earlier_history: false,
            thinking: true,
            tools: false,
            theme: TranscriptTheme::default(),
            cached_width: None,
            cached_rows: Vec::new(),
            cached_prompts: Vec::new(),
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
        if self.contains_node(node.id) {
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

    pub(crate) fn assistant_preview_rows(
        &self,
        text: &str,
        thinking: &str,
        show_thinking: bool,
        width: u16,
    ) -> Vec<Line<'static>> {
        let mut rows = Rows::new(self.theme);
        let mut builder = Builder::new();
        builder.reasoning("", thinking, 2048, 0);
        builder.section("", text, Kind::Markdown, Color::Reset);
        let entry = builder.finish(NodeId::new(), EntryKind::Assistant);
        entry.render(&mut rows, width, show_thinking, false, |_| None);
        rows.finish(width)
    }

    pub(crate) fn tool_preview_rows(
        &self,
        name: &str,
        arguments: &str,
        width: u16,
    ) -> Vec<Line<'static>> {
        let mut rows = Rows::new(self.theme);
        let name = fragment(name);
        let arguments = safe_text(arguments);
        let parsed = serde_json::from_str(&arguments).ok();
        let (detail, range) = parsed
            .as_ref()
            .map(|json| call_details(&name, json))
            .unwrap_or_default();
        let arguments = if name == "write" {
            parsed
                .as_ref()
                .map(|json| tool_argument_preview(&name, json, MAX_NODE_BYTES).0)
                .unwrap_or_default()
        } else {
            arguments
        };
        let call = ToolPreview {
            id: None,
            detail,
            range,
        };
        render_tool(&mut rows, width, &name, &call, &arguments, None, self.tools);
        rows.finish(width)
    }

    pub(crate) fn shell_preview_rows(
        &self,
        record: &quip_types::UserShellRecord,
        spinner: char,
        width: u16,
    ) -> Vec<Line<'static>> {
        let mut rows = Rows::new(self.theme);
        shell::Card::live(record).render(&mut rows, width, self.tools, spinner);
        rows.finish(width)
    }

    // The terminal may discover theme colors after the first frame.
    pub(crate) fn set_theme(&mut self, theme: TranscriptTheme) {
        if self.theme != theme {
            self.theme = theme;
            self.cached_width = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The first prompt's text, when the window starts where the chat does.
    pub(crate) fn first_prompt(&self) -> Option<&str> {
        if self.earlier_history {
            return None;
        }
        self.entries
            .iter()
            .find(|entry| matches!(entry.kind, EntryKind::User))?
            .sections
            .iter()
            .map(|section| section.body.as_str())
            .find(|body| !body.trim().is_empty())
    }

    pub(crate) fn contains_node(&self, id: NodeId) -> bool {
        self.entries.iter().any(|entry| entry.id == id)
    }

    pub(crate) fn oldest_id(&self) -> Option<NodeId> {
        self.entries.front().map(|entry| entry.id)
    }

    pub(crate) fn latest_id(&self) -> Option<NodeId> {
        self.entries.back().map(|entry| entry.id)
    }

    pub(crate) fn clear_notices(&mut self) {
        self.notices.clear();
        self.cached_width = None;
    }

    /// Consecutive status updates share one line until another chat entry arrives.
    pub(crate) fn add_notice(&mut self, message: String, status: bool) {
        let message = safe_text(&message);
        self.push_notice(if status {
            NoticeContent::Status(message)
        } else {
            NoticeContent::Text(message)
        });
    }

    pub(crate) fn show_hotkeys(&mut self, fullscreen: bool) {
        self.push_notice(NoticeContent::Hotkeys(fullscreen));
    }

    /// Pi shows command and extension failures as error-colored lines.
    pub(crate) fn add_error(&mut self, message: String) {
        self.push_notice(NoticeContent::Error(safe_text(&message)));
    }

    /// Move the newest error line reading `message` below the entry `after`,
    /// for an error added before that entry reached the window.
    pub(crate) fn move_error(&mut self, message: &str, after: NodeId) {
        let message = safe_text(message);
        let index = self.notices.iter().rposition(
            |notice| matches!(&notice.content, NoticeContent::Error(text) if *text == message),
        );
        if let Some(mut notice) = index.and_then(|index| self.notices.remove(index)) {
            notice.after = Some(after);
            self.notices.push_back(notice);
            self.cached_width = None;
        }
    }

    /// Panel lines are untrusted display text; each is sanitized and kept on one row.
    pub(crate) fn add_panel(&mut self, label: &str, title: &str, lines: &[String]) {
        self.push_notice(NoticeContent::Panel(Panel {
            label: fragment(label),
            title: fragment(title),
            lines: lines
                .iter()
                .map(|line| safe_text(line).replace('\n', " "))
                .collect(),
        }));
    }

    fn push_notice(&mut self, content: NoticeContent) {
        let after = self.latest_id();
        self.cached_width = None;
        if matches!(content, NoticeContent::Status(_))
            && let Some(last) = self.notices.back_mut()
            && matches!(last.content, NoticeContent::Status(_))
            && last.after == after
        {
            last.content = content;
            return;
        }
        if self.notices.len() == 32 {
            self.notices.pop_front();
        }
        self.notices.push_back(Notice { after, content });
    }

    fn render_notices(&self, rows: &mut Rows, width: u16, after: Option<NodeId>) {
        for notice in self.notices.iter().filter(|notice| notice.after == after) {
            rows.push(Line::raw(""));
            // Pi draws these with `Text`, which wraps at word boundaries, so a
            // URL or config key stays on one row when it fits.
            match &notice.content {
                NoticeContent::Status(message) | NoticeContent::Text(message) => {
                    rows.padded(
                        message,
                        width,
                        crate::palette::role("dim"),
                        Style::default(),
                        true,
                    );
                }
                NoticeContent::Error(message) => {
                    rows.padded(message, width, rows.theme.error, Style::default(), true);
                }
                NoticeContent::Panel(panel) => {
                    let style = rows.theme.custom;
                    rows.blank(style);
                    let mut title = vec![Span::styled(
                        format!("[{}]", panel.label),
                        rows.theme.accent.add_modifier(Modifier::BOLD),
                    )];
                    if !panel.title.is_empty() {
                        title.push(Span::styled(
                            format!(" {}", panel.title),
                            style.add_modifier(Modifier::BOLD),
                        ));
                    }
                    rows.styled(&title, width, style, true);
                    if !panel.lines.is_empty() {
                        rows.blank(style);
                    }
                    for line in &panel.lines {
                        rows.padded(line, width, style, style, true);
                    }
                    rows.blank(style);
                }
                NoticeContent::Hotkeys(fullscreen) => rows.hotkeys(width, *fullscreen),
                NoticeContent::Session(info) => info.render(rows, width),
            }
        }
    }

    /// Rewrapping occurs only when the window, visibility, or width changes.
    pub(crate) fn rows(&mut self, width: u16) -> &[Line<'static>] {
        let width = width.max(1);
        if self.cached_width != Some(width) {
            let mut rows = Rows::new(self.theme);
            if self.earlier_history {
                rows.wrapped(HISTORY_NOTICE, width, Style::default().fg(Color::DarkGray));
            }
            if !self.earlier_history {
                self.render_notices(&mut rows, width, None);
            }
            let (results, consumed_results) = self.tool_results();
            for (entry_index, entry) in self.entries.iter().enumerate() {
                if !consumed_results.contains(&entry_index) {
                    entry.render(
                        &mut rows,
                        width,
                        self.thinking,
                        self.tools,
                        |section_index| {
                            results
                                .get(&(entry_index, section_index))
                                .map(|&index| &self.entries[index])
                        },
                    );
                }
                self.render_notices(&mut rows, width, Some(entry.id));
            }
            (self.cached_rows, self.cached_prompts) = rows.finish_with_marks(width);
            self.cached_width = Some(width);
        }
        &self.cached_rows
    }

    /// Rows from the last `rows` call where Pi places an OSC 133 prompt
    /// mark: the first row of each user message and of each assistant
    /// message without tool calls. Fullscreen prompt jumps stop there.
    pub(crate) fn prompt_rows(&self) -> &[usize] {
        &self.cached_prompts
    }

    fn tool_results(&self) -> (HashMap<(usize, usize), usize>, HashSet<usize>) {
        let mut pending: HashMap<&str, Vec<_>> = HashMap::new();
        let mut results = HashMap::new();
        let mut consumed = HashSet::new();
        for (entry_index, entry) in self.entries.iter().enumerate() {
            if let EntryKind::Tool { id: Some(id), .. } = &entry.kind
                && let Some(request) = pending.get_mut(id.as_str()).and_then(Vec::pop)
            {
                results.insert(request, entry_index);
                consumed.insert(entry_index);
            }
            for (section_index, section) in entry.sections.iter().enumerate() {
                if let Kind::Tool(ToolPreview { id: Some(id), .. }) = &section.kind {
                    pending
                        .entry(id)
                        .or_default()
                        .push((entry_index, section_index));
                }
            }
        }
        (results, consumed)
    }
}

impl Entry {
    fn render<'a>(
        &self,
        rows: &mut Rows,
        width: u16,
        thinking: bool,
        tools: bool,
        result: impl Fn(usize) -> Option<&'a Entry>,
    ) {
        if self.sections.is_empty()
            && !matches!(
                self.kind,
                EntryKind::Tool { .. } | EntryKind::Shell(_) | EntryKind::Failed(_)
            )
        {
            return;
        }
        let base = crate::palette::role("text");
        match &self.kind {
            EntryKind::User => {
                let style = rows.theme.user;
                rows.blank(base);
                let first = rows.pushed;
                rows.blank(style);
                rows.mark(first);
                for section in &self.sections {
                    rows.markdown(&section.body, width, style, true);
                }
                rows.blank(style);
            }
            EntryKind::Assistant | EntryKind::Diagnostic | EntryKind::Failed(_) => {
                let first = rows.pushed;
                let mut needs_spacer = true;
                let mut sections = self.sections.iter().peekable();
                while let Some(section) = sections.next() {
                    match &section.kind {
                        Kind::Tool(_) => {}
                        Kind::Reasoning => {
                            let mut paragraphs: Vec<_> = Some(section.body.trim())
                                .filter(|body| !body.is_empty())
                                .into_iter()
                                .collect();
                            while sections
                                .peek()
                                .is_some_and(|next| matches!(next.kind, Kind::Reasoning))
                            {
                                if let Some(next) = sections.next() {
                                    let body = next.body.trim();
                                    if !body.is_empty() {
                                        paragraphs.push(body);
                                    }
                                }
                            }
                            if paragraphs.is_empty() {
                                continue;
                            }
                            if needs_spacer {
                                rows.blank(base);
                            }
                            if thinking {
                                rows.markdown(
                                    &paragraphs.join("\n\n"),
                                    width,
                                    rows.theme.thinking,
                                    false,
                                );
                            } else {
                                rows.padded("Thinking...", width, rows.theme.thinking, base, false);
                            }
                            needs_spacer = true;
                        }
                        Kind::Skill => {
                            rows.blank(base);
                            let style = rows.theme.custom;
                            rows.blank(style);
                            let mut label = vec![
                                Span::styled(
                                    "[skill] ",
                                    rows.theme.accent.add_modifier(Modifier::BOLD),
                                ),
                                Span::raw(section.title.as_str()),
                            ];
                            if !tools {
                                label.push(Span::styled(" (ctrl+o to expand)", MUTED));
                            }
                            rows.styled(&label, width, style, true);
                            if tools {
                                rows.padded(&section.body, width, style, style, true);
                            }
                            rows.blank(style);
                            needs_spacer = true;
                        }
                        Kind::Markdown | Kind::Plain => {
                            if section.title.is_empty() && section.body.trim().is_empty() {
                                continue;
                            }
                            if needs_spacer {
                                rows.blank(base);
                            }
                            needs_spacer = false;
                            let style = Style::new().fg(section.color);
                            if !section.title.is_empty() {
                                rows.padded(
                                    &section.title,
                                    width,
                                    style.add_modifier(Modifier::BOLD),
                                    base,
                                    true,
                                );
                            }
                            if matches!(section.kind, Kind::Markdown) {
                                rows.markdown(section.body.trim(), width, base, false);
                            } else if !section.body.is_empty() {
                                rows.padded(&section.body, width, style, base, true);
                            }
                        }
                    }
                }
                // Each call of a failed reply takes the failure as its result.
                let failure = match &self.kind {
                    EntryKind::Failed(message) => Some(failed_result(message)),
                    _ => None,
                };
                let result = |index| failure.as_ref().or_else(|| result(index));
                // Pi renders the assistant's whole message before its tool cards,
                // even when the provider interleaves calls and text in one response.
                let mut tool_calls = false;
                for (index, section) in self.sections.iter().enumerate() {
                    if let Kind::Tool(call) = &section.kind {
                        tool_calls = true;
                        render_tool(
                            rows,
                            width,
                            &section.title,
                            call,
                            &section.body,
                            result(index),
                            tools,
                        );
                    }
                }
                if matches!(self.kind, EntryKind::Assistant) && !tool_calls {
                    rows.mark(first);
                }
                // Pi ends a failed reply without tool calls with its error.
                if let EntryKind::Failed(message) = &self.kind
                    && !tool_calls
                {
                    let message = if message.is_empty() {
                        "Unknown error"
                    } else {
                        message
                    };
                    rows.blank(base);
                    rows.padded(
                        &format!("Error: {message}"),
                        width,
                        rows.theme.error,
                        base,
                        true,
                    );
                    rows.mark(first);
                }
            }
            EntryKind::Custom { collapsed } => {
                let style = rows.theme.custom;
                rows.blank(base);
                rows.blank(style);
                for section in &self.sections {
                    if !section.title.is_empty() {
                        rows.padded(
                            &section.title,
                            width,
                            rows.theme.accent.add_modifier(Modifier::BOLD),
                            style,
                            true,
                        );
                        rows.blank(style);
                    }
                    if let Some(label) = collapsed.filter(|_| !tools) {
                        let spans = [
                            Span::raw(label),
                            Span::styled("ctrl+o", MUTED),
                            Span::raw(" to expand)"),
                        ];
                        rows.styled(&spans, width, style, true);
                        break;
                    }
                    rows.markdown(&section.body, width, style, false);
                }
                rows.blank(style);
            }
            EntryKind::Tool { id, .. } => {
                let call = ToolPreview {
                    id: None,
                    detail: id.as_deref().map(fragment).unwrap_or_default(),
                    range: String::new(),
                };
                render_tool(rows, width, "Tool result", &call, "", Some(self), tools);
            }
            EntryKind::Shell(card) => card.render(rows, width, tools, ' '),
        }
    }
}

/// The error result Pi gives each tool call of a failed reply.
fn failed_result(message: &str) -> Entry {
    Entry {
        id: NodeId::new(),
        kind: EntryKind::Tool {
            id: None,
            failed: true,
        },
        sections: vec![Section {
            title: String::new(),
            body: if message.is_empty() { "Error" } else { message }.to_owned(),
            kind: Kind::Plain,
            color: Color::Reset,
        }],
        bytes: 0,
    }
}

/// The tool calls a failed reply had started, as the executor saves them in
/// `partial_response.tool_calls`. Pi draws each as a tool box whose result is
/// the failure. Their partial arguments stay in saved blobs, so a box shows
/// the tool's name only. No box keeps its call ID, so no result pairs with it.
fn failed_calls(builder: &mut Builder, partial_response: &serde_json::Value) {
    let calls = partial_response
        .get("tool_calls")
        .and_then(serde_json::Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    for call in calls.iter().take(MAX_BLOCKS) {
        let name = call
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let call = ToolPreview {
            id: None,
            detail: String::new(),
            range: String::new(),
        };
        builder.section(&fragment(name), "", Kind::Tool(call), Color::Yellow);
    }
    builder.omitted |= calls.len() > MAX_BLOCKS;
}

fn bounded_call_id(id: &str) -> Option<String> {
    (!id.is_empty() && id.len() <= 256).then(|| id.to_owned())
}

#[derive(Default)]
struct Rows {
    rows: VecDeque<Line<'static>>,
    omitted: bool,
    theme: TranscriptTheme,
    /// Rows pushed so far, including any dropped from the front.
    pushed: usize,
    /// Pushed-row positions where a prompt starts.
    marks: Vec<usize>,
}

impl Rows {
    fn new(theme: TranscriptTheme) -> Self {
        Self {
            theme,
            ..Self::default()
        }
    }

    fn push(&mut self, line: Line<'static>) {
        self.rows.push_back(line);
        self.pushed += 1;
        if self.rows.len() > MAX_ROWS {
            self.rows.pop_front();
            self.omitted = true;
        }
    }

    fn wrapped(&mut self, text: &str, width: u16, style: Style) {
        for logical in text.split('\n') {
            self.wrap_spans(&[Span::styled(logical, style)], width, style, false, false);
        }
    }

    fn blank(&mut self, style: Style) {
        self.push(Line::styled(" ", style));
    }

    fn padded(&mut self, text: &str, width: u16, style: Style, base: Style, word_wrap: bool) {
        for logical in text.split('\n') {
            self.styled(&[Span::styled(logical, style)], width, base, word_wrap);
        }
    }

    fn hotkeys(&mut self, width: u16, fullscreen: bool) {
        // Pi 1.8.0 interactive-mode.js uses a bordered, padded Markdown table.
        let border = Line::styled(
            "─".repeat(usize::from(width)),
            crate::palette::role("border"),
        );
        self.push(border.clone());
        self.padded(
            "Keyboard Shortcuts",
            width,
            crate::palette::role("accent").add_modifier(Modifier::BOLD),
            Style::default(),
            false,
        );
        self.push(Line::raw(""));
        self.push(Line::raw(""));
        let mut bindings = include_str!("transcript/hotkeys.md").to_owned();
        // Pi has no fullscreen mode. Quip adds its keys only where they work.
        if fullscreen {
            bindings.push('\n');
            bindings.push_str(include_str!("transcript/hotkeys-fullscreen.md"));
        }
        if cfg!(target_os = "macos") {
            bindings = bindings.replace("Alt+", "Option+");
        }
        if crate::terminal::windows_keybindings() {
            // Pi 1.8.0 binds fewer fullscreen keys on Windows and WSL.
            for (key, windows) in [
                ("Ctrl+Up/Ctrl+Shift+Up", "Ctrl+Up"),
                ("Ctrl+Down/Ctrl+Shift+Down", "Ctrl+Down"),
                ("Ctrl+Shift+F", "Ctrl+F"),
            ] {
                bindings = bindings.replace(key, windows);
            }
        }
        self.markdown(&bindings, width, Style::default(), false);
        self.push(Line::raw(""));
        self.push(border);
    }

    fn markdown(&mut self, text: &str, width: u16, style: Style, user: bool) {
        let pad = width >= 4;
        let content_width = if pad { width - 2 } else { width };
        let options = if user {
            MarkdownOptions::user()
        } else {
            MarkdownOptions::default()
        };
        for mut line in render_markdown(text, content_width, style, options) {
            line.style = style.patch(line.style);
            if line.spans.is_empty() {
                self.blank(line.style);
            } else {
                if pad {
                    line.spans.insert(0, Span::raw(" "));
                }
                self.push(line);
            }
        }
    }

    fn styled(&mut self, spans: &[Span<'_>], width: u16, style: Style, word_wrap: bool) {
        self.wrap_spans(spans, width, style, word_wrap, true);
    }

    fn wrap_spans(
        &mut self,
        spans: &[Span<'_>],
        width: u16,
        style: Style,
        word_wrap: bool,
        padded: bool,
    ) {
        let full_width = usize::from(width.max(1));
        let pad = usize::from(padded && full_width >= 4);
        let width = full_width - pad * 2;

        let graphemes: Vec<_> = spans
            .iter()
            .flat_map(|span| {
                span.content.graphemes(true).map(move |text| {
                    let mut size = text.width();
                    let text = if size > width {
                        size = 1;
                        "\u{fffd}"
                    } else {
                        text
                    };
                    (text, size, span.style)
                })
            })
            .collect();
        let mut start = 0;
        loop {
            let mut end = start;
            let mut columns = 0;
            let mut last_break = None;
            let mut seen_word = false;
            for &(text, size, _) in &graphemes[start..] {
                if word_wrap && text == " " && seen_word {
                    last_break = Some(end);
                } else if text != " " {
                    seen_word = true;
                }
                if columns + size > width {
                    break;
                }
                columns += size;
                end += 1;
            }
            let mut next = end;
            if word_wrap
                && end < graphemes.len()
                && let Some(boundary) = last_break
            {
                end = boundary;
                while end > start && graphemes[end - 1].0 == " " {
                    end -= 1;
                }
                next = boundary + 1;
                while next < graphemes.len() && graphemes[next].0 == " " {
                    next += 1;
                }
            }
            let mut line = Vec::new();
            if pad > 0 {
                line.push(Span::raw(" "));
            }
            for &(text, _, span_style) in &graphemes[start..end] {
                if let Some(last) = line.last_mut().filter(|last| last.style == span_style) {
                    last.content.to_mut().push_str(text);
                } else {
                    line.push(Span::styled(text.to_owned(), span_style));
                }
            }
            if line.is_empty() {
                self.blank(style);
            } else {
                self.push(Line::from(line).style(style));
            }
            if next == graphemes.len() {
                break;
            }
            start = next;
        }
    }

    /// Mark a prompt at `row`, a value of `pushed` taken before rendering it.
    fn mark(&mut self, row: usize) {
        if row < self.pushed {
            self.marks.push(row);
        }
    }

    fn finish(self, width: u16) -> Vec<Line<'static>> {
        self.finish_with_marks(width).0
    }

    fn finish_with_marks(mut self, width: u16) -> (Vec<Line<'static>>, Vec<usize>) {
        let mut dropped = self.pushed - self.rows.len();
        let mut shift = 0;
        if self.omitted {
            // One row keeps the cache bound stable even on very narrow terminals.
            // The terminal will clip the notice to its available columns.
            if self.rows.len() == MAX_ROWS {
                self.rows.pop_front();
                dropped += 1;
            }
            let notice = clip_columns(ROW_NOTICE, usize::from(width));
            self.rows
                .push_front(Line::styled(notice, Style::default().fg(Color::DarkGray)));
            shift = 1;
        }
        let marks = self
            .marks
            .iter()
            .filter(|&&row| row >= dropped)
            .map(|row| row - dropped + shift)
            .collect();
        (self.rows.into_iter().collect(), marks)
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

    fn content(
        &mut self,
        blocks: &[ContentBlock],
        markdown: bool,
        color: Color,
        interrupted: bool,
    ) {
        let mut pending_calls = blocks
            .iter()
            .take(MAX_BLOCKS)
            .filter(|block| matches!(block, ContentBlock::ToolCall { .. }))
            .count();
        for block in blocks.iter().take(MAX_BLOCKS) {
            let kind = if markdown {
                Kind::Markdown
            } else {
                Kind::Plain
            };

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
                        self.section("", &reference, Kind::Plain, color);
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
                    let name = fragment(name);
                    let (detail, range) = call_details(&name, arguments);
                    let (detail, range) =
                        if detail.len() + range.len() + name.len() + 64 <= self.remaining() {
                            (detail, range)
                        } else {
                            (String::new(), String::new())
                        };
                    let id = bounded_call_id(call_id)
                        .filter(|id| {
                            id.len() + detail.len() + range.len() + name.len() + 64
                                <= self.remaining()
                        })
                        .filter(|_| !interrupted);
                    self.bytes += id.as_ref().map_or(0, String::len) + detail.len() + range.len();
                    let (title, kind) = if interrupted {
                        (format!("Unexecuted tool fragment: {name}"), Kind::Plain)
                    } else {
                        (name, Kind::Tool(ToolPreview { id, detail, range }))
                    };
                    let body_limit = self
                        .remaining()
                        .saturating_sub(pending_calls.min(8) * 256 + title.len().min(256))
                        .min(8 * 1024);
                    let (json, cut) = tool_argument_preview(&title, arguments, body_limit);
                    self.omitted |= cut;
                    self.limited_section(
                        &title,
                        &json,
                        kind,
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
                        "Source: {}\n[Saved body: {} bytes; blob {}]",
                        fragment(source_path),
                        source.byte_length,
                        fragment(&source.sha256)
                    );
                    self.section(&fragment(name), &body, Kind::Skill, color);
                }
            }
        }
        self.omitted |= blocks.len() > MAX_BLOCKS;
    }

    fn finish(mut self, id: NodeId, kind: EntryKind) -> Entry {
        if self.omitted {
            self.sections.push(Section {
                title: String::new(),
                body: TRUNCATED.trim_start_matches('\n').into(),
                kind: Kind::Plain,
                color: Color::DarkGray,
            });
            self.bytes += TRUNCATED.len();
        }
        Entry {
            id,
            kind,
            sections: self.sections,
            bytes: self.bytes,
        }
    }
}

fn preview(node: &ConversationNode) -> Entry {
    let mut builder = Builder::new();
    let mut kind = EntryKind::Diagnostic;
    match &node.payload {
        NodePayload::Message(message) => match message.role {
            Role::User => {
                kind = EntryKind::User;
                builder.content(&message.content, true, Color::Reset, false);
            }
            Role::Assistant => {
                kind = EntryKind::Assistant;
                builder.content(&message.content, true, Color::Reset, false);
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().and_then(bounded_call_id);
                let failed = matches!(message.content.first(), Some(ContentBlock::Text { text })
                    if text.trim_end_matches('\n') == "Tool reported an error:");
                builder.bytes += id.as_ref().map_or(0, String::len);
                kind = EntryKind::Tool { id, failed };
                builder.content(
                    &message.content[usize::from(failed)..],
                    false,
                    Color::Reset,
                    false,
                );
            }
            Role::System => {}
        },
        NodePayload::UserShell(result) => {
            let card = shell::Card::saved(result);
            builder.bytes = card.bytes();
            kind = EntryKind::Shell(card);
        }
        NodePayload::InterruptedAssistant {
            content,
            partial_response,
            failure: Some(failure),
            ..
        } => {
            // Pi's failed assistant message: the partial content, then the
            // error, with no interrupted-output header. The store keeps tool
            // calls out of `content`; the calls the reply had started are in
            // `partial_response`.
            builder.content(content, true, Color::Reset, true);
            failed_calls(&mut builder, partial_response);
            let message = safe_text(&failure.message);
            builder.bytes += message.len();
            kind = EntryKind::Failed(message);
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
            builder.content(content, true, Color::Reset, true);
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
            kind = EntryKind::Custom {
                collapsed: Some("Context compacted ("),
            };
            builder.section("[compaction]", summary, Kind::Markdown, Color::Reset);
        }
        NodePayload::BranchSummary { summary, .. } => {
            kind = EntryKind::Custom {
                collapsed: Some("Branch summary ("),
            };
            builder.section("[branch]", summary, Kind::Markdown, Color::Reset);
        }
        NodePayload::CustomMessage {
            kind: custom_kind,
            content,
            display,
        } => {
            if *display {
                kind = EntryKind::Custom { collapsed: None };
                builder.section(
                    &format!("[{}]", fragment(custom_kind)),
                    "",
                    Kind::Plain,
                    Color::Magenta,
                );
                builder.content(content, true, Color::Reset, false);
            }
        }
        NodePayload::AgentMail { items } => {
            kind = EntryKind::Custom { collapsed: None };
            builder.section("Agent activity", "", Kind::Plain, Color::Magenta);
            for item in items.iter().take(MAX_BLOCKS) {
                if builder.remaining() < 64 || builder.scan_remaining == 0 {
                    builder.omitted = true;
                    break;
                }
                let mail = &item.item.mail;
                let origin = match item.context.as_ref().map(|context| context.origin) {
                    Some(AgentMailOrigin::Agent) => "Agent",
                    Some(AgentMailOrigin::User) => "User",
                    None => "Legacy",
                };
                let mail_kind = match mail.kind {
                    MailKind::Update => "update",
                    MailKind::Question => "question",
                    MailKind::Answer => "answer",
                    MailKind::Redirect => "redirect",
                    MailKind::Result => "result",
                };
                builder.section(
                    &format!("{origin} {mail_kind} from {}", mail.from),
                    &mail.body,
                    Kind::Markdown,
                    Color::Reset,
                );
            }
            builder.omitted |= items.len() > MAX_BLOCKS;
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
    builder.finish(node.id, kind)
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

/// Rows for Pi's `Text` component with one column of padding: terminal-safe
/// text wrapped at word boundaries, a long word broken where it must be.
pub(crate) fn text_rows(text: &str, width: u16, style: Style) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut rows = Rows::default();
    rows.padded(&safe_text(text), width, style, Style::default(), true);
    rows.finish(width)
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
    use quip_types::{
        AgentInboxItem, AgentMail, AgentMailContext, BlobRef, BranchId, MailId, MailItem, Message,
        RunId, SessionId, SystemPatch,
    };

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
    fn status_lines_coalesce_between_messages_and_remain_in_transcript_order() {
        let mut transcript = Transcript::new();
        let first = node(NodePayload::Message(Message::text(
            Role::User,
            "first turn",
        )));
        let second = node(NodePayload::Message(Message::text(
            Role::User,
            "second turn",
        )));
        transcript.append(&first);
        transcript.add_notice("expanded".into(), true);
        transcript.add_notice("hidden".into(), true);
        transcript.add_notice("disk full".into(), false);
        transcript.add_notice("retry".into(), true);
        transcript.append(&second);
        transcript.add_notice("done".into(), true);
        transcript.replace(&[first, second]);
        let text = lines(&mut transcript, 80);
        assert!(!text.contains("expanded"));
        let offsets = [
            "first turn",
            "hidden",
            "disk full",
            "retry",
            "second turn",
            "done",
        ]
        .map(|needle| text.find(needle).unwrap());
        assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));
        transcript.clear_notices();
        assert!(!lines(&mut transcript, 80).contains("done"));
    }

    #[test]
    fn notices_wrap_at_word_boundaries_like_pi_text() {
        let mut transcript = Transcript::new();
        let url = "https://github.com/sam0x17/quip/issues";
        transcript.add_notice(format!("Report bugs and feature requests at {url}"), false);
        transcript.add_notice("Set [execution.auth] to sign requests".into(), true);
        transcript.add_error(format!("Error: Failed to export session: {url}"));
        let text = lines(&mut transcript, 44);
        let rows: Vec<&str> = text.lines().map(str::trim_end).collect();
        for expected in [
            " Report bugs and feature requests at",
            &format!(" {url}"),
            " Set [execution.auth] to sign requests",
            " Error: Failed to export session:",
        ] {
            assert!(rows.contains(&expected), "{expected:?} in {text}");
        }
        assert_eq!(rows.iter().filter(|row| row.contains(url)).count(), 2);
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
    fn prompt_rows_mark_user_messages_and_tool_free_assistant_replies() {
        let user = Message::text(Role::User, "First prompt");
        let mut calling = Message::text(Role::Assistant, "Looking.");
        calling.content.push(ContentBlock::ToolCall {
            call_id: "read-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"note.txt"}),
        });
        let reply = Message::text(Role::Assistant, "Final answer");
        let mut transcript = Transcript::new();
        transcript.replace(&[
            node(NodePayload::Message(user)),
            node(NodePayload::Message(calling)),
            node(NodePayload::Message(reply)),
            node(NodePayload::Message(Message::text(
                Role::User,
                "Second prompt",
            ))),
        ]);
        let rows: Vec<String> = transcript
            .rows(40)
            .iter()
            .map(ToString::to_string)
            .collect();
        let marks = transcript.prompt_rows().to_vec();
        assert_eq!(marks.len(), 3, "{rows:#?}");
        // The user's mark is its padded first row, directly above the text.
        assert!(rows[marks[0]].trim().is_empty());
        assert_eq!(rows[marks[0] + 1].trim(), "First prompt");
        // The assistant reply's mark is its leading spacer.
        assert!(rows[marks[1]].trim().is_empty());
        assert_eq!(rows[marks[1] + 1].trim(), "Final answer");
        assert_eq!(rows[marks[2] + 1].trim(), "Second prompt");
        assert!(!marks.iter().any(|&row| rows[row + 1].contains("Looking.")));
        assert!(marks.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn prompt_rows_follow_the_row_cap_and_its_notice() {
        let mut rows = Rows::default();
        for index in 0..MAX_ROWS + 10 {
            let first = rows.pushed;
            rows.push(Line::raw(format!("row {index}")));
            if index % 1000 == 0 {
                rows.mark(first);
            }
        }
        rows.mark(rows.pushed);
        let (lines, marks) = rows.finish_with_marks(80);
        assert_eq!(lines.len(), MAX_ROWS);
        assert!(
            lines[0]
                .to_string()
                .starts_with("[Earlier display rows omitted")
        );
        // Row 0 and the cap's overflow were dropped; a mark past the end is ignored.
        assert_eq!(marks.len(), 4);
        for row in marks {
            let text = lines[row].to_string();
            let index: usize = text.trim_start_matches("row ").parse().unwrap();
            assert_eq!(index % 1000, 0, "{text}");
        }
    }

    #[test]
    fn assistant_and_tool_rows_match_the_pi_reference_geometry() {
        let user = Message::text(Role::User, "Read note.txt then reply.");
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.content = vec![
            ContentBlock::Thinking {
                text: "I should use the fixture.".into(),
            },
            ContentBlock::ToolCall {
                call_id: "read-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path":"note.txt"}),
            },
        ];
        let mut tool = Message::text(Role::Tool, "A synthetic fixture line.");
        tool.tool_call_id = Some("read-1".into());
        let mut final_answer =
            Message::text(Role::Assistant, "Oracle **reply**.\n\n- alpha\n- beta");
        final_answer.content.insert(
            0,
            ContentBlock::Thinking {
                text: "I should use the fixture.".into(),
            },
        );
        let mut transcript = Transcript::new();
        transcript.replace(&[
            node(NodePayload::Message(user)),
            node(NodePayload::SystemPatch(SystemPatch::default())),
            node(NodePayload::Message(assistant)),
            node(NodePayload::Message(tool)),
            node(NodePayload::Message(final_answer)),
        ]);
        let muted_thinking = Style::new()
            .fg(Color::Rgb(150, 150, 150))
            .add_modifier(Modifier::ITALIC);
        let result_background = Color::Rgb(27, 49, 25);
        let user_background = Color::Rgb(25, 41, 76);
        transcript.set_theme(TranscriptTheme {
            user: Style::new().bg(user_background),
            tool_success: Style::new().bg(result_background),
            thinking: muted_thinking,
            ..TranscriptTheme::default()
        });
        let lines = transcript.rows(100);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.to_string().trim_end().to_owned())
                .collect::<Vec<_>>(),
            [
                "",
                "",
                " Read note.txt then reply.",
                "",
                "",
                " I should use the fixture.",
                "",
                "",
                " read note.txt",
                "",
                "",
                " I should use the fixture.",
                "",
                " Oracle reply.",
                "",
                " - alpha",
                " - beta",
            ]
        );
        assert_eq!(lines[1].style.bg, Some(user_background));
        assert_eq!(lines[2].style.bg, Some(user_background));
        assert_eq!(lines[3].style.bg, Some(user_background));
        assert_eq!(lines[5].style, muted_thinking);
        assert_eq!(lines[7].style.bg, Some(result_background));
        assert_eq!(lines[8].style.bg, Some(result_background));
        assert_eq!(lines[9].style.bg, Some(result_background));
        assert!(
            lines[8]
                .spans
                .iter()
                .any(|span| span.content == "read"
                    && span.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(lines[13].spans.iter().any(
            |span| span.content == "reply" && span.style.add_modifier.contains(Modifier::BOLD)
        ));

        transcript.set_visibility(true, true);
        assert!(
            self::lines(&mut transcript, 100)
                .contains(" read note.txt\n \n A synthetic fixture line.")
        );
    }

    #[test]
    fn tool_results_match_raw_ids_and_unmatched_results_survive_paging() {
        let mut request = Message::text(Role::Assistant, "");
        request.content = vec![
            ContentBlock::ToolCall {
                call_id: "call\x1b[31m".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path":"first.txt"}),
            },
            ContentBlock::ToolCall {
                call_id: "call".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path":"second.txt"}),
            },
        ];
        let results = [
            ("call", "second output"),
            ("call\x1b[31m", "first output"),
            ("paged-out", "earlier output"),
        ]
        .map(|(id, text)| {
            let mut message = Message::text(Role::Tool, text);
            message.tool_call_id = Some(id.into());
            node(NodePayload::Message(message))
        });
        let mut transcript = Transcript::new();
        transcript.append(&node(NodePayload::Message(request)));
        for result in &results {
            transcript.append(result);
        }
        transcript.set_visibility(true, true);
        let rendered = lines(&mut transcript, 80);
        assert!(rendered.contains("read first.txt\n \n first output"));
        assert!(rendered.contains("read second.txt\n \n second output"));
        assert!(rendered.contains("Tool result paged-out\n \n earlier output"));
        assert!(!rendered.contains('\x1b'));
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
                failure: None,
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
        assert!(output.contains("[compaction]"));
        assert!(output.contains("Context compacted (ctrl+o to expand)"));
        assert!(!output.contains("retained summary"));
        transcript.set_visibility(true, true);
        assert!(lines(&mut transcript, 120).contains("retained summary"));
    }

    fn failed_attempt(content: Vec<ContentBlock>, message: &str) -> ConversationNode {
        node(NodePayload::InterruptedAssistant {
            run_id: RunId::new(),
            content,
            model: None,
            usage: None,
            reason: format!("Backend: {message}"),
            partial_response: serde_json::json!({"raw_tool_argument":"secret fragment"}),
            failure: Some(quip_types::AttemptFailure {
                message: message.into(),
                cause: Some(quip_types::TransientCause::ServerError),
                retry_attempt: Some(1),
            }),
        })
    }

    fn trimmed(transcript: &mut Transcript, width: u16) -> Vec<String> {
        transcript
            .rows(width)
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    #[test]
    fn failed_attempts_end_with_pi_error_line_after_their_partial_content() {
        let mut transcript = Transcript::new();
        transcript.set_theme(TranscriptTheme {
            error: Style::new().fg(Color::Rgb(204, 102, 102)),
            ..TranscriptTheme::default()
        });
        transcript.replace(&[failed_attempt(
            vec![
                ContentBlock::Thinking {
                    text: "Planning the answer.".into(),
                },
                ContentBlock::text("Partial answer"),
            ],
            "Service Unavailable\x1b[31m",
        )]);
        let rows = trimmed(&mut transcript, 80);
        assert_eq!(
            rows,
            [
                "",
                " Planning the answer.",
                "",
                " Partial answer",
                "",
                " Error: Service Unavailable",
            ]
        );
        let lines = transcript.rows(80);
        let error = lines.last().unwrap();
        assert!(
            error
                .spans
                .iter()
                .any(|span| span.content == "Error: Service Unavailable"
                    && span.style.fg == Some(Color::Rgb(204, 102, 102))),
            "{error:?}"
        );
        // Like an accepted reply without tool calls, the failure is a prompt stop.
        assert_eq!(transcript.prompt_rows(), [0]);

        // A request that failed before any output shows only the error, and
        // an empty diagnostic reads as Pi's fallback.
        transcript.replace(&[failed_attempt(Vec::new(), "")]);
        assert_eq!(trimmed(&mut transcript, 80), ["", " Error: Unknown error"]);
    }

    /// A failed attempt as the executor's `persist_partial` saves it: tool
    /// calls only in `partial_response`, each with its arguments in a blob.
    fn failed_tool_attempt(text: &str, calls: &[(&str, &str)], message: &str) -> ConversationNode {
        let calls: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(index, (id, name))| {
                let blob = BlobRef {
                    sha256: "a".repeat(64),
                    byte_length: 24,
                    media_type: "text/plain".into(),
                };
                serde_json::json!({"index":index,"id":id,"name":name,"arguments_blob":blob})
            })
            .collect();
        let mut node = failed_attempt(vec![ContentBlock::text(text)], message);
        if let NodePayload::InterruptedAssistant {
            partial_response,
            failure: Some(failure),
            ..
        } = &mut node.payload
        {
            *partial_response = serde_json::json!({"tool_calls":calls,"finish_reason":"None"});
            failure.cause = Some(quip_types::TransientCause::StreamTruncated);
        }
        node
    }

    #[test]
    fn failed_attempt_tool_fragments_are_error_boxes_with_the_failure() {
        let mut transcript = Transcript::new();
        let error = Style::new().fg(Color::Rgb(204, 102, 102));
        let error_background = Color::Rgb(60, 30, 30);
        transcript.set_theme(TranscriptTheme {
            error,
            tool_error: Style::new().bg(error_background),
            ..TranscriptTheme::default()
        });
        transcript.replace(&[failed_tool_attempt(
            "Writing the file.",
            &[("fragment-1", "write"), ("fragment-2", "read")],
            "stream ended before [DONE]",
        )]);
        let rows = trimmed(&mut transcript, 80);
        assert_eq!(
            rows,
            [
                "",
                " Writing the file.",
                "",
                "",
                " write",
                "",
                " stream ended before [DONE]",
                "",
                "",
                "",
                " read",
                "",
                " stream ended before [DONE]",
                "",
            ]
        );
        let lines = transcript.rows(80);
        for row in [3, 4, 5, 6, 7, 9, 10, 11, 12, 13] {
            assert_eq!(lines[row].style.bg, Some(error_background), "row {row}");
        }
        // Pi colors a failed write's result as an error.
        assert!(
            lines[6]
                .spans
                .iter()
                .any(|span| span.content == "stream ended before [DONE]"
                    && span.style.fg == error.fg),
            "{:?}",
            lines[6]
        );
        // A reply with tool calls is not a prompt stop.
        assert!(transcript.prompt_rows().is_empty());

        // Expanded tool output shows nothing more: the arguments stay saved.
        transcript.set_visibility(true, true);
        assert_eq!(trimmed(&mut transcript, 80), rows);
    }

    #[test]
    fn failed_attempt_boxes_never_take_a_tool_result() {
        // A result with the failed call's ID and no accepted call to own it
        // stays a result of its own; the failed box keeps the failure.
        let mut result = Message::text(Role::Tool, "orphan output");
        result.tool_call_id = Some("call_0".into());
        let mut transcript = Transcript::new();
        transcript.replace(&[
            failed_tool_attempt("Reading.", &[("call_0", "read")], "Service Unavailable"),
            node(NodePayload::Message(result)),
        ]);
        transcript.set_visibility(true, true);
        let rows = trimmed(&mut transcript, 80);
        let failed = rows
            .iter()
            .position(|row| row == " read")
            .expect("failed call box");
        assert_eq!(rows[failed + 2], " Service Unavailable", "{rows:#?}");
        let result = rows
            .iter()
            .position(|row| row == " Tool result call_0")
            .expect("the result renders on its own");
        assert!(result > failed);
        assert_eq!(rows[result + 2], " orphan output", "{rows:#?}");
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("orphan output"))
                .count(),
            1
        );
    }

    #[test]
    fn coordinated_mail_renders_as_agent_activity_with_typed_provenance() {
        let recipient = SessionId::new();
        let sender = SessionId::new();
        let mail = |sequence, origin: Option<AgentMailOrigin>, kind, body: &str| {
            let id = MailId::new();
            AgentInboxItem {
                item: MailItem {
                    sequence,
                    mail: AgentMail {
                        id,
                        from: sender,
                        to: recipient,
                        reply_to: None,
                        kind,
                        body: body.into(),
                        attachments: Vec::new(),
                    },
                },
                context: origin.map(|origin| AgentMailContext {
                    id,
                    correlation_id: id,
                    origin,
                }),
            }
        };
        let mut transcript = Transcript::new();
        transcript.append(&node(NodePayload::AgentMail {
            items: vec![
                mail(
                    1,
                    Some(AgentMailOrigin::Agent),
                    MailKind::Question,
                    "Can we use UTF-8?\x1b]0;hidden title\x07",
                ),
                mail(2, Some(AgentMailOrigin::User), MailKind::Answer, "Yes."),
                mail(3, None, MailKind::Update, "Earlier correspondence."),
            ],
        }));
        assert!(matches!(
            transcript.entries[0].kind,
            EntryKind::Custom { collapsed: None }
        ));

        let output = lines(&mut transcript, 120);
        assert!(output.contains("Agent activity"));
        for label in ["Agent question", "User answer", "Legacy update"] {
            assert!(output.contains(&format!("{label} from {sender}")));
        }
        assert!(output.contains("Can we use UTF-8?"));
        assert!(output.contains("Earlier correspondence."));
        assert!(!output.contains("hidden title"));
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
        assert!(hidden.contains("[skill] fix-slop (ctrl+o to expand)"));
        assert!(!hidden.contains("Source: /skills/fix-slop/SKILL.md"));
        assert!(hidden.len() < 1024);
        transcript.set_visibility(true, true);
        let shown = lines(&mut transcript, 120);
        assert!(shown.contains("saved reasoning preview"));
        assert!(shown.contains("Source: /skills/fix-slop/SKILL.md"));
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
