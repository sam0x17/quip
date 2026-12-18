//! `/delete` and the resume picker's Ctrl+D share one rule: deletion archives
//! a chat, and only an unmodified `y` confirms. Every other key cancels.

use super::{Action, App, render::truncate};
use crate::{keymap::Action::AppInterrupt, palette::role, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{RunState, Session};
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

pub(super) const DELEGATED: &str = "This is a delegated agent chat. Delete its root chat instead.";
/// The picker cannot stop work (Esc leaves it), so its refusals say where to go.
pub(super) const PICKER_WORKING: &str =
    "This chat is still working. Open it and stop the work, then delete it.";
pub(super) const DELEGATED_WORKING: &str = "A delegated agent in this chat is still working. Wait for it or stop it, then delete the chat.";
pub(super) const CANCELLED: &str = "Delete cancelled.";
const ACTIVE: &str = "Cannot delete the currently active session";

/// Columns of a first prompt that stand in for a missing chat name.
const PROMPT_LABEL: usize = 40;

/// A picker delete's outcome in the header's first hint row, shown once as
/// upstream shows it: a refusal in red for three seconds, a result for two.
pub(super) struct Flash {
    pub(super) text: String,
    pub(super) kind: FlashKind,
    /// The text may name an ephemeral chat, which the debug log leaves out.
    pub(super) ephemeral: bool,
    until: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FlashKind {
    Error,
    Done,
    /// A deletion in flight, shown until its result replaces it.
    Working,
    Cancelled,
}

impl Flash {
    pub(super) fn style(&self) -> Style {
        role(match self.kind {
            FlashKind::Error => "error",
            FlashKind::Done => "accent",
            FlashKind::Working | FlashKind::Cancelled => "muted",
        })
    }

    fn live(&self, now: Instant) -> bool {
        self.until.is_none_or(|until| now < until)
    }
}

/// Only `y` or `Y` with no modifier other than Shift confirms.
fn confirms(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('y' | 'Y'))
        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
}

impl App {
    /// The chat's name for confirmations and notices. An unnamed chat goes by
    /// its first prompt, as its picker row does.
    pub(super) fn chat_label(&self, session: &Session) -> String {
        let name = safe_text(session.name.trim());
        if !name.is_empty() {
            return name;
        }
        let attached = self
            .session
            .as_ref()
            .is_some_and(|current| current.id == session.id);
        let prompt = self
            .rows
            .iter()
            .find(|row| row.session.id == session.id)
            .and_then(|row| row.first_prompt.as_deref())
            .or_else(|| attached.then(|| self.transcript.first_prompt()).flatten())
            .map(|prompt| {
                safe_text(prompt)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|prompt| !prompt.is_empty());
        match prompt {
            Some(prompt) => truncate(&prompt, PROMPT_LABEL, "…"),
            None => "Untitled chat".into(),
        }
    }

    pub(super) fn open_delete_dialog(&mut self, argument: &str) -> bool {
        if !argument.is_empty() {
            self.status =
                "Usage: /delete (deletes the current chat after a y/N confirmation)".into();
            return false;
        }
        let Some(session) = self.session.clone() else {
            self.status = "Open a chat before deleting it.".into();
            return false;
        };
        let interrupt = if self.keymap.configured(AppInterrupt) {
            self.keymap.display(AppInterrupt)
        } else {
            "Esc"
        };
        let refusal = if self.is_working() {
            Some(if interrupt.is_empty() {
                "This chat is still working. Use /pause to stop it, then delete it.".into()
            } else {
                format!("This chat is still working. Press {interrupt} to stop it, then delete it.")
            })
        } else if self.running_shell().is_some() {
            Some(if interrupt.is_empty() {
                "A shell command in this chat is still running. Wait for it to finish, then delete the chat.".into()
            } else {
                format!(
                    "A shell command in this chat is still running. Wait for it or press {interrupt} to stop it, then delete the chat."
                )
            })
        } else if self.compaction.is_some() || self.branch_summary_working() {
            Some(if interrupt.is_empty() {
                "This chat is still summarizing. Wait for it to finish, then delete it.".into()
            } else {
                format!(
                    "This chat is still summarizing. Wait for it or press {interrupt} to stop it, then delete it."
                )
            })
        } else if self.extension_running.is_some() {
            Some(if interrupt.is_empty() {
                "An extension command in this chat is still running. Wait for it to finish, then delete the chat.".into()
            } else {
                format!(
                    "An extension command in this chat is still running. Press {interrupt} to cancel it, then delete the chat."
                )
            })
        } else if session.parent_id.is_some() {
            Some(DELEGATED.into())
        } else {
            None
        };
        if let Some(message) = refusal {
            self.status = message;
            return false;
        }
        self.input.menu.close();
        self.status.clear();
        self.delete_dialog = Some(session);
        true
    }

    pub(super) fn cancel_delete(&mut self) {
        self.delete_dialog = None;
        if self.picker_delete.take().is_some() {
            self.flash(CANCELLED, FlashKind::Cancelled);
        } else {
            self.status = CANCELLED.into();
        }
    }

    /// Show a picker delete's outcome in the header.
    pub(super) fn flash(&mut self, text: impl Into<String>, kind: FlashKind) {
        self.flash_naming(text, kind, false);
    }

    /// [`Self::flash`] for text that names a chat, which the debug log leaves out while it shows
    /// if the chat was ephemeral.
    pub(super) fn flash_naming(
        &mut self,
        text: impl Into<String>,
        kind: FlashKind,
        ephemeral: bool,
    ) {
        let lasts = match kind {
            FlashKind::Error => Some(Duration::from_secs(3)),
            FlashKind::Done | FlashKind::Cancelled => Some(Duration::from_secs(2)),
            FlashKind::Working => None,
        };
        self.picker_flash = Some(Flash {
            text: text.into(),
            kind,
            ephemeral,
            until: lasts.map(|lasts| Instant::now() + lasts),
        });
    }

    /// The header's flash while it lasts and the picker shows.
    pub(super) fn live_flash(&self) -> Option<&Flash> {
        self.picker_flash
            .as_ref()
            .filter(|flash| self.screen == super::Screen::Picker && flash.live(Instant::now()))
    }

    /// Forget an expired flash. Returns true when the header must redraw.
    pub(super) fn poll_flash(&mut self) -> bool {
        let expired = self
            .picker_flash
            .as_ref()
            .is_some_and(|flash| !flash.live(Instant::now()));
        if expired {
            self.picker_flash = None;
        }
        expired
    }

    /// Keys while the `/delete` dialog is open. Returns true to detach.
    pub(super) fn delete_dialog_key(
        &mut self,
        key: KeyEvent,
        clear: bool,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        if clear && self.clear_dialog(actions) {
            return true;
        }
        if self.pending {
            return false;
        }
        if !confirms(&key)
            || self
                .keymap
                .matches(crate::keymap::Action::TuiSelectCancel, &key)
            || self.keymap.matches(crate::keymap::Action::AppClear, &key)
        {
            self.cancel_delete();
            return false;
        }
        let Some(target) = self.delete_dialog.clone() else {
            return false;
        };
        // Confirm the chat pinned when the dialog opened, at its current revision.
        let Some(session) = self
            .session
            .clone()
            .filter(|session| session.id == target.id)
        else {
            self.delete_dialog = None;
            self.status = "The attached chat changed, so nothing was deleted.".into();
            return false;
        };
        let ephemeral = self.ephemeral;
        if self.send(actions, Action::Delete { session, ephemeral }) {
            self.pending = true;
            self.status = "Deleting chat…".into();
        } else {
            self.delete_dialog = None;
        }
        false
    }

    /// Ctrl+D (or Ctrl+Backspace with an empty query) on a picker row.
    pub(super) fn start_picker_delete(&mut self) {
        let Some(row) = self.filtered_rows().get(self.selected).copied() else {
            return;
        };
        let session = row.session.clone();
        let ephemeral = row.ephemeral;
        let current = self
            .session
            .as_ref()
            .is_some_and(|current| current.id == session.id || current.root_id == session.id);
        let working = row.shell == Some(quip_types::SessionShellActivity::Running)
            || row
                .run
                .as_ref()
                .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting));
        let refusal = if current {
            ACTIVE
        } else if session.parent_id.is_some() {
            DELEGATED
        } else if working {
            PICKER_WORKING
        } else if row.coordination.active_descendants > 0 {
            DELEGATED_WORKING
        } else {
            self.picker_flash = None;
            self.picker_delete = Some((session, ephemeral));
            return;
        };
        self.flash(refusal, FlashKind::Error);
    }

    pub(super) fn picker_delete_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some((session, ephemeral)) = self.picker_delete.clone() else {
            return;
        };
        if !confirms(&key)
            || self
                .keymap
                .matches(crate::keymap::Action::TuiSelectCancel, &key)
            || self.keymap.matches(crate::keymap::Action::AppClear, &key)
        {
            self.cancel_delete();
            return;
        }
        if self.send(actions, Action::Delete { session, ephemeral }) {
            self.pending = true;
            self.flash("Deleting chat…", FlashKind::Working);
        } else {
            self.picker_delete = None;
        }
    }

    /// An ephemeral chat lives only in the daemon's memory: deleting it
    /// discards it, so its dialog must not promise a restore. The consequences
    /// wrap, and the restore command has a line of its own so that no width
    /// cuts the chat ID short.
    pub(super) fn delete_dialog_lines(
        &self,
        target: &Session,
        ephemeral: bool,
        width: u16,
    ) -> Vec<Line<'static>> {
        let muted = role("muted");
        let consequences = if ephemeral {
            vec![
                "This ephemeral chat exists only in memory.".to_owned(),
                "Deleting discards it now; it cannot be restored.".to_owned(),
            ]
        } else {
            vec![
                "Deleting archives the chat and cancels any paused work, timers and background jobs. Restore it later with:"
                    .to_owned(),
                format!("  quip session unarchive {}", target.id),
            ]
        };
        let mut lines = vec![
            Line::from(vec![
                Span::raw(" "),
                Span::styled("Delete this chat?", role("error")),
            ]),
            Line::raw(""),
            Line::from(vec![
                Span::styled(" Name  ", muted),
                Span::raw(self.chat_label(target)),
            ]),
            Line::from(vec![
                Span::styled(" ID    ", muted),
                Span::raw(target.id.to_string()),
            ]),
            Line::raw(""),
        ];
        for text in consequences {
            lines.extend(crate::transcript::text_rows(&text, width, muted));
        }
        lines.extend([
            Line::raw(""),
            Line::from(vec![
                Span::raw(" "),
                Span::styled("y", role("error")),
                Span::raw(" delete  "),
                Span::styled(
                    if self
                        .keymap
                        .configured(crate::keymap::Action::TuiSelectCancel)
                    {
                        "any other key"
                    } else {
                        "n, enter, esc"
                    },
                    muted,
                ),
                Span::raw(" cancel (default)"),
            ]),
        ]);
        lines
    }

    /// The picker's confirmation for the row awaiting deletion. Upstream shows its
    /// keys and no name; Quip names the chat, so only the name shortens to
    /// fit, and the keys keep their own row.
    pub(super) fn picker_delete_hint(
        &self,
        session: &Session,
        ephemeral: bool,
        width: usize,
    ) -> [Line<'static>; 2] {
        let (before, after) = if ephemeral {
            ("Discard ephemeral chat ", "? It cannot be restored.")
        } else {
            let background = self
                .rows
                .iter()
                .find(|row| row.session.id == session.id)
                .map(|row| row.coordination.background)
                .unwrap_or_default();
            let question = match (background.running_job, background.standalone_timer) {
                (true, true) => "Stop jobs, cancel timer and delete chat ",
                (true, false) => "Stop background jobs and delete chat ",
                (false, true) => "Cancel timer and delete chat ",
                (false, false) => "Delete chat ",
            };
            (question, "?")
        };
        let room = width.saturating_sub(before.width() + after.width());
        let label = truncate(&self.chat_label(session), room.max(1), "…");
        let question = truncate(&format!("{before}{label}{after}"), width, "…");
        let (key, text) = (role("dim"), role("muted"));
        [
            Line::styled(question, role("error")),
            Line::from(vec![
                Span::styled("y", key),
                Span::styled(" delete · ", text),
                Span::styled("any other key", key),
                Span::styled(" cancels", text),
            ]),
        ]
    }
}

#[cfg(test)]
mod tests;
