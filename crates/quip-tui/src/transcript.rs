//! Bounded transcript previews. The journal remains the full source of history.

mod agent;
mod compact;
mod diff;
mod group;
mod session;
mod shell;
mod tool;
mod word_diff;

use crate::markdown::{MarkdownOptions, render_markdown};

use group::CallView;
use quip_types::{
    Collapse, ContentBlock, ConversationNode, NodeId, NodePayload, Role, TextBlobKind, ToolSummary,
};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    ops::Range,
    sync::Arc,
};
use tool::{BoxState, call_details, render_tool, tool_argument_preview};

pub(crate) use agent::{AgentNames, names_in};
pub(crate) use diff::{DiffView, EditFile};
pub(crate) use group::Live;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    pub(crate) diff_added: Style,
    pub(crate) diff_removed: Style,
    pub(crate) diff_context: Style,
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
            diff_added: Style::new().fg(Color::Green),
            diff_removed: Style::new().fg(Color::Red),
            diff_context: MUTED,
        }
    }
}

/// What an edit's box shows below its title: Pi shows the diff.
#[derive(Clone, Debug)]
pub(crate) enum EditDiff {
    /// The patch was asked for and has not arrived.
    Loading,
    /// The daemon is too old to send patches.
    Unavailable,
    /// The daemon could not send the patch.
    Failed,
    Ready(Arc<DiffView>),
}

impl PartialEq for EditDiff {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Loading, Self::Loading)
            | (Self::Unavailable, Self::Unavailable)
            | (Self::Failed, Self::Failed) => true,
            (Self::Ready(left), Self::Ready(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

/// A transcript item and the rows it covers, where a click toggles it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Region {
    /// Rows of [`Transcript::rows`].
    pub(crate) rows: Range<usize>,
    /// Whether the first and last columns are left out, as they are from
    /// the inside of a Pi box.
    pub(crate) inner: bool,
    pub(crate) item: Item,
    /// Whether the item is drawn open: a box expanded, a row opened into
    /// its boxes, thinking shown or a card's body shown.
    pub(crate) open: bool,
    /// The row a box stands for when a click on it returns to that row
    /// instead of toggling the box: a single call's row opened into its
    /// box, which is at its most detailed level (design 3.1).
    pub(crate) closes: Option<Item>,
    /// The single call's row a box was opened from, at either of Pi's
    /// levels, which Alt+O's focus follows from the row to its box.
    pub(crate) from: Option<Item>,
}

/// An item as the last [`Transcript::rows`] and [`Transcript::live_rows`]
/// calls drew it, with rows counted from the transcript's first row as
/// drawn with the live calls in place.
pub(crate) struct Drawn<'a> {
    /// The rows a click on the item reaches.
    pub(crate) rows: Range<usize>,
    /// Every row the item takes: a box's or card's rows with the padding
    /// rows above and below them.
    pub(crate) covers: Range<usize>,
    pub(crate) region: &'a Region,
}

impl<'a> Drawn<'a> {
    /// `region` drawn `by` rows further down than it was rendered.
    fn at(region: &'a Region, by: usize) -> Self {
        let covers = if region.inner {
            region.rows.start.saturating_sub(1)..region.rows.end + 1
        } else {
            region.rows.clone()
        };
        Self {
            rows: region.rows.start + by..region.rows.end + by,
            covers: covers.start + by..covers.end + by,
            region,
        }
    }
}

/// What a click toggles, as Pi's `MouseRegion`s do.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Item {
    /// A settled tool call's box, by call ID: Pi's collapsed or expanded
    /// level.
    Tool(String),
    /// An activity or change row, by its first call's message and section:
    /// folded, or opened into Pi's boxes.
    Row { node: NodeId, section: usize },
    /// The `run`th thinking run of an assistant message.
    Thinking { node: NodeId, run: usize },
    /// A skill card: its message and section.
    Skill { node: NodeId, section: usize },
    /// A compaction or branch-summary card.
    Card(NodeId),
    /// The `item`th message of a mail node: its row, or its card.
    Mail { node: NodeId, item: usize },
}

impl Item {
    fn node(&self) -> Option<NodeId> {
        match self {
            Self::Tool(_) => None,
            Self::Row { node, .. }
            | Self::Thinking { node, .. }
            | Self::Skill { node, .. }
            | Self::Card(node)
            | Self::Mail { node, .. } => Some(*node),
        }
    }
}

/// How entries are drawn besides the width: the Ctrl+T and Ctrl+O states,
/// and items a click set apart from those states.
struct Display<'a> {
    thinking: bool,
    tools: bool,
    overrides: &'a HashMap<Item, bool>,
}

