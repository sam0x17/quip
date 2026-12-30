//! The observer is saved with the parent chat, including over SSH.
//! Each dialog owns its request so cancelling or switching drops the reply.

use super::{Action, App, dialog, render::truncate};
use crate::{
    keymap::{Action::*, Keymap},
    palette::role,
    transcript::span_rows,
};
use crossterm::event::{KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use quip_types::{ObserverSettings, SessionId};
use ratatui::text::Line;
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
mod tests;

type Reply = oneshot::Receiver<Result<ObserverSettings, String>>;

pub(super) struct Dialog {
    session_id: SessionId,
    draft: Option<ObserverSettings>,
    reply: Option<Reply>,
    context: bool,
    pub(super) body_origin: i64,
    steps: u16,
    dragging: bool,
}

fn request(
    actions: &mpsc::Sender<Action>,
    session_id: SessionId,
    change: Option<ObserverSettings>,
) -> Result<Reply, String> {
    let (reply, result) = oneshot::channel();
    actions
        .try_send(Action::ObserverSettings {
            session_id,
            change,
            reply,
        })
        .map_err(|_| "Client queue is busy. Try /observer again shortly.".to_owned())?;
    Ok(result)
}

impl App {
    pub(super) fn observer_session(&mut self) -> Option<SessionId> {
        if !self.ephemeral
            && !self.anonymous.active()
            && !self.switching
            && self.agent.is_none()
            && let Some(session) = &self.session
            && session.parent_id.is_none()
            && !session.archived
        {
            return Some(session.id);
        }
        self.status = if self.fresh.id.is_some() {
            "Send a message to save this chat before using /observer."
        } else {
            "Use /observer in a saved parent chat."
        }
        .into();
        None
    }

    pub(super) fn open_observer(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let Some(session_id) = self.observer_session() else {
            return false;
        };
        if [TuiSelectCancel, AppClear, AppInterrupt]
            .into_iter()
            .all(|key| self.keymap.keys(key).is_empty())
        {
            self.status = "Bind a cancel key before opening /observer.".into();
            return false;
        }
        let reply = match request(actions, session_id, None) {
            Ok(reply) => reply,
            Err(message) => {
                self.status = message;
                return false;
            }
        };
        self.input.menu.close();
        self.status.clear();
        self.reset_selection();
        self.input.observer = Some(Dialog {
            session_id,
            draft: None,
            reply: Some(reply),
            context: false,
            body_origin: -3,
            steps: 0,
            dragging: false,
        });
        true
    }

    pub(super) fn poll_observer(&mut self) -> bool {
        let Some(dialog) = &mut self.input.observer else {
            return false;
        };
        if self.session.as_ref().map(|s| s.id) != Some(dialog.session_id) {
            self.input.observer = None;
            return true;
        }
        let Some(reply) = &mut dialog.reply else {
            return false;
        };
        let result = match reply.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Err("Connection closed.".to_owned()),
            Ok(result) => result,
        };
        self.status = match result {
            Ok(settings) if dialog.draft.is_none() => {
                dialog.reply = None;
                dialog.draft = Some(settings);
                return true;
            }
            Ok(settings) => format!(
                "Observer {} for this chat · {}% context.",
                enabled(settings.enabled),
                settings.context_percent
            ),
            Err(message) => {
                let detail = if crate::terminal::markers::marked(&message) {
                    "Error detail hidden.".to_owned()
                } else {
                    dialog::joined_lines(&message)
                };
                format!("Check /observer again. {detail}")
            }
        };
        self.input.observer = None;
        true
    }

    pub(super) fn observer_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(dialog) = &mut self.input.observer else {
            return;
        };
        dialog.dragging = false;
        let action = self.keymap.first_match(
            &[
                TuiSelectCancel,
                AppClear,
                AppInterrupt,
                TuiSelectConfirm,
                TuiSelectUp,
                TuiSelectDown,
                TuiInputTab,
                TuiEditorCursorLeft,
                TuiEditorCursorRight,
                TuiEditorCursorLineStart,
                TuiEditorCursorLineEnd,
            ],
            &key,
        );
        // Escape cancels an outstanding read or an edit, never a sent save.
        if dialog.pending() && dialog.draft.is_some() {
            return;
        }
        if matches!(action, Some(TuiSelectCancel | AppClear | AppInterrupt)) {
            self.input.observer = None;
            return;
        }
        let Some(draft) = &mut dialog.draft else {
            return;
        };
        match action {
            Some(TuiSelectConfirm) if key.kind == KeyEventKind::Press => {
                match request(actions, dialog.session_id, Some(*draft)) {
                    Ok(reply) => dialog.reply = Some(reply),
                    Err(message) => {
                        self.input.observer = None;
                        self.status = message;
                    }
                }
            }
            Some(TuiSelectUp | TuiSelectDown | TuiInputTab) => dialog.context = !dialog.context,
            Some(TuiEditorCursorLineStart) if dialog.context => draft.context_percent = 1,
            Some(TuiEditorCursorLineEnd) if dialog.context => draft.context_percent = 50,
            Some(TuiEditorCursorLeft | TuiEditorCursorRight) => {
                let right = action == Some(TuiEditorCursorRight);
                if dialog.context {
                    draft.context_percent = step(draft.context_percent, right);
                } else {
                    draft.enabled = right;
                }
            }
            _ => {}
        }
    }
}

