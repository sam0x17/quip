use super::{App, PickerSort, Screen};
use crate::network::{Action, PickerRow};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::SessionId;
use regex::{Regex, RegexBuilder};
use std::{cmp::Reverse, collections::HashMap, path::Path};
use tokio::sync::mpsc;

impl App {
    pub(super) fn picker_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.pending {
            return false;
        }
        if self.picker_rename.is_some() {
            match key.code {
                KeyCode::Esc => self.finish_picker_rename(),
                KeyCode::Enter => {
                    let name = self.editor.text().trim().to_owned();
                    if let Some((session, _)) = &self.picker_rename
                        && !name.is_empty()
                    {
                        self.pending = self.send(
                            actions,
                            Action::Rename {
                                session: session.clone(),
                                name,
                            },
                        );
                    }
                }
                _ => self.picker_edit(key),
            }
            return false;
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(session) = &self.session {
                    let draft = self.drafts.remove(&session.id).unwrap_or_default();
                    let _ = self.editor.set_text(&draft);
                    self.status.clear();
                    self.screen = Screen::Chat;
                } else {
                    return true;
                }
            }
            KeyCode::Tab => {
                self.picker_all = !self.picker_all;
                self.selected = 0;
            }
            KeyCode::Char('s') if control => {
                self.picker_sort = self.picker_sort.next();
                self.selected = 0;
            }
            KeyCode::Char('n') if control => {
                self.picker_named = !self.picker_named;
                self.selected = 0;
            }
            KeyCode::Char('p') if control => self.picker_paths = !self.picker_paths,
            KeyCode::Char('r') if control && self.session.is_some() => {
                if let Some(row) = self.filtered_rows().get(self.selected) {
                    let session = row.session.clone();
                    let query = self.editor.text().to_owned();
                    let _ = self.editor.set_text(&session.name);
                    self.picker_rename = Some((session, query));
                }
            }
            KeyCode::Char('d') if control => {
                self.status = "Session deletion is unavailable.".into();
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.move_picker_down(1),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(10),
            KeyCode::PageDown => self.move_picker_down(10),
            KeyCode::Enter => {
                if let Some(row) = self.filtered_rows().get(self.selected) {
                    self.send(actions, Action::Attach(row.session.id));
                }
            }
            _ if !alt => {
                let edit = matches!(key.code, KeyCode::Backspace | KeyCode::Delete)
                    || matches!(key.code, KeyCode::Char(_)) && !control;
                self.picker_edit(key);
                if edit {
                    self.selected = 0;
                    self.status.clear();
                }
            }
            _ => {}
        }
        false
    }

    fn picker_edit(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('a') if control => self.editor.home(),
            KeyCode::Char('e') if control => self.editor.end(),
            KeyCode::Char('u') if control => {
                self.editor.take();
            }
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Char(ch) if !control && !alt => self.insert(&ch.to_string()),
            _ => {}
        }
    }

    fn move_picker_down(&mut self, distance: usize) {
        self.selected =
            (self.selected + distance).min(self.filtered_rows().len().saturating_sub(1));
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
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .filter(|row| self.picker_all || Path::new(&row.session.cwd) == self.launch_cwd)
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
            (rank, score, Reverse(row.session.updated_at), row.session.id)
        });
        if self.picker_sort != PickerSort::Threaded || !query.trim().is_empty() {
            return rows.into_iter().map(|(row, _)| row).collect();
        }
        let ids: std::collections::HashSet<_> =
            rows.iter().map(|(row, _)| row.session.id).collect();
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
            if let Some(branch) = children.remove(&Some(row.session.id)) {
                stack.extend(branch.into_iter().rev());
            }
        }
        flat
    }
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
        let id = row.session.id.to_string();
        let name = &row.session.name;
        let objective = row.goal.as_ref().map_or("", |goal| &goal.objective);
        let other = [
            row.session.cwd.as_str(),
            row.first_prompt.as_deref().unwrap_or(""),
            id.as_str(),
            objective,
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
