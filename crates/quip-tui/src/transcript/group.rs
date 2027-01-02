//! The grouping pass and the per-item row cache (design 3.14).
//!
//! Folding makes an item depend on its neighbours, the collapse switches,
//! display facts, patches and clicks, so rows are not cached per entry.
//! Instead every change to those runs the grouping pass, which turns the
//! window's entries into pieces: an entry's text, a call in the full box, an
//! activity row of consecutive calls, a change row, an agent row, a mail
//! row, or the notices after an entry or before one of its calls. It reads
//! no Markdown and wraps nothing. Each piece holds what its rows depend on
//! besides the width and theme, so a piece equal to the one drawn last time
//! reuses that piece's rows. Appending a node draws only the pieces it
//! changes, and a fact arriving draws only the rows that show it.

use super::{
    AgentNames, DiffView, Display, Entry, EntryKind, Item, Kind, MAX_ROWS, Overlay, Place, Region,
    Rows, Section, ToolPreview, Transcript, TranscriptTheme, TurnNotices, agent, compact,
    tool::{BoxState, render_tool},
};
use quip_types::{Collapse, JobId, NodeId, SessionId, ToolState, ToolSummary};
use ratatui::{style::Style, text::Line};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
    time::Duration,
};

/// A tool call of the window: the assistant entry and section that made it,
/// the result that answers it, and its display facts.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Call {
    pub(super) node: NodeId,
    pub(super) section: usize,
    pub(super) result: Option<NodeId>,
    pub(super) summary: Option<Box<ToolSummary>>,
    /// Proposed replacements for an edit in the live overlay only.
    proposal: Option<Arc<DiffView>>,
}

impl Call {
    /// Whether the call is a shell command that moved into a background
    /// job, as [`CallView::detached`] says. Only a folded call's facts are
    /// kept, and only a shell call's facts name a job.
    fn detached(&self) -> bool {
        self.summary
            .as_ref()
            .is_some_and(|summary| summary.job.is_some())
    }
}

/// A monitor can span several mail nodes and the undelivered tail.
/// Retain references in transcript order, without copying command output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Reading {
    Saved(NodeId, usize),
    Pending(usize),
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
    /// One call in the full tool box.
    Box { call: Call, state: BoxState },
    /// Consecutive read, search, list, web, shell and other calls on one row.
    /// `spaced`: a blank row separates it from what is above. `open`: the
    /// row heads the boxes of its calls, which follow it.
    Activity {
        calls: Vec<Call>,
        spaced: bool,
        open: bool,
    },
    /// An edit or write on a row of its own. Consecutive edits of one path
    /// share it.
    Change {
        calls: Vec<Call>,
        spaced: bool,
        open: bool,
    },
    /// An agent tool's row, or the launch tree of consecutive spawns
    /// (design 3.10).
    Agent {
        calls: Vec<Call>,
        spaced: bool,
        open: bool,
    },
    /// The `item`th message of a mail node: a row, or with `open` its card.
    /// `clickable`: the `mail` switch is on, so a click moves between them.
    Mail {
        node: NodeId,
        item: usize,
        spaced: bool,
        open: bool,
        clickable: bool,
    },
    /// One contiguous run of the same job, anchored to its first reading
    /// so that appending a reading retains a click on this run alone.
    Monitor {
        job: JobId,
        first: quip_types::MailId,
        readings: Vec<Reading>,
        spaced: bool,
        open: bool,
        clickable: bool,
    },
    /// The notices at a place of an entry: after it, or before one of its
    /// tool calls. They change often and are cheap to draw, so they are
    /// drawn on every assembly.
    Notices(NodeId, Place),
    /// A label between entries for a turn that agent mail started or a
    /// one-turn answer run. Like notices, it is drawn on every assembly.
    Label(String),
    /// The display-only security notices after an entry's calls: a
    /// high-risk call in a turn that has read data, and a result that looks
    /// like instructions aimed at the agent. Folding never hides them. Like
    /// notices, they are drawn on every assembly.
    Security(Vec<String>),
    /// Where the calls of the last message that have not settled go while
    /// a run is live, with the spawns before them that wait for their
    /// launch tree. They are drawn on every frame, not here (design 3.6).
    /// `spaced`: a blank row separates the first from what is above.
    Live { calls: Vec<Call>, spaced: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Key {
    Entry(NodeId),
    Call(NodeId, usize),
    Row(NodeId, usize),
    Mail(NodeId, usize),
}

impl Piece {
    fn key(&self) -> Option<Key> {
        let first = |calls: &[Call]| calls.first().map(|call| Key::Row(call.node, call.section));
        match self {
            Self::Entry { node, .. } => Some(Key::Entry(*node)),
            Self::Box { call, .. } => Some(Key::Call(call.node, call.section)),
            Self::Activity { calls, .. }
            | Self::Change { calls, .. }
            | Self::Agent { calls, .. } => first(calls),
            Self::Mail { node, item, .. } => Some(Key::Mail(*node, *item)),
            // Pending indices name a replaceable snapshot. Only cache a run
            // when all its rows come from immutable history.
            Self::Monitor { readings, .. } => match readings.as_slice() {
                [.., Reading::Saved(node, item)] => Some(Key::Mail(*node, *item)),
                _ => None,
            },
            Self::Notices(..) | Self::Label(_) | Self::Security(_) | Self::Live { .. } => None,
        }
    }

    /// Whether the piece draws any of `nodes`: an entry's text, or a call
    /// made or answered by one of them.
    fn draws_any(&self, nodes: &HashSet<NodeId>) -> bool {
        let calls = match self {
            Self::Entry { node, .. } | Self::Mail { node, .. } => return nodes.contains(node),
            Self::Monitor { readings, .. } => {
                return readings.iter().any(
                    |reading| matches!(reading, Reading::Saved(node, _) if nodes.contains(node)),
                );
            }
            Self::Box { call, .. } => std::slice::from_ref(call),
            Self::Activity { calls, .. }
            | Self::Change { calls, .. }
            | Self::Agent { calls, .. }
            | Self::Live { calls, .. } => calls.as_slice(),
            Self::Notices(..) | Self::Label(_) | Self::Security(_) => return false,
        };
        calls.iter().any(|call| {
            nodes.contains(&call.node) || call.result.is_some_and(|result| nodes.contains(&result))
        })
    }

    /// Completion labels belong to entries (including unpaired tool
    /// results) or to the results drawn by a call. A folded activity or
    /// change group has no combined time. Agent trees time each child.
    fn next_finish(&self, deadline: impl Fn(NodeId) -> Option<u64>) -> Option<u64> {
        match self {
            Self::Entry { node, .. } => deadline(*node),
            Self::Box { call, .. } => call.result.and_then(deadline),
            Self::Activity { calls, .. } | Self::Change { calls, .. } => match calls.as_slice() {
                [call] => call.result.and_then(deadline),
                _ => None,
            },
            Self::Agent { calls, .. } => calls
                .iter()
                .filter_map(|call| call.result)
                .filter_map(deadline)
                .min(),
            Self::Mail { .. }
            | Self::Monitor { .. }
            | Self::Notices(..)
            | Self::Label(_)
            | Self::Security(_)
            | Self::Live { .. } => None,
        }
    }

    fn is_row(&self) -> bool {
        match self {
            Self::Activity { .. } | Self::Change { .. } | Self::Agent { .. } => true,
            Self::Mail { open, .. } | Self::Monitor { open, .. } => !open,
            _ => false,
        }
    }
}

/// How the transcript shows a tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Activity,
    Change,
    /// An agent row, which no switch governs.
    Agent,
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
    AgentHistory,
    /// `agent_mail_read`, which reads whole messages by ID.
    MailRead,
    Shell,
    Edit,
    Write,
    /// `agent_spawn`, whose rows share a launch tree.
    Spawn,
    /// `agent_send`, `agent_wait`, `agent_interrupt` and `agent_follow_up`.
    Agent,
    /// `propose_plan`.
    Plan,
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
            "agent_mail_read" => Self::MailRead,
            "bash" | "shell" => Self::Shell,
            "edit" => Self::Edit,
            "write" => Self::Write,
            "agent_spawn" => Self::Spawn,
            "agent_send" | "agent_wait" | "agent_interrupt" | "agent_follow_up" => Self::Agent,
            "propose_plan" => Self::Plan,
            _ => Self::Other,
        }
    }

    /// Whether a settled call of this kind is an agent row: upstream has no agent
    /// tools, so no switch governs them (design 3.2).
    pub(super) fn agent_row(self) -> bool {
        matches!(self, Self::Spawn | Self::Agent | Self::Plan)
    }

    /// Whether Ctrl+O shows the kind's folded calls at the expanded level.
    /// Reads and fetched pages stay at the collapsed header, as Claude
    /// Code's show-all view shows `Read 55 lines` and not the file (D9).
    fn expands_under_ctrl_o(self) -> bool {
        !matches!(self, Self::Read | Self::WebFetch)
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
            | Self::AgentHistory
            | Self::AgentResult
            | Self::MailRead => Some(collapse.reads),
            Self::Shell => Some(collapse.shell),
            Self::Edit | Self::Write => Some(collapse.changes),
            Self::Other => Some(collapse.other),
            Self::Spawn | Self::Agent | Self::Plan => None,
        }
    }

    /// Whether a call of this kind that has not settled is a live row
    /// rather than a pending box, Ctrl+O aside.
    fn live_row(self, collapse: Collapse) -> bool {
        self.agent_row() || self.switch(collapse) == Some(true)
    }
}

