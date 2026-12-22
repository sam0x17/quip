use super::{App, PickerSort, Screen};
use crate::{
    keymap::{Action::*, order},
    network::{Action, PickerRow},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{SessionCardEntry, SessionId};
use regex::{Regex, RegexBuilder};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    path::Path,
};
use tokio::sync::mpsc;

/// The same byte limit applies to keys, yanks and pastes in both picker fields.
pub(super) const INPUT_LIMIT: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    Current,
    Active,
    Remaining,
}

impl Section {
    fn title(self) -> &'static str {
        match self {
            Self::Current => "Current Folder",
            Self::Active => "Active",
            Self::Remaining => "All",
        }
    }
}

/// Navigation uses chat indices only. Headings never become selection,
/// rename, delete or attach targets.
#[derive(Default)]
pub(super) struct PickerRows<'a> {
    pub(super) items: Vec<&'a PickerRow>,
    sections: Vec<(usize, Section)>,
}

impl<'a> PickerRows<'a> {
    fn push(&mut self, row: &'a PickerRow, section: Option<Section>) {
        if let Some(section) = section
            && self
                .sections
                .last()
                .is_none_or(|&(_, last)| last != section)
        {
            self.sections.push((self.items.len(), section));
        }
        self.items.push(row);
    }

    fn section(&self, index: usize) -> Option<Section> {
        self.sections
            .iter()
            .rev()
            .find_map(|&(first, section)| (index >= first).then_some(section))
    }

    pub(super) fn heading(&self, index: usize, start: usize) -> Option<&'static str> {
        let section = self.section(index)?;
        (index == start || self.section(index - 1) != Some(section)).then_some(section.title())
    }

    /// Grow around the selected row, paying for the heading at the top
    /// even when the first row of that section has scrolled offscreen.
    pub(super) fn window(&self, selected: usize, height: usize) -> std::ops::Range<usize> {
        if self.items.is_empty() {
            return 0..0;
        }
        let selected = selected.min(self.items.len() - 1);
        let mut visible = selected..selected + 1;
        let mut left = height.saturating_sub(1 + usize::from(!self.sections.is_empty()));
        while left > 0 {
            let cost = |a, b| 1 + usize::from(self.section(a) != self.section(b));
            let up = (visible.start > 0).then(|| cost(visible.start - 1, visible.start));
            let down = (visible.end < self.items.len()).then(|| cost(visible.end - 1, visible.end));
            let above = selected - visible.start;
            let below = visible.end - selected - 1;
            if let Some(n) = up.filter(|&n| n <= left)
                && (above <= below || down.is_none_or(|n| n > left))
            {
                visible.start -= 1;
                left -= n;
            } else if let Some(n) = down.filter(|&n| n <= left) {
                visible.end += 1;
                left -= n;
            } else {
                break;
            }
        }
        visible
    }
}

impl App {
    // Before attaching, pick a chat. Once inside it, /resume can also
    // navigate its agent threads. Keep child cards for parent activity.
    pub(super) fn picker_sort_mode(&self) -> PickerSort {
        if self.session.is_none() && self.picker_sort == PickerSort::Threaded {
            PickerSort::Fuzzy
        } else {
            self.picker_sort
        }
    }

    /// An activity update can reorder rows. Keep the chat under the
    /// cursor, the search, and the user's expansion choices.
    pub(super) fn refresh_picker_cards(&mut self, cards: Vec<SessionCardEntry>) -> bool {
        let updates = cards
            .into_iter()
            .map(|entry| (entry.session_id, entry.card))
            .collect::<HashMap<_, _>>();
        if updates.is_empty()
            || !self.rows.iter().any(|row| {
                updates
                    .get(&row.session.id)
                    .is_some_and(|card| !row.matches_card(card))
            })
        {
            return false;
        }
        let selected = self
            .filtered_rows()
            .get(self.selected)
            .map(|r| r.session.id);
        PickerRow::refresh_cards(&mut self.rows, updates);
        let visible = self.filtered_rows();
        self.selected = selected
            .and_then(|id| visible.iter().position(|r| r.session.id == id))
            .unwrap_or_else(|| self.selected.min(visible.len().saturating_sub(1)));
        true
    }

