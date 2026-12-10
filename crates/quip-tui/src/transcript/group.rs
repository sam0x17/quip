//! The grouping pass and the per-item row cache (design 3.14).
//!
//! Folding makes an item depend on its neighbours, the collapse switches,
//! display facts, patches and clicks, so rows are not cached per entry.
//! Instead every change to those runs the grouping pass, which turns the
//! window's entries into pieces: an entry's text, a call in Pi's box, an
//! activity row of consecutive calls, a change row, or the notices after an
//! entry. It reads no Markdown and wraps nothing. Each piece holds what its
//! rows depend on besides the width and theme, so a piece equal to the one
//! drawn last time reuses that piece's rows. Appending a node draws only the
//! pieces it changes, and a fact arriving draws only the rows that show it.

use super::{
    Display, EditDiff, Entry, EntryKind, Item, Kind, MAX_ROWS, Region, Rows, Section, ToolPreview,
    Transcript, TranscriptTheme, compact, tool::render_tool,
};
use quip_types::{Collapse, NodeId, ToolSummary};
use ratatui::text::Line;
use std::collections::{HashMap, HashSet};

/// A tool call of the window: the assistant entry and section that made it,
/// the result that answers it, and its display facts.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Call {
    pub(super) node: NodeId,
    pub(super) section: usize,
    pub(super) result: Option<NodeId>,
    pub(super) summary: Option<ToolSummary>,
}

/// Something the transcript draws, with what its rows depend on.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Piece {
    /// An entry's rows other than its tool calls. `levels` says whether each
    /// item a click toggles is open, in the order the entry draws them;
    /// `absorb` leaves out hidden thinking inside a folded run.
    Entry {
        node: NodeId,
        absorb: bool,
        levels: Vec<bool>,
    },
    /// One call in Pi's tool box. `ephemeral`: the call's outcome is
    /// unknown and the chat is ephemeral, which changes how the box says to
    /// settle it.
    Box {
        call: Call,
        expanded: bool,
        diff: Option<EditDiff>,
        ephemeral: bool,
    },
    /// Consecutive read, search, list, web, shell and other calls on one row.
    /// `spaced`: a blank row separates it from what is above.
    Activity { calls: Vec<Call>, spaced: bool },
    /// An edit or write on a row of its own. Consecutive edits of one path
    /// share it.
    Change { calls: Vec<Call>, spaced: bool },
    /// The notices after an entry. They change often and are cheap to draw,
    /// so they are drawn on every assembly.
    Notices(NodeId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Key {
    Entry(NodeId),
    Call(NodeId, usize),
}

impl Piece {
    fn key(&self) -> Option<Key> {
        let first = |calls: &[Call]| calls.first().map(|call| Key::Call(call.node, call.section));
        match self {
            Self::Entry { node, .. } => Some(Key::Entry(*node)),
            Self::Box { call, .. } => Some(Key::Call(call.node, call.section)),
            Self::Activity { calls, .. } | Self::Change { calls, .. } => first(calls),
            Self::Notices(_) => None,
        }
    }

    fn is_row(&self) -> bool {
        matches!(self, Self::Activity { .. } | Self::Change { .. })
    }
}

/// How the transcript shows a tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Activity,
    Change,
    Box,
}

/// What a call does, for folding and for the words of its row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ToolKind {
    Read,
    Search,
    List,
    WebSearch,
    WebFetch,
    Skill,
    AgentList,
    AgentResult,
    Shell,
    Edit,
    Write,
    /// Agent tools and plans get rows of their own in a later batch; until
    /// then they keep Pi's box.
    Agent,
    Other,
}

impl ToolKind {
    pub(super) fn of(name: &str) -> Self {
        match name {
            "read" => Self::Read,
            "grep" | "find" => Self::Search,
            "ls" => Self::List,
            "web_search" => Self::WebSearch,
            "web_fetch" => Self::WebFetch,
            "load_skill" => Self::Skill,
            "agent_list" => Self::AgentList,
            "agent_result" => Self::AgentResult,
            "bash" | "shell" => Self::Shell,
            "edit" => Self::Edit,
            "write" => Self::Write,
            "agent_spawn" | "agent_send" | "agent_wait" | "agent_interrupt" | "agent_follow_up"
            | "propose_plan" => Self::Agent,
            _ => Self::Other,
        }
    }

