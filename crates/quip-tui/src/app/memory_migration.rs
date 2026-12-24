//! Optional upgrade for a saved parent chat. Discovering an offer, opening
//! it and leaving it for later are all local to this client.
use super::{
    App, Keymap,
    dialog::{self, SelectItem, SelectList},
};
use crate::{
    keymap::Action::*,
    network::Action,
    palette::role,
    transcript::{safe_text, text_rows},
};
use crossterm::event::{KeyEvent, KeyEventKind};
use quip_types::{AgentId, SessionId};
use ratatui::text::Line;
use std::collections::HashSet;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Migration {
    pub(super) review: Option<Review>,
    pub(super) pending: Option<SessionId>,
    // A resource read started before the decision can still arrive later.
    pub(super) decided: HashSet<SessionId>,
}

pub(super) struct Review {
    session_id: SessionId,
    prompt: String,
    choices: SelectList,
    offset: usize,
    page: usize,
    max_offset: usize,
}

impl Review {
    pub(super) fn scroll(&mut self, rows: isize) -> bool {
        let previous = self.offset;
        self.offset = self.offset.saturating_add_signed(rows).min(self.max_offset);
        previous != self.offset
    }

    pub(super) fn rows(&mut self, width: u16, height: u16, keys: &Keymap) -> Vec<Line<'static>> {
        let rule = || Line::styled("─".repeat(usize::from(width)), role("border"));
        let mut rows = vec![rule()];
        rows.extend(text_rows(
            "Quip upgrade · A side agent will review this chat and update its MEMORY.md in Quip storage.",
            width,
            role("accent"),
        ));
        let prompt = text_rows(&self.prompt, width, role("text"));
        let choices = self.choices.render_within(width, 3).0;
        // Keep the choices and their boundaries fixed while paging the prompt.
        // The prompt heading doubles as a divider on small screens.
        let fixed = rows.len() + choices.len() + 4;
        self.page = usize::from(height).saturating_sub(fixed);
        if self.page == 0 || width < 16 {
            self.page = 0;
            self.choices.set_selected_index(0);
            return text_rows(
                "Enlarge the terminal to review this upgrade or cancel.",
                width,
                role("warning"),
            );
        }
        self.max_offset = prompt.len().saturating_sub(self.page);
        self.offset = self.offset.min(self.max_offset);
        let heading = if self.max_offset > 0 {
            let up = keys.text(TuiSelectPageUp);
            let down = keys.text(TuiSelectPageDown);
            let end = self.offset + self.page;
            let range = format!("{}–{end}/{}", self.offset + 1, prompt.len());
            let hint = format!("{range} · {up}/{down} scroll");
            if hint.width() + 5 <= usize::from(width) {
                hint
            } else {
                range
            }
        } else {
            "Agent prompt".into()
        };
        let heading = format!("── {heading} ");
        let tail = "─".repeat(usize::from(width).saturating_sub(heading.width()));
        rows.push(Line::styled(heading + &tail, role("muted")));
        rows.extend(prompt.into_iter().skip(self.offset).take(self.page));
        rows.push(rule());
        rows.extend(choices);
        rows.push(Line::from(dialog::selector_hints(keys, "choose")));
        rows.push(rule());
        rows
    }
}

impl App {
    pub(super) fn migration_available(&self) -> bool {
        self.session.as_ref().is_some_and(|session| {
            !self.ephemeral
                && session.parent_id.is_none()
                && self.migration.pending != Some(session.id)
                && !self.migration.decided.contains(&session.id)
                && self
                    .resources
                    .memory_migration
                    .as_ref()
                    .is_some_and(|p| !p.trim().is_empty())
        })
    }

    pub(super) fn migration_label(&self, width: usize) -> Option<String> {
        if !self.migration_available() || !self.can_open_delayed_dialog() {
            return None;
        }
        let hint = match self.keymap.display(AppMemoryMigration) {
            "" if self.fullscreen => "Click",
            "" => return None,
            key => key,
        };
        let label = format!("New Quip upgrade migration available · {hint} to view");
        Some(if label.width() <= width {
            label
        } else {
            format!("{hint} to view · Memory migration")
        })
    }

