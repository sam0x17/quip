pub(super) mod summary;

use super::{Action, App, render::truncate};
use crate::keymap::{Action::*, Keymap, actions::Context, order};
use crate::{editor::Editor, network::TreeMutation, palette::role, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{
    Branch, ConversationNode, ImportedMetadata, MAX_TREE_LABEL_BYTES, NodeId, NodePayload, Session,
    SessionId, SessionTreeEntry, SessionTreePage, TreeEntryKind,
};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Tree,
    Fork,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    Default,
    NoTools,
    User,
    Labeled,
    All,
}

impl Filter {
    fn suffix(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::NoTools => " [no-tools]",
            Self::User => " [user]",
            Self::Labeled => " [labeled]",
            Self::All => " [all]",
        }
    }
}

impl From<quip_types::TreeFilterMode> for Filter {
    fn from(mode: quip_types::TreeFilterMode) -> Self {
        use quip_types::TreeFilterMode;
        match mode {
            TreeFilterMode::Default => Self::Default,
            TreeFilterMode::NoTools => Self::NoTools,
            TreeFilterMode::UserOnly => Self::User,
            TreeFilterMode::LabeledOnly => Self::Labeled,
            TreeFilterMode::All => Self::All,
        }
    }
}

const FILTERS: [Filter; 5] = [
    Filter::Default,
    Filter::NoTools,
    Filter::User,
    Filter::Labeled,
    Filter::All,
];
const QUERY_LIMIT: usize = 4096;

struct Row {
    entry: usize,
    indent: usize,
    connector: Option<bool>,
    parent: Option<usize>,
    foldable: bool,
}

pub(super) struct Picker {
    pub(super) mode: Mode,
    pub(super) id: SessionId,
    snapshot: Option<(Session, Branch)>,
    entries: Vec<SessionTreeEntry>,
    next: Option<NodeId>,
    query: Editor,
    rows: Vec<Row>,
    selected: usize,
    page_size: usize,
    filter: Filter,
    folded: HashSet<NodeId>,
    show_label_times: bool,
    label_edit: Option<(NodeId, Editor)>,
    summary: Option<summary::Summary>,
}

impl Picker {
    pub(super) fn input_editor(&self) -> Option<(&Editor, &'static str)> {
        if self.summary.is_some() {
            return self.summary_editor().map(|editor| (editor, "summary"));
        }
        if let Some((_, editor)) = &self.label_edit {
            return Some((editor, "tree-label"));
        }
        (self.mode == Mode::Tree).then_some((&self.query, "tree-search"))
    }

    fn new(mode: Mode, id: SessionId, filter: Filter) -> Self {
        Self {
            mode,
            id,
            snapshot: None,
            entries: Vec::new(),
            next: None,
            query: Editor::new(),
            rows: Vec::new(),
            selected: 0,
            page_size: 10,
            filter,
            folded: HashSet::new(),
            show_label_times: false,
            label_edit: None,
            summary: None,
        }
    }

    fn selected_id(&self) -> Option<NodeId> {
        self.rows
            .get(self.selected)
            .map(|row| self.entries[row.entry].id)
    }

    fn install(&mut self, page: SessionTreePage, after: Option<NodeId>) -> bool {
        if page.session.id != self.id || after.is_some() && after != self.next {
            return false;
        }
        let selection = if after.is_none() {
            self.entries.clear();
            match self.mode {
                Mode::Tree => page.branch.head,
                Mode::Fork => None,
            }
        } else {
            if self.snapshot.as_ref().is_none_or(|(session, branch)| {
                session.metadata_revision != page.session.metadata_revision
                    || branch != &page.branch
            }) {
                return false;
            }
            self.selected_id()
        };
        self.snapshot = Some((page.session, page.branch));
        self.entries.extend(page.entries);
        self.next = page.next;
        self.rebuild(selection);
        true
    }

