//! A self-contained, script-free HTML page for reading a chat. Like the upstream
//! export, it has a tree of every entry beside the transcript. The active
//! branch comes first and every other branch follows it, so nothing in the
//! chat is left out. Every recorded string is escaped, Markdown passes through
//! a strict emitter that never copies raw HTML, the page forbids scripts and
//! remote loads through its content security policy, and images are embedded
//! as data URIs only after their bytes identify a supported image format.

mod skill;

use super::*;
use crate::session_tree;
use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::{borrow::Cow, collections::BTreeSet, rc::Rc};

/// Images above this size are named instead of embedded.
const MAX_HTML_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
/// Text attachments above this size show their recorded preview only.
const MAX_HTML_TEXT_BLOB_BYTES: u64 = 4 * 1024 * 1024;
const MAX_HEADER_MODELS: usize = 16;
/// Deeper tree levels share the last indentation column.
const MAX_TREE_INDENT: usize = 32;
/// Characters of entry text shown in the tree.
const TREE_PREVIEW_CHARS: usize = 100;
/// System prompts longer than this start collapsed.
const SYSTEM_PREVIEW_LINES: usize = 10;
const NONE: u32 = u32::MAX;
const ON_PATH: u8 = 1;
/// The entry sets system prompt state: a system patch or message, or a
/// compaction that carries a system checkpoint.
const SYSTEM: u8 = 2;

const ERROR_PREFIX: &str = "Tool reported an error:";

/// Identity for the header of a page rendered from a file rather than from a
/// stored chat, such as `quip --export`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HtmlHeader {
    /// The session ID recorded in the file.
    pub session_id: String,
    /// When the recorded session last changed, if the file says.
    pub updated_at: Option<TimestampMs>,
}

impl Store {
    /// Render a chat as one HTML file: the active branch, then every other
    /// branch, with a tree of all entries.
    pub fn export_session_html(
        &self,
        id: SessionId,
        blobs: &BlobStore,
        writer: impl Write,
        now: TimestampMs,
    ) -> Result<SessionExportSummary> {
        self.export_session_html_as(id, blobs, writer, now, None)
    }

    /// Render a chat, naming it with `header` instead of the stored chat.
    pub fn export_session_html_as(
        &self,
        id: SessionId,
        blobs: &BlobStore,
        writer: impl Write,
        now: TimestampMs,
        header: Option<&HtmlHeader>,
    ) -> Result<SessionExportSummary> {
        let snapshot = self.connection.unchecked_transaction()?;
        let result = write_html(&snapshot, id, blobs, writer, now, header);
        snapshot.commit()?;
        result
    }
}

#[derive(Default)]
struct Stats {
    user: u64,
    assistant: u64,
    tool_results: u64,
    custom: u64,
    compactions: u64,
    branch_summaries: u64,
    tool_calls: u64,
    usage: TokenUsage,
    models: BTreeSet<String>,
    more_models: bool,
}

impl Stats {
    fn add_usage(&mut self, usage: Option<&TokenUsage>) {
        if let Some(usage) = usage {
            self.usage.input = self.usage.input.saturating_add(usage.input);
            self.usage.output = self.usage.output.saturating_add(usage.output);
            self.usage.cache_read = self.usage.cache_read.saturating_add(usage.cache_read);
            self.usage.cache_write = self.usage.cache_write.saturating_add(usage.cache_write);
        }
    }

    fn add_model(&mut self, model: &str) {
        if self.models.contains(model) {
            return;
        }
        if self.models.len() >= MAX_HEADER_MODELS {
            self.more_models = true;
        } else {
            self.models.insert(model.to_owned());
        }
    }

    fn visit(&mut self, payload: &NodePayload) {
        match payload {
            NodePayload::Message(message) => {
                match message.role {
                    Role::User => self.user += 1,
                    Role::Assistant => self.assistant += 1,
                    Role::Tool => self.tool_results += 1,
                    Role::System => {}
                }
                self.tool_calls += message
                    .content
                    .iter()
                    .filter(|block| matches!(block, ContentBlock::ToolCall { .. }))
                    .count() as u64;
                if let Some(model) = &message.model {
                    self.add_model(model);
                }
                self.add_usage(message.usage.as_ref());
            }
            NodePayload::InterruptedAssistant { model, usage, .. } => {
                self.assistant += 1;
                if let Some(model) = model {
                    self.add_model(model);
                }
                self.add_usage(usage.as_ref());
            }
            NodePayload::CustomMessage { .. } | NodePayload::AgentMail { .. } => self.custom += 1,
            NodePayload::Compaction { .. } => self.compactions += 1,
            NodePayload::BranchSummary { .. } => self.branch_summaries += 1,
            NodePayload::ImportedMetadata(ImportedMetadata::Model { provider, model }) => {
                self.add_model(&format!("{provider}/{model}"));
            }
            NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage)) => {
                self.add_usage(Some(usage));
            }
            _ => {}
        }
    }
}

/// Hashes, counts, and bounds every byte of the page.
struct Page<W> {
    writer: W,
    hash: Sha256,
    bytes: u64,
}

impl<W: Write> Page<W> {
    fn raw(&mut self, value: &str) -> Result<()> {
        self.bytes += value.len() as u64;
        if self.bytes > MAX_SESSION_EXPORT_BYTES {
            return Err(exceeds_limit());
        }
        self.writer.write_all(value.as_bytes())?;
        self.hash.update(value.as_bytes());
        Ok(())
    }

    /// Write text with every markup-significant character escaped. Control
    /// characters other than tab and line breaks become U+FFFD.
    fn text(&mut self, value: &str) -> Result<()> {
        let mut start = 0;
        for (index, character) in value.char_indices() {
            let replacement = match character {
                '&' => "&amp;",
                '<' => "&lt;",
                '>' => "&gt;",
                '"' => "&quot;",
                '\'' => "&#39;",
                '\t' | '\n' | '\r' => continue,
                c if c.is_control() => "\u{fffd}",
                _ => continue,
            };
            self.raw(&value[start..index])?;
            self.raw(replacement)?;
            start = index + character.len_utf8();
        }
        self.raw(&value[start..])
    }

    fn element(&mut self, open: &str, value: &str, close: &str) -> Result<()> {
        self.raw(open)?;
        self.text(value)?;
        self.raw(close)
    }

    /// Render Markdown as the upstream export does, with line breaks kept. Raw HTML
    /// appears as text, links keep only safe schemes, and images show their
    /// description because the page loads nothing remote.
    fn markdown(&mut self, source: &str) -> Result<()> {
        let options =
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        let mut alignments = Vec::new();
        let mut cell = 0usize;
        let mut head = false;
        let mut links = Vec::new();
        self.raw("<div class=\"markdown-content\">")?;
        for event in Parser::new_ext(source, options) {
            match event {
                Event::Start(tag) => match tag {
                    Tag::Paragraph => self.raw("<p>")?,
                    Tag::Heading { level, .. } => self.raw(match level {
                        HeadingLevel::H1 => "<h1>",
                        HeadingLevel::H2 => "<h2>",
                        HeadingLevel::H3 => "<h3>",
                        HeadingLevel::H4 => "<h4>",
                        HeadingLevel::H5 => "<h5>",
                        HeadingLevel::H6 => "<h6>",
                    })?,
                    Tag::BlockQuote(_) => self.raw("<blockquote>")?,
                    Tag::CodeBlock(_) => self.raw("<pre><code>")?,
                    Tag::HtmlBlock => self.raw("<p class=\"markdown-html\">")?,
                    Tag::List(Some(1)) => self.raw("<ol>")?,
                    Tag::List(Some(start)) => self.raw(&format!("<ol start=\"{start}\">"))?,
                    Tag::List(None) => self.raw("<ul>")?,
                    Tag::Item => self.raw("<li>")?,
                    Tag::Table(columns) => {
                        alignments = columns;
                        self.raw("<table>")?;
                    }
                    Tag::TableHead => {
                        head = true;
                        cell = 0;
                        self.raw("<thead><tr>")?;
                    }
                    Tag::TableRow => {
                        cell = 0;
                        self.raw("<tr>")?;
                    }
                    Tag::TableCell => {
                        let class = match alignments.get(cell) {
                            Some(Alignment::Center) => " class=\"align-center\"",
                            Some(Alignment::Right) => " class=\"align-right\"",
                            _ => "",
                        };
                        cell += 1;
                        self.raw(&format!("<{}{class}>", if head { "th" } else { "td" }))?;
                    }
                    Tag::Emphasis => self.raw("<em>")?,
                    Tag::Strong => self.raw("<strong>")?,
                    Tag::Strikethrough => self.raw("<del>")?,
                    Tag::Link {
                        dest_url, title, ..
                    } => match safe_url(&dest_url) {
                        Some(url) => {
                            self.raw("<a rel=\"noopener noreferrer nofollow\" href=\"")?;
                            self.text(&url)?;
                            if !title.is_empty() {
                                self.raw("\" title=\"")?;
                                self.text(&title)?;
                            }
                            self.raw("\">")?;
                            links.push(true);
                        }
                        None => links.push(false),
                    },
                    Tag::Image { .. } => self.raw("<span class=\"markdown-image\">[image: ")?,
                    _ => {}
                },
                Event::End(tag) => match tag {
                    TagEnd::Paragraph | TagEnd::HtmlBlock => self.raw("</p>")?,
                    TagEnd::Heading(level) => self.raw(match level {
                        HeadingLevel::H1 => "</h1>",
                        HeadingLevel::H2 => "</h2>",
                        HeadingLevel::H3 => "</h3>",
                        HeadingLevel::H4 => "</h4>",
                        HeadingLevel::H5 => "</h5>",
                        HeadingLevel::H6 => "</h6>",
                    })?,
                    TagEnd::BlockQuote(_) => self.raw("</blockquote>")?,
                    TagEnd::CodeBlock => self.raw("</code></pre>")?,
                    TagEnd::List(true) => self.raw("</ol>")?,
                    TagEnd::List(false) => self.raw("</ul>")?,
                    TagEnd::Item => self.raw("</li>")?,
                    TagEnd::Table => self.raw("</tbody></table>")?,
                    TagEnd::TableHead => {
                        head = false;
                        self.raw("</tr></thead><tbody>")?;
                    }
                    TagEnd::TableRow => self.raw("</tr>")?,
                    TagEnd::TableCell => self.raw(if head { "</th>" } else { "</td>" })?,
                    TagEnd::Emphasis => self.raw("</em>")?,
                    TagEnd::Strong => self.raw("</strong>")?,
                    TagEnd::Strikethrough => self.raw("</del>")?,
                    TagEnd::Link => {
                        if links.pop() == Some(true) {
                            self.raw("</a>")?;
                        }
                    }
                    TagEnd::Image => self.raw("]</span>")?,
                    _ => {}
                },
                Event::Text(text)
                | Event::Html(text)
                | Event::InlineHtml(text)
                | Event::InlineMath(text)
                | Event::DisplayMath(text) => self.text(&text)?,
                Event::Code(code) => self.element("<code>", &code, "</code>")?,
                Event::SoftBreak | Event::HardBreak => self.raw("<br>")?,
                Event::Rule => self.raw("<hr>")?,
                Event::TaskListMarker(checked) => {
                    self.raw(if checked { "[x] " } else { "[ ] " })?
                }
                Event::FootnoteReference(name) => self.text(&format!("[^{name}]"))?,
            }
        }
        self.raw("</div>")
    }
}