    /// The switch that folds this kind, if one does.
    fn switch(self, collapse: Collapse) -> Option<bool> {
        match self {
            Self::Read
            | Self::Search
            | Self::List
            | Self::WebSearch
            | Self::WebFetch
            | Self::Skill
            | Self::AgentList
            | Self::AgentResult => Some(collapse.reads),
            Self::Shell => Some(collapse.shell),
            Self::Edit | Self::Write => Some(collapse.changes),
            Self::Other => Some(collapse.other),
            Self::Agent => None,
        }
    }
}

/// One call with everything its row or box is drawn from.
#[derive(Clone, Copy)]
pub(super) struct CallView<'a> {
    pub(super) name: &'a str,
    pub(super) preview: &'a ToolPreview,
    pub(super) args: &'a str,
    pub(super) result: Option<&'a Entry>,
    pub(super) summary: Option<&'a ToolSummary>,
}

impl CallView<'_> {
    pub(super) fn kind(&self) -> ToolKind {
        ToolKind::of(self.name)
    }

    pub(super) fn failed(&self) -> bool {
        self.result
            .is_some_and(|entry| matches!(entry.kind, EntryKind::Tool { failed: true, .. }))
    }

    /// A shell command that exited with a non-zero status and a known
    /// outcome: the one failure that folds (U5).
    pub(super) fn exit_failure(&self) -> Option<i32> {
        let summary = self.summary?;
        (self.kind() == ToolKind::Shell && self.failed() && !summary.uncertain)
            .then_some(summary.exit_code?)
            .filter(|code| *code != 0)
    }

    /// Whether only the user can settle the call's outcome.
    pub(super) fn unknown(&self) -> bool {
        self.summary.is_some_and(|summary| summary.uncertain)
    }

    fn shape(&self, collapse: Collapse, tools: bool) -> Shape {
        let kind = self.kind();
        let folds = kind.switch(collapse) == Some(true);
        if tools || !folds || self.unknown() || self.result.is_none() {
            return Shape::Box;
        }
        if self.failed() {
            return if self.exit_failure().is_some() {
                Shape::Activity
            } else {
                Shape::Box
            };
        }
        match kind {
            ToolKind::Edit | ToolKind::Write => Shape::Change,
            _ => Shape::Activity,
        }
    }
}

/// An item's rows, with its prompt marks and click regions counted from its
/// first row.
pub(super) struct Rendered {
    rows: Vec<Line<'static>>,
    marks: Vec<usize>,
    regions: Vec<Region>,
    /// Rows were dropped from its front to keep it within `MAX_ROWS`.
    omitted: bool,
}

impl Rows {
    fn into_rendered(self) -> Rendered {
        let dropped = self.pushed - self.rows.len();
        Rendered {
            marks: self
                .marks
                .iter()
                .filter(|&&row| row >= dropped && row < self.pushed)
                .map(|row| row - dropped)
                .collect(),
            regions: self
                .regions
                .into_iter()
                .filter(|region| region.rows.end > dropped)
                .map(|region| Region {
                    rows: region.rows.start.max(dropped) - dropped..region.rows.end - dropped,
                    ..region
                })
                .collect(),
            rows: self.rows.into_iter().collect(),
            omitted: self.omitted,
        }
    }

    /// Append an item drawn on its own.
    fn extend_rendered(&mut self, rendered: &Rendered) {
        let base = self.pushed;
        for row in &rendered.rows {
            self.push(row.clone());
        }
        self.omitted |= rendered.omitted;
        self.marks
            .extend(rendered.marks.iter().map(|row| base + row));
        self.regions
            .extend(rendered.regions.iter().map(|region| Region {
                rows: base + region.rows.start..base + region.rows.end,
                ..region.clone()
            }));
    }
}

/// Rows of the pieces drawn at one width and theme, by piece.
#[derive(Default)]
pub(super) struct Cache {
    width: u16,
    theme: Option<TranscriptTheme>,
    pieces: HashMap<Key, (Piece, Rendered)>,
    /// The pieces of the last `rows` call, in order. They are the window's
    /// pieces until something changes, which clears `cached_width`.
    pub(super) last: Vec<Piece>,
    /// Pieces drawn, for tests of what a change draws again.
    #[cfg(test)]
    pub(super) drawn: usize,
    /// Draw every piece, even those whose rows the row limit drops, for
    /// tests that leaving them out changes nothing.
    #[cfg(test)]
    pub(super) draw_all: bool,
}