    fn rebuild(&mut self, selection: Option<NodeId>) {
        let terms: Vec<_> = self
            .query
            .text()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let leaf = self.snapshot.as_ref().and_then(|(_, branch)| branch.head);
        let visible = |entry: &SessionTreeEntry| {
            let visible = match self.mode {
                Mode::Fork => {
                    entry.kind == TreeEntryKind::User
                        && !entry.preview.trim().is_empty()
                        && entry.preview.trim() != "[image]"
                }
                Mode::Tree
                    if entry.kind == TreeEntryKind::Usage
                        || entry.kind == TreeEntryKind::AssistantToolCall
                            && leaf != Some(entry.id) =>
                {
                    false
                }
                Mode::Tree => match self.filter {
                    Filter::User => entry.kind == TreeEntryKind::User,
                    Filter::Labeled => entry.label.is_some(),
                    Filter::Default => entry.kind != TreeEntryKind::Metadata,
                    Filter::NoTools => {
                        !matches!(entry.kind, TreeEntryKind::Metadata | TreeEntryKind::Tool)
                    }
                    Filter::All => true,
                },
            };
            visible
                && (terms.is_empty() || {
                    let haystack = format!(
                        "{} {} {}",
                        label(entry.kind),
                        entry.preview.to_lowercase(),
                        entry.label.as_deref().unwrap_or_default().to_lowercase(),
                    );
                    terms.iter().all(|term| haystack.contains(term))
                })
        };
        if self.mode == Mode::Fork {
            self.rows = self
                .entries
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, entry)| visible(entry))
                .map(|(entry, _)| Row {
                    entry,
                    indent: 0,
                    connector: None,
                    parent: None,
                    foldable: false,
                })
                .collect();
            self.selected = self
                .row_for(selection)
                .unwrap_or(self.rows.len().saturating_sub(1));
        } else {
            let ids: HashMap<_, _> = self
                .entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (entry.id, index))
                .collect();
            let root = self.entries.len();
            let mut children = vec![Vec::new(); root + 1];
            for (index, entry) in self.entries.iter().enumerate().rev() {
                let parent = entry
                    .parent
                    .and_then(|parent| ids.get(&parent).copied())
                    .unwrap_or(root);
                children[parent].push(index);
            }
            for siblings in &mut children {
                siblings.sort_by_key(|index| !self.entries[*index].on_active_path);
            }
            // A filtered row attaches to its nearest visible ancestor. Walk the
            // unfiltered order so hidden siblings still retain their ordering.
            let mut visible_children = vec![Vec::new(); root + 1];
            let mut stack: Vec<_> = children[root]
                .iter()
                .rev()
                .map(|&entry| (entry, root))
                .collect();
            while let Some((entry, parent)) = stack.pop() {
                let parent = if visible(&self.entries[entry]) {
                    visible_children[parent].push(entry);
                    entry
                } else {
                    parent
                };
                stack.extend(children[entry].iter().rev().map(|&child| (child, parent)));
            }
            self.flatten_visible(root, &visible_children);
            let mut visible_rows = vec![None; root];
            for (index, row) in self.rows.iter().enumerate() {
                visible_rows[row.entry] = Some(index);
            }
            let mut cursor = selection.and_then(|id| ids.get(&id).copied());
            self.selected = loop {
                let Some(index) = cursor else {
                    break self
                        .rows
                        .iter()
                        .rposition(|row| self.entries[row.entry].on_active_path)
                        .unwrap_or(0);
                };
                if let Some(row) = visible_rows[index] {
                    break row;
                }
                cursor = self.entries[index]
                    .parent
                    .and_then(|id| ids.get(&id).copied());
            };
        }
    }

    fn row_for(&self, id: Option<NodeId>) -> Option<usize> {
        id.and_then(|id| {
            self.rows
                .iter()
                .position(|row| self.entries[row.entry].id == id)
        })
    }

    fn flatten_visible(&mut self, root: usize, children: &[Vec<usize>]) {
        let multiple_roots = children[root].len() > 1;
        let mut stack: Vec<_> = children[root]
            .iter()
            .rev()
            .map(|&entry| (entry, 0usize, None, None))
            .collect();
        self.rows.clear();
        while let Some((entry, indent, parent, connector)) = stack.pop() {
            let row = self.rows.len();
            let foldable = !children[entry].is_empty() && (parent.is_none() || connector.is_some());
            self.rows.push(Row {
                entry,
                indent,
                connector,
                parent,
                foldable,
            });
            if self.folded.contains(&self.entries[entry].id) {
                continue;
            }
            let siblings = &children[entry];
            let split = siblings.len() > 1;
            let indent = indent
                + usize::from(split || connector.is_some() || (multiple_roots && parent.is_none()));
            stack.extend(siblings.iter().enumerate().rev().map(|(sibling, &entry)| {
                (
                    entry,
                    indent,
                    Some(row),
                    split.then_some(sibling + 1 == siblings.len()),
                )
            }));
        }
    }

    fn prefix(&self, row: &Row, width: usize) -> String {
        let indent = row.indent.min(width / 3);
        let mut levels = vec!["   "; indent];
        let mut ancestor = row.parent;
        while let Some(index) = ancestor {
            let row = &self.rows[index];
            if row.connector == Some(false) && row.indent <= indent {
                levels[row.indent - 1] = "│  ";
            }
            ancestor = row.parent;
        }
        let folded = self.folded.contains(&self.entries[row.entry].id);
        if let Some(last) = row.connector
            && row.indent <= indent
        {
            levels[row.indent - 1] = match (last, folded, row.foldable) {
                (false, true, _) => "├⊞ ",
                (true, true, _) => "└⊞ ",
                (false, false, true) => "├⊟ ",
                (true, false, true) => "└⊟ ",
                (false, false, false) => "├─ ",
                (true, false, false) => "└─ ",
            };
        }
        let mut prefix = levels.concat();
        if folded && row.connector.is_none() {
            prefix.push_str("⊞ ");
        }
        prefix
    }

    fn branch_key(&mut self, forward: bool) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let id = self.entries[row.entry].id;
        if (forward && self.folded.remove(&id))
            || (!forward && row.foldable && self.folded.insert(id))
        {
            self.rebuild(Some(id));
            return;
        }
        if forward {
            while let Some(next) = self.rows.get(self.selected + 1) {
                if next.parent != Some(self.selected) {
                    break;
                }
                self.selected += 1;
                if next.connector.is_some() {
                    break;
                }
            }
        } else {
            while let Some(parent) = self.rows[self.selected].parent {
                self.selected = parent;
                if self.rows[parent].connector.is_some() {
                    break;
                }
            }
        }
    }

    pub(super) fn paste(&mut self, value: &str) {
        if let Some(summary) = &mut self.summary {
            if let Some(editor) = summary.editor()
                && editor.text().len().saturating_add(value.len())
                    <= quip_types::MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES
            {
                let _ = editor.insert(value);
            }
            return;
        }
        if let Some((_, editor)) = &mut self.label_edit {
            if editor.text().len().saturating_add(value.len()) <= MAX_TREE_LABEL_BYTES {
                let _ = editor.insert(&value.replace(['\n', '\r', '\t'], " "));
            }
            return;
        }
        if self.mode == Mode::Tree
            && self.query.text().len().saturating_add(value.len()) <= QUERY_LIMIT
        {
            let selection = self.selected_id();
            let _ = self.query.insert(&value.replace(['\n', '\r'], " "));
            self.rebuild(selection);
        }
    }

    pub(super) fn rows(
        &mut self,
        width: u16,
        height: u16,
        keys: &Keymap,
    ) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
        if let Some(summary) = &self.summary {
            return summary.rows(width, height, keys);
        }
        let width = usize::from(width);
        let border = || Line::styled("─".repeat(width), role("border"));
        let muted = role("muted");
        let mut lines = vec![Line::raw("")];
        let mut cursor = if self.mode == Mode::Tree {
            lines.push(border());
            lines.push(Line::styled("   Session Tree", Modifier::BOLD));
            let hints = [
                format!(
                    "  {}/{} move · {}/{} page · {} copy · {} label · {} time",
                    keys.text(TuiSelectUp),
                    keys.text(TuiSelectDown),
                    keys.text(TuiSelectPageUp),
                    keys.text(TuiSelectPageDown),
                    keys.text(AppMessageCopy),
                    keys.text(AppTreeEditLabel),
                    keys.text(AppTreeToggleLabelTimestamp)
                ),
                format!(
                    "  {}/{} branch · {} filter · {}/{} cycle",
                    keys.text(AppTreeFoldOrUp),
                    keys.text(AppTreeUnfoldOrDown),
                    keys.text(AppTreeFilterDefault),
                    keys.text(AppTreeFilterCycleForward),
                    keys.text(AppTreeFilterCycleBackward)
                ),
            ];
            lines.extend(
                hints
                    .into_iter()
                    .map(|hint| Line::styled(truncate(&hint, width, ""), muted)),
            );
            let prompt = "  Type to search: ";
            let available = width.saturating_sub(UnicodeWidthStr::width(prompt));
            let query = self.query.display(available.max(1) as u16, 1);
            let cursor = (
                (UnicodeWidthStr::width(prompt) + usize::from(query.cursor.0))
                    .min(width.saturating_sub(1)) as u16,
                lines.len() as u16,
            );
            lines.push(Line::from(vec![
                Span::styled(truncate(prompt, width, ""), muted),
                Span::raw(query.lines.into_iter().next().unwrap_or_default()),
            ]));
            Some(cursor)
        } else {
            lines.push(Line::styled(" Fork from Message", Modifier::BOLD));
            lines.push(Line::styled(truncate(
                " Select a user message to copy the active path up to that point into a new session", width, ""
            ), muted));
            lines.push(Line::raw(""));
            None
        };
        lines.push(border());
        lines.push(Line::raw(""));
        if let Some((_, editor)) = &self.label_edit {
            lines.push(Line::styled("  Label (empty to remove):", muted));
            let value = editor.display(width.saturating_sub(2).max(1) as u16, 1);
            cursor = Some((
                (value.cursor.0 + 2).min(width.saturating_sub(1) as u16),
                lines.len() as u16,
            ));
            lines.push(Line::raw(format!(
                "  {}",
                value.lines.into_iter().next().unwrap_or_default()
            )));
            lines.push(Line::styled(
                format!(
                    "  {} save  {} cancel",
                    keys.display(TuiInputSubmit),
                    keys.display(TuiSelectCancel)
                ),
                muted,
            ));
            lines.push(Line::raw(""));
            lines.push(border());
            return (lines, cursor);
        }
        let available = usize::from(height).saturating_sub(lines.len() + 6);
        self.page_size = match self.mode {
            Mode::Tree => (usize::from(height) / 2).max(5).min(available.max(1)),
            Mode::Fork => (available / 3).clamp(1, 10),
        };
        let from = self
            .selected
            .saturating_sub(self.page_size / 2)
            .min(self.rows.len().saturating_sub(self.page_size));
        for (index, row) in self.rows.iter().enumerate().skip(from).take(self.page_size) {
            let current = index == self.selected;
            let entry = &self.entries[row.entry];
            let text = safe_text(&entry.preview)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let mut spans = vec![Span::styled(
                if current { "› " } else { "  " },
                role("accent"),
            )];
            if self.mode == Mode::Tree {
                let path = if entry.on_active_path { "• " } else { "" };
                spans.push(Span::styled(self.prefix(row, width), role("dim")));
                spans.push(Span::styled(path, role("accent")));
                if let Some(label) = &entry.label {
                    let label = safe_text(label)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    spans.push(Span::styled(format!("[{label}] "), role("warning")));
                    if self.show_label_times
                        && let Some(timestamp) = entry.label_timestamp.and_then(format_label_time)
                    {
                        spans.push(Span::styled(format!("{timestamp} "), muted));
                    }
                }
                let kind = label(entry.kind);
                if !kind.is_empty() && !(entry.kind == TreeEntryKind::Tool && text.starts_with('['))
                {
                    let style = match entry.kind {
                        TreeEntryKind::User => role("accent"),
                        TreeEntryKind::Assistant | TreeEntryKind::AssistantToolCall => {
                            role("success")
                        }
                        TreeEntryKind::BranchSummary => role("warning"),
                        _ => muted,
                    };
                    spans.push(Span::styled(format!("{kind}: "), style));
                }
            }
            let body = if entry.kind == TreeEntryKind::Tool || entry.kind == TreeEntryKind::Metadata
            {
                muted
            } else {
                ratatui::style::Style::default()
            };
            let body = if current {
                body.add_modifier(Modifier::BOLD)
            } else {
                body
            };
            spans.push(Span::styled(text, body));
            let mut available = width;
            for span in &mut spans {
                let text = truncate(span.content.as_ref(), available, "…");
                available = available.saturating_sub(UnicodeWidthStr::width(text.as_str()));
                span.content = text.into();
            }
            let line = Line::from(spans);
            let line = if current && self.mode == Mode::Tree {
                line.style(role("selectedBg"))
            } else {
                line
            };
            lines.push(line);
            if self.mode == Mode::Fork {
                lines.push(Line::styled(
                    format!("  Message {} of {}", index + 1, self.rows.len()),
                    muted,
                ));
                lines.push(Line::raw(""));
            }
        }
        if self.rows.is_empty() {
            let text = if self.snapshot.is_none() {
                " Loading session history…"
            } else {
                "  No entries found"
            };
            lines.push(Line::styled(text, muted));
            if self.mode == Mode::Tree && self.snapshot.is_some() {
                lines.push(Line::styled(
                    format!("  (0/0){}", self.filter.suffix()),
                    muted,
                ));
            }
        } else if self.mode == Mode::Tree || self.rows.len() > self.page_size {
            lines.push(Line::styled(
                format!(
                    "  ({}/{}){}",
                    self.selected + 1,
                    self.rows.len(),
                    self.filter.suffix()
                ),
                muted,
            ));
        }
        if self.next.is_some() {
            lines.push(Line::styled(
                "  Page Up at the first entry loads older history",
                muted,
            ));
        }
        lines.push(Line::raw(""));
        lines.push(border());
        (lines, cursor)
    }
}