impl Display<'_> {
    /// Whether `item` is expanded: thinking shown, or a box or card open.
    fn expanded(&self, item: &Item) -> bool {
        self.overrides.get(item).copied().unwrap_or(match item {
            Item::Thinking { .. } => self.thinking,
            _ => self.tools,
        })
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
    /// What the call acts on, named as every view names it (`tool_target`).
    target: Option<String>,
    /// What an agent tool's arguments say.
    agent: Option<Box<agent::AgentCall>>,
}

enum EntryKind {
    User,
    Assistant,
    Diagnostic,
    Custom {
        collapsed: Option<&'static str>,
    },
    Tool {
        id: Option<String>,
        failed: bool,
        /// A failed result's last non-blank output line, which a failed
        /// command's `⎿` line shows.
        last_line: Option<String>,
        /// What an agent tool's result recorded.
        receipt: Option<Box<agent::Receipt>>,
    },
    Shell(shell::Card),
    /// Delivered agent mail, one message per row or card.
    Mail(Vec<agent::MailView>),
}

struct Entry {
    id: NodeId,
    kind: EntryKind,
    sections: Vec<Section>,
    bytes: usize,
    /// The model that wrote an assistant message, which an agent it starts
    /// on another model is compared with.
    model: Option<String>,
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
    cached_regions: Vec<Region>,
    /// What each edit's box shows, by call ID.
    diffs: HashMap<String, EditDiff>,
    /// Items a click expanded or collapsed against Ctrl+T or Ctrl+O, which
    /// clear them, as Pi's toggles reset its components.
    overrides: HashMap<Item, bool>,
    /// Which kinds of successful call fold into rows.
    collapse: Collapse,
    /// Display facts of the window's calls, by call ID.
    summaries: HashMap<String, ToolSummary>,
    /// Whether the chat is ephemeral, whose unknown outcomes the command
    /// line can settle.
    ephemeral: bool,
    /// Rows of the pieces the last `rows` call drew.
    cache: group::Cache,
    /// A run is live, so the calls of the last message that have not
    /// settled are drawn on every frame (design 3.6).
    live: bool,
    /// The row of the last `rows` call where those calls go.
    cached_live: Option<usize>,
    /// Those calls as the last `live_rows` call drew them.
    overlay: Overlay,
    /// The names of the chat's parent and child agents.
    names: AgentNames,
}

/// The live calls as last drawn into the rows: where, how many rows, and
/// the items they show.
#[derive(Default)]
struct Overlay {
    at: usize,
    rows: usize,
    regions: Vec<Region>,
    /// The last of them is a live row, which a row after it joins.
    ends_with_row: bool,
    /// Each call's ID and the first of its rows, counted from `at`.
    calls: Vec<(String, usize)>,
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
            cached_regions: Vec::new(),
            diffs: HashMap::new(),
            overrides: HashMap::new(),
            // Pi 1.8's transcript until the app applies the appearance.
            collapse: Collapse::none(),
            summaries: HashMap::new(),
            ephemeral: false,
            cache: group::Cache::default(),
            live: false,
            cached_live: None,
            overlay: Overlay::default(),
            names: AgentNames::new(),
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
        // Clicks hold for items still in the window, as Pi keeps the
        // components of the session it shows.
        let mut overrides = std::mem::take(&mut self.overrides);
        overrides.retain(|item, _| match item.node() {
            Some(node) => self.contains_node(node),
            None => matches!(item, Item::Tool(id) if self.shows_call(id)),
        });
        self.overrides = overrides;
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

    /// Set the Ctrl+T and Ctrl+O states. A change clears what clicks set on
    /// the items it covers: thinking runs for Ctrl+T, boxes and cards for
    /// Ctrl+O.
    pub(crate) fn set_visibility(&mut self, thinking: bool, tools: bool) {
        if self.thinking != thinking || self.tools != tools {
            let (cleared_thinking, cleared_tools) =
                (self.thinking != thinking, self.tools != tools);
            self.overrides.retain(|item, _| match item {
                Item::Thinking { .. } => !cleared_thinking,
                _ => !cleared_tools,
            });
            self.thinking = thinking;
            self.tools = tools;
            self.cached_width = None;
        }
    }

    /// Show one more level of the item drawn at `column` of transcript row
    /// `row`, as the last `rows` call drew it `width` columns wide, or the
    /// least once it shows everything (design 3.1). A row opens into Pi's
    /// collapsed boxes and an open group's row closes it; a box, thinking
    /// run or card toggles as Pi's click does, except that a single call's
    /// box at its last level returns to its row. Returns whether an item was
    /// there. Inside a box or card, the padding columns are not part of it.
    /// Rows count from the transcript's first as drawn with the live
    /// calls ([`Transcript::live_rows`]).
    pub(crate) fn click(&mut self, row: usize, column: u16, width: u16) -> bool {
        let Some(region) = self
            .drawn()
            .find(|drawn| {
                drawn.rows.contains(&row)
                    && (!drawn.region.inner || (1..width.saturating_sub(1)).contains(&column))
            })
            .map(|drawn| drawn.region.clone())
        else {
            return false;
        };
        self.open_one_more(&region);
        self.cached_width = None;
        true
    }