/// One call with everything its row or box is drawn from.
#[derive(Clone, Copy)]
pub(super) struct CallView<'a> {
    pub(super) name: &'a str,
    pub(super) preview: &'a ToolPreview,
    pub(super) args: &'a str,
    pub(super) proposal: Option<&'a DiffView>,
    pub(super) result: Option<&'a Entry>,
    pub(super) summary: Option<&'a ToolSummary>,
    /// The names of the chat's parent and child agents.
    pub(super) names: &'a AgentNames,
    /// The model that made the call.
    pub(super) spawner: Option<&'a str>,
}

impl CallView<'_> {
    pub(super) fn kind(&self) -> ToolKind {
        if matches!(self.agent(), Some(agent::AgentCall::History(_))) {
            ToolKind::AgentHistory
        } else {
            ToolKind::of(self.name)
        }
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

    /// The background job a shell command moved into while it was still
    /// running. Its result is provisional: the command's exit arrives later
    /// as mail.
    pub(super) fn detached(&self) -> Option<JobId> {
        (self.kind() == ToolKind::Shell && self.result.is_some() && !self.failed())
            .then_some(self.summary?.job?)
    }

    /// How the call is drawn while folded. Ctrl+O and clicks open rows
    /// into boxes later, keeping the rows' grouping.
    fn shape(&self, collapse: Collapse) -> Shape {
        let kind = self.kind();
        if kind.agent_row() {
            // A plan the user was never shown has a row of its own even when
            // it is reported as an error; other failures are an error box.
            let settled = self.result.is_some() && !self.unknown();
            return if settled && (!self.failed() || self.plan_not_shown()) {
                Shape::Agent
            } else {
                Shape::Box
            };
        }
        let folds = kind.switch(collapse) == Some(true);
        if !folds || self.unknown() || self.result.is_none() {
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
    sources: Vec<crate::row_source::RowSource>,
    ends_with_user: bool,
    marks: Vec<usize>,
    regions: Vec<Region>,
    /// Rows were dropped from its front to keep it within `MAX_ROWS`.
    omitted: bool,
}

impl Rendered {
    fn starts_with_user(&self) -> bool {
        // A skill card can precede the prompt. A clipped prompt loses its mark.
        self.ends_with_user && self.marks.first() == Some(&0)
    }
}

impl Rows {
    fn into_rendered(self) -> Rendered {
        let dropped = self.pushed - self.rows.len();
        Rendered {
            ends_with_user: self.ends_with_user,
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
            sources: self.sources.into_iter().collect(),
            omitted: self.omitted,
        }
    }

    /// Append an item drawn on its own.
    fn extend_rendered(&mut self, rendered: &Rendered, follows_prompt: bool) {
        // Adjacent prompts share one neutral row. Keep it as the next prompt's
        // mark, and never skip a body row if its top padding was clipped.
        let mut skip = 0;
        if self.pushed > 0 && rendered.starts_with_user() {
            if follows_prompt && let Some(padding) = self.rows.back_mut() {
                padding.style = crate::palette::role("text");
                skip = 1;
            } else {
                self.blank(crate::palette::role("text"));
            }
        }
        let base = self.pushed - skip;
        for (row, source) in rendered.rows.iter().zip(&rendered.sources).skip(skip) {
            self.push_with(row.clone(), source.clone());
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
    hints: crate::keymap::Hints,
    links: super::Links,
    images: super::ImageDisplay,
    pieces: HashMap<Key, (Piece, Rendered)>,
    /// The pieces of the last `rows` call, in order. They are the window's
    /// pieces until something changes, which clears `cached_width`.
    pub(super) last: Vec<Piece>,
    /// Only index rows when an age can change. An empty index means the
    /// pieces hide all times, for example in a folded group.
    pub(super) timed: Option<Vec<(Range<usize>, u64)>>,
    /// The last viewport and its deadline for this exact assembly.
    pub(super) viewport: Option<(Range<usize>, Option<u64>)>,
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
            if !matches!(section.kind, Kind::Reasoning { .. }) {
                continue;
            }
            let mut text = !section.body.trim().is_empty();
            while let Some(next) =
                sections.next_if(|next| matches!(next.kind, Kind::Reasoning { .. }))
            {
                text |= !next.body.trim().is_empty();
            }
            runs += usize::from(text);
        }
        runs
    }

    /// Record which clickable items are open. For assistant messages the
    /// order is thinking runs, skill cards and the final disclosure.
    fn levels(&self, display: &Display<'_>) -> Vec<bool> {
        match &self.kind {
            EntryKind::User
                if self
                    .sections
                    .first()
                    .is_some_and(|section| matches!(section.kind, Kind::Skill(_))) =>
            {
                vec![display.expanded(&Item::Skill {
                    node: self.id,
                    section: 0,
                })]
            }
            EntryKind::Assistant | EntryKind::Diagnostic | EntryKind::Failed { .. } => {
                let thinking = (0..self.thinking_runs())
                    .map(|run| display.expanded(&Item::Thinking { node: self.id, run }));
                let skills = self
                    .sections
                    .iter()
                    .enumerate()
                    .filter(|(_, section)| matches!(section.kind, Kind::Skill(_)))
                    .map(|(index, _)| {
                        display.expanded(&Item::Skill {
                            node: self.id,
                            section: index,
                        })
                    });
                let disclosure = self
                    .sections
                    .iter()
                    .any(|section| matches!(section.kind, Kind::Disclosure))
                    .then(|| display.expanded(&Item::Card(self.id)));
                thinking.chain(skills).chain(disclosure).collect()
            }
            EntryKind::Custom { collapsed: Some(_) } => {
                vec![display.expanded(&Item::Card(self.id))]
            }
            EntryKind::Tool { .. } | EntryKind::Shell(_) => vec![display.tools],
            EntryKind::User
            | EntryKind::Observer
            | EntryKind::Custom { collapsed: None }
            | EntryKind::Mail(_) => Vec::new(),
        }
    }

    /// Whether the entry draws any row besides its tool calls.
    fn draws_text(&self, absorb: bool) -> bool {
        let text = || {
            self.sections.iter().any(|section| match section.kind {
                Kind::Tool(_) => false,
                Kind::Reasoning { .. } => !absorb && !section.body.trim().is_empty(),
                Kind::Skill(_) | Kind::Disclosure | Kind::Saved => true,
                Kind::Markdown | Kind::Plain => {
                    !(section.title.is_empty() && section.body.trim().is_empty())
                }
            })
        };
        match self.kind {
            EntryKind::Assistant | EntryKind::Diagnostic => text(),
            // A failed reply without tool calls ends with its error line.
            EntryKind::Failed { .. } => {
                text()
                    || !self
                        .sections
                        .iter()
                        .any(|section| matches!(section.kind, Kind::Tool(_)))
            }
            EntryKind::Tool { .. } | EntryKind::Shell(_) => true,
            _ => !self.sections.is_empty(),
        }
    }

    /// Whether the message holds text a reader sees whatever thinking does.
    fn has_text(&self) -> bool {
        self.sections.iter().any(|section| match section.kind {
            Kind::Skill(_) | Kind::Disclosure | Kind::Saved => true,
            Kind::Markdown | Kind::Plain => {
                !(section.title.is_empty() && section.body.trim().is_empty())
            }
            Kind::Tool(_) | Kind::Reasoning { .. } => false,
        })
    }
}

/// A folded call of a group, or the hidden thinking of a message whose
/// calls all fold, which the group shows only while it is open (design 3.7).
enum Member {
    Call {
        call: Call,
        id: Option<String>,
        kind: ToolKind,
        /// The path of an edit, which later edits of it join.
        path: Option<String>,
    },
    Thinking(NodeId),
}

/// Consecutive folded calls waiting to be drawn as one row.
struct Group {
    /// Activity, change or agent.
    shape: Shape,
    members: Vec<Member>,
    spaced: bool,
}

impl Group {
    fn calls(&self) -> impl Iterator<Item = &Call> {
        self.members.iter().filter_map(|member| match member {
            Member::Call { call, .. } => Some(call),
            Member::Thinking(_) => None,
        })
    }

    /// Whether `member`, a call of `shape`, joins the group: any activity
    /// call joins an activity row, except that a command that moved into a
    /// background job has a row of its own, an edit joins a row of edits of
    /// its path, and a spawn joins a launch tree of the spawns before it in
    /// its message. Spawns of separate messages never share a tree: the
    /// first is drawn before the next message exists, and a drawn agent row
    /// never changes (design 3.10).
    fn takes(&self, shape: Shape, member: &Member) -> bool {
        let Member::Call {
            call, kind, path, ..
        } = member
        else {
            return false;
        };
        if shape != self.shape {
            return false;
        }
        let last = self.members.iter().rev().find_map(|member| match member {
            Member::Call {
                call, kind, path, ..
            } => Some((call.node, *kind, path.as_ref(), call.detached())),
            Member::Thinking(_) => None,
        });
        match shape {
            Shape::Activity => !call.detached() && last.is_none_or(|(.., detached)| !detached),
            Shape::Change => {
                *kind == ToolKind::Edit
                    && path.is_some()
                    && last.is_some_and(|(_, last, last_path, _)| {
                        last == ToolKind::Edit && last_path == path.as_ref()
                    })
            }
            Shape::Agent => {
                *kind == ToolKind::Spawn && last == Some((call.node, ToolKind::Spawn, None, false))
            }
            Shape::Box => false,
        }
    }
}

/// Builds the pieces in order, closing a group of folded calls wherever
/// something else is drawn.
struct Grouping<'a> {
    transcript: &'a Transcript,
    display: &'a Display<'a>,
    pieces: Vec<Piece>,
    group: Option<Group>,
    /// Whether the last piece that draws rows is a row.
    after_row: bool,
}

impl Grouping<'_> {
    /// Draw the waiting group: its row, which a click or Ctrl+O opens into
    /// full boxes. Single calls become a box and groups keep their header
    /// over the boxes and any absorbed thinking. A change opens directly
    /// to the full change, so the next activation returns to the row.
    fn flush(&mut self) {
        let Some(group) = self.group.take() else {
            return;
        };
        let Some(first) = group.calls().next() else {
            return;
        };
        let row = Item::Row {
            node: first.node,
            section: first.section,
        };
        let open = self.display.expanded(&row);
        let clicked = self.display.overrides.contains_key(&row);
        let single = group.calls().count() == 1;
        let change = group.shape == Shape::Change;
        if !(open && single) {
            let calls: Vec<Call> = group.calls().cloned().collect();
            let (spaced, open) = (group.spaced, open);
            self.pieces.push(match group.shape {
                Shape::Change => Piece::Change {
                    calls,
                    spaced,
                    open,
                },
                Shape::Agent => Piece::Agent {
                    calls,
                    spaced,
                    open,
                },
                Shape::Activity | Shape::Box => Piece::Activity {
                    calls,
                    spaced,
                    open,
                },
            });
        }
        self.after_row = !open;
        if !open {
            return;
        }
        for member in group.members {
            match member {
                Member::Thinking(node) => {
                    if let Some(entry) = self.transcript.entry(node) {
                        self.pieces.push(Piece::Entry {
                            node,
                            absorb: false,
                            levels: entry.levels(self.display),
                        });
                    }
                }
                Member::Call { call, id, kind, .. } => {
                    let expanded = change
                        || id
                            .as_ref()
                            .and_then(|id| self.display.overrides.get(&Item::Tool(id.clone())))
                            .copied()
                            .unwrap_or(
                                !clicked && self.display.tools && kind.expands_under_ctrl_o(),
                            );
                    let diff = id
                        .as_ref()
                        .and_then(|id| self.transcript.diffs.get(id))
                        .cloned();
                    // An opened box retains a command's wall time and
                    // the exit code that ends a failed command's box.
                    let summary = call.summary.filter(|summary| {
                        kind == ToolKind::Shell
                            && !summary.uncertain
                            && (summary.job.is_some()
                                || summary.wall_ms.is_some()
                                || summary.exit_code.is_some_and(|code| code != 0))
                    });
                    self.pieces.push(Piece::Box {
                        call: Call { summary, ..call },
                        state: BoxState {
                            expanded,
                            elapsed: None,
                            diff,
                            ephemeral: false,
                            // A click inside a grouped diff closes the same
                            // row as a click on the group's heading.
                            row: (single || change).then(|| row.clone()),
                        },
                    });
                }
            }
        }
    }

    /// Add a folded call, after the hidden thinking its message absorbed.
    fn fold(&mut self, member: Member, shape: Shape, thinking: Option<NodeId>) {
        if !self
            .group
            .as_ref()
            .is_some_and(|group| group.takes(shape, &member))
        {
            self.flush();
            self.group = Some(Group {
                shape,
                members: Vec::new(),
                spaced: !self.after_row,
            });
        }
        let group = self.group.as_mut().expect("a group");
        group.members.extend(thinking.map(Member::Thinking));
        group.members.push(member);
    }

    fn monitor(&mut self, job: JobId, id: quip_types::MailId, reading: Reading) {
        self.flush();
        if let Some(Piece::Monitor {
            job: previous,
            readings,
            ..
        }) = self.pieces.last_mut()
            && *previous == job
        {
            readings.push(reading);
            return;
        }
        let clickable = self.transcript.collapse.mail;
        let open = !clickable || self.display.expanded(&Item::Monitor(id));
        self.push_spaced(|spaced| Piece::Monitor {
            job,
            first: id,
            readings: vec![reading],
            spaced: spaced && !open,
            open,
            clickable,
        });
    }

    fn push(&mut self, piece: Piece) {
        self.flush();
        self.after_row = piece.is_row();
        self.pieces.push(piece);
    }

    /// Push a piece made knowing whether a blank row must separate it from
    /// what is above, which is so unless a row is.
    fn push_spaced(&mut self, piece: impl FnOnce(bool) -> Piece) {
        self.flush();
        let piece = piece(!self.after_row);
        self.push(piece);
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

    pub(super) fn entry_index(&self) -> HashMap<NodeId, usize> {
        self.entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id, index))
            .collect()
    }

    fn entry(&self, node: NodeId) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id == node)
    }

    /// The first call of the window's last message that has not settled
    /// while a run is live, as entry and section: it and the calls after it
    /// are drawn on every frame. Quip runs a message's calls in order, so
    /// they are the window's last; calls found otherwise are left in place.
    /// A call whose outcome is unknown has settled as far as it ever will.
    /// When that call is a spawn, the spawns that started just before it
    /// are drawn with it, until the launch tree they share is complete.
    fn live_split(
        &self,
        results: &HashMap<(usize, usize), usize>,
        consumed: &HashSet<usize>,
    ) -> Option<(usize, usize)> {
        if !self.live {
            return None;
        }
        let (entry_index, entry) = self
            .entries
            .iter()
            .enumerate()
            .rev()
            .find(|(index, _)| !consumed.contains(index))?;
        if !matches!(entry.kind, EntryKind::Assistant | EntryKind::Diagnostic) {
            return None;
        }
        let unsettled: Vec<bool> = entry
            .sections
            .iter()
            .enumerate()
            .filter_map(|(section_index, section)| {
                let Kind::Tool(preview) = &section.kind else {
                    return None;
                };
                let unknown = preview
                    .id
                    .as_ref()
                    .and_then(|id| self.summaries.get(id))
                    .is_some_and(|summary| summary.uncertain);
                Some(!results.contains_key(&(entry_index, section_index)) && !unknown)
            })
            .collect();
        let mut first = unsettled.iter().position(|unsettled| *unsettled)?;
        if !unsettled[first..].iter().all(|unsettled| *unsettled) {
            return None;
        }
        let calls: Vec<(usize, &Section)> = entry
            .sections
            .iter()
            .enumerate()
            .filter(|(_, section)| matches!(section.kind, Kind::Tool(_)))
            .collect();
        // Spawns that settled while a later spawn of their message is still
        // pending wait with it, so the launch tree they share is drawn once,
        // complete, and never redrawn (design 3.10).
        let spawn = |section: &Section| ToolKind::of(&section.title) == ToolKind::Spawn;
        if spawn(calls[first].1) {
            while first > 0 && {
                let (section_index, section) = calls[first - 1];
                spawn(section) && self.started(entry_index, section_index, results)
            } {
                first -= 1;
            }
        }
        Some((entry_index, calls[first].0))
    }

    /// Whether the spawn at `section` of the entry settled into a launch
    /// block: it succeeded and its outcome is known.
    fn started(
        &self,
        entry_index: usize,
        section: usize,
        results: &HashMap<(usize, usize), usize>,
    ) -> bool {
        let Some(result) = results
            .get(&(entry_index, section))
            .map(|&index| &self.entries[index])
        else {
            return false;
        };
        let failed = matches!(result.kind, EntryKind::Tool { failed: true, .. });
        let unknown = match &self.entries[entry_index].sections[section].kind {
            Kind::Tool(preview) => preview
                .id
                .as_ref()
                .and_then(|id| self.summaries.get(id))
                .is_some_and(|summary| summary.uncertain),
            _ => false,
        };
        !failed && !unknown
    }

    /// The window's pieces, in the order they are drawn after the notices
    /// that precede every entry.
    pub(super) fn group(&self) -> Vec<Piece> {
        let (results, consumed) = self.tool_results();
        let split = self.live_split(&results, &consumed);
        let display = self.display();
        let noticed: HashSet<NodeId> = self
            .notices
            .iter()
            .filter(|notice| notice.place == Place::After)
            .filter_map(|notice| notice.after)
            .collect();
        let mut grouping = Grouping {
            transcript: self,
            display: &display,
            pieces: Vec::new(),
            group: None,
            after_row: false,
        };
        let mut turns = super::Turns::new(self.earlier_history);
        let mut turn = TurnNotices {
            tainted: self.earlier_history,
            ..TurnNotices::default()
        };
        for (entry_index, entry) in self.entries.iter().enumerate() {
            for label in turns.before(&entry.turn) {
                grouping.push(Piece::Label(label));
            }
            if matches!(entry.turn, super::TurnMark::User) {
                turn = TurnNotices {
                    request: entry.request_text(),
                    ..TurnNotices::default()
                };
            }
            if !consumed.contains(&entry_index) {
                if matches!(
                    entry.kind,
                    EntryKind::Assistant | EntryKind::Diagnostic | EntryKind::Failed { .. }
                ) {
                    let live = split
                        .filter(|(split, _)| *split == entry_index)
                        .map(|(_, section)| section);
                    let calls = self.group_message(&mut grouping, entry_index, &results, live);
                    if !calls.is_empty() {
                        // A pending call ends a run.
                        grouping.push_spaced(|spaced| Piece::Live { calls, spaced });
                    }
                } else if let EntryKind::Mail(items) = &entry.kind {
                    for (item, mail) in items.iter().enumerate() {
                        if let Some((job, id)) = mail.monitor_reading() {
                            grouping.monitor(job, id, Reading::Saved(entry.id, item));
                            continue;
                        }
                        let clickable = self.collapse.mail;
                        let open = !clickable
                            || display.expanded(&Item::Mail {
                                node: entry.id,
                                item,
                            });
                        // A card is spaced as custom cards are.
                        grouping.push_spaced(|spaced| Piece::Mail {
                            node: entry.id,
                            item,
                            spaced: spaced && !open,
                            open,
                            clickable,
                        });
                    }
                } else if entry.draws_text(false) {
                    grouping.push(Piece::Entry {
                        node: entry.id,
                        absorb: false,
                        levels: entry.levels(&display),
                    });
                }
                let security = self.security_notices(
                    entry,
                    |section| {
                        results
                            .get(&(entry_index, section))
                            .map(|&index| &self.entries[index])
                    },
                    &mut turn,
                );
                if !security.is_empty() {
                    grouping.push(Piece::Security(security));
                }
            }
            if let Some(label) = turns.after(&entry.turn) {
                grouping.push(Piece::Label(label));
            }
            if noticed.contains(&entry.id) {
                grouping.push(Piece::Notices(entry.id, Place::After));
            }
        }
        grouping.flush();
        if !self.monitor_readings.is_empty() {
            // History and the mailbox can update on different frames.
            // The durable copy wins, including at the join between them.
            let delivered: HashSet<_> = self.delivered_monitors().collect();
            for (index, mail) in self.monitor_readings.iter().enumerate() {
                if let Some((job, id)) = mail.monitor_reading()
                    && !delivered.contains(&id)
                {
                    grouping.monitor(job, id, Reading::Pending(index));
                }
            }
        }
        grouping.pieces
    }

    /// An assistant message: its text, then each call in upstream order.
    /// Hidden thinking is absorbed when the message has no other text and
    /// every call it makes folds into a row; it shows again when that row
    /// opens. Calls from section `live` on are left to the live overlay and
    /// returned; until they settle, they keep the thinking from being
    /// absorbed.
    fn group_message(
        &self,
        grouping: &mut Grouping<'_>,
        entry_index: usize,
        results: &HashMap<(usize, usize), usize>,
        live: Option<usize>,
    ) -> Vec<Call> {
        let display = grouping.display;
        let entry = &self.entries[entry_index];
        let mut calls = Vec::new();
        for (section_index, section) in entry.sections.iter().enumerate() {
            let Kind::Tool(preview) = &section.kind else {
                continue;
            };
            // Each call of a failed reply takes the failure as its result.
            let result = results
                .get(&(entry_index, section_index))
                .map(|&index| &self.entries[index])
                .or_else(|| entry.failure());
            let summary = preview.id.as_ref().and_then(|id| self.summaries.get(id));
            let view = CallView {
                name: &section.title,
                preview,
                args: &section.body,
                proposal: None,
                result,
                summary,
                names: &self.names,
                spawner: entry.model.as_deref(),
            };
            let shape = view.shape(self.collapse);
            // Keep only the summaries that can affect the rendered piece.
            // Boxes can show a command's duration, exit or unknown outcome.
            let unknown = view.unknown() && self.collapse != Collapse::none();
            let summary = summary.filter(|summary| {
                matches!(shape, Shape::Activity | Shape::Change)
                    || unknown
                    || view.exit_failure().is_some()
                    || (view.result.is_some()
                        && (summary.job.is_some() || summary.wall_ms.is_some())
                        && !summary.uncertain)
            });
            let call = Call {
                node: entry.id,
                section: section_index,
                result: result.map(|entry| entry.id),
                summary: summary.cloned().map(Box::new),
                proposal: None,
            };
            calls.push((call, shape, view.kind(), preview, unknown));
        }
        // Absorption follows Ctrl+T, not a click on one run, so a click on
        // the thinking of an open row keeps the row together. Only folded
        // calls absorb: a box or an agent row keeps its `Thinking...` above
        // it, so with every switch off nothing is absorbed.
        // A regular reply always keeps its thinking above the calls. Short
        // runs show in place, and longer ones need their own click target.
        let absorb = !display.thinking
            && !matches!(entry.kind, EntryKind::Assistant)
            && entry.step_time.is_none()
            && !calls.is_empty()
            && !entry.has_text()
            && calls
                .iter()
                .all(|(_, shape, ..)| matches!(shape, Shape::Activity | Shape::Change));
        if entry.draws_text(absorb) {
            grouping.push(Piece::Entry {
                node: entry.id,
                absorb,
                levels: entry.levels(display),
            });
        }
        let mut thinking = (absorb && entry.thinking_runs() > 0).then_some(entry.id);
        let mut pending = Vec::new();
        // Notices that arrived while the reply streamed stand before the
        // calls that started streaming after them, splitting a row of
        // folded calls. Those before a call the live overlay draws stand
        // before the overlay.
        let before: HashSet<usize> = self
            .notices
            .iter()
            .filter(|notice| notice.after == Some(entry.id))
            .filter_map(|notice| match notice.place {
                Place::BeforeCall(index) => Some(index),
                Place::After | Place::Streaming(_) => None,
            })
            .collect();
        for (index, (call, shape, kind, preview, unknown)) in calls.into_iter().enumerate() {
            if before.contains(&index) {
                grouping.push(Piece::Notices(entry.id, Place::BeforeCall(index)));
            }
            if live.is_some_and(|live| call.section >= live) {
                // Only the committed assistant message has final arguments.
                // Compute the visible proposal once per grouping pass.
                let proposal = if kind == ToolKind::Edit
                    && call.result.is_none()
                    && (!self.collapse.changes
                        || display.tools
                        || display.overrides.get(&Item::Row {
                            node: entry.id,
                            section: call.section,
                        }) == Some(&true))
                    && let Some(id) = &preview.id
                    && self.summaries.get(id).is_none_or(|summary| {
                        matches!(summary.state, ToolState::Prepared | ToolState::Started)
                    }) {
                    DiffView::proposal(&entry.sections[call.section].body).map(Arc::new)
                } else {
                    None
                };
                pending.push(Call {
                    proposal,
                    summary: None,
                    ..call
                });
                continue;
            }
            match shape {
                Shape::Activity | Shape::Change | Shape::Agent => {
                    let path = (kind == ToolKind::Edit && !preview.detail.is_empty())
                        .then(|| preview.detail.clone());
                    let member = Member::Call {
                        call,
                        id: preview.id.clone(),
                        kind,
                        path,
                    };
                    grouping.fold(member, shape, thinking.take());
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
                        state: BoxState {
                            expanded,
                            elapsed: None,
                            diff,
                            ephemeral: unknown && self.ephemeral,
                            row: None,
                        },
                    });
                }
            }
        }
        pending
    }

    /// Draw `pieces` at `width`, reusing each piece's rows from the last
    /// draw when nothing it depends on changed, and keep the rows of these
    /// pieces only. Pieces are taken from the last back until they hold
    /// more than `MAX_ROWS` rows: `rows` would drop every row of the pieces
    /// before those, so they are neither drawn nor kept.
    pub(super) fn assemble(&mut self, pieces: &[Piece], width: u16, rows: &mut Rows) {
        if self.cache.width != width
            || self.cache.theme != Some(self.theme)
            || !self.cache.hints.same_generation(&self.hints)
            || self.cache.links != self.links
            || self.cache.images != self.images.display
        {
            self.cache.pieces.clear();
            self.cache.width = width;
            self.cache.theme = Some(self.theme);
            self.cache.hints = self.hints.clone();
            self.cache.links = self.links.clone();
            self.cache.images = self.images.display;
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
                None if matches!(piece, Piece::Monitor { .. }) => {
                    self.render_piece(piece, width, &index)
                }
                None => {
                    let mut notices = self.new_rows();
                    match piece {
                        Piece::Notices(after, place) => {
                            self.render_notices(&mut notices, width, |notice| {
                                notice.after == Some(*after) && notice.place == *place
                            });
                        }
                        Piece::Label(text) => super::turn_label(&mut notices, text, width),
                        Piece::Security(texts) => {
                            Transcript::render_security(&mut notices, width, texts);
                        }
                        _ => {}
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
            // Count only guaranteed rows. A prompt may share its top padding
            // with a piece we haven't reached yet.
            count += rendered
                .rows
                .len()
                .saturating_sub(usize::from(rendered.starts_with_user()));
            shown.push((piece, rendered));
        }
        let mut kept = HashMap::with_capacity(shown.len());
        let mut follows_prompt = false;
        let mut timed = self.finish_clock.next.map(|_| {
            let mut timed = self.cache.timed.take().unwrap_or_default();
            timed.clear();
            timed
        });
        let deadline = |node: NodeId| self.entries[*index.get(&node)?].finish.next;
        for (piece, rendered) in shown.into_iter().rev() {
            if matches!(piece, Piece::Live { .. }) {
                rows.live = Some(rows.pushed);
                follows_prompt = false;
            }
            let start = rows.pushed;
            rows.extend_rendered(&rendered, follows_prompt);
            if let Some(timed) = &mut timed
                && start < rows.pushed
                && let Some(at) = piece.next_finish(deadline)
            {
                timed.push((start..rows.pushed, at));
            }
            if !rendered.rows.is_empty() {
                follows_prompt = rendered.ends_with_user;
            }
            if let Some(key) = piece.key() {
                kept.insert(key, (piece.clone(), rendered));
            }
        }
        self.cache.pieces = kept;
        self.cache.timed = timed;
        self.cache.viewport = None;
    }

    /// Forget the rows of the pieces that draw one of `nodes`, whose
    /// entries changed in place, so the next draw draws only those again.
    pub(super) fn forget_entries(&mut self, nodes: &HashSet<NodeId>) {
        let mut pieces = std::mem::take(&mut self.cache.pieces);
        pieces.retain(|_, (piece, _)| !piece.draws_any(nodes));
        self.cache.pieces = pieces;
    }

    /// Forget the rows of the pieces that name one of `agents`, so the next
    /// draw draws only those again, with the names they have now.
    pub(super) fn forget_names(&mut self, agents: &HashSet<SessionId>) {
        let index = self.entry_index();
        let mut pieces = std::mem::take(&mut self.cache.pieces);
        pieces.retain(|_, (piece, _)| !self.names_any(piece, &index, agents));
        self.cache.pieces = pieces;
    }

    /// Whether the piece's rows name one of `agents`.
    fn names_any(
        &self,
        piece: &Piece,
        index: &HashMap<NodeId, usize>,
        agents: &HashSet<SessionId>,
    ) -> bool {
        let calls = match piece {
            Piece::Box { call, .. } => std::slice::from_ref(call),
            Piece::Activity { calls, .. }
            | Piece::Change { calls, .. }
            | Piece::Agent { calls, .. }
            | Piece::Live { calls, .. } => calls.as_slice(),
            Piece::Mail { node, item, .. } => {
                return index
                    .get(node)
                    .and_then(|&entry| match &self.entries[entry].kind {
                        EntryKind::Mail(items) => items.get(*item),
                        _ => None,
                    })
                    .is_some_and(|mail| mail.from().is_some_and(|from| agents.contains(&from)));
            }
            Piece::Monitor { .. }
            | Piece::Entry { .. }
            | Piece::Notices(..)
            | Piece::Label(_)
            | Piece::Security(_) => {
                return false;
            }
        };
        calls
            .iter()
            .filter_map(|call| self.call_view(call, index))
            .any(|view| view.names_any(agents))
    }

    fn call_view<'a>(
        &'a self,
        call: &'a Call,
        index: &HashMap<NodeId, usize>,
    ) -> Option<CallView<'a>> {
        let entry = self.entries.get(*index.get(&call.node)?)?;
        let section: &Section = entry.sections.get(call.section)?;
        let Kind::Tool(preview) = &section.kind else {
            return None;
        };
        let result = call
            .result
            .and_then(|id| index.get(&id))
            .map(|&entry| &self.entries[entry])
            .or_else(|| entry.failure());
        Some(CallView {
            name: &section.title,
            preview,
            args: &section.body,
            proposal: call.proposal.as_deref(),
            result,
            summary: call.summary.as_deref(),
            names: &self.names,
            spawner: entry.model.as_deref(),
        })
    }

    fn render_piece(&self, piece: &Piece, width: u16, index: &HashMap<NodeId, usize>) -> Rendered {
        let mut rows = self.new_rows();
        let display = self.display();
        match piece {
            Piece::Entry { node, absorb, .. } => {
                if let Some(entry) = index.get(node).map(|&entry| &self.entries[entry]) {
                    entry.render_text(&mut rows, width, &display, *absorb);
                }
            }
            Piece::Box { call, state } => {
                if let Some(view) = self.call_view(call, index) {
                    render_tool(&mut rows, width, &view, state);
                }
            }
            Piece::Activity {
                calls,
                spaced,
                open,
            }
            | Piece::Change {
                calls,
                spaced,
                open,
            }
            | Piece::Agent {
                calls,
                spaced,
                open,
            } => {
                let views: Vec<_> = calls
                    .iter()
                    .filter_map(|call| self.call_view(call, index))
                    .collect();
                if *spaced {
                    rows.blank(ratatui::style::Style::default());
                }
                let start = rows.pushed;
                match piece {
                    Piece::Change { .. } => compact::change(&mut rows, width, &views, *open),
                    Piece::Agent { .. } => agent::rows(&mut rows, width, &views),
                    _ => compact::activity(&mut rows, width, &views, *open),
                }
                let end = rows.pushed;
                // A folded call's images show below its row, as below its box.
                if matches!(piece, Piece::Activity { .. }) {
                    for view in &views {
                        super::tool::render_images(&mut rows, width, view.result);
                    }
                }
                // A click opens the row, or closes the group it heads.
                if let Some(first) = calls.first() {
                    let item = Item::Row {
                        node: first.node,
                        section: first.section,
                    };
                    rows.region(start..end, false, item, *open);
                }
            }
            Piece::Monitor {
                job,
                first,
                readings,
                spaced,
                open,
                clickable,
            } => {
                let lookup = |reading: &Reading| match reading {
                    Reading::Saved(node, item) => match &self.entries[index[node]].kind {
                        EntryKind::Mail(items) => &items[*item],
                        _ => unreachable!("monitor belongs to a mail entry"),
                    },
                    Reading::Pending(item) => &self.monitor_readings[*item],
                };
                if *spaced {
                    rows.blank(Style::default());
                }
                let shown = agent::monitor_rows(
                    &mut rows,
                    width,
                    *job,
                    readings.iter().map(lookup),
                    *open,
                    *clickable,
                );
                if *clickable {
                    rows.region(shown, *open, Item::Monitor(*first), *open);
                }
            }
            Piece::Mail {
                node,
                item,
                spaced,
                open,
                clickable,
            } => {
                let mail = index
                    .get(node)
                    .and_then(|&entry| match &self.entries[entry].kind {
                        EntryKind::Mail(items) => items.get(*item),
                        _ => None,
                    });
                if let Some(mail) = mail {
                    let region = Item::Mail {
                        node: *node,
                        item: *item,
                    };
                    let shown = if *open {
                        agent::mail_card(&mut rows, width, mail, &self.names)
                    } else {
                        if *spaced {
                            rows.blank(Style::default());
                        }
                        let start = rows.pushed;
                        agent::mail_row(&mut rows, width, mail, &self.names);
                        start..rows.pushed
                    };
                    if *clickable {
                        rows.region(shown, *open, region, *open);
                    }
                }
            }
            Piece::Notices(..) | Piece::Label(_) | Piece::Security(_) | Piece::Live { .. } => {}
        }
        rows.into_rendered()
    }
}