/// The link rule: control characters are removed and only web, mail, phone
/// and FTP schemes, or relative references, become links.
fn safe_url(value: &str) -> Option<String> {
    let href: String = value
        .trim()
        .chars()
        .filter(|character| !matches!(character, '\0'..='\x1f' | '\x7f'))
        .collect();
    if href.is_empty() {
        return None;
    }
    let scheme_end = href.find(':');
    if let Some(end) = scheme_end {
        let scheme = &href[..end];
        let is_scheme = scheme
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "+.-".contains(character));
        if is_scheme
            && !["http", "https", "mailto", "tel", "ftp"]
                .iter()
                .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
        {
            return None;
        }
    }
    Some(href)
}

/// Format milliseconds since the Unix epoch as a UTC date and time.
pub(crate) fn utc(timestamp: TimestampMs) -> String {
    let seconds = timestamp / 1000;
    let days = (seconds / 86_400) as i64;
    let time = seconds % 86_400;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

fn tokens(value: u64) -> String {
    match value {
        0..1_000 => value.to_string(),
        1_000..1_000_000 => format!("{:.1}k", value as f64 / 1_000.0),
        _ => format!("{:.1}M", value as f64 / 1_000_000.0),
    }
}

fn bytes_label(value: u64) -> String {
    match value {
        0..1024 => format!("{value} B"),
        1024..1_048_576 => format!("{:.1} KiB", value as f64 / 1024.0),
        _ => format!("{:.1} MiB", value as f64 / 1_048_576.0),
    }
}

fn tool_failed(message: &Message) -> bool {
    matches!(message.content.first(), Some(ContentBlock::Text { text, .. })
        if text.trim_end_matches('\n') == ERROR_PREFIX)
}

/// Tree truncation: whitespace runs of tabs and newlines become spaces.
fn tree_text(text: &str) -> String {
    let normalized = text.replace(['\n', '\t', '\r'], " ");
    let normalized = normalized.trim();
    let mut characters = normalized.chars();
    let mut preview: String = characters.by_ref().take(TREE_PREVIEW_CHARS).collect();
    if characters.next().is_some() {
        preview.push_str("...");
    }
    preview
}

fn system_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The short description of a later system entry, such as
/// "instructions, project_context, -rules, tools +bash".
fn describe_system_update(patch: &SystemPatch) -> String {
    let mut parts = Vec::new();
    if patch.text.as_deref().is_some_and(|text| !text.is_empty()) {
        parts.push("instructions".to_owned());
    }
    for (name, value) in &patch.sections {
        parts.push(match value {
            Some(_) => name.clone(),
            None => format!("-{name}"),
        });
    }
    let tools: Vec<String> = patch
        .tools_added
        .iter()
        .map(|tool| format!("+{}", tool.name))
        .chain(patch.tools_removed.iter().map(|name| format!("-{name}")))
        .collect();
    if !tools.is_empty() {
        parts.push(format!("tools {}", tools.join(" ")));
    }
    parts.join(", ")
}

/// Parent links and flags for every entry, about 21 bytes each, so the tree
/// can be walked without holding any entry's contents.
#[derive(Default)]
struct Tree {
    ordinals: Vec<i64>,
    parents: Vec<u32>,
    first_child: Vec<u32>,
    next_sibling: Vec<u32>,
    flags: Vec<u8>,
    roots: Vec<u32>,
    leaf: Option<u32>,
    labels: HashMap<u32, String>,
}

impl Tree {
    fn load(c: &Connection, chat: &Session) -> Result<Self> {
        let mut tree = Self::default();
        let key = chat.id.to_string();
        let mut last_child = Vec::new();
        let mut statement = c.prepare(
            "SELECT n.ordinal, p.ordinal,
                    CASE json_extract(n.record, '$.payload.type')
                      WHEN 'system_patch' THEN 1
                      WHEN 'message' THEN json_extract(n.record, '$.payload.data.role') = 'system'
                      WHEN 'compaction' THEN
                        json_extract(n.record, '$.payload.data.system_checkpoint.text') IS NOT NULL
                        OR json_array_length(n.record, '$.payload.data.system_checkpoint.sections') > 0
                        OR json_array_length(n.record, '$.payload.data.system_checkpoint.tools_added') > 0
                      ELSE 0 END
             FROM nodes n LEFT JOIN nodes p ON p.id = n.parent_id AND p.session_id = n.session_id
             WHERE n.session_id = ?1 ORDER BY n.ordinal",
        )?;
        let mut rows = statement.query([&key])?;
        while let Some(row) = rows.next()? {
            let ordinal: i64 = row.get(0)?;
            let parent = row
                .get::<_, Option<i64>>(1)?
                .and_then(|parent| tree.index(parent))
                .unwrap_or(NONE);
            let system = row.get::<_, Option<i64>>(2)?.unwrap_or(0) != 0;
            let index = tree.ordinals.len() as u32;
            tree.ordinals.push(ordinal);
            tree.parents.push(parent);
            tree.first_child.push(NONE);
            tree.next_sibling.push(NONE);
            tree.flags.push(if system { SYSTEM } else { 0 });
            last_child.push(NONE);
            if parent == NONE {
                tree.roots.push(index);
            } else if last_child[parent as usize] == NONE {
                tree.first_child[parent as usize] = index;
                last_child[parent as usize] = index;
            } else {
                tree.next_sibling[last_child[parent as usize] as usize] = index;
                last_child[parent as usize] = index;
            }
        }
        drop(rows);
        drop(statement);
        let head: Option<i64> = c
            .query_row(
                "SELECT n.ordinal FROM branches b
                 JOIN nodes n ON n.id = b.head AND n.session_id = b.session_id
                 WHERE b.id = ?1 AND b.session_id = ?2",
                params![chat.active_branch.to_string(), key],
                |row| row.get(0),
            )
            .optional()?;
        tree.leaf = head.and_then(|head| tree.index(head));
        let mut cursor = tree.leaf.unwrap_or(NONE);
        while cursor != NONE && tree.flags[cursor as usize] & ON_PATH == 0 {
            tree.flags[cursor as usize] |= ON_PATH;
            cursor = tree.parents[cursor as usize];
        }
        // The newest label for each entry wins; an empty label removes it.
        let mut statement = c.prepare(
            "SELECT t.ordinal, json_extract(l.record, '$.payload.data.data.label')
             FROM nodes l JOIN nodes t
               ON t.id = json_extract(l.record, '$.payload.data.data.target')
              AND t.session_id = l.session_id
             WHERE l.session_id = ?1
               AND json_extract(l.record, '$.payload.type') = 'imported_metadata'
               AND json_extract(l.record, '$.payload.data.type') = 'label'
             ORDER BY l.ordinal DESC",
        )?;
        let mut rows = statement.query([&key])?;
        let mut seen = HashSet::new();
        while let Some(row) = rows.next()? {
            let Some(target) = tree.index(row.get(0)?) else {
                continue;
            };
            if seen.insert(target)
                && let Some(label) = row.get::<_, Option<String>>(1)?
            {
                let label = session_tree::label_preview(&label);
                if !label.is_empty() {
                    tree.labels.insert(target, label);
                }
            }
        }
        Ok(tree)
    }

    fn index(&self, ordinal: i64) -> Option<u32> {
        self.ordinals
            .binary_search(&ordinal)
            .ok()
            .map(|index| index as u32)
    }

    fn len(&self) -> usize {
        self.ordinals.len()
    }

    fn on_path(&self, index: u32) -> bool {
        self.flags[index as usize] & ON_PATH != 0
    }

    /// Children in recorded order, with the one on the active path first.
    fn children(&self, index: u32) -> Vec<u32> {
        let mut children = Vec::new();
        let mut child = self.first_child[index as usize];
        while child != NONE {
            children.push(child);
            child = self.next_sibling[child as usize];
        }
        children.sort_by_key(|child| !self.on_path(*child));
        children
    }

    /// Whether no ancestor sets system prompt state, so a system entry
    /// starts the prompt on its branch instead of updating it.
    fn leading_system(&self, index: u32) -> bool {
        let mut cursor = self.parents[index as usize];
        while cursor != NONE {
            if self.flags[cursor as usize] & SYSTEM != 0 {
                return false;
            }
            cursor = self.parents[cursor as usize];
        }
        true
    }

    /// The active path from its root to the leaf.
    fn path(&self) -> Vec<u32> {
        let mut path = Vec::new();
        let mut cursor = self.leaf.unwrap_or(NONE);
        while cursor != NONE {
            path.push(cursor);
            cursor = self.parents[cursor as usize];
        }
        path.reverse();
        path
    }
}

/// One row of the tree, with the indentation rules of the tree selector.
struct Row {
    index: u32,
    indent: usize,
    just_branched: bool,
    show_connector: bool,
    last: bool,
    /// Columns that continue a vertical line, bounded by [`MAX_TREE_INDENT`].
    gutters: Rc<Vec<(usize, bool)>>,
    virtual_root_child: bool,
}

fn tree_prefix(row: &Row, multiple_roots: bool) -> String {
    let display = if multiple_roots {
        row.indent.saturating_sub(1)
    } else {
        row.indent
    }
    .min(MAX_TREE_INDENT);
    let connector = row.show_connector && !row.virtual_root_child;
    let connector_position = connector.then(|| display.saturating_sub(1));
    let mut prefix = String::with_capacity(display * 3);
    for level in 0..display {
        let gutter = row.gutters.iter().find(|(position, _)| *position == level);
        let cell = match (gutter, connector_position) {
            (Some((_, true)), _) => "│  ",
            (Some((_, false)), _) => "   ",
            (None, Some(position)) if position == level => {
                if row.last {
                    "└─ "
                } else {
                    "├─ "
                }
            }
            _ => "   ",
        };
        prefix.push_str(cell);
    }
    prefix
}

fn load(c: &Connection, ordinal: i64) -> Result<ConversationNode> {
    let record: String = c.query_row(
        "SELECT record FROM nodes WHERE ordinal = ?1",
        [ordinal],
        |row| row.get(0),
    )?;
    check_record(&record)?;
    Ok(serde_json::from_str(&record)?)
}

struct Renderer<'a, W> {
    c: &'a Connection,
    blobs: &'a BlobStore,
    tree: &'a Tree,
    page: Page<W>,
    images: u64,
}

