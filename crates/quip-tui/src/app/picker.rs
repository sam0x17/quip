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

impl App {
    /// An activity update can reorder rows. Keep the chat under the
    /// cursor, the search, and the user's expansion choices.
    pub(super) fn refresh_picker_agents(&mut self, cards: Vec<SessionCardEntry>) -> bool {
        let updates = cards
            .into_iter()
            .map(|entry| (entry.session_id, entry.card))
            .collect::<HashMap<_, _>>();
        if updates.is_empty()
            || !self.rows.iter().any(|row| {
                updates
                    .get(&row.session.id)
                    .is_some_and(|card| card.agent != row.coordination.agent)
            })
        {
            return false;
        }
        let selected = self
            .filtered_rows()
            .get(self.selected)
            .map(|r| r.session.id);
        PickerRow::refresh_agents(&mut self.rows, updates);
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
                AppSuspend => false,
                AppSessionRename => self.session.is_some(),
                AppSessionDeleteNoninvasive => self.editor.is_empty(),
                _ => true,
            });
        match action {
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
            _ if self.picker_sort == PickerSort::Threaded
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
        let query = self
            .picker_rename
            .as_ref()
            .map_or(self.editor.text(), |(_, query)| query);
        let Some(search) = Search::parse(query.trim()) else {
            return Vec::new();
        };
        let scoped_roots = if self.picker_all {
            HashSet::new()
        } else {
            coordinated_roots_in(&self.rows, &self.launch_cwd)
        };
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .filter(|row| self.picker_all || in_scope(row, &self.launch_cwd, &scoped_roots))
            .filter(|row| !self.picker_named || !row.session.name.trim().is_empty())
            .filter_map(|row| search.score(row).map(|score| (row, score)))
            .collect();
        rows.sort_by_key(|(row, score)| {
            let rank = row.rank();
            let score = if self.picker_sort == PickerSort::Recent {
                0
            } else {
                *score
            };
            (rank, score, Reverse(row.last_activity()), row.session.id)
        });
        if self.picker_sort != PickerSort::Threaded || !query.trim().is_empty() {
            return rows.into_iter().map(|(row, _)| row).collect();
        }
        let ids: HashSet<_> = rows.iter().map(|(row, _)| row.session.id).collect();
        let mut children = HashMap::<Option<SessionId>, Vec<&PickerRow>>::new();
        for (row, _) in rows {
            let parent = row.session.parent_id.filter(|id| ids.contains(id));
            children.entry(parent).or_default().push(row);
        }
        let mut flat = Vec::with_capacity(ids.len());
        let mut stack: Vec<_> = children
            .remove(&None)
            .unwrap_or_default()
            .into_iter()
            .rev()
            .collect();
        while let Some(row) = stack.pop() {
            flat.push(row);
            if !self.picker_collapsed.contains(&row.session.id)
                && let Some(branch) = children.remove(&Some(row.session.id))
            {
                stack.extend(branch.into_iter().rev());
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
    use quip_types::{AgentCard, AgentState, BranchId, Session};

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
        let mut app = App::default();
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
                goal: None,
                agent: Some(AgentCard {
                    state,
                    ..info.clone()
                }),
                mail: None,
            },
        };
        assert!(!app.refresh_picker_agents(vec![card(AgentState::Running)]));
        assert!(app.refresh_picker_agents(vec![card(AgentState::Paused)]));
        assert!(app.refresh_picker_agents(vec![card(AgentState::Complete)]));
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
        let mut app = App::default();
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