/// Elapsed time by call ID for an executing tool. A call that
/// waits behind it, or that the model is still streaming, has no time.
pub(crate) struct Live<'a> {
    pub(crate) elapsed: &'a dyn Fn(&str) -> Option<Duration>,
}

impl Transcript {
    /// Draw a call that has not settled (design 3.6): a live row while its
    /// kind folds and Ctrl+O is off, otherwise a pending box. `row` is
    /// the call's row in the window, which a click opens into the box;
    /// `elapsed`, how long the call has run. A spawn that settled while a
    /// later spawn of its message is pending is its launch block, or its
    /// box, until the tree they share is drawn. Returns whether it drew a
    /// row.
    pub(super) fn live_call(
        &self,
        rows: &mut Rows,
        width: u16,
        view: &CallView<'_>,
        row: Option<Item>,
        spaced: bool,
        elapsed: Option<Duration>,
    ) -> bool {
        let open = row
            .as_ref()
            .is_some_and(|row| self.overrides.get(row) == Some(&true));
        if view.kind().live_row(self.collapse) && !self.tools && !open {
            if spaced {
                rows.blank(Style::default());
            }
            let start = rows.pushed;
            if view.result.is_some() {
                agent::rows(rows, width, std::slice::from_ref(view));
            } else {
                compact::live(rows, width, view, elapsed);
            }
            if let Some(row) = row {
                rows.region(start..rows.pushed, false, row, false);
            }
            return true;
        }
        let expanded = match &view.preview.id {
            Some(id) => self.display().expanded(&Item::Tool(id.clone())),
            None => self.tools,
        };
        let state = BoxState {
            expanded,
            elapsed,
            row: row.filter(|_| open),
            ..BoxState::default()
        };
        render_tool(rows, width, view, &state);
        false
    }