    pub(super) fn picker_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        if self.pending {
            return false;
        }
        if self.picker_delete.is_some() {
            self.picker_delete_key(key, actions);
            return false;
        }
        if self.picker_rename.is_some() {
            match self.keymap.first_match(order::INPUT, &key) {
                Some(TuiSelectCancel) => self.finish_picker_rename(),
                Some(TuiInputSubmit) => {
                    let name = self.editor.text().trim().to_owned();
                    if let Some((session, _)) = &self.picker_rename
                        && !name.is_empty()
                    {
                        self.pending = self.send(
                            actions,
                            Action::Rename {
                                ephemeral: self
                                    .rows
                                    .iter()
                                    .any(|row| row.session.id == session.id && row.ephemeral),
                                session: session.clone(),
                                name,
                            },
                        );
                    }
                }
                action => super::input::edit_bounded(&mut self.editor, key, action, INPUT_LIMIT),
            }
            return false;
        }
        let action = self
            .keymap
            .first_enabled(order::PICKER, &key, |action| match action {
                AppSshLogin | AppSuspend => false,
                AppCopyRemoteDraft => self.orphaned_draft.is_some(),
                AppSessionRename => self.session.is_some(),
                AppSessionDeleteNoninvasive => self.editor.is_empty(),
                _ => true,
            });
        match action {
            Some(AppCopyRemoteDraft) => {
                if let Some(text) = self.orphaned_draft.clone() {
                    self.copy_text(text, None, actions);
                }
            }
            Some(TuiSelectCancel) => {
                if let Some(session) = &self.session {
                    self.restore_chat_draft(session.id);
                    self.status.clear();
                    self.screen = Screen::Chat;
                } else {
                    return true;
                }
            }
            Some(TuiInputTab) => {
                self.picker_all = !self.picker_all;
                self.selected = 0;
            }
            Some(AppSessionToggleSort) => {
                self.picker_sort = self.picker_sort.next();
                if self.session.is_none() && self.picker_sort == PickerSort::Threaded {
                    self.picker_sort = PickerSort::Recent;
                }
                self.selected = 0;
            }
            Some(AppSessionToggleNamedFilter) => {
                self.picker_named = !self.picker_named;
                self.selected = 0;
            }
            Some(AppSessionTogglePath) => self.picker_paths = !self.picker_paths,
            Some(AppSessionRename) => {
                if let Some(row) = self.filtered_rows().get(self.selected) {
                    let session = row.session.clone();
                    let query = self.editor.text().to_owned();
                    let _ = self.editor.set_text(&session.name);
                    self.picker_rename = Some((session, query));
                }
            }
            Some(AppSessionDelete | AppSessionDeleteNoninvasive) => self.start_picker_delete(),
            Some(TuiSelectUp) => self.selected = self.selected.saturating_sub(1),
            Some(TuiSelectDown) => self.move_picker_down(1),
            Some(TuiSelectPageUp) => self.selected = self.selected.saturating_sub(10),
            Some(TuiSelectPageDown) => self.move_picker_down(10),
            Some(TuiSelectConfirm) => {
                if let Some(row) = self.filtered_rows().get(self.selected) {
                    self.send(actions, Action::Attach(row.session.id));
                }
            }
            _ if self.picker_sort_mode() == PickerSort::Threaded
                && self.editor.is_empty()
                && key.modifiers == KeyModifiers::NONE
                && matches!(key.code, KeyCode::Left | KeyCode::Right) =>
            {
                self.picker_branch(key.code == KeyCode::Right);
            }
            _ => {
                let before = self.editor.text().len();
                super::input::edit_bounded(&mut self.editor, key, action, INPUT_LIMIT);
                if self.editor.text().len() != before
                    || matches!(action, Some(TuiEditorUndo | TuiEditorYankPop))
                {
                    self.selected = 0;
                    self.status.clear();
                }
            }
        }
        false
    }

    fn move_picker_down(&mut self, distance: usize) {
        self.selected =
            (self.selected + distance).min(self.filtered_rows().len().saturating_sub(1));
    }

    fn picker_branch(&mut self, expand: bool) {
        let rows = self.filtered_rows();
        let Some(row) = rows.get(self.selected) else {
            return;
        };
        let id = row.session.id;
        let has_children = row.coordination.child_count > 0;
        let parent_index = row.session.parent_id.and_then(|parent| {
            row.coordination.agent.as_ref()?;
            rows.iter().position(|row| row.session.id == parent)
        });
        let next_is_child = rows.get(self.selected + 1).is_some_and(|next| {
            next.session.parent_id == Some(id) && next.coordination.agent.is_some()
        });
        if expand {
            if !self.picker_collapsed.remove(&id) && next_is_child {
                self.selected += 1;
            }
        } else if !(has_children && self.picker_collapsed.insert(id))
            && let Some(index) = parent_index
        {
            self.selected = index;
        }
    }

    pub(super) fn finish_picker_rename(&mut self) {
        if let Some((_, query)) = self.picker_rename.take() {
            let _ = self.editor.set_text(&query);
        }
    }

    pub(super) fn filtered_rows(&self) -> Vec<&PickerRow> {
        self.picker_rows().items
    }

    pub(super) fn picker_rows(&self) -> PickerRows<'_> {
        let query = self
            .picker_rename
            .as_ref()
            .map_or(self.editor.text(), |(_, query)| query);
        let Some(search) = Search::parse(query.trim()) else {
            return PickerRows::default();
        };
        let sectioned = self.session.is_none() && self.picker_all;
        let scoped_roots = if sectioned || !self.picker_all {
            coordinated_roots_in(&self.rows, &self.launch_cwd)
        } else {
            HashSet::new()
        };
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .filter(|row| self.session.is_some() || row.session.parent_id.is_none())
            .filter(|row| !self.picker_named || !row.session.name.trim().is_empty())
            .filter_map(|row| {
                let local = || in_scope(row, &self.launch_cwd, &scoped_roots);
                if !self.picker_all && !local() {
                    return None;
                }
                let score = search.score(row)?;
                let section = sectioned.then(|| {
                    if local() {
                        Section::Current
                    } else if row.rank() <= 1 && !row.assignment_closed() {
                        Section::Active
                    } else {
                        Section::Remaining
                    }
                });
                Some((row, score, section))
            })
            .collect();
        rows.sort_by_key(|(row, score, section)| {
            let score = if self.picker_sort == PickerSort::Recent {
                0
            } else {
                *score
            };
            (
                *section,
                row.rank(),
                score,
                Reverse(row.last_activity()),
                row.session.id,
            )
        });
        let mut flat = PickerRows {
            items: Vec::with_capacity(rows.len()),
            ..Default::default()
        };
        if self.picker_sort_mode() != PickerSort::Threaded || !query.trim().is_empty() {
            for (row, _, section) in rows {
                flat.push(row, section);
            }
            return flat;
        }
        let ids: HashSet<_> = rows.iter().map(|(row, _, _)| row.session.id).collect();
        let mut children = HashMap::<SessionId, Vec<&PickerRow>>::new();
        let mut stack = Vec::new();
        for (row, _, section) in rows {
            if let Some(parent) = row.session.parent_id.filter(|id| ids.contains(id)) {
                children.entry(parent).or_default().push(row);
            } else {
                stack.push((row, section));
            }
        }
        stack.reverse();
        while let Some((row, section)) = stack.pop() {
            flat.push(row, section);
            if !self.picker_collapsed.contains(&row.session.id)
                && let Some(branch) = children.remove(&row.session.id)
            {
                // A thread belongs to its root's section, even when its
                // children run in other worktrees or have finished.
                stack.extend(branch.into_iter().rev().map(|child| (child, section)));
            }
        }
        flat
    }
}