fn enabled(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn step(value: u8, right: bool) -> u8 {
    if right {
        (value + 1).min(50)
    } else {
        (value - 1).max(1)
    }
}

// Two cells for the selection arrow, eight for the label and four for "10% ".
const LEFT: u16 = 14;

impl Dialog {
    pub(super) fn pending(&self) -> bool {
        self.reply.is_some()
    }

    pub(super) fn rows(&mut self, width: u16, height: u16, keys: &Keymap) -> Vec<Line<'static>> {
        let width_usize = usize::from(width);
        let title = if width >= 21 {
            " Observer · this chat"
        } else {
            " Observer"
        };
        let mut rows = vec![Line::styled(
            truncate(title, width_usize, ""),
            role("accent"),
        )];
        let Some(draft) = self.draft else {
            rows.push(Line::styled(
                truncate(" Loading…", width_usize, ""),
                role("muted"),
            ));
            return rows;
        };
        let row = |context, text: String| {
            let (mark, style) = if self.context == context {
                ("→ ", role("accent"))
            } else {
                ("  ", role("text"))
            };
            Line::styled(truncate(&format!("{mark}{text}"), width_usize, ""), style)
        };
        let toggle = if width >= 13 { "Enabled " } else { "" };
        rows.push(row(false, format!("{toggle}{}", enabled(draft.enabled))));
        let percent = draft.context_percent;
        let label = if width >= 13 { "Context " } else { "Ctx " };
        let mut budget = format!("{label}{percent:>2}%");
        self.steps = width.saturating_sub(LEFT + 1).min(49);
        if self.steps > 0 {
            let point = (u16::from(percent - 1) * self.steps + 24) / 49;
            budget.push(' ');
            budget.push_str(&"━".repeat(usize::from(point)));
            budget.push('●');
            budget.push_str(&"─".repeat(usize::from(self.steps - point)));
        }
        rows.push(row(true, budget));
        if self.pending() {
            rows.push(Line::styled(
                truncate(" Saving…", width_usize, ""),
                role("muted"),
            ));
            return rows;
        }
        let edit = if keys.configured(TuiEditorCursorLeft) || keys.configured(TuiEditorCursorRight)
        {
            [
                keys.text(TuiEditorCursorLeft),
                keys.text(TuiEditorCursorRight),
            ]
            .into_iter()
            .filter(|key| !key.is_empty())
            .collect::<Vec<_>>()
            .join("/")
        } else {
            "←→".to_owned()
        };
        let hints = dialog::hint_spans(
            &[
                dialog::Hint::new(keys.navigation(), "move"),
                dialog::Hint::new(edit, "edit"),
                dialog::Hint::new(keys.text(TuiSelectConfirm), "save"),
                dialog::Hint::new(keys.compact_cancel("esc"), "cancel"),
            ],
            "  ",
        );
        let available = usize::from(height).saturating_sub(rows.len());
        let hints = span_rows(&hints, width);
        let detail = if self.context {
            "Limit the observer to 1–50% of this chat's context window."
        } else {
            "Uses this chat's model to advise or interrupt the current turn."
        };
        if hints.len() < available && width_usize > detail.chars().count() {
            rows.push(Line::styled(format!(" {detail}"), role("muted")));
        }
        rows.extend(hints.into_iter().take(available));
        rows
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> bool {
        if self.pending() {
            return false;
        }
        let Some(draft) = &mut self.draft else {
            return false;
        };
        let row = i64::from(mouse.row) - self.body_origin;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.dragging = false;
                match row {
                    1 => {
                        self.context = false;
                        draft.enabled = !draft.enabled;
                    }
                    2 => {
                        self.context = true;
                        self.dragging =
                            self.steps > 0 && (LEFT..=LEFT + self.steps).contains(&mouse.column);
                    }
                    _ => return false,
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {}
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging = false;
                return false;
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if row == 2 => {
                self.context = true;
                draft.context_percent = step(
                    draft.context_percent,
                    mouse.kind == MouseEventKind::ScrollUp,
                );
                return true;
            }
            _ => return false,
        }
        if self.dragging && self.steps > 0 {
            let position = mouse.column.saturating_sub(LEFT).min(self.steps);
            draft.context_percent = 1 + ((position * 49 + self.steps / 2) / self.steps) as u8;
        }
        true
    }
}