    /// Draw the calls of the last message that have not settled, which the
    /// last `rows` call left out, for the row it says they go at.
    pub(super) fn render_live(&self, width: u16, live: &Live<'_>) -> (Vec<Line<'static>>, Overlay) {
        let Some(at) = self.cached_live else {
            return (Vec::new(), Overlay::default());
        };
        let Some(Piece::Live { calls, spaced }) = self
            .cache
            .last
            .iter()
            .rev()
            .find(|piece| matches!(piece, Piece::Live { .. }))
        else {
            return (Vec::new(), Overlay::default());
        };
        // The calls are the last message's, and the spawns among them that
        // wait for a later one have results after it.
        let position = |node: NodeId| {
            let entry = self.entries.iter().rposition(|entry| entry.id == node)?;
            Some((node, entry))
        };
        let index: HashMap<NodeId, usize> = calls
            .first()
            .map(|call| call.node)
            .into_iter()
            .chain(calls.iter().filter_map(|call| call.result))
            .filter_map(position)
            .collect();
        let mut rows = self.new_rows();
        let (mut spaced, mut ends_with_row) = (*spaced, false);
        let mut starts = Vec::new();
        for call in calls {
            let Some(view) = self.call_view(call, &index) else {
                continue;
            };
            let row = Item::Row {
                node: call.node,
                section: call.section,
            };
            // A settled spawn waiting for its tree has no running timer.
            let id = view.preview.id.as_deref().filter(|_| view.result.is_none());
            // A live row follows the blank row that spaces it.
            if let Some(id) = id {
                starts.push((id.to_owned(), rows.pushed + usize::from(spaced)));
            }
            let elapsed = id.and_then(live.elapsed);
            ends_with_row = self.live_call(&mut rows, width, &view, Some(row), spaced, elapsed);
            spaced = !ends_with_row;
        }
        let rendered = rows.into_rendered();
        let overlay = Overlay {
            at,
            rows: rendered.rows.len(),
            regions: rendered.regions,
            ends_with_row,
            calls: starts,
            sources: rendered.sources,
        };
        (rendered.rows, overlay)
    }