    pub(super) fn open_migration(&mut self) {
        if !self.migration_available() || !self.can_open_delayed_dialog() {
            return;
        }
        if self.pending || self.migration.pending.is_some() || self.restoring_inputs {
            self.status = "Wait for the current command before reviewing this upgrade.".into();
            return;
        }
        if [TuiSelectCancel, AppInterrupt, AppClear]
            .into_iter()
            .all(|key| self.keymap.keys(key).is_empty())
        {
            self.status = "Bind a cancel key before opening the upgrade.".into();
            return;
        }
        // Refuse a prompt that the terminal would shorten or sanitize.
        let (Some(session), Some(prompt)) = (&self.session, &self.resources.memory_migration)
        else {
            return;
        };
        if safe_text(prompt) != *prompt {
            self.status =
                "Quip cannot display the complete migration prompt. No decision sent.".into();
            return;
        }
        self.migration.review = Some(Review {
            session_id: session.id,
            prompt: prompt.clone(),
            choices: SelectList::menu(vec![
                SelectItem::new("later", "Later", "Keep this offer"),
                SelectItem::new("run", "Run", "Start the side agent now"),
                SelectItem::new("skip", "Skip", "Dismiss this upgrade for this chat"),
            ])
            .with_columns(dialog::Columns::SLASH),
            offset: 0,
            page: 0,
            max_offset: 0,
        });
        self.focus = None;
        self.agent_panel.focus = None;
        self.reset_selection();
    }

    pub(super) fn migration_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let Some(mut review) = self.migration.review.take() else {
            return false;
        };
        match self.keymap.selection_with_letters(&key) {
            Some(TuiSelectPageUp) => {
                review.scroll(-(review.page as isize));
            }
            Some(TuiSelectPageDown) => {
                review.scroll(review.page as isize);
            }
            Some(TuiSelectCancel) => return true,
            None if self.keymap.matches(AppClear, &key)
                || self.keymap.matches(AppInterrupt, &key) =>
            {
                return true;
            }
            _ if review.page == 0 || self.terminal_unfocused => {}
            Some(direction @ (TuiSelectUp | TuiSelectDown)) => {
                review.choices.wheel(direction == TuiSelectDown);
            }
            Some(TuiSelectConfirm) if key.kind == KeyEventKind::Press => {
                match review.choices.selected_index() {
                    1 => self.decide_migration(review, true, actions),
                    2 => self.decide_migration(review, false, actions),
                    _ => {}
                }
                return true;
            }
            _ => {}
        }
        self.migration.review = Some(review);
        true
    }

    fn decide_migration(&mut self, review: Review, run: bool, actions: &mpsc::Sender<Action>) {
        let Review {
            session_id, prompt, ..
        } = review;
        if self.pending
            || self.switching
            || self.migration.pending.is_some()
            || !self.migration_available()
            || self.session.as_ref().is_none_or(|s| s.id != session_id)
            || self.resources.memory_migration.as_ref() != Some(&prompt)
        {
            self.status =
                "The chat or upgrade changed. Review the current offer before choosing.".into();
            return;
        }
        if self.send(
            actions,
            Action::DecideMemoryMigration {
                session_id,
                prompt,
                run,
            },
        ) {
            self.migration.pending = Some(session_id);
            self.status = if run {
                "Starting memory migration…"
            } else {
                "Skipping memory migration…"
            }
            .into();
        }
    }

    pub(super) fn migration_answered(
        &mut self,
        session_id: SessionId,
        result: Result<Option<AgentId>, String>,
    ) {
        if self.migration.pending != Some(session_id) {
            return;
        }
        self.migration.pending = None;
        if result.is_ok() {
            self.migration.decided.insert(session_id);
        }
        if self.session.as_ref().is_none_or(|s| s.id != session_id) {
            return;
        }
        self.status = match result {
            Ok(Some(_)) => "Memory migration started. Follow the side agent in /agents.".into(),
            Ok(None) => "Memory migration skipped for this chat.".into(),
            Err(message) => message,
        };
    }
}