impl<W: Write> Renderer<'_, W> {
    fn anchor(&self, index: u32) -> String {
        format!("e-{}", self.tree.ordinals[index as usize])
    }

    fn timestamp(&mut self, created_at: TimestampMs) -> Result<()> {
        self.page.element(
            "<div class=\"message-timestamp\">",
            &utc(created_at),
            "</div>",
        )
    }

    /// The tree beside the transcript: every entry, with CSS-only filters
    /// matching the upstream export's and links to each entry's place in the page.
    fn sidebar(&mut self) -> Result<()> {
        self.page.raw(
            "<aside id=\"sidebar\"><div class=\"sidebar-header\"><div class=\"sidebar-filters\">\
             <label for=\"filter-default\" class=\"filter-btn\" title=\"Hide settings entries\">Default</label>\
             <label for=\"filter-no-tools\" class=\"filter-btn\" title=\"Default minus tool results\">No-tools</label>\
             <label for=\"filter-user\" class=\"filter-btn\" title=\"Only user messages\">User</label>\
             <label for=\"filter-labeled\" class=\"filter-btn\" title=\"Only labeled entries\">Labeled</label>\
             <label for=\"filter-all\" class=\"filter-btn\" title=\"Show everything\">All</label>\
             <label for=\"show-tree\" class=\"sidebar-close\" title=\"Close\">\u{2715}</label>\
             </div></div><nav class=\"tree-container\" aria-label=\"Session tree\">\n",
        )?;
        let tree = self.tree;
        let mut roots = tree.roots.clone();
        roots.sort_by_key(|root| !tree.on_path(*root));
        let multiple_roots = roots.len() > 1;
        let shared = Rc::new(Vec::new());
        let mut stack: Vec<Row> = roots
            .iter()
            .enumerate()
            .rev()
            .map(|(position, index)| Row {
                index: *index,
                indent: usize::from(multiple_roots),
                just_branched: multiple_roots,
                show_connector: multiple_roots,
                last: position + 1 == roots.len(),
                gutters: shared.clone(),
                virtual_root_child: multiple_roots,
            })
            .collect();
        while let Some(row) = stack.pop() {
            self.tree_row(&row, multiple_roots)?;
            let children = tree.children(row.index);
            let multiple = children.len() > 1;
            let child_indent = if multiple || (row.just_branched && row.indent > 0) {
                row.indent + 1
            } else {
                row.indent
            };
            let display = if multiple_roots {
                row.indent.saturating_sub(1)
            } else {
                row.indent
            };
            let position = display.saturating_sub(1);
            let gutters =
                if row.show_connector && !row.virtual_root_child && position < MAX_TREE_INDENT {
                    let mut gutters = Vec::clone(&row.gutters);
                    gutters.push((position, !row.last));
                    Rc::new(gutters)
                } else {
                    row.gutters.clone()
                };
            for (position, child) in children.iter().enumerate().rev() {
                stack.push(Row {
                    index: *child,
                    indent: child_indent,
                    just_branched: multiple,
                    show_connector: multiple,
                    last: position + 1 == children.len(),
                    gutters: gutters.clone(),
                    virtual_root_child: false,
                });
            }
        }
        self.page.raw("</nav>")?;
        self.page.element(
            "<div class=\"tree-status\">",
            &format!("{} entries", tree.len()),
            "</div></aside>\n",
        )
    }

    fn tree_row(&mut self, row: &Row, multiple_roots: bool) -> Result<()> {
        let tree = self.tree;
        let index = row.index;
        let on_path = tree.on_path(index);
        let node = load(self.c, tree.ordinals[index as usize])?;
        let system = match &node.payload {
            NodePayload::SystemPatch(patch) => Some(describe_system_update(patch)),
            NodePayload::Message(message) if message.role == Role::System => {
                Some("instructions".to_owned())
            }
            _ => None,
        };
        let tool = match &node.payload {
            NodePayload::Message(Message {
                role: Role::Tool,
                tool_call_id: Some(call),
                ..
            }) => session_tree::tool_preview(self.c, &node, call)?,
            _ => None,
        };
        let skill = match &node.payload {
            NodePayload::Message(message) => self.tree_skill(message)?,
            _ => None,
        };
        let entry = session_tree::preview(node, on_path, tool);
        let (class, role) = match entry.kind {
            TreeEntryKind::User => ("k-user", Some(("tree-role-user", "user:"))),
            TreeEntryKind::Assistant => {
                ("k-assistant", Some(("tree-role-assistant", "assistant:")))
            }
            TreeEntryKind::AssistantToolCall => {
                ("k-silent", Some(("tree-role-assistant", "assistant:")))
            }
            TreeEntryKind::Tool => ("k-tool", None),
            TreeEntryKind::CustomMessage => ("k-custom", Some(("tree-custom", "custom:"))),
            TreeEntryKind::Compaction => {
                ("k-compaction", Some(("tree-compaction", "[compaction]:")))
            }
            TreeEntryKind::BranchSummary => (
                "k-summary",
                Some(("tree-branch-summary", "[branch summary]:")),
            ),
            TreeEntryKind::Metadata => ("k-meta", None),
            TreeEntryKind::Usage => ("k-silent", None),
        };
        // A system entry starts or updates the prompt, as in the tree selector.
        let (class, text) = match system {
            Some(_) if tree.leading_system(index) => ("k-system", "[system prompt]".to_owned()),
            Some(changes) if changes.is_empty() => ("k-system", "[system update]".to_owned()),
            Some(changes) => (
                "k-system",
                format!("[system update: {}]", tree_text(&changes)),
            ),
            None => (class, tree_text(&entry.preview)),
        };
        self.page.raw("<a class=\"tree-node ")?;
        self.page.raw(class)?;
        if on_path {
            self.page.raw(" in-path")?;
        }
        if tree.leaf == Some(index) {
            self.page.raw(" leaf")?;
        }
        let label = tree.labels.get(&index);
        if label.is_some() {
            self.page.raw(" labeled")?;
        }
        let anchor = self.anchor(index);
        self.page.raw("\" href=\"#")?;
        self.page.raw(&anchor)?;
        self.page.raw("\"><span class=\"tree-prefix\">")?;
        self.page.text(&tree_prefix(row, multiple_roots))?;
        self.page.raw("</span><span class=\"tree-marker\">")?;
        self.page.raw(if on_path { "\u{2022}" } else { " " })?;
        self.page.raw("</span><span class=\"tree-content\">")?;
        if let Some(label) = label {
            self.page
                .element("<span class=\"tree-label\">[", label, "]</span> ")?;
        }
        // The tree names a skill block's skill and its arguments.
        if let Some(skill) = skill.filter(|_| class == "k-user") {
            self.page
                .raw("<span class=\"tree-role-skill\">skill:</span> ")?;
            self.page.text(&skill.name)?;
            if let Some(args) = &skill.args {
                self.page
                    .raw(" \u{b7} <span class=\"tree-role-user\">user:</span> ")?;
                self.page.text(&tree_text(args))?;
            }
            return self.page.raw("</span></a>\n");
        }
        let muted = matches!(
            entry.kind,
            TreeEntryKind::Tool | TreeEntryKind::Metadata | TreeEntryKind::Usage
        ) || class == "k-system";
        match role {
            Some((role_class, role)) if class != "k-system" => {
                self.page.raw("<span class=\"")?;
                self.page.raw(role_class)?;
                self.page.raw("\">")?;
                self.page.text(role)?;
                self.page.raw("</span> ")?;
            }
            _ => {}
        }
        if muted {
            self.page
                .element("<span class=\"tree-muted\">", &text, "</span>")?;
        } else if text.is_empty() && entry.kind == TreeEntryKind::AssistantToolCall {
            self.page
                .raw("<span class=\"tree-muted\">(no text)</span>")?;
        } else {
            self.page.text(&text)?;
        }
        self.page.raw("</span></a>\n")
    }

    /// Render a linear run of entries. Each tool call shows the result that
    /// answers it: the next result with its call ID before another call
    /// reuses that ID. Results without a call appear on their own.
    fn sequence(&mut self, sequence: &[u32]) -> Result<()> {
        let mut open: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
        let mut pairs: HashMap<(u32, u32), u32> = HashMap::new();
        for (position, index) in sequence.iter().enumerate() {
            let node = load(self.c, self.tree.ordinals[*index as usize])?;
            let NodePayload::Message(message) = node.payload else {
                continue;
            };
            match message.role {
                Role::Assistant => {
                    for (block, content) in message.content.iter().enumerate() {
                        if let ContentBlock::ToolCall { call_id, .. } = content {
                            open.entry(call_id.clone())
                                .or_default()
                                .push((position as u32, block as u32));
                        }
                    }
                }
                Role::Tool => {
                    if let Some(call) = &message.tool_call_id
                        && let Some(calls) = open.get_mut(call)
                        && let Some(answered) = calls.pop()
                    {
                        pairs.insert(answered, position as u32);
                        if calls.is_empty() {
                            open.remove(call);
                        }
                    }
                }
                _ => {}
            }
        }
        drop(open);
        let paired: HashSet<u32> = pairs.values().copied().collect();
        for (position, index) in sequence.iter().enumerate() {
            let position = position as u32;
            if paired.contains(&position) {
                continue;
            }
            let node = load(self.c, self.tree.ordinals[*index as usize])?;
            self.node(*index, &node, |call| {
                pairs
                    .get(&(position, call))
                    .map(|result| sequence[*result as usize])
            })?;
        }
        Ok(())
    }

    fn node(
        &mut self,
        index: u32,
        node: &ConversationNode,
        result: impl Fn(u32) -> Option<u32>,
    ) -> Result<()> {
        let anchor = self.anchor(index);
        let open = |class: &str| format!("<div class=\"{class}\" id=\"{anchor}\">");
        match &node.payload {
            NodePayload::Message(message) => match message.role {
                Role::User => {
                    if self.skill_invocation(&anchor, node.created_at, message, &result)? {
                        return Ok(());
                    }
                    self.page.raw(&open("user-message"))?;
                    self.timestamp(node.created_at)?;
                    self.content(&message.content, &result)?;
                    self.page.raw("</div>\n")
                }
                Role::Assistant => {
                    self.page.raw(&open("assistant-message"))?;
                    self.timestamp(node.created_at)?;
                    self.content(&message.content, &result)?;
                    self.page.raw("</div>\n")
                }
                Role::Tool => {
                    let failed = tool_failed(message);
                    self.page.raw(&format!(
                        "<details class=\"tool-execution {}\" id=\"{anchor}\" open><summary class=\"tool-header\">",
                        if failed { "error" } else { "success" }
                    ))?;
                    self.page
                        .raw("<span class=\"tool-name\">Tool result</span>")?;
                    if let Some(call) = &message.tool_call_id {
                        self.page
                            .element(" <span class=\"tool-call-id\">", call, "</span>")?;
                    }
                    self.page.raw("</summary>")?;
                    self.tool_output(message)?;
                    self.page.raw("</details>\n")
                }
                Role::System => {
                    self.page.raw(&open("system-entry"))?;
                    self.timestamp(node.created_at)?;
                    let text = system_text(&message.content);
                    if self.tree.leading_system(index) {
                        self.system_prompt("System Prompt", &text)?;
                    } else {
                        self.system_prompt("System Prompt Update: instructions", &text)?;
                    }
                    self.page.raw("</div>\n")
                }
            },
            NodePayload::UserShell(shell) => {
                let failed = shell.cancelled || shell.exit_code.is_some_and(|code| code != 0);
                self.page.raw(&open(if failed {
                    "tool-execution error"
                } else {
                    "tool-execution success"
                }))?;
                self.timestamp(node.created_at)?;
                let prompt = if shell.exclude_from_context {
                    "$$ "
                } else {
                    "$ "
                };
                self.page.raw("<div class=\"tool-command\">")?;
                self.page.text(prompt)?;
                self.page.text(&shell.command)?;
                self.page.raw("</div>")?;
                if !shell.output.is_empty() {
                    self.page.element(
                        "<details class=\"tool-output\" open><summary>Output</summary><pre>",
                        &shell.output,
                        "</pre></details>",
                    )?;
                }
                if shell.cancelled {
                    self.page
                        .raw("<div class=\"warning-text\">(cancelled)</div>")?;
                } else if let Some(code) = shell.exit_code.filter(|code| *code != 0) {
                    self.page
                        .raw(&format!("<div class=\"tool-error\">(exit {code})</div>"))?;
                }
                if shell.truncated {
                    self.page
                        .raw("<div class=\"dim-text\">(output truncated)</div>")?;
                }
                if shell.exclude_from_context {
                    self.page
                        .raw("<div class=\"dim-text\">(excluded from context)</div>")?;
                }
                self.page.raw("</div>\n")
            }
            NodePayload::InterruptedAssistant {
                content,
                reason,
                partial_response,
                failure,
                ..
            } => {
                self.page.raw(&open("assistant-message"))?;
                self.timestamp(node.created_at)?;
                self.content(content, &result)?;
                match failure {
                    // A failed assistant message (`stopReason: "error"`).
                    Some(failure) => {
                        self.started_calls(partial_response)?;
                        self.page.element(
                            "<div class=\"error-text\">Error: ",
                            if failure.message.is_empty() {
                                "Unknown error"
                            } else {
                                &failure.message
                            },
                            "</div></div>\n",
                        )
                    }
                    None => self.page.element(
                        "<div class=\"error-text\">Interrupted (not executed): ",
                        reason,
                        "</div></div>\n",
                    ),
                }
            }
            NodePayload::SystemPatch(patch) => {
                if patch == &SystemPatch::default() {
                    return self.page.raw(&format!("<span id=\"{anchor}\"></span>\n"));
                }
                self.page.raw(&open("system-entry"))?;
                self.timestamp(node.created_at)?;
                self.system_patch(index, patch)?;
                self.page.raw("</div>\n")
            }
            NodePayload::ContextEdit { replacement, .. } => {
                self.page.raw(&open("model-change"))?;
                self.page.raw(if replacement.is_some() {
                    "An earlier entry was replaced in context.</div>\n"
                } else {
                    "An earlier entry was removed from context.</div>\n"
                })
            }
            NodePayload::Compaction { summary, .. } => {
                self.page.raw(&format!(
                    "<details class=\"compaction\" id=\"{anchor}\"><summary><span class=\"compaction-label\">[compaction]</span> <span class=\"compaction-collapsed\">Context compacted</span></summary><div class=\"compaction-content\">"
                ))?;
                self.page.text(summary)?;
                self.page.raw("</div></details>\n")
            }
            NodePayload::BranchSummary { summary, .. } => {
                self.page.raw(&open("branch-summary"))?;
                self.timestamp(node.created_at)?;
                self.page
                    .raw("<div class=\"branch-summary-header\">Branch Summary</div>")?;
                self.page.markdown(summary)?;
                self.page.raw("</div>\n")
            }
            NodePayload::CustomMessage {
                kind,
                content,
                display,
            } => {
                self.page.raw(&open(if *display {
                    "custom-message"
                } else {
                    "custom-message custom-message-hidden"
                }))?;
                self.timestamp(node.created_at)?;
                self.page.raw("<div class=\"custom-label\">[")?;
                self.page.text(kind)?;
                self.page.raw(if *display {
                    "]</div>"
                } else {
                    "] \u{b7} Hidden in terminal</div>"
                })?;
                self.content(content, &result)?;
                self.page.raw("</div>\n")
            }
            NodePayload::AgentMail { items, .. } => {
                self.page.raw(&format!(
                    "<details class=\"custom-message\" id=\"{anchor}\"><summary class=\"custom-label\">Agent activity</summary>"
                ))?;
                for item in items {
                    self.page.raw("<div class=\"mail-item\">")?;
                    // Mail from outside Quip names its sender and message.
                    if let Some(sender) = item
                        .context
                        .as_ref()
                        .filter(|context| context.origin == AgentMailOrigin::External)
                        .and_then(|context| context.external.as_ref())
                    {
                        self.page
                            .raw("<div class=\"custom-label\">External mail from ")?;
                        self.page.text(&external_label_for_display(&sender.label))?;
                        self.page.raw(" \u{b7} message ")?;
                        self.page.text(&sender.message_id.to_string())?;
                        self.page.raw(if sender.expects_reply {
                            " \u{b7} expects a reply</div>"
                        } else {
                            "</div>"
                        })?;
                    }
                    self.page.markdown(&item.item.mail.body)?;
                    for source in &item.item.mail.attachments {
                        self.attachment(source, None)?;
                    }
                    self.page.raw("</div>")?;
                }
                self.page.raw("</details>\n")
            }
            NodePayload::ImportedMetadata(metadata) => {
                self.page.raw(&open("model-change"))?;
                match metadata {
                    ImportedMetadata::Model { provider, model } => {
                        self.page
                            .raw("Switched to model: <span class=\"model-name\">")?;
                        self.page.text(provider)?;
                        self.page.raw("/")?;
                        self.page.text(model)?;
                        self.page.raw("</span>")?;
                    }
                    ImportedMetadata::Reasoning { level } => self.page.element(
                        "Thinking level: <span class=\"model-name\">",
                        level,
                        "</span>",
                    )?,
                    ImportedMetadata::Name { name: Some(name) } => {
                        self.page.element("Session name: ", name, "")?;
                    }
                    ImportedMetadata::Label {
                        label: Some(label), ..
                    } => self.page.element("Label: ", label, "")?,
                    ImportedMetadata::Label { label: None, .. } => {
                        self.page.raw("Label removed")?;
                    }
                    _ => {}
                }
                self.page.raw("</div>\n")
            }
            NodePayload::ImportedOpaque { source_format, .. } => {
                self.page.raw(&open("model-change"))?;
                self.page.element(
                    "An imported ",
                    quip_types::source_format_name(source_format),
                    " entry is kept in the source but not shown.</div>\n",
                )
            }
        }
    }

    /// The text of system section `name`: its own text, or the text of the
    /// blob that holds it, verified, or a placeholder when that blob cannot
    /// be read.
    fn section_text<'a>(&self, name: &str, value: &'a SectionText) -> Cow<'a, str> {
        let blob = match value {
            SectionText::Inline(text) => return Cow::Borrowed(text),
            SectionText::Blob { blob } => blob,
        };
        let read = || -> Option<String> {
            let length = usize::try_from(blob.byte_length)
                .ok()
                .filter(|length| *length <= MAX_SECTION_BLOB_BYTES)?;
            let mut bytes = Vec::with_capacity(length);
            self.blobs
                .open_reader(blob)
                .ok()?
                .take(blob.byte_length)
                .read_to_end(&mut bytes)
                .ok()?;
            String::from_utf8(bytes).ok()
        };
        read().map_or_else(
            || Cow::Owned(format!("[system section {name} unavailable]")),
            Cow::Owned,
        )
    }

    /// The system prompt block. Long prompts start collapsed.
    fn system_prompt(&mut self, title: &str, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let lines = text.lines().count();
        self.page.raw(if lines > SYSTEM_PREVIEW_LINES {
            "<details class=\"system-prompt\">"
        } else {
            "<details class=\"system-prompt\" open>"
        })?;
        self.page
            .element("<summary class=\"system-prompt-header\">", title, "")?;
        if lines > SYSTEM_PREVIEW_LINES {
            self.page.element(
                " <span class=\"system-prompt-expand-hint\">(",
                &format!("{lines} lines"),
                ")</span>",
            )?;
        }
        self.page.element(
            "</summary><div class=\"system-prompt-full\">",
            text,
            "</div></details>",
        )
    }

    /// A leading system entry shows the full prompt and its tools; a later
    /// one shows what it changes.
    fn system_patch(&mut self, index: u32, patch: &SystemPatch) -> Result<()> {
        if self.tree.leading_system(index) {
            // A chat's SYSTEM.md replaces the recorded base text, as in its requests.
            let base = match patch
                .sections
                .iter()
                .find(|(name, _)| name == SYSTEM_OVERRIDE_SECTION)
                .and_then(|(name, value)| Some((name, value.as_ref()?)))
            {
                Some((name, value)) => Some(self.section_text(name, value)),
                None => patch.text.as_deref().map(Cow::Borrowed),
            };
            let sections = patch
                .sections
                .iter()
                .filter(|(name, _)| name != SYSTEM_OVERRIDE_SECTION)
                .filter_map(|(name, value)| Some(self.section_text(name, value.as_ref()?)))
                .collect::<Vec<_>>();
            let text = base
                .iter()
                .chain(&sections)
                .map(|part| part.as_ref())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            self.system_prompt("System Prompt", &text)?;
            return self.tools("Available Tools", &patch.tools_added);
        }
        let mut parts = Vec::new();
        if let Some(text) = patch.text.as_deref().filter(|text| !text.is_empty()) {
            parts.push(text.to_owned());
        }
        for (name, value) in &patch.sections {
            parts.push(match value {
                Some(value) => format!(
                    "Updated system prompt section \"{name}\":\n\n{}",
                    self.section_text(name, value)
                ),
                None => format!("Removed system prompt section \"{name}\"."),
            });
        }
        let changes = describe_system_update(patch);
        let title = if changes.is_empty() {
            "System Prompt Update".to_owned()
        } else {
            format!("System Prompt Update: {changes}")
        };
        self.system_prompt(&title, &parts.join("\n\n"))?;
        self.tools("Tools Added", &patch.tools_added)?;
        if !patch.tools_removed.is_empty() {
            self.page.raw(
                "<div class=\"tools-list\"><div class=\"tools-header\">Tools Removed</div><div class=\"tools-content\">",
            )?;
            for name in &patch.tools_removed {
                self.page.element(
                    "<div class=\"tool-item\"><span class=\"tool-item-name\">",
                    name,
                    "</span></div>",
                )?;
            }
            self.page.raw("</div></div>")?;
        }
        Ok(())
    }

    /// The tool list: name, description, and parameters to expand.
    fn tools(&mut self, title: &str, tools: &[ToolDefinition]) -> Result<()> {
        if tools.is_empty() {
            return Ok(());
        }
        self.page.element(
            "<div class=\"tools-list\"><div class=\"tools-header\">",
            title,
            "</div><div class=\"tools-content\">",
        )?;
        for tool in tools {
            let properties = tool
                .parameters
                .get("properties")
                .and_then(serde_json::Value::as_object)
                .filter(|properties| !properties.is_empty());
            let Some(properties) = properties else {
                self.page.element(
                    "<div class=\"tool-item\"><span class=\"tool-item-name\">",
                    &tool.name,
                    "</span>",
                )?;
                self.page.element(
                    " - <span class=\"tool-item-desc\">",
                    &tool.description,
                    "</span></div>",
                )?;
                continue;
            };
            let required: HashSet<&str> = tool
                .parameters
                .get("required")
                .and_then(serde_json::Value::as_array)
                .map(|names| names.iter().filter_map(serde_json::Value::as_str).collect())
                .unwrap_or_default();
            self.page.element(
                "<details class=\"tool-item\"><summary><span class=\"tool-item-name\">",
                &tool.name,
                "</span>",
            )?;
            self.page.element(
                " - <span class=\"tool-item-desc\">",
                &tool.description,
                "</span></summary><div class=\"tool-params-content\">",
            )?;
            for (name, property) in properties {
                let kind = property
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("any");
                self.page.element(
                    "<div class=\"tool-param\"><span class=\"tool-param-name\">",
                    name,
                    "</span>",
                )?;
                self.page
                    .element(" <span class=\"tool-param-type\">", kind, "</span> ")?;
                self.page.raw(if required.contains(name.as_str()) {
                    "<span class=\"tool-param-required\">required</span>"
                } else {
                    "<span class=\"tool-param-optional\">optional</span>"
                })?;
                if let Some(description) = property
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                {
                    self.page
                        .element("<div class=\"tool-param-desc\">", description, "</div>")?;
                }
                self.page.raw("</div>")?;
            }
            self.page.raw("</div></details>")?;
        }
        self.page.raw("</div></div>")
    }

    fn content(
        &mut self,
        content: &[ContentBlock],
        result: &impl Fn(u32) -> Option<u32>,
    ) -> Result<()> {
        for (block_index, block) in content.iter().enumerate() {
            match block {
                ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                    self.page.raw("<div class=\"assistant-text\">")?;
                    self.page.markdown(text)?;
                    self.page.raw("</div>")?;
                }
                ContentBlock::Text { .. } => {}
                ContentBlock::Thinking { text, .. } if !text.trim().is_empty() => {
                    self.page.element(
                        "<details class=\"thinking-block\"><summary class=\"thinking-collapsed\">Thinking ...</summary><div class=\"thinking-text\">",
                        text,
                        "</div></details>",
                    )?;
                }
                ContentBlock::Thinking { .. } => {}
                ContentBlock::TextBlob {
                    source,
                    preview,
                    kind,
                    ..
                } => {
                    let (open, close) = match kind {
                        TextBlobKind::Text => {
                            ("<div class=\"assistant-text plain-text\">", "</div>")
                        }
                        TextBlobKind::Thinking => (
                            "<details class=\"thinking-block\"><summary class=\"thinking-collapsed\">Thinking ...</summary><div class=\"thinking-text\">",
                            "</div></details>",
                        ),
                    };
                    self.page.raw(open)?;
                    self.text_blob(source, preview)?;
                    self.page.raw(close)?;
                }
                ContentBlock::Image { source } => self.image(source)?,
                ContentBlock::ToolCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } => self.tool_call(call_id, name, arguments, result(block_index as u32))?,
                ContentBlock::Resource {
                    source,
                    description,
                } => self.attachment(source, Some(description))?,
                ContentBlock::Skill {
                    name,
                    source_path,
                    source,
                } => {
                    self.page.raw("<details class=\"skill-invocation\"><summary><span class=\"skill-invocation-label\">[skill]</span> ")?;
                    self.page.text(name)?;
                    self.page
                        .raw("</summary><div class=\"skill-invocation-content\">")?;
                    self.page
                        .element("<div class=\"tool-path\">", source_path, "</div>")?;
                    self.page.raw("<div class=\"plain-text\">")?;
                    self.text_blob(source, "")?;
                    self.page.raw("</div></div></details>")?;
                }
            }
        }
        Ok(())
    }

    /// The tool calls a failed attempt had started, saved in its
    /// `partial_response`, as the upstream template draws calls without a result.
    /// Their partial arguments stay in blobs; the box names the tool only.
    fn started_calls(&mut self, partial_response: &serde_json::Value) -> Result<()> {
        let calls = partial_response
            .get("tool_calls")
            .and_then(serde_json::Value::as_array);
        for call in calls.into_iter().flatten() {
            self.page.element(
                "<div class=\"tool-execution pending\"><div class=\"tool-header\"><span class=\"tool-name\">",
                call.get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
                "</span></div></div>",
            )?;
        }
        Ok(())
    }

    fn tool_call(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &serde_json::Value,
        result: Option<u32>,
    ) -> Result<()> {
        let answer = match result {
            Some(index) => match load(self.c, self.tree.ordinals[index as usize])?.payload {
                NodePayload::Message(message) => Some((index, message)),
                _ => None,
            },
            None => None,
        };
        let class = match &answer {
            None => "pending",
            Some((_, message)) if tool_failed(message) => "error",
            Some(_) => "success",
        };
        self.page.raw(&format!(
            "<details class=\"tool-execution {class}\"><summary class=\"tool-header\"><span class=\"tool-name\">"
        ))?;
        self.page.text(name)?;
        self.page.raw("</span>")?;
        let field = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
        if let Some(command) = field("command") {
            self.page
                .element(" <span class=\"tool-command\">$ ", command, "</span>")?;
        } else if let Some(path) = field("path").or_else(|| field("file_path")) {
            self.page
                .element(" <span class=\"tool-path\">", path, "</span>")?;
        }
        self.page.raw("</summary>")?;
        let pretty = serde_json::to_string_pretty(arguments)?;
        self.page
            .element("<pre class=\"tool-args\">", &pretty, "</pre>")?;
        match answer {
            Some((index, message)) => {
                // The tree links the result here.
                let anchor = self.anchor(index);
                self.page.raw(&format!("<span id=\"{anchor}\"></span>"))?;
                self.tool_output(&message)?;
            }
            None => {
                self.page.raw("<div class=\"dim-text\">")?;
                self.page.text(&format!(
                    "No result for call {call_id} was recorded on this branch."
                ))?;
                self.page.raw("</div>")?;
            }
        }
        self.page.raw("</details>")
    }

    fn tool_output(&mut self, message: &Message) -> Result<()> {
        let failed = tool_failed(message);
        self.page.raw("<div class=\"tool-output\">")?;
        if failed {
            self.page
                .raw("<div class=\"tool-error\">Tool reported an error</div>")?;
        }
        for block in &message.content[usize::from(failed)..] {
            match block {
                ContentBlock::Text { text, .. } => {
                    self.page.element("<pre>", text, "</pre>")?;
                }
                ContentBlock::TextBlob {
                    source, preview, ..
                } => {
                    self.page.raw("<pre>")?;
                    self.text_blob(source, preview)?;
                    self.page.raw("</pre>")?;
                }
                ContentBlock::Image { source } => self.image(source)?,
                ContentBlock::Resource {
                    source,
                    description,
                } => self.attachment(source, Some(description))?,
                other => self.content(std::slice::from_ref(other), &|_| None)?,
            }
        }
        self.page.raw("</div>")
    }

    fn attachment(&mut self, source: &BlobRef, description: Option<&str>) -> Result<()> {
        self.page.raw("<div class=\"attachment\">[attachment] ")?;
        if let Some(description) = description.filter(|value| !value.is_empty()) {
            self.page.text(description)?;
            self.page.raw(" ")?;
        }
        self.page.raw("<span class=\"dim-text\">(")?;
        self.page.text(&source.media_type)?;
        self.page
            .text(&format!(", {})", bytes_label(source.byte_length)))?;
        self.page.raw("</span></div>")
    }

    fn missing(&mut self, source: &BlobRef) -> Result<()> {
        self.page
            .raw("<div class=\"dim-text\">[unavailable attachment ")?;
        self.page
            .text(&source.sha256[..source.sha256.len().min(12)])?;
        self.page.raw("]</div>")
    }

    /// Stream a text attachment, replacing invalid UTF-8 without splitting characters.
    fn text_blob(&mut self, source: &BlobRef, preview: &str) -> Result<()> {
        if source.byte_length > MAX_HTML_TEXT_BLOB_BYTES {
            self.page.text(preview)?;
            return self.page.element(
                "<div class=\"dim-text\">[",
                &format!(
                    "{} total; only the preview is shown",
                    bytes_label(source.byte_length)
                ),
                "]</div>",
            );
        }
        let mut reader = match self.blobs.open_reader(source) {
            Ok(reader) => reader,
            Err(StoreError::NotFound { .. }) => {
                self.page.text(preview)?;
                return self.missing(source);
            }
            Err(error) => return Err(error),
        };
        let mut buffer = vec![0u8; 64 * 1024];
        let mut carry = Vec::with_capacity(4);
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let mut chunk = std::mem::take(&mut carry);
            chunk.extend_from_slice(&buffer[..read]);
            let mut rest = chunk.as_slice();
            loop {
                match std::str::from_utf8(rest) {
                    Ok(text) => {
                        self.page.text(text)?;
                        break;
                    }
                    Err(error) => {
                        let (valid, after) = rest.split_at(error.valid_up_to());
                        // `valid_up_to` marks a valid prefix.
                        self.page
                            .text(std::str::from_utf8(valid).unwrap_or_default())?;
                        match error.error_len() {
                            Some(length) => {
                                self.page.raw("\u{fffd}")?;
                                rest = &after[length..];
                            }
                            None => {
                                carry.extend_from_slice(after);
                                break;
                            }
                        }
                    }
                }
            }
        }
        if !carry.is_empty() {
            self.page.raw("\u{fffd}")?;
        }
        Ok(())
    }

    fn image(&mut self, source: &BlobRef) -> Result<()> {
        if source.byte_length > MAX_HTML_IMAGE_BYTES {
            return self.attachment(source, Some("image too large to embed"));
        }
        let mut reader = match self.blobs.open_reader(source) {
            Ok(reader) => reader,
            Err(StoreError::NotFound { .. }) => return self.missing(source),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::with_capacity(source.byte_length as usize);
        reader.read_to_end(&mut bytes)?;
        let Some(media_type) = image_media_type(&bytes) else {
            return self.attachment(source, Some("image in an unsupported format"));
        };
        self.page.raw(
            "<div class=\"message-images\"><img class=\"message-image\" alt=\"\" src=\"data:",
        )?;
        self.page.raw(media_type)?;
        self.page.raw(";base64,")?;
        for chunk in bytes.chunks(48 * 1024) {
            self.page.raw(&STANDARD.encode(chunk))?;
        }
        self.page.raw("\"></div>")?;
        self.images += 1;
        Ok(())
    }

    /// Every entry off the active path, as runs that each continue an entry
    /// shown earlier. A depth-first walk visits one run after another.
    fn other_branches(&mut self) -> Result<()> {
        let tree = self.tree;
        let mut stack: Vec<u32> = tree.roots.iter().rev().copied().collect();
        let mut run: Vec<u32> = Vec::new();
        let mut started = false;
        while let Some(index) = stack.pop() {
            let mut child = tree.first_child[index as usize];
            let first = stack.len();
            while child != NONE {
                stack.push(child);
                child = tree.next_sibling[child as usize];
            }
            stack[first..].reverse();
            if tree.on_path(index) {
                continue;
            }
            let parent = tree.parents[index as usize];
            if run.last().is_some_and(|last| *last != parent) {
                self.branch_run(&run, &mut started)?;
                run.clear();
            }
            run.push(index);
        }
        if !run.is_empty() {
            self.branch_run(&run, &mut started)?;
        }
        if started {
            self.page.raw("</div>\n")?;
        }
        Ok(())
    }

    fn branch_run(&mut self, run: &[u32], started: &mut bool) -> Result<()> {
        if !*started {
            *started = true;
            self.page.raw(
                "<div id=\"other-branches\"><div class=\"branches-header\">Other branches</div>\n",
            )?;
        }
        self.page
            .raw("<div class=\"branch-run\"><div class=\"branch-run-header\">")?;
        let parent = self.tree.parents[run[0] as usize];
        if parent == NONE {
            self.page.raw("A separate root")?;
        } else {
            let node = load(self.c, self.tree.ordinals[parent as usize])?;
            let preview = session_tree::preview(node, false, None).preview;
            let anchor = self.anchor(parent);
            self.page
                .raw(&format!("Continues from <a href=\"#{anchor}\">"))?;
            self.page.text(&if preview.is_empty() {
                "an earlier entry".to_owned()
            } else {
                tree_text(&preview)
            })?;
            self.page.raw("</a>")?;
        }
        self.page.text(&format!(
            " \u{b7} {} {}",
            run.len(),
            if run.len() == 1 { "entry" } else { "entries" }
        ))?;
        self.page.raw("</div>\n")?;
        self.sequence(run)?;
        self.page.raw("</div>\n")
    }
}