    /// Call IDs of the calls the last `rows` call left to the live overlay,
    /// which [`Transcript::live_rows`] draws.
    #[cfg(test)]
    pub(crate) fn live_calls(&self) -> Vec<String> {
        let Some(Piece::Live { calls, .. }) = self
            .cache
            .last
            .iter()
            .rev()
            .find(|piece| matches!(piece, Piece::Live { .. }))
        else {
            return Vec::new();
        };
        let Some(entry) = calls.first().and_then(|call| {
            self.entries
                .iter()
                .rev()
                .find(|entry| entry.id == call.node)
        }) else {
            return Vec::new();
        };
        calls
            .iter()
            .filter_map(|call| match &entry.sections.get(call.section)?.kind {
                Kind::Tool(ToolPreview { id, .. }) => id.clone(),
                _ => None,
            })
            .collect()
    }

    /// Whether the rows drawn last, live rows included, end with a row,
    /// which a live row after them joins without a blank row.
    pub(crate) fn ends_with_row(&self) -> bool {
        match self.cache.last.last() {
            Some(
                Piece::Activity { open, .. }
                | Piece::Change { open, .. }
                | Piece::Agent { open, .. }
                | Piece::Mail { open, .. }
                | Piece::Monitor { open, .. },
            ) => !open,
            Some(Piece::Live { .. }) => self.overlay.ends_with_row,
            _ => false,
        }
    }
}

#[cfg(test)]
#[path = "group_tests.rs"]
mod tests;