    /// Show one more level of `item` as drawn last, as a click on it does.
    /// Returns whether the item was drawn.
    pub(crate) fn toggle(&mut self, item: &Item) -> bool {
        let Some(region) = self.drawn_item(item) else {
            return false;
        };
        self.open_one_more(&region);
        self.cached_width = None;
        true
    }

    /// The edits [`Transcript::edits`] would list once [`Transcript::toggle`]
    /// showed one more level of `item`. Nothing drawn changes.
    pub(crate) fn edits_toggling(&mut self, item: &Item) -> Vec<String> {
        let Some(region) = self.drawn_item(item) else {
            return self.edits();
        };
        let overrides = self.overrides.clone();
        self.open_one_more(&region);
        let edits = self.edits_in(&self.group());
        self.overrides = overrides;
        edits
    }

    fn drawn_item(&self, item: &Item) -> Option<Region> {
        self.drawn()
            .find(|drawn| drawn.region.item == *item)
            .map(|drawn| drawn.region.clone())
    }

    /// Set what a click on `region` changes: a single call's box at its
    /// last level returns to its row, and any other item toggles.
    fn open_one_more(&mut self, region: &Region) {
        match &region.closes {
            Some(row) => {
                self.overrides.remove(&region.item);
                self.overrides.insert(row.clone(), false);
            }
            None => {
                self.overrides.insert(region.item.clone(), !region.open);
            }
        }
    }

    /// The items the last [`Transcript::rows`] and [`Transcript::live_rows`]
    /// calls drew, in row order. Nothing is allocated.
    pub(crate) fn drawn(&self) -> impl DoubleEndedIterator<Item = Drawn<'_>> + '_ {
        let overlay = &self.overlay;
        let at = overlay.at;
        self.cached_regions
            .iter()
            .filter(move |region| region.rows.start < at)
            .map(|region| Drawn::at(region, 0))
            .chain(
                overlay
                    .regions
                    .iter()
                    .map(move |region| Drawn::at(region, at)),
            )
            .chain(
                self.cached_regions
                    .iter()
                    .filter(move |region| region.rows.start >= at)
                    .map(move |region| Drawn::at(region, overlay.rows)),
            )
    }

    /// Draw again what changed since the last frame `width` columns wide,
    /// so that [`Transcript::drawn`] holds every click and key so far. The
    /// live calls are drawn without spinner frames or times, which change
    /// no row's place.
    pub(crate) fn refresh(&mut self, width: u16) {
        if width == 0 || self.cached_width == Some(width) {
            return;
        }
        self.rows(width);
        let live = Live {
            spinner: &|_| ' ',
            elapsed: &|_| None,
        };
        self.live_rows(width, &live);
    }

    /// Set what each edit's box shows below its title.
    pub(crate) fn set_diffs(&mut self, diffs: HashMap<String, EditDiff>) {
        if self.diffs != diffs {
            self.diffs = diffs;
            self.cached_width = None;
        }
    }

    /// Set which kinds of successful call fold into rows.
    pub(crate) fn set_collapse(&mut self, collapse: Collapse) {
        if self.collapse != collapse {
            self.collapse = collapse;
            self.cached_width = None;
        }
    }

    /// Which kinds of successful call fold into rows.
    pub(crate) fn collapse(&self) -> Collapse {
        self.collapse
    }

    /// Set the display facts of the window's calls, by call ID.
    pub(crate) fn set_summaries(&mut self, summaries: &HashMap<String, ToolSummary>) {
        if self.summaries != *summaries {
            self.summaries.clone_from(summaries);
            self.cached_width = None;
        }
    }

    /// Set whether a run is live, which draws the calls of the last message
    /// that have not settled on every frame ([`Transcript::live_rows`]).
    pub(crate) fn set_live(&mut self, live: bool) {
        if self.live != live {
            self.live = live;
            self.cached_width = None;
        }
    }

    /// Set the names agent rows and mail rows give the chat's parent and
    /// child agents. Only the rows that name an agent whose name changed are
    /// drawn again.
    pub(crate) fn set_agent_names(&mut self, names: &AgentNames) {
        let names: AgentNames = names
            .iter()
            .map(|(id, name)| (*id, fragment_of(name, 64)))
            .collect();
        if self.names != names {
            let changed: HashSet<_> = self
                .names
                .keys()
                .chain(names.keys())
                .filter(|id| self.names.get(id) != names.get(id))
                .copied()
                .collect();
            self.names = names;
            self.forget_names(&changed);
            self.cached_width = None;
        }
    }

    /// Set whether the attached chat is ephemeral.
    pub(crate) fn set_ephemeral(&mut self, ephemeral: bool) {
        if self.ephemeral != ephemeral {
            self.ephemeral = ephemeral;
            self.cached_width = None;
        }
    }