fn coordinated_roots_in(rows: &[PickerRow], cwd: &Path) -> HashSet<SessionId> {
    rows.iter()
        .filter(|row| in_coordinated_family(row) && Path::new(&row.session.cwd) == cwd)
        .map(|row| row.session.root_id)
        .collect()
}

fn in_coordinated_family(row: &PickerRow) -> bool {
    row.coordination.agent.is_some() || row.coordination.child_count > 0
}

fn in_scope(row: &PickerRow, cwd: &Path, coordinated_roots: &HashSet<SessionId>) -> bool {
    Path::new(&row.session.cwd) == cwd
        || (in_coordinated_family(row) && coordinated_roots.contains(&row.session.root_id))
}

enum Search {
    Regex(Regex),
    Terms(Vec<(bool, String)>),
}

impl Search {
    fn parse(query: &str) -> Option<Self> {
        if let Some(pattern) = query.strip_prefix("re:") {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return None;
            }
            return RegexBuilder::new(pattern)
                .case_insensitive(true)
                .size_limit(256 * 1024)
                .build()
                .ok()
                .map(Self::Regex);
        }
        let mut pieces = query.split('"').peekable();
        let mut terms = Vec::new();
        let mut quoted = false;
        while let Some(piece) = pieces.next() {
            if quoted && pieces.peek().is_some() {
                let phrase = normalize(piece);
                if !phrase.is_empty() {
                    terms.push((true, phrase));
                }
            } else {
                terms.extend(
                    piece
                        .split_whitespace()
                        .map(|word| (false, word.to_lowercase())),
                );
            }
            quoted = !quoted;
        }
        Some(Self::Terms(terms))
    }

    fn score(&self, row: &PickerRow) -> Option<usize> {
        if matches!(self, Self::Terms(terms) if terms.is_empty()) {
            return Some(0);
        }
        let id = row.session.id.to_string();
        let name = &row.session.name;
        let objective = row.goal.as_ref().map_or("", |goal| &goal.objective);
        let agent_objective = row
            .coordination
            .agent
            .as_ref()
            .map_or("", |agent| agent.objective.as_str());
        let other = [
            row.session.cwd.as_str(),
            row.first_prompt.as_deref().unwrap_or(""),
            id.as_str(),
            objective,
            agent_objective,
        ];
        match self {
            Self::Regex(regex) => {
                if regex.is_match(name) {
                    Some(0)
                } else {
                    other
                        .iter()
                        .any(|field| regex.is_match(field))
                        .then_some(100)
                }
            }
            Self::Terms(terms) => {
                let name = normalize(name);
                let other = other.map(normalize);
                let mut score = 0;
                for (phrase, term) in terms {
                    score += if let Some(index) = name.find(term) {
                        index.min(99)
                    } else if other.iter().any(|field| field.contains(term)) {
                        100
                    } else if !phrase
                        && [name.as_str(), &other[0]]
                            .into_iter()
                            .any(|field| is_subsequence(term, field))
                    {
                        200
                    } else {
                        return None;
                    };
                }
                Some(score)
            }
        }
    }
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle
        .chars()
        .all(|ch| chars.by_ref().any(|candidate| ch == candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::drawn_screen;
    use quip_types::{
        AgentCard, AgentState, BranchId, GoalCard, GoalStatusKind, Session, SessionCard,
        SessionShellActivity,
    };

    fn row(id: SessionId, parent: Option<SessionId>, cwd: &str) -> PickerRow {
        PickerRow {
            ephemeral: false,
            shell: None,
            session: Session {
                id,
                root_id: parent.unwrap_or(id),
                parent_id: parent,
                copied_from: None,
                cwd: cwd.into(),
                name: String::new(),
                environment: None,
                active_branch: BranchId::new(),
                metadata_revision: 1,
                created_at: 1,
                updated_at: 1,
                archived: false,
                binding: None,
            },
            run: None,
            goal: None,
            first_prompt: None,
            message_count: 0,
            coordination: Default::default(),
        }
    }

    fn named(name: &str, cwd: &str) -> PickerRow {
        let mut entry = row(SessionId::new(), None, cwd);
        entry.session.name = name.into();
        entry
    }

    #[test]
    fn standalone_sections_keep_local_first_and_headers_out_of_navigation() {
        let mut local = named("Local task", "/home");
        local.shell = Some(SessionShellActivity::Running);
        let mut remote = named("Remote task", "/away");
        let active = remote.session.id;
        remote.goal = Some(GoalCard {
            id: None,
            objective: "Remote task".into(),
            status: GoalStatusKind::Waiting,
            blocked_on: None,
        });
        let mut paused = named("Paused task", "/away");
        paused.goal = Some(GoalCard {
            id: None,
            objective: "Paused task".into(),
            status: GoalStatusKind::Paused,
            blocked_on: None,
        });
        let mut app = App {
            launch_cwd: "/home".into(),
            ..Default::default()
        };
        app.update(super::super::Update::Picker(vec![paused, remote, local]));
        let screen = drawn_screen(&mut app, 90, 24);
        let lines: Vec<_> = screen.lines().map(str::trim).collect();
        for (name, heading) in [
            ("Local task", "Current Folder"),
            ("Remote task", "Active"),
            ("Paused task", "All"),
        ] {
            assert_eq!(screen.matches(name).count(), 1, "{screen}");
            let index = lines.iter().position(|line| line.contains(name)).unwrap();
            assert_eq!(lines[index - 1], heading, "{screen}");
        }
        let (actions, mut commands) = mpsc::channel(1);
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.picker_key(press(KeyCode::Down), &actions);
        assert_eq!(app.selected, 1);
        app.picker_key(press(KeyCode::Enter), &actions);
        assert!(matches!(commands.try_recv(), Ok(Action::Attach(id)) if id == active));
    }

    #[test]
    fn standalone_resume_lists_only_roots_and_keeps_live_agent_activity_on_the_parent() {
        let owner = named("Parent", "/away");
        let root = owner.session.id;
        let mut closed = row(SessionId::new(), Some(root), "/worktree");
        closed.session.name = "Old assignment".into();
        let child = closed.session.id;
        let agent = |state| AgentCard {
            objective: "Check".into(),
            state,
            model: "fixture".into(),
            updated_at: 2,
        };
        closed.coordination.agent = Some(agent(AgentState::Complete));
        closed.shell = Some(SessionShellActivity::Running);
        closed.coordination.background.running_job = true;
        let mut live = row(SessionId::new(), Some(root), "/worktree");
        live.session.name = "Live assignment".into();
        live.coordination.agent = Some(agent(AgentState::Running));
        let mut nested = row(SessionId::new(), Some(child), "/worktree");
        nested.session.root_id = root;
        nested.session.name = "Nested assignment".into();
        nested.coordination.agent = Some(agent(AgentState::Complete));
        let mut rows = vec![owner, closed, live, nested];
        PickerRow::refresh_cards(&mut rows, HashMap::new());
        let mut app = App {
            launch_cwd: "/home".into(),
            ..Default::default()
        };
        app.update(super::super::Update::Picker(rows));
        let listing = app.picker_rows();
        assert_eq!(listing.items.len(), 1);
        assert_eq!(listing.items[0].session.id, root);
        assert_eq!(listing.sections, [(0, Section::Active)]);
        let screen = drawn_screen(&mut app, 120, 24);
        assert!(screen.contains("Parent"), "{screen}");
        assert!(!screen.contains("assignment"), "{screen}");
        assert!(!screen.contains("collapse/expand"), "{screen}");
        for sort in [PickerSort::Threaded, PickerSort::Recent, PickerSort::Fuzzy] {
            app.picker_sort = sort;
            app.editor.set_text("assignment").unwrap();
            assert!(app.filtered_rows().is_empty());
            app.editor.clear();
            assert_eq!(app.filtered_rows().len(), 1);
        }
        app.launch_cwd = "/worktree".into();
        let listing = app.picker_rows();
        assert_eq!(listing.items.len(), 1);
        assert_eq!(listing.sections, [(0, Section::Current)]);
        let (actions, mut commands) = mpsc::channel(1);
        for code in [KeyCode::Tab, KeyCode::Right, KeyCode::Down, KeyCode::Enter] {
            app.picker_key(KeyEvent::new(code, KeyModifiers::NONE), &actions);
        }
        assert!(matches!(commands.try_recv(), Ok(Action::Attach(id)) if id == root));
    }

    #[test]
    fn scrolling_a_short_picker_repeats_the_current_heading_and_keeps_the_cursor() {
        let mut app = App {
            launch_cwd: "/home".into(),
            ..Default::default()
        };
        let entries = (0..24)
            .map(|index| {
                let mut item = named(&format!("Task{index:02}"), "/away");
                item.session.updated_at = 100 - index;
                item.shell = Some(SessionShellActivity::Running);
                item
            })
            .collect();
        app.update(super::super::Update::Picker(entries));
        app.editor.set_text("Task").unwrap();
        let (actions, _) = mpsc::channel(1);
        app.picker_key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            &actions,
        );
        assert_eq!(app.selected, 10);
        for height in [4, 6, 8, 13, 19, 20, 24, 40] {
            let screen = drawn_screen(&mut app, 34, height);
            assert!(
                screen.lines().any(|line| line.trim() == "Active"),
                "{screen}"
            );
            assert!(screen.contains("› Task10"), "{screen}");
            assert!(screen.contains("> Task"), "{screen}");
            let lines = app.inline_document(34, height);
            assert!(lines.len() < usize::from(height), "{screen}");
        }
    }

    #[test]
    fn background_jobs_and_timers_move_in_and_out_of_active_without_a_run() {
        let mut app = App {
            launch_cwd: "/home".into(),
            ..Default::default()
        };
        let mut local = named("Here", "/home");
        local.coordination.background.standalone_timer = true;
        let job = named("Build", "/away");
        let timer = named("Reminder", "/away");
        let (build, remind) = (job.session.id, timer.session.id);
        app.update(super::super::Update::Picker(vec![local, timer, job]));
        let cards = |active| {
            [remind, build]
                .into_iter()
                .map(|id| SessionCardEntry {
                    session_id: id,
                    card: SessionCard {
                        active_run: None,
                        first_prompt: None,
                        message_count: 1,
                        shell: None,
                        background: quip_types::SessionBackground {
                            running_job: active && id == build,
                            standalone_timer: active && id == remind,
                        },
                        goal: None,
                        agent: None,
                        mail: None,
                    },
                })
                .collect()
        };
        assert!(app.refresh_picker_cards(cards(true)));
        let listing = app.picker_rows();
        assert_eq!(
            listing.sections,
            [(0, Section::Current), (1, Section::Active)]
        );
        assert_eq!(listing.items[1].session.id, build);
        assert_eq!(listing.items[2].session.id, remind);
        let screen = drawn_screen(&mut app, 80, 24);
        for (name, label) in [
            ("Here", "timer"),
            ("Build", "background job"),
            ("Reminder", "timer"),
        ] {
            assert!(
                screen
                    .lines()
                    .any(|line| line.contains(name) && line.contains(label)),
                "{screen}"
            );
        }
        assert!(!app.refresh_picker_cards(cards(true)));
        assert!(app.refresh_picker_cards(cards(false)));
        assert_eq!(
            app.picker_rows().sections,
            [(0, Section::Current), (1, Section::Remaining)]
        );
    }

    #[test]
    fn ordinary_activity_moves_a_row_between_sections_without_losing_selection() {
        let mut app = App {
            launch_cwd: "/home".into(),
            ..Default::default()
        };
        let mut first = named("Task one", "/away");
        first.session.updated_at = 10;
        let second = named("Task two", "/away");
        let id = second.session.id;
        app.update(super::super::Update::Picker(vec![first, second]));
        app.editor.set_text("Task").unwrap();
        app.selected = 1;
        let change = |shell| SessionCardEntry {
            session_id: id,
            card: SessionCard {
                active_run: None,
                first_prompt: None,
                message_count: 1,
                shell: Some(shell),
                background: Default::default(),
                goal: None,
                agent: None,
                mail: None,
            },
        };
        assert!(app.refresh_picker_cards(vec![change(SessionShellActivity::Running)]));
        assert_eq!(app.selected, 0);
        assert_eq!(
            app.picker_rows().sections,
            [(0, Section::Active), (1, Section::Remaining)]
        );
        assert!(!app.refresh_picker_cards(vec![change(SessionShellActivity::Running)]));
        assert!(app.refresh_picker_cards(vec![change(SessionShellActivity::Finished)]));
        assert_eq!(app.selected, 1);
        assert_eq!(app.filtered_rows()[app.selected].session.id, id);
        assert_eq!(app.editor.text(), "Task");
        assert_eq!(app.picker_rows().sections, [(0, Section::Remaining)]);
    }

    #[test]
    fn finishing_in_an_open_picker_preserves_the_query_selection_and_expansion() {
        let parent = SessionId::new();
        let child = SessionId::new();
        let other = SessionId::new();
        let mut owner = row(parent, None, "/project");
        owner.coordination.child_count = 1;
        owner.coordination.active_descendants = 1;
        let mut working = row(child, Some(parent), "/project");
        let mut other_row = row(other, None, "/project");
        other_row.session.name = "Review notes".into();
        other_row.session.updated_at = 10;
        let info = AgentCard {
            objective: "Review source".into(),
            state: AgentState::Running,
            model: "fixture".into(),
            updated_at: 2,
        };
        working.coordination.agent = Some(info.clone());
        working.message_count = 1;
        let mut app = App {
            session: Some(owner.session.clone()),
            launch_cwd: "/project".into(),
            ..Default::default()
        };
        app.update(super::super::Update::Picker(vec![
            owner, working, other_row,
        ]));
        app.editor.set_text("Review").unwrap();
        assert_eq!(app.filtered_rows()[app.selected].session.id, child);
        let card = |state| SessionCardEntry {
            session_id: child,
            card: quip_types::SessionCard {
                active_run: None,
                first_prompt: None,
                message_count: 1,
                shell: None,
                background: Default::default(),
                goal: None,
                agent: Some(AgentCard {
                    state,
                    ..info.clone()
                }),
                mail: None,
            },
        };
        assert!(!app.refresh_picker_cards(vec![card(AgentState::Running)]));
        assert!(app.refresh_picker_cards(vec![card(AgentState::Paused)]));
        assert!(app.refresh_picker_cards(vec![card(AgentState::Complete)]));
        assert_eq!(app.editor.text(), "Review");
        assert_eq!(app.selected, 1);
        assert_eq!(app.filtered_rows()[app.selected].session.id, child);
        app.editor.clear();
        assert!(!app.picker_collapsed.contains(&parent));
        let rows = app.filtered_rows();
        assert_eq!(rows.len(), 3);
        let family = &rows
            .iter()
            .find(|r| r.session.id == parent)
            .unwrap()
            .coordination;
        assert_eq!(family.agent_counts(), "Agent history (1)");
        assert!(family.history_only());
    }

    #[test]
    fn standalone_resume_lists_idle_chats_across_projects_and_tab_toggles_scope() {
        let local = SessionId::new();
        let other = SessionId::new();
        let mut app = App {
            launch_cwd: "/project".into(),
            ..Default::default()
        };
        let rows = || vec![row(local, None, "/project"), row(other, None, "/elsewhere")];
        app.update(super::super::Update::Picker(rows()));
        assert_eq!(app.filtered_rows().len(), 2);
        let (actions, _) = mpsc::channel(1);
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        app.picker_key(tab, &actions);
        assert_eq!(app.filtered_rows().len(), 1);
        assert_eq!(app.filtered_rows()[0].session.id, local);
        app.picker_key(tab, &actions);
        assert_eq!(app.filtered_rows().len(), 2);

        app.session = Some(row(local, None, "/project").session);
        app.update(super::super::Update::Picker(rows()));
        assert_eq!(app.filtered_rows().len(), 1);
        assert_eq!(app.filtered_rows()[0].session.id, local);
    }

    #[test]
    fn closed_agent_history_starts_folded_but_can_be_found_opened_and_reassigned() {
        let parent_id = SessionId::new();
        let child_id = SessionId::new();
        let rows = |state: AgentState| {
            let mut parent = row(parent_id, None, "/project");
            parent.coordination.child_count = 1;
            if state.is_terminal() {
                parent.coordination.closed_descendants = 1;
            } else {
                parent.coordination.active_descendants = 1;
            }
            let mut child = row(child_id, Some(parent_id), "/private/worktree");
            child.coordination.agent = Some(AgentCard {
                objective: "Audit the parser".into(),
                state,
                model: "fixture".into(),
                updated_at: 3,
            });
            super::super::Update::Picker(vec![parent, child])
        };
        let mut app = App {
            session: Some(row(parent_id, None, "/project").session),
            launch_cwd: "/project".into(),
            ..Default::default()
        };
        let (actions, mut commands) = mpsc::channel(1);
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        for state in [
            AgentState::Complete,
            AgentState::Failed,
            AgentState::Cancelled,
        ] {
            app.update(rows(state));
            assert_eq!(app.filtered_rows().len(), 1);
            app.editor.set_text("Audit the parser").unwrap();
            assert_eq!(app.filtered_rows()[0].session.id, child_id);
            app.editor.clear();
            assert_eq!(app.filtered_rows().len(), 1);
            app.picker_key(press(KeyCode::Right), &actions);
            assert_eq!(app.filtered_rows().len(), 2);
            app.picker_key(press(KeyCode::Right), &actions);
            app.picker_key(press(KeyCode::Enter), &actions);
            assert!(matches!(commands.try_recv(), Ok(Action::Attach(id)) if id == child_id));
        }
        app.update(rows(AgentState::Complete));
        assert_eq!(app.filtered_rows().len(), 1);
        app.update(rows(AgentState::Pending));
        assert_eq!(app.filtered_rows().len(), 2);
    }

    #[test]
    fn a_waiting_worktree_is_in_its_project_and_searchable_after_collapse() {
        let parent_id = SessionId::new();
        let child_id = SessionId::new();
        let mut parent = row(parent_id, None, "/project");
        parent.session.name = "Project chat".into();
        parent.coordination.child_count = 1;
        parent.coordination.active_descendants = 1;
        let mut child = row(child_id, Some(parent_id), "/private/worktree");
        child.coordination.agent = Some(AgentCard {
            objective: "Check the λ decoder".into(),
            state: AgentState::Waiting,
            model: "fixture".into(),
            updated_at: 3,
        });
        let mut app = App {
            session: Some(parent.session.clone()),
            launch_cwd: "/project".into(),
            ..Default::default()
        };
        app.update(super::super::Update::Picker(vec![parent, child]));

        let (actions, mut commands) = mpsc::channel(1);
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(!app.picker_all);
        assert_eq!(app.filtered_rows().len(), 2);
        assert_eq!(app.filtered_rows()[1].session.id, child_id);

        app.picker_key(press(KeyCode::Left), &actions);
        assert_eq!(app.filtered_rows().len(), 1);
        app.editor.set_text("λ decoder").unwrap();
        assert_eq!(app.filtered_rows()[0].session.id, child_id);
        app.editor.clear();

        app.picker_key(press(KeyCode::Right), &actions);
        assert_eq!(app.filtered_rows().len(), 2);
        app.picker_key(press(KeyCode::Right), &actions);
        assert_eq!(app.filtered_rows()[app.selected].session.id, child_id);
        app.picker_key(press(KeyCode::Enter), &actions);
        assert!(matches!(commands.try_recv(), Ok(Action::Attach(id)) if id == child_id));
        assert!(commands.try_recv().is_err());

        app.launch_cwd = "/unrelated".into();
        assert!(app.filtered_rows().is_empty());
        app.launch_cwd = "/private/worktree".into();
        assert_eq!(app.filtered_rows().len(), 2);
    }
}