impl Entry {
    /// The thinking runs the entry draws: runs of consecutive reasoning
    /// sections with any text, numbered as [`Item::Thinking`] numbers them.
    fn thinking_runs(&self) -> usize {
        let mut runs = 0;
        let mut sections = self.sections.iter().peekable();
        while let Some(section) = sections.next() {
            if !matches!(section.kind, Kind::Reasoning) {
                continue;
            }
            let mut text = !section.body.trim().is_empty();
            while let Some(next) = sections.next_if(|next| matches!(next.kind, Kind::Reasoning)) {
                text |= !next.body.trim().is_empty();
            }
            runs += usize::from(text);
        }
        runs
    }

    /// Whether any thinking run of the entry is shown.
    fn thinking_open(&self, display: &Display<'_>) -> bool {
        (0..self.thinking_runs())
            .any(|run| display.expanded(&Item::Thinking { node: self.id, run }))
    }

    /// Whether each item a click toggles is open: an assistant message's
    /// thinking runs, then its skill cards; a compaction or branch card; a
    /// shell card or unmatched result.
    fn levels(&self, display: &Display<'_>) -> Vec<bool> {
        match &self.kind {
            EntryKind::Assistant | EntryKind::Diagnostic => {
                let thinking = (0..self.thinking_runs())
                    .map(|run| display.expanded(&Item::Thinking { node: self.id, run }));
                let skills = self
                    .sections
                    .iter()
                    .enumerate()
                    .filter(|(_, section)| matches!(section.kind, Kind::Skill))
                    .map(|(index, _)| {
                        display.expanded(&Item::Skill {
                            node: self.id,
                            section: index,
                        })
                    });
                thinking.chain(skills).collect()
            }
            EntryKind::Custom { collapsed: Some(_) } => {
                vec![display.expanded(&Item::Card(self.id))]
            }
            EntryKind::Tool { .. } | EntryKind::Shell(_) => vec![display.tools],
            EntryKind::User | EntryKind::Custom { collapsed: None } => Vec::new(),
        }
    }

    /// Whether the entry draws any row besides its tool calls.
    fn draws_text(&self, absorb: bool) -> bool {
        match self.kind {
            EntryKind::Assistant | EntryKind::Diagnostic => {
                self.sections.iter().any(|section| match section.kind {
                    Kind::Tool(_) => false,
                    Kind::Reasoning => !absorb && !section.body.trim().is_empty(),
                    Kind::Skill => true,
                    Kind::Markdown | Kind::Plain => {
                        !(section.title.is_empty() && section.body.trim().is_empty())
                    }
                })
            }
            EntryKind::Tool { .. } | EntryKind::Shell(_) => true,
            _ => !self.sections.is_empty(),
        }
    }

    /// Whether the message holds text a reader sees whatever thinking does.
    fn has_text(&self) -> bool {
        self.sections.iter().any(|section| match section.kind {
            Kind::Skill => true,
            Kind::Markdown | Kind::Plain => {
                !(section.title.is_empty() && section.body.trim().is_empty())
            }
            Kind::Tool(_) | Kind::Reasoning => false,
        })
    }
}

/// Builds the pieces in order, closing a run of folded calls wherever
/// something else is drawn.
struct Grouping {
    pieces: Vec<Piece>,
    run: Vec<Call>,
    /// Whether the last piece that draws rows is a row.
    after_row: bool,
    /// The path the last piece edits, when it is a change row of edits.
    edited: Option<String>,
}

impl Grouping {
    fn close_run(&mut self) {
        if !self.run.is_empty() {
            self.pieces.push(Piece::Activity {
                calls: std::mem::take(&mut self.run),
                spaced: !self.after_row,
            });
            self.after_row = true;
            self.edited = None;
        }
    }

    fn push(&mut self, piece: Piece) {
        self.close_run();
        self.after_row = piece.is_row();
        self.edited = None;
        self.pieces.push(piece);
    }
}