    /// Call IDs of the window's edits that succeeded and are drawn in Pi's
    /// box, which shows the diff, newest first. An edit on a change row
    /// needs only its counts. The pieces of the last `rows` call are used
    /// while nothing has changed since.
    pub(crate) fn edits(&self) -> Vec<String> {
        if self.cached_width.is_some() {
            self.edits_in(&self.cache.last)
        } else {
            self.edits_in(&self.group())
        }
    }

    /// The edits [`Transcript::edits`] would list with Ctrl+O at `tools`
    /// and the switches of `collapse`, after a change of Ctrl+O cleared what
    /// clicks set. Nothing drawn changes.
    pub(crate) fn edits_with(&mut self, tools: bool, collapse: Collapse) -> Vec<String> {
        let overrides = self.overrides.clone();
        if tools != self.tools {
            self.overrides
                .retain(|item, _| matches!(item, Item::Thinking { .. }));
        }
        let saved = (
            std::mem::replace(&mut self.tools, tools),
            std::mem::replace(&mut self.collapse, collapse),
        );
        let edits = self.edits_in(&self.group());
        (self.tools, self.collapse) = saved;
        self.overrides = overrides;
        edits
    }

    fn edits_in(&self, pieces: &[group::Piece]) -> Vec<String> {
        let index = self.entry_index();
        let mut edits = Vec::new();
        for piece in pieces.iter().rev() {
            if let group::Piece::Box { call, .. } = piece
                && let Some(entry) = index.get(&call.node).map(|&entry| &self.entries[entry])
                && let Some(section) = entry.sections.get(call.section)
                && let Kind::Tool(ToolPreview { id: Some(id), .. }) = &section.kind
                && section.title == "edit"
                && call
                    .result
                    .and_then(|result| index.get(&result))
                    .is_some_and(|&result| {
                        matches!(
                            self.entries[result].kind,
                            EntryKind::Tool { failed: false, .. }
                        )
                    })
            {
                edits.push(id.clone());
            }
        }
        edits
    }

    /// Whether the window holds the call `call_id`, settled or not.
    pub(crate) fn shows_call(&self, call_id: &str) -> bool {
        self.entries.iter().any(|entry| {
            entry.sections.iter().any(|section| {
                matches!(&section.kind, Kind::Tool(ToolPreview { id: Some(id), .. }) if id == call_id)
            })
        })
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
        let display = Display {
            thinking: show_thinking,
            tools: false,
            overrides: &HashMap::new(),
        };
        entry.render_text(&mut rows, width, &display, false);
        rows.finish(width)
    }

    /// A call the model is still streaming, or one the window does not
    /// hold yet, drawn as [`Transcript::live_rows`] draws the window's.
    /// `spaced`: a blank row separates a live row from what is above.
    /// Returns the rows and whether they are a live row.
    pub(crate) fn tool_preview_rows(
        &self,
        name: &str,
        arguments: &str,
        width: u16,
        spaced: bool,
        live: &Live<'_>,
        call_id: &str,
    ) -> (Vec<Line<'static>>, bool) {
        let mut rows = Rows::new(self.theme);
        let name = fragment(name);
        let arguments = safe_text(arguments);
        let parsed = serde_json::from_str(&arguments).ok();
        let (detail, range) = parsed
            .as_ref()
            .map(|json| call_details(&name, json))
            .unwrap_or_default();
        let target = parsed
            .as_ref()
            .and_then(|json| quip_types::tool_target(&name, json))
            .map(|target| fragment_of(&target, 512));
        let arguments = if name == "write" {
            parsed
                .as_ref()
                .map(|json| tool_argument_preview(&name, json, MAX_NODE_BYTES).0)
                .unwrap_or_default()
        } else {
            arguments
        };
        let agent = parsed
            .as_ref()
            .and_then(|json| agent::AgentCall::parse(&name, json))
            .map(Box::new);
        let preview = ToolPreview {
            id: None,
            detail,
            range,
            target,
            agent,
        };
        let call = CallView {
            name: &name,
            preview: &preview,
            args: &arguments,
            result: None,
            summary: None,
            names: &self.names,
            spawner: None,
        };
        let row = self.live_call(
            &mut rows,
            width.max(1),
            &call,
            None,
            spaced,
            (live.spinner)(Some(call_id)),
            (live.elapsed)(call_id),
        );
        (rows.finish(width.max(1)), row)
    }