fn label(kind: TreeEntryKind) -> &'static str {
    match kind {
        TreeEntryKind::User => "user",
        TreeEntryKind::Assistant | TreeEntryKind::AssistantToolCall => "assistant",
        TreeEntryKind::Tool => "tool",
        TreeEntryKind::CustomMessage => "custom",
        TreeEntryKind::Compaction => "compaction",
        TreeEntryKind::BranchSummary => "summary",
        TreeEntryKind::Metadata | TreeEntryKind::Usage => "",
    }
}

fn format_label_time(timestamp: u64) -> Option<String> {
    use time::{OffsetDateTime, UtcOffset};
    let date = OffsetDateTime::from_unix_timestamp_nanos(i128::from(timestamp) * 1_000_000).ok()?;
    let offset = UtcOffset::local_offset_at(date).unwrap_or(UtcOffset::UTC);
    let date = date.checked_to_offset(offset)?;
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let time = format!("{:02}:{:02}", date.hour(), date.minute());
    if date.date() == now.date() {
        Some(time)
    } else if date.year() == now.year() {
        Some(format!("{}/{} {time}", u8::from(date.month()), date.day()))
    } else {
        Some(format!(
            "{:02}/{}/{} {time}",
            date.year().rem_euclid(100),
            u8::from(date.month()),
            date.day()
        ))
    }
}