impl Transcript {
    pub(super) fn display(&self) -> Display<'_> {
        Display {
            thinking: self.thinking,
            tools: self.tools,
            overrides: &self.overrides,
        }
    }

    fn entry_index(&self) -> HashMap<NodeId, usize> {
        self.entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id, index))
            .collect()
    }

    /// The window's pieces, in the order they are drawn after the notices
    /// that precede every entry.
    pub(super) fn group(&self) -> Vec<Piece> {
        let (results, consumed) = self.tool_results();
        let display = self.display();
        let noticed: HashSet<NodeId> = self
            .notices
            .iter()
            .filter_map(|notice| notice.after)
            .collect();
        let mut grouping = Grouping {
            pieces: Vec::new(),
            run: Vec::new(),
            after_row: false,
            edited: None,
        };
        for (entry_index, entry) in self.entries.iter().enumerate() {
            if !consumed.contains(&entry_index) {
                if matches!(entry.kind, EntryKind::Assistant | EntryKind::Diagnostic) {
                    self.group_message(&mut grouping, entry_index, &results, &display);
                } else if entry.draws_text(false) {
                    grouping.push(Piece::Entry {
                        node: entry.id,
                        absorb: false,
                        levels: entry.levels(&display),
                    });
                }
            }
            if noticed.contains(&entry.id) {
                grouping.push(Piece::Notices(entry.id));
            }
        }
        grouping.close_run();
        grouping.pieces
    }

    /// An assistant message: its text, then each call as Pi orders them.
    /// Hidden thinking is absorbed when the message has no other text and
    /// every call it makes is drawn as a row.
    fn group_message(
        &self,
        grouping: &mut Grouping,
        entry_index: usize,
        results: &HashMap<(usize, usize), usize>,
        display: &Display<'_>,
    ) {
        let entry = &self.entries[entry_index];
        let mut calls = Vec::new();
        for (section_index, section) in entry.sections.iter().enumerate() {
            let Kind::Tool(preview) = &section.kind else {
                continue;
            };
            let result = results
                .get(&(entry_index, section_index))
                .map(|&index| &self.entries[index]);
            let summary = preview.id.as_ref().and_then(|id| self.summaries.get(id));
            let view = CallView {
                name: &section.title,
                preview,
                args: &section.body,
                result,
                summary,
            };
            let shape = view.shape(self.collapse, self.tools);
            // A box shows facts only for an unknown outcome, so a fact
            // arriving draws no box again. With every switch off the box is
            // Pi's, which has no such outcome.
            let unknown = view.unknown() && self.collapse != Collapse::none();
            let summary = summary.filter(|_| shape != Shape::Box || unknown);
            let call = Call {
                node: entry.id,
                section: section_index,
                result: result.map(|entry| entry.id),
                summary: summary.cloned(),
            };
            calls.push((call, shape, view.kind(), preview, unknown));
        }
        let levels = entry.levels(display);
        let absorb = !entry.thinking_open(display)
            && !calls.is_empty()
            && !entry.has_text()
            && calls.iter().all(|(_, shape, ..)| *shape != Shape::Box);
        if entry.draws_text(absorb) {
            grouping.push(Piece::Entry {
                node: entry.id,
                absorb,
                levels,
            });
        }
        for (call, shape, kind, preview, unknown) in calls {
            match shape {
                Shape::Activity => grouping.run.push(call),
                Shape::Change => {
                    grouping.close_run();
                    let path = (kind == ToolKind::Edit && !preview.detail.is_empty())
                        .then(|| preview.detail.clone());
                    if path.is_some()
                        && grouping.edited == path
                        && let Some(Piece::Change { calls, .. }) = grouping.pieces.last_mut()
                    {
                        calls.push(call);
                    } else {
                        let spaced = !grouping.after_row;
                        grouping.push(Piece::Change {
                            calls: vec![call],
                            spaced,
                        });
                        grouping.edited = path;
                    }
                }
                Shape::Box => {
                    let expanded = match &preview.id {
                        Some(id) => display.expanded(&Item::Tool(id.clone())),
                        None => display.tools,
                    };
                    let diff = preview
                        .id
                        .as_ref()
                        .and_then(|id| self.diffs.get(id))
                        .cloned();
                    grouping.push(Piece::Box {
                        call,
                        expanded,
                        diff,
                        ephemeral: unknown && self.ephemeral,
                    });
                }
            }
        }
    }

    /// Draw `pieces` at `width`, reusing each piece's rows from the last
    /// draw when nothing it depends on changed, and keep the rows of these
    /// pieces only. Pieces are taken from the last back until they hold
    /// more than `MAX_ROWS` rows: `rows` would drop every row of the pieces
    /// before those, so they are neither drawn nor kept.
    pub(super) fn assemble(&mut self, pieces: &[Piece], width: u16, rows: &mut Rows) {
        if self.cache.width != width || self.cache.theme != Some(self.theme) {
            self.cache.pieces.clear();
            self.cache.width = width;
            self.cache.theme = Some(self.theme);
        }
        let index = self.entry_index();
        let mut cache = std::mem::take(&mut self.cache.pieces);
        #[cfg(test)]
        let limit = if self.cache.draw_all {
            usize::MAX
        } else {
            MAX_ROWS
        };
        #[cfg(not(test))]
        let limit = MAX_ROWS;
        let mut shown = Vec::new();
        let mut count = 0;
        for piece in pieces.iter().rev() {
            if count > limit {
                break;
            }
            let rendered = match piece.key() {
                None => {
                    let mut notices = Rows::new(self.theme);
                    if let Piece::Notices(after) = piece {
                        self.render_notices(&mut notices, width, Some(*after));
                    }
                    notices.into_rendered()
                }
                Some(key) => match cache.remove(&key) {
                    Some((cached, rendered)) if cached == *piece => rendered,
                    _ => {
                        #[cfg(test)]
                        {
                            self.cache.drawn += 1;
                        }
                        self.render_piece(piece, width, &index)
                    }
                },
            };
            count += rendered.rows.len();
            shown.push((piece, rendered));
        }
        let mut kept = HashMap::with_capacity(shown.len());
        for (piece, rendered) in shown.into_iter().rev() {
            rows.extend_rendered(&rendered);
            if let Some(key) = piece.key() {
                kept.insert(key, (piece.clone(), rendered));
            }
        }
        self.cache.pieces = kept;
    }

    fn call_view<'a>(
        &'a self,
        call: &'a Call,
        index: &HashMap<NodeId, usize>,
    ) -> Option<CallView<'a>> {
        let section: &Section = self
            .entries
            .get(*index.get(&call.node)?)?
            .sections
            .get(call.section)?;
        let Kind::Tool(preview) = &section.kind else {
            return None;
        };
        let result = call
            .result
            .and_then(|id| index.get(&id))
            .map(|&entry| &self.entries[entry]);
        Some(CallView {
            name: &section.title,
            preview,
            args: &section.body,
            result,
            summary: call.summary.as_ref(),
        })
    }

    fn render_piece(&self, piece: &Piece, width: u16, index: &HashMap<NodeId, usize>) -> Rendered {
        let mut rows = Rows::new(self.theme);
        let display = self.display();
        match piece {
            Piece::Entry { node, absorb, .. } => {
                if let Some(entry) = index.get(node).map(|&entry| &self.entries[entry]) {
                    entry.render_text(&mut rows, width, &display, *absorb);
                }
            }
            Piece::Box {
                call,
                expanded,
                diff,
                ephemeral,
            } => {
                if let Some(view) = self.call_view(call, index) {
                    render_tool(
                        &mut rows,
                        width,
                        &view,
                        *expanded,
                        diff.as_ref(),
                        *ephemeral,
                    );
                }
            }
            Piece::Activity { calls, spaced } | Piece::Change { calls, spaced } => {
                let views: Vec<_> = calls
                    .iter()
                    .filter_map(|call| self.call_view(call, index))
                    .collect();
                if *spaced {
                    rows.blank(ratatui::style::Style::default());
                }
                if matches!(piece, Piece::Change { .. }) {
                    compact::change(&mut rows, width, &views);
                } else {
                    compact::activity(&mut rows, width, &views);
                }
            }
            Piece::Notices(_) => {}
        }
        rows.into_rendered()
    }
}

#[cfg(test)]
#[path = "group_tests.rs"]
mod tests;