    /// The calls of the window's last message that have not settled while
    /// a run is live, drawn on every frame for the spinner and the elapsed
    /// times. They go at transcript row [`Transcript::live_row`] of the last
    /// `rows` call, which must be for the same `width`, and clicks count
    /// rows with them in place.
    pub(crate) fn live_rows(&mut self, width: u16, live: &Live<'_>) -> Vec<Line<'static>> {
        let (rows, overlay) = self.render_live(width.max(1), live);
        self.overlay = overlay;
        rows
    }

    /// The row of the last `rows` call where [`Transcript::live_rows`] go.
    pub(crate) fn live_row(&self) -> Option<usize> {
        self.cached_live
    }

    /// The ID of each call the last [`Transcript::live_rows`] drew, with
    /// the first of its rows, counted from where they go.
    pub(crate) fn live_call_rows(&self) -> &[(String, usize)] {
        &self.overlay.calls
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

    /// The grouping pass runs again whenever the window, a switch, a fact or
    /// a click changes, and draws only the pieces it changed (design 3.14).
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
            let pieces = self.group();
            self.assemble(&pieces, width, &mut rows);
            self.cache.last = pieces;
            let finished = rows.finish_with_marks(width);
            self.cached_rows = finished.rows;
            self.cached_prompts = finished.marks;
            self.cached_regions = finished.regions;
            self.cached_live = finished.live;
            self.cached_width = Some(width);
        }
        &self.cached_rows
    }