impl App {
    pub(super) fn open_tree(&mut self, mode: Mode, actions: &mpsc::Sender<Action>) {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            self.status = "No chat attached.".into();
            return;
        };
        self.pending = self.send(
            actions,
            Action::ReadTree {
                session_id,
                after: None,
            },
        );
        if self.pending {
            // Like the upstream `/tree`, the tree opens with `[ui].tree_filter_mode`.
            // The fork selector lists user messages and has no filter.
            let filter = match mode {
                Mode::Tree => self.preferences.ui.tree_filter_mode.into(),
                Mode::Fork => Filter::Default,
            };
            self.tree = Some(Picker::new(mode, session_id, filter));
            self.status.clear();
        }
    }

    pub(super) fn tree_page(&mut self, page: SessionTreePage, after: Option<NodeId>) {
        self.pending = false;
        let Some(tree) = &mut self.tree else {
            return;
        };
        if !tree.install(page, after) {
            self.tree = None;
            self.status = "Session tree changed. Open it again.".into();
        } else if tree.rows.is_empty()
            && tree.next.is_none()
            && after.is_none()
            // A saved filter that hides every entry still opens the tree,
            // as upstream does, where only an empty session closes it.
            && (tree.filter == Filter::Default || tree.entries.is_empty())
        {
            let message = if tree.mode == Mode::Fork {
                "No messages to fork from"
            } else {
                "No entries in session"
            };
            self.tree = None;
            // Upstream shows these with `showStatus`, so a repeated attempt updates
            // the last status line instead of adding another.
            self.transcript.add_notice(message.into(), true);
        }
    }

    pub(super) fn tree_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(tree) = self.tree.as_mut() else {
            return;
        };
        if tree.label_edit.is_some() {
            self.tree_label_key(key, actions);
            return;
        }
        if tree.summary.is_some() {
            self.tree_summary_key(key, actions);
            return;
        }
        let selection = tree.selected_id();
        let mut rebuild = false;
        let action = self
            .keymap
            .first_enabled(order::TREE, &key, |action| {
                action != AppSuspend
                    && (tree.mode == Mode::Tree
                        || action == AppClear
                        || order::SELECT.contains(&action))
            })
            .or_else(|| match (key.code, key.modifiers) {
                (KeyCode::Left, KeyModifiers::NONE) if tree.mode == Mode::Fork => {
                    Some(TuiSelectPageUp)
                }
                (KeyCode::Right, KeyModifiers::NONE) if tree.mode == Mode::Fork => {
                    Some(TuiSelectPageDown)
                }
                _ => None,
            });
        match action {
            Some(AppClear | TuiSelectCancel) if !tree.query.is_empty() => {
                tree.query.clear();
                tree.folded.clear();
                rebuild = true;
            }
            Some(AppClear | TuiSelectCancel) => self.tree = None,
            _ if self.pending => {}
            Some(TuiSelectConfirm) => {
                if let (Some(node), Some((session, branch))) = (selection, tree.snapshot.clone()) {
                    let same = tree.mode == Mode::Tree
                        && branch.head == Some(node)
                        && !matches!(
                            tree.entries[tree.rows[tree.selected].entry].kind,
                            TreeEntryKind::User | TreeEntryKind::CustomMessage
                        );
                    if same {
                        self.tree = None;
                        self.notice("Already at this point".into());
                        return;
                    }
                    match tree.mode {
                        Mode::Tree => {
                            tree.summary = Some(summary::Summary::Choice {
                                target: node,
                                selected: 0,
                            });
                        }
                        Mode::Fork => self.apply_tree(
                            session,
                            branch,
                            TreeMutation::Fork(node),
                            actions,
                            None,
                        ),
                    }
                }
                return;
            }
            Some(AppTreeFoldOrUp | AppTreeUnfoldOrDown) => {
                tree.branch_key(action == Some(AppTreeUnfoldOrDown));
            }
            Some(TuiSelectPageUp) if tree.selected == 0 && tree.next.is_some() => {
                let request = Action::ReadTree {
                    session_id: tree.id,
                    after: tree.next,
                };
                self.pending = self.send(actions, request);
                return;
            }
            Some(TuiSelectPageUp) => tree.selected = tree.selected.saturating_sub(tree.page_size),
            Some(TuiSelectPageDown) => {
                tree.selected =
                    (tree.selected + tree.page_size).min(tree.rows.len().saturating_sub(1));
            }
            Some(TuiSelectUp) if tree.selected == 0 => {
                tree.selected = tree.rows.len().saturating_sub(1)
            }
            Some(TuiSelectUp) => tree.selected -= 1,
            Some(TuiSelectDown) if !tree.rows.is_empty() => {
                tree.selected = (tree.selected + 1) % tree.rows.len()
            }
            Some(AppTreeToggleLabelTimestamp) => {
                tree.show_label_times = !tree.show_label_times;
            }
            Some(AppTreeEditLabel) => {
                if let Some(id) = selection {
                    let mut edit = Editor::new();
                    let label = tree.entries[tree.rows[tree.selected].entry]
                        .label
                        .as_deref()
                        .unwrap_or_default();
                    let _ = edit.set_text(label);
                    tree.label_edit = Some((id, edit));
                }
            }
            Some(AppMessageCopy) => {
                if let Some(node_id) = selection {
                    let request = Action::CopyTreeEntry {
                        session_id: tree.id,
                        node_id,
                    };
                    self.pending = self.send(actions, request);
                }
                return;
            }
            Some(filter) if filter.info().context == Context::TreeFilter => {
                tree.filter = match filter {
                    AppTreeFilterDefault => Filter::Default,
                    AppTreeFilterNoTools if tree.filter != Filter::NoTools => Filter::NoTools,
                    AppTreeFilterUserOnly if tree.filter != Filter::User => Filter::User,
                    AppTreeFilterLabeledOnly if tree.filter != Filter::Labeled => Filter::Labeled,
                    AppTreeFilterAll if tree.filter != Filter::All => Filter::All,
                    AppTreeFilterNoTools
                    | AppTreeFilterUserOnly
                    | AppTreeFilterLabeledOnly
                    | AppTreeFilterAll => Filter::Default,
                    AppTreeFilterCycleForward | AppTreeFilterCycleBackward => {
                        let index = FILTERS
                            .iter()
                            .position(|filter| *filter == tree.filter)
                            .unwrap_or_default();
                        let step = if filter == AppTreeFilterCycleBackward {
                            FILTERS.len() - 1
                        } else {
                            1
                        };
                        FILTERS[(index + step) % FILTERS.len()]
                    }
                    _ => return,
                };
                tree.folded.clear();
                rebuild = true;
            }
            _ if tree.mode == Mode::Tree => {
                super::input::edit_bounded(&mut tree.query, key, action, QUERY_LIMIT);
                rebuild = true;
            }
            _ => {}
        }
        if rebuild && let Some(tree) = &mut self.tree {
            tree.rebuild(selection);
        }
    }

    fn tree_label_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(tree) = &mut self.tree else {
            return;
        };
        let Some((id, editor)) = &mut tree.label_edit else {
            return;
        };
        if self.pending {
            return;
        }
        match self.keymap.first_match(order::RENAME, &key) {
            Some(TuiSelectCancel | AppClear) => tree.label_edit = None,
            Some(TuiInputSubmit) => {
                if let Some((session, branch)) = tree.snapshot.as_ref() {
                    let text = editor.text().trim();
                    let request = Action::SetTreeLabel {
                        session_id: session.id,
                        expected_revision: session.metadata_revision,
                        expected_context_revision: branch.context_revision,
                        node_id: *id,
                        label: (!text.is_empty()).then(|| text.to_owned()),
                    };
                    self.pending = self.send(actions, request);
                }
            }
            action => super::input::edit_bounded(editor, key, action, MAX_TREE_LABEL_BYTES),
        }
    }

    pub(super) fn tree_label_saved(&mut self, node: ConversationNode, branch: Branch) {
        self.pending = false;
        self.status.clear();
        let Some(tree) = self.tree.as_mut().filter(|tree| tree.id == node.session_id) else {
            return;
        };
        let NodePayload::ImportedMetadata(ImportedMetadata::Label { target, label }) = node.payload
        else {
            return;
        };
        if let Some((_, current)) = &mut tree.snapshot {
            *current = branch;
        }
        if let Some(entry) = tree.entries.iter_mut().find(|entry| entry.id == target) {
            entry.label_timestamp = label.as_ref().map(|_| node.created_at);
            entry.label.clone_from(&label);
        }
        tree.entries.insert(
            0,
            SessionTreeEntry {
                id: node.id,
                parent: node.parent,
                kind: TreeEntryKind::Metadata,
                preview: label.unwrap_or_default(),
                on_active_path: true,
                label: None,
                label_timestamp: None,
            },
        );
        tree.label_edit = None;
        tree.rebuild(Some(target));
    }

    pub(super) fn clone_session(&mut self, command: &str, actions: &mpsc::Sender<Action>) -> bool {
        match (self.session.clone(), self.branch.clone()) {
            (Some(session), Some(branch)) if branch.head.is_some() => {
                self.apply_tree(session, branch, TreeMutation::Clone, actions, Some(command));
                self.pending
            }
            _ => {
                self.notice("Nothing to clone yet".into());
                true
            }
        }
    }

    fn apply_tree(
        &mut self,
        session: Session,
        branch: Branch,
        mutation: TreeMutation,
        actions: &mpsc::Sender<Action>,
        command: Option<&str>,
    ) {
        if self.is_working() {
            self.status =
                "Wait for the current response to finish before changing the session tree.".into();
            self.tree = None;
            return;
        }
        self.pending = self.send_with_command(
            actions,
            Action::ApplyTree {
                session,
                branch,
                mutation,
            },
            command,
        );
        if self.pending {
            self.tree = None;
            self.status = "Opening selected history…".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{attached, key};
    use quip_types::TreeFilterMode;

    fn entry(kind: TreeEntryKind, preview: &str, parent: Option<NodeId>) -> SessionTreeEntry {
        SessionTreeEntry {
            id: NodeId::new(),
            parent,
            kind,
            preview: preview.into(),
            on_active_path: true,
            label: None,
            label_timestamp: None,
        }
    }

    /// A chat with two prompts, a reply and a tool call, newest first.
    fn chat(app: &App) -> SessionTreePage {
        let first = entry(TreeEntryKind::User, "first prompt", None);
        let reply = entry(TreeEntryKind::Assistant, "first reply", Some(first.id));
        let second = entry(TreeEntryKind::User, "second prompt", Some(reply.id));
        let tool = entry(TreeEntryKind::Tool, "tool output", Some(second.id));
        let mut branch = app.branch.clone().unwrap();
        branch.head = Some(tool.id);
        SessionTreePage {
            session: app.session.clone().unwrap(),
            branch,
            entries: vec![tool, second, reply, first],
            next: None,
        }
    }

    fn rows(app: &mut App) -> Vec<String> {
        let (lines, _) = app.tree.as_mut().unwrap().rows(100, 30, &app.keymap);
        lines.iter().map(ToString::to_string).collect()
    }

    fn open(app: &mut App, mode: Mode, mode_filter: TreeFilterMode) -> mpsc::Receiver<Action> {
        app.preferences.ui.tree_filter_mode = mode_filter;
        let (actions, receiver) = mpsc::channel(4);
        app.open_tree(mode, &actions);
        assert!(app.pending);
        receiver
    }

    fn confirm_history(
        app: &mut App,
        mode: Mode,
        actions: &mpsc::Sender<Action>,
        receiver: &mut mpsc::Receiver<Action>,
    ) {
        let action = if mode == Mode::Tree {
            AppSessionTree
        } else {
            AppSessionFork
        };
        app.set_keymap(Keymap::test_bindings(&[(action, "f2")]));
        app.preferences.ui.tree_filter_mode = TreeFilterMode::UserOnly;
        app.key(key(KeyCode::F(2), KeyModifiers::NONE), actions);
        assert!(matches!(receiver.try_recv(), Ok(Action::ReadTree { .. })));
        app.tree_page(chat(app), None);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), actions);
    }

    fn attach(app: &mut App, session: Session, branch: Branch) {
        app.update(crate::network::Update::Attached {
            session: Box::new(session),
            branch,
            ephemeral: app.anonymous.active(),
            nodes: vec![],
            run: None,
            summaries: vec![],
            names: Default::default(),
        });
    }

    #[test]
    fn tree_shortcut_keeps_an_unfinished_queue_edit_and_its_files_in_the_source_chat() {
        use crate::{editor::QueuedText, network::Update};
        use quip_types::{GoalId, QueuedDraftId};

        let borrowed = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        for source in [QueuedText::Literal, QueuedText::Borrowed(borrowed)] {
            let mut app = attached();
            let original = app.session.clone().unwrap();
            let branch = app.branch.clone().unwrap();
            let id = original.id;
            let (tx, mut rx) = mpsc::channel(2);
            let text = "/close\nnotes.txt";
            let file =
                quip_runtime::prompt::Attachment::text("notes.txt".into(), "snapshot".into());
            app.attachments.restore(id, vec![file.clone()]);
            app.editor.set_draft(text, Some(source)).unwrap();
            app.editor.record_history("unrelated");
            app.editor.history_previous();
            confirm_history(&mut app, Mode::Fork, &tx, &mut rx);
            let Action::ApplyTree { mutation, .. } = rx.try_recv().unwrap() else {
                panic!("missing fork")
            };
            assert!(matches!(mutation, TreeMutation::Fork(_)));
            let fork = attached();
            let session = fork.session.unwrap();
            let session_id = session.id;
            attach(&mut app, session, fork.branch.unwrap());
            app.update(Update::TreeApplied {
                session_id,
                mutation,
                draft: Some("fork prompt".into()),
            });
            assert_eq!(app.editor.text(), "fork prompt");
            assert_eq!(app.editor.queued, Some(QueuedText::Literal));
            assert!(app.attachments.selected(session_id, text).is_empty());
            assert!(app.send(&tx, Action::Attach(id)));
            assert!(matches!(rx.try_recv(), Ok(Action::Attach(target)) if target == id));
            attach(&mut app, original, branch);
            assert_eq!(app.editor.text(), text);
            assert_eq!(app.editor.queued, Some(source));
            assert!(app.attachments.selected(id, text) == vec![file]);
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            if source == QueuedText::Literal {
                assert!(matches!(rx.try_recv(), Ok(Action::Submit {
                    from_queue: Some(QueuedText::Literal), attachments, ..
                }) if attachments.len() == 1));
            } else {
                // An unverified borrowed item cannot be sent as fresh input.
                assert_eq!(app.editing_queued(), Some(borrowed));
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn tree_navigation_keeps_the_edit_with_or_without_a_branch_summary() {
        use crate::network::Update;
        for (summarize, private) in [(false, false), (true, false), (false, true)] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(2);
            if private {
                app.update(Update::AnonymousOpened(app.session.as_ref().unwrap().id));
            }
            app.editor.set_text("draft").unwrap();
            confirm_history(&mut app, Mode::Tree, &tx, &mut rx);
            if summarize {
                app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
            }
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            let mutation = match rx.try_recv().unwrap() {
                Action::SummarizeBranch(request) if summarize => {
                    app.key(key(KeyCode::Char('!'), KeyModifiers::NONE), &tx);
                    TreeMutation::Navigate(request.node_id)
                }
                Action::ApplyTree { mutation, .. } if !summarize => mutation,
                _ => panic!("missing navigation"),
            };
            if private {
                assert!(app.drafts.is_empty());
            }
            let mut session = app.session.clone().unwrap();
            let mut branch = app.branch.clone().unwrap();
            let session_id = session.id;
            branch.id = quip_types::BranchId::new();
            session.active_branch = branch.id;
            attach(&mut app, session, branch);
            app.update(Update::TreeApplied {
                session_id,
                mutation,
                draft: Some("original user message".into()),
            });
            assert_eq!(
                app.editor.text(),
                if summarize { "draft!" } else { "draft" }
            );
            assert!(app.editor.queued.is_none() && rx.try_recv().is_err());
        }
    }

    #[test]
    fn tree_shortcut_server_refusal_keeps_the_editor_live_and_the_next_switch_saves_new_edits() {
        use crate::{editor::QueuedText, network::Update};

        let mut app = attached();
        let session = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(2);
        app.editor
            .set_draft("draft", Some(QueuedText::Literal))
            .unwrap();
        confirm_history(&mut app, Mode::Fork, &tx, &mut rx);
        assert!(matches!(rx.try_recv(), Ok(Action::ApplyTree { .. })));
        app.update(Update::Error {
            message: "branch changed".into(),
            draft: None,
        });
        assert!(!app.pending && !app.switching);
        assert_eq!(app.editor.text(), "draft");
        app.key(key(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
        confirm_history(&mut app, Mode::Fork, &tx, &mut rx);
        assert!(matches!(rx.try_recv(), Ok(Action::ApplyTree { .. })));
        assert_eq!(app.drafts[&session], "drafts");
        assert_eq!(app.saved_queue_sources[&session], QueuedText::Literal);
    }

    #[test]
    fn tree_shortcut_refusal_keeps_the_edit_and_does_not_overflow_the_cache() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text("draft").unwrap();
        for _ in 0..32 {
            app.drafts.insert(SessionId::new(), "other".into());
        }
        confirm_history(&mut app, Mode::Fork, &tx, &mut rx);
        assert_eq!(app.editor.text(), "draft");
        assert_eq!(app.drafts.len(), 32);
        assert!(rx.try_recv().is_err() && !app.switching && !app.pending);
        assert!(app.status.contains("Draft cache is full"));
    }

    #[test]
    fn tree_shortcut_clone_command_is_consumed_only_on_successful_dispatch() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(1);
        app.branch.as_mut().unwrap().head = Some(NodeId::new());
        app.editor.set_text(" /clone").unwrap();
        tx.try_send(Action::Picker).unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), " /clone");
        assert!(!app.switching);
        rx.try_recv().unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::ApplyTree {
                mutation: TreeMutation::Clone,
                ..
            })
        ));
        assert!(app.switching && app.editor.is_empty() && app.drafts.is_empty());
    }

    #[test]
    fn tree_labels_and_summaries_use_their_own_active_bindings() {
        let mut app = attached();
        let _receiver = open(&mut app, Mode::Tree, TreeFilterMode::UserOnly);
        app.tree_page(chat(&app), None);
        app.set_keymap(Keymap::test_bindings(&[
            (AppTreeEditLabel, "f1"),
            (AppTreeFilterDefault, "f2"),
            (TuiSelectConfirm, "f3"),
            (TuiSelectPageDown, "f4"),
            (TuiSelectCancel, "f5"),
            (TuiInputSubmit, "f6"),
            (TuiInputNewLine, "f7"),
            (AppInterrupt, "f8"),
        ]));
        let (actions, mut sent) = mpsc::channel(4);
        let press = |app: &mut App, code| {
            assert!(!app.key(key(code, KeyModifiers::NONE), &actions));
        };
        assert!(rows(&mut app).iter().any(|line| line.contains("f1 label")));
        app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &actions);
        assert!(app.tree.as_ref().unwrap().filter == Filter::User);
        press(&mut app, KeyCode::F(2));
        assert!(app.tree.as_ref().unwrap().filter == Filter::Default);
        press(&mut app, KeyCode::F(1));
        assert!(
            rows(&mut app)
                .iter()
                .any(|line| line.contains("F6 save  F5 cancel"))
        );
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Enter);
        assert!(sent.try_recv().is_err());
        press(&mut app, KeyCode::F(6));
        assert!(
            matches!(sent.try_recv(), Ok(Action::SetTreeLabel { label: Some(text), .. }) if text == "a")
        );
        app.pending = false;
        press(&mut app, KeyCode::F(5));
        press(&mut app, KeyCode::Enter);
        assert!(app.tree.as_ref().unwrap().summary.is_none());
        press(&mut app, KeyCode::F(3));
        press(&mut app, KeyCode::PageDown);
        assert!(matches!(
            app.tree.as_ref().unwrap().summary,
            Some(summary::Summary::Choice { selected: 0, .. })
        ));
        press(&mut app, KeyCode::F(4));
        press(&mut app, KeyCode::F(3));
        assert!(
            rows(&mut app)
                .iter()
                .any(|line| line.contains("f6 submit  f7 newline  f5 cancel"))
        );
        for code in [
            KeyCode::Char('a'),
            KeyCode::F(7),
            KeyCode::Char('b'),
            KeyCode::Enter,
        ] {
            press(&mut app, code);
        }
        assert!(sent.try_recv().is_err());
        press(&mut app, KeyCode::F(6));
        assert!(
            matches!(sent.try_recv(), Ok(Action::SummarizeBranch(request)) if request.instructions.as_deref() == Some("a\nb"))
        );
        assert!(
            app.tree
                .as_ref()
                .unwrap()
                .summary_progress(&app.cancel_hint())
                .unwrap()
                .contains("f8 to cancel")
        );
        for code in [KeyCode::F(5), KeyCode::F(8)] {
            app.editor.clear();
            press(&mut app, KeyCode::Char('/'));
            assert!(app.input.menu.open());
            press(&mut app, code);
            assert!(sent.try_recv().is_err());
            assert!(!app.input.menu.active());
            assert_eq!(app.editor.text(), "/");
        }
        press(&mut app, KeyCode::Esc);
        assert!(sent.try_recv().is_err());
        press(&mut app, KeyCode::F(8));
        assert!(matches!(sent.try_recv(), Ok(Action::CancelSummary(_))));
    }

    #[test]
    fn the_tree_opens_with_the_saved_filter_and_its_keys_still_cycle() {
        let mut app = attached();
        let _receiver = open(&mut app, Mode::Tree, TreeFilterMode::UserOnly);
        app.tree_page(chat(&app), None);
        let tree = app.tree.as_ref().expect("the tree stays open");
        assert!(tree.filter == Filter::User);
        assert_eq!(tree.rows.len(), 2);
        assert!(
            rows(&mut app)
                .iter()
                .any(|row| row.ends_with("(2/2) [user]"))
        );

        let (actions, _receiver) = mpsc::channel(4);
        app.tree_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &actions);
        let tree = app.tree.as_ref().unwrap();
        assert!(tree.filter == Filter::Default);
        assert_eq!(tree.rows.len(), 4);
        app.tree_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &actions);
        assert!(app.tree.as_ref().unwrap().filter == Filter::NoTools);

        // Each tree opens with the saved filter again.
        app.tree = None;
        let _receiver = open(&mut app, Mode::Tree, TreeFilterMode::NoTools);
        app.tree_page(chat(&app), None);
        assert!(app.tree.as_ref().unwrap().filter == Filter::NoTools);
        assert_eq!(app.tree.as_ref().unwrap().rows.len(), 3);
    }

    #[test]
    fn a_saved_filter_that_hides_every_entry_still_opens_the_tree() {
        let mut app = attached();
        let _receiver = open(&mut app, Mode::Tree, TreeFilterMode::LabeledOnly);
        app.tree_page(chat(&app), None);
        assert!(!app.pending);
        assert!(app.tree.as_ref().unwrap().rows.is_empty());
        let screen = rows(&mut app);
        assert!(
            screen.contains(&"  No entries found".to_owned()),
            "{screen:?}"
        );
        assert!(
            screen.contains(&"  (0/0) [labeled]".to_owned()),
            "{screen:?}"
        );

        // Only an empty chat closes it.
        app.tree = None;
        let _receiver = open(&mut app, Mode::Tree, TreeFilterMode::LabeledOnly);
        let mut empty = chat(&app);
        empty.entries.clear();
        app.tree_page(empty, None);
        assert!(app.tree.is_none());
        assert!(!app.pending);
    }

    #[test]
    fn the_fork_selector_ignores_the_saved_filter() {
        let mut app = attached();
        let _receiver = open(&mut app, Mode::Fork, TreeFilterMode::LabeledOnly);
        app.tree_page(chat(&app), None);
        let tree = app.tree.as_ref().expect("both prompts can be forked");
        assert!(tree.filter == Filter::Default);
        assert_eq!(tree.rows.len(), 2);
        assert!(!rows(&mut app).iter().any(|row| row.contains("[labeled]")));
    }

    #[test]
    fn repeated_double_escapes_on_an_empty_chat_keep_one_status_line() {
        use quip_types::DoubleEscapeAction;
        for (action, message) in [
            (DoubleEscapeAction::Tree, "No entries in session"),
            (DoubleEscapeAction::Fork, "No messages to fork from"),
        ] {
            let mut app = attached();
            app.preferences.ui.double_escape_action = action;
            let (actions, mut receiver) = mpsc::channel(4);
            for _ in 0..3 {
                for _ in 0..2 {
                    assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions));
                }
                assert!(matches!(
                    receiver.try_recv(),
                    Ok(Action::ReadTree { after: None, .. })
                ));
                let mut empty = chat(&app);
                empty.entries.clear();
                empty.branch.head = None;
                app.tree_page(empty, None);
                assert!(app.tree.is_none());
            }
            // The upstream `showStatus` updates its last status line in place.
            let shown: Vec<String> = app
                .transcript
                .rows(100)
                .iter()
                .map(|line| line.to_string().trim_end().to_owned())
                .collect();
            assert_eq!(shown, ["".to_owned(), format!(" {message}")], "{action:?}");
        }
    }
}