fn write_html(
    c: &Connection,
    id: SessionId,
    blobs: &BlobStore,
    writer: impl Write,
    now: TimestampMs,
    identity: Option<&HtmlHeader>,
) -> Result<SessionExportSummary> {
    let chat = session(c, id)?;
    let key = id.to_string();
    let branches: u64 = c.query_row(
        "SELECT count(*) FROM branches WHERE session_id = ?1",
        [&key],
        |row| read_u64(row, 0),
    )?;
    let total: u64 = c.query_row(
        "SELECT count(*) FROM nodes WHERE session_id = ?1",
        [&key],
        |row| read_u64(row, 0),
    )?;
    if total > MAX_EXPORT_NODES {
        return Err(invalid(format!(
            "the chat has more than {MAX_EXPORT_NODES} entries to export"
        )));
    }
    let mut stats = Stats::default();
    {
        let mut statement =
            c.prepare("SELECT record FROM nodes WHERE session_id = ?1 ORDER BY ordinal")?;
        let mut rows = statement.query([&key])?;
        while let Some(row) = rows.next()? {
            let record: String = row.get(0)?;
            check_record(&record)?;
            let node: ConversationNode = serde_json::from_str(&record)?;
            stats.visit(&node.payload);
        }
    }
    let tree = Tree::load(c, &chat)?;
    let mut renderer = Renderer {
        c,
        blobs,
        tree: &tree,
        page: Page {
            writer,
            hash: Sha256::new(),
            bytes: 0,
        },
        images: 0,
    };
    let page = &mut renderer.page;
    let title = if chat.name.is_empty() {
        "Session Export".to_owned()
    } else {
        chat.name.clone()
    };
    page.raw(HEAD)?;
    page.element("<title>", &title, "</title>\n<style>")?;
    page.raw(CSS)?;
    page.raw(
        "</style>\n</head>\n<body>\n\
         <input type=\"checkbox\" id=\"hide-thinking\" class=\"page-toggle\">\n\
         <input type=\"checkbox\" id=\"show-tree\" class=\"page-toggle\">\n\
         <input type=\"radio\" name=\"tree-filter\" id=\"filter-default\" class=\"page-toggle\" checked>\n\
         <input type=\"radio\" name=\"tree-filter\" id=\"filter-no-tools\" class=\"page-toggle\">\n\
         <input type=\"radio\" name=\"tree-filter\" id=\"filter-user\" class=\"page-toggle\">\n\
         <input type=\"radio\" name=\"tree-filter\" id=\"filter-labeled\" class=\"page-toggle\">\n\
         <input type=\"radio\" name=\"tree-filter\" id=\"filter-all\" class=\"page-toggle\">\n\
         <label for=\"show-tree\" id=\"hamburger\" title=\"Open sidebar\">Tree</label>\n\
         <div id=\"app\">\n",
    )?;
    renderer.sidebar()?;
    let page = &mut renderer.page;
    page.raw("<main id=\"content\">\n<div class=\"header\">")?;
    let shown_id = identity.map_or_else(|| id.to_string(), |header| header.session_id.clone());
    page.element("<h1>Session: ", &shown_id, "</h1>")?;
    page.raw("<div class=\"help-bar\"><span class=\"help-hint\">Select a tree entry to jump to it. The active branch comes first; other branches follow it. Exported by Quip; scripts are disabled.</span><div class=\"help-actions\"><label for=\"hide-thinking\" class=\"header-toggle-btn\">Hide thinking</label></div></div><div class=\"header-info\">")?;
    let info = |page: &mut Page<_>, label: &str, value: &str| -> Result<()> {
        page.raw("<div class=\"info-item\"><span class=\"info-label\">")?;
        page.text(label)?;
        page.raw("</span><span class=\"info-value\">")?;
        page.text(value)?;
        page.raw("</span></div>")
    };
    if !chat.name.is_empty() {
        info(page, "Name:", &chat.name)?;
    }
    info(page, "Date:", &utc(chat.created_at))?;
    let updated = match identity {
        Some(header) => header.updated_at,
        None => Some(chat.updated_at),
    };
    if let Some(updated) = updated {
        info(page, "Updated:", &utc(updated))?;
    }
    info(page, "Directory:", &chat.cwd)?;
    let mut models = stats.models.iter().cloned().collect::<Vec<_>>().join(", ");
    if stats.more_models {
        models.push_str(", ...");
    }
    info(
        page,
        "Models:",
        if models.is_empty() {
            "unknown"
        } else {
            &models
        },
    )?;
    let mut parts = Vec::new();
    for (count, label) in [
        (stats.user, "user"),
        (stats.assistant, "assistant"),
        (stats.tool_results, "tool results"),
        (stats.custom, "custom"),
        (stats.compactions, "compactions"),
        (stats.branch_summaries, "branch summaries"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    info(
        page,
        "Messages:",
        &if parts.is_empty() {
            "0".to_owned()
        } else {
            parts.join(", ")
        },
    )?;
    info(page, "Tool Calls:", &stats.tool_calls.to_string())?;
    let mut usage = Vec::new();
    for (value, prefix) in [
        (stats.usage.input, "\u{2191}"),
        (stats.usage.output, "\u{2193}"),
        (stats.usage.cache_read, "R"),
        (stats.usage.cache_write, "W"),
    ] {
        if value > 0 {
            usage.push(format!("{prefix}{}", tokens(value)));
        }
    }
    info(
        page,
        "Tokens:",
        &if usage.is_empty() {
            "0".to_owned()
        } else {
            usage.join(" ")
        },
    )?;
    let path = tree.path();
    info(
        page,
        "Branches:",
        &format!(
            "{branches} ({} of {total} entries on the active branch)",
            path.len()
        ),
    )?;
    info(page, "Exported:", &utc(now))?;
    page.raw("</div></div>\n<div id=\"messages\">\n")?;
    if total == 0 {
        page.raw("<div class=\"model-change\">This chat has no entries.</div>\n")?;
    }
    renderer.sequence(&path)?;
    renderer.page.raw("</div>\n")?;
    renderer.other_branches()?;
    renderer.page.raw("</main>\n</div>\n</body>\n</html>\n")?;
    let Renderer {
        mut page, images, ..
    } = renderer;
    page.writer.flush()?;
    Ok(SessionExportSummary {
        bytes: page.bytes,
        sha256: hex(&page.hash.finalize()),
        branches,
        nodes: total,
        blobs: images,
    })
}

const HEAD: &str = "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"UTF-8\">\n<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'\">\n<meta name=\"referrer\" content=\"no-referrer\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">\n";

/// Layout and colors follow the upstream export template and its dark and light themes.
const CSS: &str = r#"
:root {
  --text: #dee0e1; --accent: #a798d7; --muted: #9da5a9; --dim: #7e888e;
  --success: #68b78d; --error: #ea7f81; --warning: #cd9a22; --borderAccent: #a08ed5;
  --thinkingText: #96a0a4; --userMessageBg: #213b49; --userMessageText: #dee0e1;
  --customMessageBg: #3a3055; --customMessageLabel: #a798d7; --customMessageText: #9da5a9;
  --toolPendingBg: #34383a; --toolSuccessBg: #254131; --toolErrorBg: #5b282a;
  --toolOutput: #9da5a9; --selectedBg: #213b49;
  --mdHeading: #e3b341; --mdLink: #8ab4f8; --mdCode: #a798d7; --mdQuote: #9da5a9;
  --mdQuoteBorder: #7e888e; --mdHr: #7e888e; --mdListBullet: #a798d7; --mdCodeBlockBorder: #4a4f55;
  --body-bg: #21252c; --container-bg: #282c34; --info-bg: #4e2f1b;
  --line-height: 18px; --sidebar-width: 400px;
  color-scheme: dark;
}
@media (prefers-color-scheme: light) {
  :root {
    --text: #3b3f41; --accent: #7459b4; --muted: #677176; --dim: #879095;
    --success: #337e58; --error: #c8253d; --warning: #8f6802; --borderAccent: #8a72cb;
    --thinkingText: #7c868c; --userMessageBg: #dfe7ec; --userMessageText: #3b3f41;
    --customMessageBg: #e6e4ee; --customMessageLabel: #7459b4; --customMessageText: #677176;
    --toolPendingBg: #e4e5e6; --toolSuccessBg: #dee9e1; --toolErrorBg: #eee2e1;
    --toolOutput: #677176; --selectedBg: #dfe7ec;
    --mdHeading: #8f6802; --mdLink: #2f63c4; --mdCode: #7459b4; --mdQuote: #677176;
    --mdQuoteBorder: #879095; --mdHr: #879095; --mdListBullet: #7459b4; --mdCodeBlockBorder: #c9cdd0;
    --body-bg: #efeeee; --container-bg: #f7f6f6; --info-bg: #ede3dd;
    color-scheme: light;
  }
}
* { margin: 0; padding: 0; box-sizing: border-box; }
body {
  font-family: ui-monospace, 'Cascadia Code', 'Source Code Pro', Menlo, Consolas, 'DejaVu Sans Mono', monospace;
  font-size: 12px; line-height: var(--line-height); color: var(--text); background: var(--body-bg);
}
#app { display: flex; min-height: 100vh; }
#sidebar {
  width: var(--sidebar-width); min-width: var(--sidebar-width); max-width: var(--sidebar-width);
  background: var(--container-bg); flex-shrink: 0; display: flex; flex-direction: column;
  position: sticky; top: 0; height: 100vh; border-right: 1px solid var(--dim);
}
.sidebar-header { padding: 8px 12px; flex-shrink: 0; }
.sidebar-filters { display: flex; padding: 4px 0; gap: 4px; align-items: center; flex-wrap: wrap; }
.filter-btn, .sidebar-close {
  padding: 3px 8px; font-size: 10px; background: transparent; color: var(--muted);
  border: 1px solid var(--dim); border-radius: 3px; cursor: pointer;
}
.filter-btn:hover, .sidebar-close:hover { color: var(--text); border-color: var(--text); }
.sidebar-close { display: none; margin-left: auto; font-size: 12px; }
#filter-default:checked ~ #app label[for="filter-default"],
#filter-no-tools:checked ~ #app label[for="filter-no-tools"],
#filter-user:checked ~ #app label[for="filter-user"],
#filter-labeled:checked ~ #app label[for="filter-labeled"],
#filter-all:checked ~ #app label[for="filter-all"] {
  background: var(--accent); color: var(--body-bg); border-color: var(--accent);
}
.tree-container { flex: 1; overflow: auto; padding: 4px 0; }
.tree-node {
  padding: 0 8px; display: flex; align-items: baseline; font-size: 11px; line-height: 13px;
  white-space: nowrap; color: inherit; text-decoration: none;
}
.tree-node:hover { background: var(--selectedBg); }
.tree-node.in-path { background: color-mix(in srgb, var(--accent) 10%, transparent); }
.tree-node:not(.in-path) { opacity: 0.5; }
.tree-node:not(.in-path):hover { opacity: 1; }
.tree-node.leaf .tree-content { font-weight: bold; }
.tree-node.k-silent:not(.leaf) { display: none; }
#filter-default:checked ~ #app .tree-node.k-meta:not(.leaf) { display: none; }
#filter-no-tools:checked ~ #app .tree-node:is(.k-meta, .k-tool):not(.leaf) { display: none; }
#filter-user:checked ~ #app .tree-node:not(.k-user):not(.leaf) { display: none; }
#filter-labeled:checked ~ #app .tree-node:not(.labeled):not(.leaf) { display: none; }
.tree-prefix { color: var(--muted); flex-shrink: 0; white-space: pre; }
.tree-marker { color: var(--accent); flex-shrink: 0; }
.tree-content { color: var(--text); }
.tree-label { color: var(--warning); }
.tree-role-user { color: var(--accent); }
.tree-role-skill { color: var(--customMessageLabel); }
.tree-role-assistant { color: var(--success); }
.tree-muted { color: var(--muted); }
.tree-compaction { color: var(--borderAccent); }
.tree-branch-summary { color: var(--warning); }
.tree-custom { color: var(--customMessageLabel); }
.tree-status { padding: 4px 12px; font-size: 10px; color: var(--muted); flex-shrink: 0; }
#hamburger {
  display: none; position: fixed; top: 10px; left: 10px; z-index: 100; padding: 3px 8px;
  font-size: 11px; background: var(--container-bg); color: var(--muted);
  border: 1px solid var(--dim); border-radius: 3px; cursor: pointer;
}
#content {
  flex: 1; min-width: 0; padding: var(--line-height) calc(var(--line-height) * 2);
  display: flex; flex-direction: column; align-items: center;
}
#content > * { width: 100%; max-width: 800px; }
.page-toggle { position: absolute; opacity: 0; pointer-events: none; }
#hide-thinking:checked ~ #app .thinking-block { display: none; }
#hide-thinking:focus-visible ~ #app .header-toggle-btn { outline: 1px solid var(--accent); }
#hide-thinking:checked ~ #app .header-toggle-btn { color: var(--accent); border-color: var(--accent); font-weight: bold; }
summary { cursor: pointer; list-style: none; }
summary::-webkit-details-marker { display: none; }
summary::before { content: '\25b8  '; color: var(--dim); }
details[open] > summary::before { content: '\25be  '; }
:target { outline: 1px solid var(--accent); outline-offset: 2px; }
.header { background: var(--container-bg); border-radius: 4px; padding: var(--line-height); margin-bottom: var(--line-height); }
.header h1 { font-size: 12px; font-weight: bold; color: var(--borderAccent); margin-bottom: var(--line-height); word-break: break-all; }
.help-bar { font-size: 11px; color: var(--warning); margin-bottom: var(--line-height); display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: 12px; }
.help-hint { flex: 1 1 240px; }
.header-toggle-btn { font-size: 10px; padding: 2px 8px; background: var(--container-bg); border: 1px solid var(--dim); border-radius: 3px; color: var(--text); cursor: pointer; }
.header-info { display: flex; flex-direction: column; font-size: 11px; }
.info-item { color: var(--dim); display: flex; align-items: baseline; }
.info-label { font-weight: 600; margin-right: 8px; min-width: 100px; }
.info-value { color: var(--text); flex: 1; overflow-wrap: anywhere; }
#messages, .branch-run { display: flex; flex-direction: column; gap: var(--line-height); }
#other-branches { margin-top: calc(var(--line-height) * 2); display: flex; flex-direction: column; gap: calc(var(--line-height) * 2); }
.branches-header { font-weight: bold; color: var(--borderAccent); border-bottom: 1px solid var(--dim); }
.branch-run { border-left: 2px solid var(--dim); padding-left: var(--line-height); }
.branch-run-header { color: var(--dim); font-size: 11px; }
.branch-run-header a { color: var(--accent); }
.message-timestamp { font-size: 10px; color: var(--dim); opacity: 0.8; }
.plain-text, .thinking-text, .compaction-content, .tool-output pre, .tool-args, .system-prompt-full, .markdown-html {
  white-space: pre-wrap; overflow-wrap: anywhere; font-family: inherit;
}
.user-message { background: var(--userMessageBg); color: var(--userMessageText); padding: var(--line-height); border-radius: 4px; }
.assistant-message > .message-timestamp { padding-left: var(--line-height); }
.assistant-message > .assistant-text { padding: 0 var(--line-height); }
.assistant-message > .assistant-text + .assistant-text { padding-top: var(--line-height); }
.thinking-block { padding: 0 var(--line-height); color: var(--thinkingText); font-style: italic; }
.thinking-text { padding-top: 4px; }
.tool-execution { padding: var(--line-height); border-radius: 4px; }
.assistant-message > .tool-execution, .assistant-message > .thinking-block + .assistant-text { margin-top: var(--line-height); }
.tool-execution.pending { background: var(--toolPendingBg); }
.tool-execution.success { background: var(--toolSuccessBg); }
.tool-execution.error { background: var(--toolErrorBg); }
.tool-header, .tool-name { font-weight: bold; }
.tool-path { color: var(--accent); word-break: break-all; font-weight: normal; }
.tool-command { font-weight: bold; white-space: pre-wrap; overflow-wrap: anywhere; }
.tool-call-id { color: var(--dim); font-weight: normal; }
.tool-args { margin-top: var(--line-height); color: var(--muted); }
.tool-output { margin-top: var(--line-height); color: var(--toolOutput); overflow-x: auto; }
.tool-output > summary { color: var(--dim); }
.tool-error { color: var(--error); }
.warning-text { color: var(--warning); }
.error-text { color: var(--error); padding: 0 var(--line-height); }
.dim-text { color: var(--dim); }
.attachment { color: var(--muted); }
.model-change { padding: 0 var(--line-height); color: var(--dim); font-size: 11px; }
.model-name { color: var(--borderAccent); font-weight: bold; }
.compaction, .skill-invocation, .custom-message, .branch-summary {
  background: var(--customMessageBg); border-radius: 4px; padding: var(--line-height); color: var(--customMessageText);
}
.custom-message-hidden { opacity: 0.7; }
.compaction-label, .skill-invocation-label, .custom-label { color: var(--customMessageLabel); font-weight: bold; }
.compaction-content, .skill-invocation-content { margin-top: var(--line-height); }
.skill-invocation + .user-message { margin-top: var(--line-height); }
.branch-summary-header { font-weight: bold; color: var(--borderAccent); }
.system-entry { display: flex; flex-direction: column; gap: var(--line-height); }
.system-prompt, .tools-list { background: var(--container-bg); border-radius: 4px; padding: var(--line-height); }
.system-prompt-header, .tools-header { font-weight: bold; color: var(--warning); }
.system-prompt-expand-hint { color: var(--dim); font-weight: normal; }
.system-prompt-full { margin-top: var(--line-height); color: var(--muted); }
.tools-content { margin-top: var(--line-height); }
.tool-item-name { font-weight: bold; color: var(--text); }
.tool-item-desc { color: var(--dim); }
.tool-params-content { padding-left: calc(var(--line-height) * 2); }
.tool-param-name { color: var(--accent); }
.tool-param-type, .tool-param-optional { color: var(--dim); }
.tool-param-required { color: var(--warning); }
.tool-param-desc { color: var(--muted); padding-left: var(--line-height); }
.mail-item + .mail-item { margin-top: var(--line-height); }
.message-image { max-width: 100%; max-height: 400px; border-radius: 4px; margin: var(--line-height) 0; }
.markdown-content h1, .markdown-content h2, .markdown-content h3,
.markdown-content h4, .markdown-content h5, .markdown-content h6 {
  color: var(--mdHeading); margin: var(--line-height) 0 0 0; font-weight: bold; font-size: 1em;
}
.markdown-content p { margin: 0; }
.markdown-content p + p { margin-top: var(--line-height); }
.markdown-content a { color: var(--mdLink); text-decoration: underline; }
.markdown-content code { background: rgba(128, 128, 128, 0.2); color: var(--mdCode); padding: 0 4px; border-radius: 3px; font-family: inherit; }
.markdown-content pre { margin: var(--line-height) 0; overflow-x: auto; white-space: pre-wrap; overflow-wrap: anywhere; }
.markdown-content pre code { display: block; background: none; color: var(--text); padding: 0; }
.markdown-content blockquote { border-left: 3px solid var(--mdQuoteBorder); padding-left: var(--line-height); margin: var(--line-height) 0; color: var(--mdQuote); font-style: italic; }
.markdown-content ul, .markdown-content ol { margin: var(--line-height) 0; padding-left: calc(var(--line-height) * 2); }
.markdown-content li::marker { color: var(--mdListBullet); }
.markdown-content hr { border: none; border-top: 1px solid var(--mdHr); margin: var(--line-height) 0; }
.markdown-content table { border-collapse: collapse; margin: 0.5em 0; width: 100%; }
.markdown-content th, .markdown-content td { border: 1px solid var(--mdCodeBlockBorder); padding: 6px 10px; text-align: left; }
.markdown-content th { background: rgba(128, 128, 128, 0.1); font-weight: bold; }
.markdown-content .align-center { text-align: center; }
.markdown-content .align-right { text-align: right; }
.markdown-image { color: var(--muted); }
@media (max-width: 900px) {
  #sidebar {
    position: fixed; left: 0; top: 0; bottom: 0; z-index: 99;
    width: min(var(--sidebar-width), 100vw); min-width: min(var(--sidebar-width), 100vw);
    max-width: min(var(--sidebar-width), 100vw); display: none;
  }
  #show-tree:checked ~ #app #sidebar { display: flex; }
  #hamburger, .sidebar-close { display: block; }
  #content { padding: var(--line-height) 16px; }
  #content > * { max-width: 100%; }
}
@media print {
  #sidebar, #hamburger { display: none !important; }
  body { background: white; color: black; }
  .help-bar, .page-toggle { display: none; }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Page<Vec<u8>> {
        Page {
            writer: Vec::new(),
            hash: Sha256::new(),
            bytes: 0,
        }
    }

    #[test]
    fn formats_utc_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(951_782_400_000), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc(1_796_825_045_123), "2026-12-09 14:04:05 UTC");
    }

    #[test]
    fn escapes_markup_and_control_characters() {
        let mut page = page();
        page.text("<script>alert('x')</script> & \"q\"\u{0}\u{1b}[31m\ttab")
            .unwrap();
        assert_eq!(
            String::from_utf8(page.writer).unwrap(),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;q&quot;\u{fffd}\u{fffd}[31m\ttab"
        );
    }

    #[test]
    fn markdown_renders_structure_and_never_passes_markup_through() {
        let mut page = page();
        page.markdown(concat!(
            "# Title\n\nSome **bold**, *em*, ~~old~~ and `<code>`.\nNext line\n\n",
            "- one\n- [x] done\n\n3. three\n\n> quoted\n\n",
            "```rust\nfn main() { println!(\"<hi>\"); }\n```\n\n",
            "| a | b |\n|:-:|--:|\n| 1 | 2 |\n\n---\n\n",
            "<script>alert(1)</script>\n\ninline <img src=x onerror=alert(2)> html\n\n",
            "[web](https://example.com/?a=1&b=\"2\") [bad](javascript:alert(3)) ",
            "[ctl](java\u{1}script:alert(4)) [rel](notes.md) ![alt text](https://example.com/x.png)\n",
        ))
        .unwrap();
        let html = String::from_utf8(page.writer).unwrap();
        for expected in [
            "<h1>Title</h1>",
            "<strong>bold</strong>",
            "<em>em</em>",
            "<del>old</del>",
            "<code>&lt;code&gt;</code>",
            ".<br>Next line",
            "<ul><li>one</li><li>[x] done</li></ul>",
            "<ol start=\"3\"><li>three</li></ol>",
            "<blockquote><p>quoted</p></blockquote>",
            "<pre><code>fn main() { println!(&quot;&lt;hi&gt;&quot;); }\n</code></pre>",
            "<th class=\"align-center\">a</th><th class=\"align-right\">b</th>",
            "<td class=\"align-center\">1</td>",
            "<hr>",
            "&lt;script&gt;alert(1)&lt;/script&gt;",
            "&lt;img src=x onerror=alert(2)&gt;",
            "href=\"https://example.com/?a=1&amp;b=&quot;2&quot;\"",
            "href=\"notes.md\"",
            "<span class=\"markdown-image\">[image: alt text]</span>",
        ] {
            assert!(html.contains(expected), "missing {expected} in {html}");
        }
        assert!(!html.contains("<script"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("javascript:"), "{html}");
        assert!(html.contains("bad") && html.contains("ctl"));
        assert_eq!(html.matches("<a ").count(), html.matches("</a>").count());
    }

    #[test]
    fn safe_urls_follow_the_scheme_rules() {
        assert_eq!(
            safe_url(" https://a.example "),
            Some("https://a.example".into())
        );
        assert_eq!(
            safe_url("MAILTO:x@example.com"),
            Some("MAILTO:x@example.com".into())
        );
        assert_eq!(
            safe_url("../relative/path"),
            Some("../relative/path".into())
        );
        assert_eq!(safe_url("#section"), Some("#section".into()));
        assert_eq!(safe_url("javascript:alert(1)"), None);
        assert_eq!(safe_url("jav\tascript:alert(1)"), None);
        assert_eq!(safe_url("data:text/html,x"), None);
        assert_eq!(safe_url("\u{1}\u{7f}"), None);
    }

    #[test]
    fn tree_prefixes_follow_the_tree_connectors() {
        let gutters = Rc::new(vec![(0, true)]);
        let row = |indent, last, gutters: &Rc<Vec<(usize, bool)>>| Row {
            index: 0,
            indent,
            just_branched: true,
            show_connector: true,
            last,
            gutters: gutters.clone(),
            virtual_root_child: false,
        };
        let none = Rc::new(Vec::new());
        assert_eq!(tree_prefix(&row(1, false, &none), false), "├─ ");
        assert_eq!(tree_prefix(&row(1, true, &none), false), "└─ ");
        assert_eq!(tree_prefix(&row(2, true, &gutters), false), "│  └─ ");
        assert_eq!(tree_prefix(&row(2, false, &none), true), "├─ ");
        // A continuing vertical line takes precedence over a connector.
        assert_eq!(tree_prefix(&row(1, false, &gutters), false), "│  ");
        let deep = row(MAX_TREE_INDENT + 10, true, &none);
        assert_eq!(
            tree_prefix(&deep, false).chars().count(),
            MAX_TREE_INDENT * 3
        );
    }
}