    /// The items in the rows from the last `rows` call, in row order.
    pub(crate) fn regions(&self) -> &[Region] {
        &self.cached_regions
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
    /// Draw the entry without its tool calls, which are pieces of their own.
    /// `absorb` leaves out hidden thinking inside a folded run.
    fn render_text(&self, rows: &mut Rows, width: u16, display: &Display<'_>, absorb: bool) {
        if self.sections.is_empty()
            && !matches!(self.kind, EntryKind::Tool { .. } | EntryKind::Shell(_))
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
            EntryKind::Assistant | EntryKind::Diagnostic => {
                let first = rows.pushed;
                let mut needs_spacer = true;
                let mut run = 0;
                let mut sections = self.sections.iter().enumerate().peekable();
                while let Some((index, section)) = sections.next() {
                    match &section.kind {
                        Kind::Tool(_) => {}
                        Kind::Reasoning => {
                            let mut paragraphs: Vec<_> = Some(section.body.trim())
                                .filter(|body| !body.is_empty())
                                .into_iter()
                                .collect();
                            while sections
                                .peek()
                                .is_some_and(|(_, next)| matches!(next.kind, Kind::Reasoning))
                            {
                                if let Some((_, next)) = sections.next() {
                                    let body = next.body.trim();
                                    if !body.is_empty() {
                                        paragraphs.push(body);
                                    }
                                }
                            }
                            if paragraphs.is_empty() || absorb {
                                continue;
                            }
                            if needs_spacer {
                                rows.blank(base);
                            }
                            // Pi's click toggles one run, across its width.
                            let item = Item::Thinking { node: self.id, run };
                            run += 1;
                            let start = rows.pushed;
                            let open = display.expanded(&item);
                            if open {
                                rows.markdown(
                                    &paragraphs.join("\n\n"),
                                    width,
                                    rows.theme.thinking,
                                    false,
                                );
                            } else {
                                rows.padded("Thinking...", width, rows.theme.thinking, base, false);
                            }
                            rows.region(start..rows.pushed, false, item, open);
                            needs_spacer = true;
                        }
                        Kind::Skill => {
                            rows.blank(base);
                            let style = rows.theme.custom;
                            rows.blank(style);
                            let item = Item::Skill {
                                node: self.id,
                                section: index,
                            };
                            let expanded = display.expanded(&item);
                            let start = rows.pushed;
                            let mut label = vec![
                                Span::styled(
                                    "[skill] ",
                                    rows.theme.accent.add_modifier(Modifier::BOLD),
                                ),
                                Span::raw(section.title.as_str()),
                            ];
                            if !expanded {
                                label.push(Span::styled(" (ctrl+o to expand)", MUTED));
                            }
                            rows.styled(&label, width, style, true);
                            if expanded {
                                rows.padded(&section.body, width, style, style, true);
                            }
                            rows.region(start..rows.pushed, true, item, expanded);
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
                // Pi renders the assistant's whole message before its tool cards,
                // even when the provider interleaves calls and text in one
                // response. The calls are pieces of their own.
                let tool_calls = self
                    .sections
                    .iter()
                    .any(|section| matches!(section.kind, Kind::Tool(_)));
                if matches!(self.kind, EntryKind::Assistant) && !tool_calls {
                    rows.mark(first);
                }
            }
            EntryKind::Custom { collapsed } => {
                let style = rows.theme.custom;
                rows.blank(base);
                rows.blank(style);
                // Compaction and branch-summary cards toggle on a click.
                let item = Item::Card(self.id);
                let expanded = display.expanded(&item);
                let start = rows.pushed;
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
                    if let Some(label) = collapsed.filter(|_| !expanded) {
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
                if collapsed.is_some() {
                    rows.region(start..rows.pushed, true, item, expanded);
                }
                rows.blank(style);
            }
            EntryKind::Tool { id, .. } => {
                let preview = ToolPreview {
                    id: None,
                    detail: id.as_deref().map(fragment).unwrap_or_default(),
                    range: String::new(),
                    target: None,
                    agent: None,
                };
                let call = CallView {
                    name: "Tool result",
                    preview: &preview,
                    args: "",
                    result: Some(self),
                    summary: None,
                    names: &AgentNames::new(),
                    spawner: None,
                };
                let state = BoxState {
                    expanded: display.tools,
                    ..BoxState::default()
                };
                render_tool(rows, width, &call, &state);
            }
            EntryKind::Shell(card) => card.render(rows, width, display.tools, ' '),
            // Each message is a piece of its own.
            EntryKind::Mail(_) => {}
        }
    }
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
    /// Items by pushed-row positions.
    regions: Vec<Region>,
    /// The pushed-row position where the live overlay goes.
    live: Option<usize>,
}

/// Rows rendered once, with where prompts start and where items lie.
struct Finished {
    rows: Vec<Line<'static>>,
    marks: Vec<usize>,
    regions: Vec<Region>,
    live: Option<usize>,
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

    /// Record an item over `rows`, values of `pushed`, drawn `open` or not.
    fn region(&mut self, rows: Range<usize>, inner: bool, item: Item, open: bool) {
        self.closing_region(rows, inner, item, open, (None, None));
    }

    /// Record a box opened `from` a single call's row, whose click may
    /// return it to the row `closes`.
    fn closing_region(
        &mut self,
        rows: Range<usize>,
        inner: bool,
        item: Item,
        open: bool,
        (closes, from): (Option<Item>, Option<Item>),
    ) {
        if rows.start < rows.end && rows.end <= self.pushed {
            self.regions.push(Region {
                rows,
                inner,
                item,
                open,
                closes,
                from,
            });
        }
    }

    fn finish(self, width: u16) -> Vec<Line<'static>> {
        self.finish_with_marks(width).rows
    }

    fn finish_with_marks(mut self, width: u16) -> Finished {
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
        let regions = self
            .regions
            .into_iter()
            .filter(|region| region.rows.end > dropped)
            .map(|region| Region {
                rows: region.rows.start.max(dropped) - dropped + shift
                    ..region.rows.end - dropped + shift,
                ..region
            })
            .collect();
        let live = self.live.map(|row| row.saturating_sub(dropped) + shift);
        Finished {
            rows: self.rows.into_iter().collect(),
            marks,
            regions,
            live,
        }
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
                    let target = quip_types::tool_target(&name, arguments)
                        .map(|target| fragment_of(&target, 512))
                        .filter(|target| {
                            target.len() + detail.len() + range.len() + name.len() + 64
                                <= self.remaining()
                        });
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
                    let agent = agent::AgentCall::parse(&name, arguments)
                        .filter(|agent| agent.bytes() + 256 <= self.remaining());
                    self.bytes += id.as_ref().map_or(0, String::len)
                        + detail.len()
                        + range.len()
                        + target.as_ref().map_or(0, String::len)
                        + agent.as_ref().map_or(0, agent::AgentCall::bytes);
                    let (title, kind) = if interrupted {
                        (format!("Unexecuted tool fragment: {name}"), Kind::Plain)
                    } else {
                        (
                            name,
                            Kind::Tool(ToolPreview {
                                id,
                                detail,
                                range,
                                target,
                                agent: agent.map(Box::new),
                            }),
                        )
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
            model: None,
        }
    }
}

fn preview(node: &ConversationNode) -> Entry {
    let mut builder = Builder::new();
    let mut kind = EntryKind::Diagnostic;
    let mut model = None;
    match &node.payload {
        NodePayload::Message(message) => match message.role {
            Role::User => {
                kind = EntryKind::User;
                builder.content(&message.content, true, Color::Reset, false);
            }
            Role::Assistant => {
                kind = EntryKind::Assistant;
                model = message.model.as_deref().map(fragment);
                builder.bytes += model.as_ref().map_or(0, String::len);
                builder.content(&message.content, true, Color::Reset, false);
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().and_then(bounded_call_id);
                let failed = matches!(message.content.first(), Some(ContentBlock::Text { text })
                    if text.trim_end_matches('\n') == "Tool reported an error:");
                let last_line = failed
                    .then(|| last_output_line(&message.content[1..]))
                    .flatten();
                // A receipt takes at most half the node's bytes; one larger
                // is cut, not dropped, so its box still says what it read.
                let receipt = (!failed)
                    .then(|| agent::Receipt::parse(&message.content))
                    .flatten()
                    .map(|mut receipt| {
                        receipt.fit(MAX_NODE_BYTES / 2);
                        receipt
                    });
                builder.bytes += id.as_ref().map_or(0, String::len)
                    + last_line.as_ref().map_or(0, String::len)
                    + receipt.as_ref().map_or(0, agent::Receipt::bytes);
                kind = EntryKind::Tool {
                    id,
                    failed,
                    last_line,
                    receipt: receipt.map(Box::new),
                };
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
            let (views, bytes) = agent::MailView::of(items, builder.remaining(), MAX_BLOCKS);
            builder.bytes += bytes;
            kind = EntryKind::Mail(views);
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
    let mut entry = builder.finish(node.id, kind);
    entry.model = model;
    entry
}

fn fragment(text: &str) -> String {
    fragment_of(text, 160)
}

/// The last non-blank line of a failed result's output: its first text
/// block, which a shell command fills with the tail of what it printed. It
/// is read from the node, not the preview, so neither the preview's byte
/// limit nor a resource block after the output hides it. Output over 16 KiB
/// reaches the node as a text blob that holds only its head, so its last
/// line is unknown. Only the last `MAX_SCAN_BYTES` of the output are read,
/// and the line is kept to 1 KiB.
fn last_output_line(blocks: &[ContentBlock]) -> Option<String> {
    const LIMIT: usize = 1024;
    let Some(ContentBlock::Text { text }) = blocks.first() else {
        return None;
    };
    let mut start = text.len().saturating_sub(MAX_SCAN_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].lines().rev().find_map(|line| {
        let mut scan = line.len();
        let (line, cut) = sanitize(line, LIMIT, &mut scan);
        let line = line.replace('\n', " ");
        let line = line.trim();
        (!line.is_empty()).then(|| {
            if cut {
                format!("{line}…")
            } else {
                line.to_owned()
            }
        })
    })
}

/// Terminal-safe text on one line, at most `limit` bytes.
fn fragment_of(text: &str, limit: usize) -> String {
    let mut scan = limit.saturating_mul(4).max(1024);
    let (text, _) = sanitize(text, limit, &mut scan);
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
        AgentInboxItem, AgentMail, AgentMailContext, AgentMailOrigin, BlobRef, BranchId, MailId,
        MailItem, MailKind, Message, RunId, SessionId, SystemPatch,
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
        let Finished {
            rows: lines, marks, ..
        } = rows.finish_with_marks(80);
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
        // With `mail` off, as in the Pi preset, each message is its card.
        let mut transcript = Transcript::new();
        transcript.set_collapse(Collapse::none());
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
            &transcript.entries[0].kind,
            EntryKind::Mail(items) if items.len() == 3
        ));

        let output = lines(&mut transcript, 120);
        assert_eq!(output.matches("Agent activity").count(), 3);
        // An agent the client has no name for is its short ID.
        for label in ["Agent question", "User answer", "Legacy update"] {
            assert!(output.contains(&format!("{label} from agent {}", agent::short(sender))));
        }
        assert!(!output.contains(&sender.to_string()));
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

    /// The transcript of a turn with each item a click toggles: two thinking
    /// runs, a skill card, a settled read, an unsettled bash call, and a
    /// compaction card.
    fn clickable() -> (Transcript, Vec<ConversationNode>) {
        let reference = BlobRef {
            sha256: "c".repeat(64),
            byte_length: 10,
            media_type: "text/plain".into(),
        };
        let mut request = Message::text(Role::Assistant, "");
        request.content = vec![
            ContentBlock::Thinking {
                text: "First run of thought.".into(),
            },
            ContentBlock::text("Between the runs."),
            ContentBlock::Thinking {
                text: "Second run of thought.".into(),
            },
            ContentBlock::Skill {
                name: "fix-slop".into(),
                source_path: "/skills/fix-slop/SKILL.md".into(),
                source: reference,
            },
            ContentBlock::ToolCall {
                call_id: "call_read".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
            },
            ContentBlock::ToolCall {
                call_id: "call_bash".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "make"}),
            },
        ];
        let mut result = Message::text(
            Role::Tool,
            (1..=12).map(|n| format!("line {n}\n")).collect::<String>(),
        );
        result.tool_call_id = Some("call_read".into());
        let nodes = vec![
            node(NodePayload::Message(request)),
            node(NodePayload::Message(result)),
            node(NodePayload::Compaction {
                summary: "The summary of earlier work.".into(),
                first_kept: None,
                source_revision: 1,
                system_checkpoint: SystemPatch::default(),
            }),
        ];
        let mut transcript = Transcript::new();
        transcript.replace(&nodes);
        transcript.set_visibility(false, false);
        (transcript, nodes)
    }

    /// The row of the first region whose item satisfies `which`, and the item.
    fn region_row(transcript: &mut Transcript, which: impl Fn(&Item) -> bool) -> (usize, Item) {
        transcript.rows(80);
        let region = transcript
            .regions()
            .iter()
            .find(|region| which(&region.item))
            .expect("a region");
        (region.rows.start, region.item.clone())
    }

    #[test]
    fn items_are_clickable_where_pi_draws_them() {
        let (mut transcript, nodes) = clickable();
        let rows: Vec<String> = transcript
            .rows(80)
            .iter()
            .map(ToString::to_string)
            .collect();
        let regions = transcript.regions().to_vec();
        let text = |region: &Region| rows[region.rows.clone()].join("\n");
        let [first, second, skill, read, card] = regions.as_slice() else {
            panic!("{regions:?}\n{}", rows.join("\n"));
        };
        // Thinking runs, across the whole width.
        assert_eq!(
            first.item,
            Item::Thinking {
                node: nodes[0].id,
                run: 0
            }
        );
        assert_eq!(
            second.item,
            Item::Thinking {
                node: nodes[0].id,
                run: 1
            }
        );
        assert!(!first.inner && text(first).trim() == "Thinking...");
        // Cards and boxes, between their padding rows and columns.
        assert!(matches!(skill.item, Item::Skill { node, .. } if node == nodes[0].id));
        assert!(skill.inner && text(skill).contains("[skill] fix-slop"));
        assert_eq!(read.item, Item::Tool("call_read".into()));
        assert!(read.inner && text(read).starts_with(" read a.txt"));
        assert!(rows[read.rows.start - 1].trim().is_empty());
        assert!(rows[read.rows.end].trim().is_empty());
        assert_eq!(card.item, Item::Card(nodes[2].id));
        assert!(card.inner && text(card).contains("[compaction]"));
        // The unsettled bash call is not clickable, as in Pi.
        assert!(rows.iter().any(|row| row.contains("$ make")));
        // Padding columns of a box are not part of it; a thinking run's are.
        assert!(!transcript.click(read.rows.start, 0, 80));
        assert!(!transcript.click(read.rows.start, 79, 80));
        assert!(transcript.click(first.rows.start, 0, 80));
        assert!(!transcript.click(read.rows.end, 5, 80));
    }

    #[test]
    fn a_click_toggles_one_item_until_its_global_toggle_resets_it() {
        let (mut transcript, nodes) = clickable();
        let shown = |transcript: &mut Transcript| lines(transcript, 80);
        // One thinking run opens; the other stays folded.
        let (row, _) = region_row(&mut transcript, |item| {
            matches!(item, Item::Thinking { run: 1, .. })
        });
        assert!(transcript.click(row, 3, 80));
        let output = shown(&mut transcript);
        assert!(output.contains("Second run of thought."));
        assert!(!output.contains("First run of thought."));
        assert_eq!(output.matches("Thinking...").count(), 1);
        // A read opens to its whole output, and the skill and compaction
        // cards to their bodies.
        let (row, _) = region_row(&mut transcript, |item| matches!(item, Item::Tool(_)));
        assert!(transcript.click(row, 3, 80));
        let (row, _) = region_row(&mut transcript, |item| matches!(item, Item::Skill { .. }));
        assert!(transcript.click(row, 3, 80));
        let (row, _) = region_row(&mut transcript, |item| matches!(item, Item::Card(_)));
        assert!(transcript.click(row, 3, 80));
        let output = shown(&mut transcript);
        assert!(output.contains("line 12"));
        assert!(output.contains("Source: /skills/fix-slop/SKILL.md"));
        assert!(output.contains("The summary of earlier work."));
        // A second click closes it again.
        let (row, _) = region_row(&mut transcript, |item| matches!(item, Item::Card(_)));
        assert!(transcript.click(row, 3, 80));
        assert!(!shown(&mut transcript).contains("The summary of earlier work."));
        // Paging the same nodes keeps the clicks.
        transcript.replace(&nodes);
        assert!(shown(&mut transcript).contains("line 12"));
        // Ctrl+O resets boxes and cards; the thinking run keeps its click.
        transcript.set_visibility(false, true);
        transcript.set_visibility(false, false);
        let output = shown(&mut transcript);
        assert!(!output.contains("line 12"));
        assert!(!output.contains("Source: /skills"));
        assert!(output.contains("Second run of thought."));
        // Ctrl+T resets thinking runs.
        transcript.set_visibility(true, false);
        transcript.set_visibility(false, false);
        assert!(!shown(&mut transcript).contains("Second run of thought."));
        // With everything expanded, a click collapses one item.
        transcript.set_visibility(true, true);
        let (row, _) = region_row(&mut transcript, |item| {
            matches!(item, Item::Thinking { run: 0, .. })
        });
        assert!(transcript.click(row, 3, 80));
        let output = shown(&mut transcript);
        assert!(!output.contains("First run of thought."));
        assert!(output.contains("Second run of thought."));
        // Another chat drops them.
        transcript.replace(&[node(NodePayload::Message(Message::text(
            Role::User,
            "other",
        )))]);
        assert!(transcript.overrides.is_empty());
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
