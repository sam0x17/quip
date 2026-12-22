//! Wake timers belong to the saved chat. They are independent of the
//! current turn, Esc/interrupt and the one-shot timer in agent_wait.

use super::{
    App, Screen,
    dialog::{self, ListKey, SelectItem, SelectList},
    render::truncate,
};
use crate::{
    keymap::{Action::*, order},
    network::{Action, Timer},
};
use crossterm::event::{KeyEvent, KeyEventKind};
use quip_types::{TimestampMs, ToolInvocationId, WakeTimer, models::human_duration};
use ratatui::text::Line;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
mod tests;

pub(super) struct WakePicker {
    selected: ToolInvocationId,
    /// Pin the exact schedule when the user opens the confirmation.
    confirmation: Option<dialog::Selector>,
}

fn next(timer: &WakeTimer, now: TimestampMs) -> String {
    let seconds = timer.next_at.saturating_sub(now).div_ceil(1000);
    if seconds == 0 {
        "due".into()
    } else {
        format!("in {}", human_duration(seconds))
    }
}

fn cadence(timer: &WakeTimer) -> String {
    let Some(seconds) = timer.every_seconds else {
        return "once".into();
    };
    let duration = if seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    };
    format!("every {duration}")
}

impl App {
    fn wake_timers(&self) -> &[WakeTimer] {
        self.mailbox
            .as_ref()
            .map_or(&[], |m| m.wake_timers.as_slice())
    }

    fn next_wake(&self) -> Option<&WakeTimer> {
        self.wake_timers().iter().min_by_key(|t| t.next_at)
    }

    /// Use the idle chat's existing one-second clock. A schedule alone
    /// neither animates the spinner nor polls at the working frame rate.
    pub(super) fn refresh_wake_clock(&self) -> bool {
        self.screen == Screen::Chat
            && !self.is_working()
            && !self.wake_timers().is_empty()
            && (!self.dialog_open() || self.input.wake_picker.is_some())
    }

    pub(super) fn wake_label(&self, width: usize) -> Option<String> {
        let timer = self.next_wake()?;
        let when = format!("Wake {}", next(timer, self.clock.now_ms()));
        let name = dialog::joined_lines(&timer.name);
        let count = self.wake_timers().len();
        let more = if count > 1 {
            format!(" · +{}", count - 1)
        } else {
            String::new()
        };
        let hint = " · /timers";
        let detail = format!(" · {name} · {}", cadence(timer));
        let room = width.saturating_sub(when.width() + more.width() + hint.width());
        let detail = if detail.width() <= room {
            detail
        } else if room >= 7 {
            format!(" · {}", truncate(&name, room - 3, "…"))
        } else {
            String::new()
        };
        let mut label = format!("{when}{detail}{more}");
        if label.width() + hint.width() <= width {
            label.push_str(hint);
        }
        Some(truncate(&label, width, "…"))
    }

    pub(super) fn timers_command(
        &mut self,
        argument: &str,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let mut words = argument.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (None | Some("list"), None, None) => {
                self.open_wake_picker();
                true
            }
            (Some("cancel"), Some(name), None) => {
                let Some(timer) = self.wake_timers().iter().find(|t| t.name == name) else {
                    self.status = "No active wake timer with that name. Check /timers.".into();
                    return false;
                };
                self.cancel_wake(timer.invocation, actions)
            }
            _ => {
                self.status = "Use /timers or /timers cancel <name>.".into();
                false
            }
        }
    }

    pub(super) fn open_wake_picker(&mut self) {
        if self.ephemeral || self.session.as_ref().is_none_or(|s| s.parent_id.is_some()) {
            self.status = "Wake timers are available in a saved parent chat.".into();
        } else if self.pending || self.switching || self.restoring_inputs {
            self.status = "Wait for the current command before opening /timers.".into();
        } else if self.mailbox.is_none() {
            self.status = "Wake timers are still loading. Try /timers again in a moment.".into();
        } else if let Some(timer) = self.next_wake() {
            // Never trap the composer when a custom keymap has unbound
            // every way out of a selector.
            if [TuiSelectCancel, AppClear, AppInterrupt]
                .into_iter()
                .all(|key| self.keymap.keys(key).is_empty())
            {
                let list = self.wake_choices(timer.invocation);
                self.status = list
                    .items()
                    .iter()
                    .map(SelectItem::display)
                    .collect::<Vec<_>>()
                    .join("\n");
                self.status
                    .push_str("\nUse /timers cancel <name> to cancel one.");
                return;
            }
            self.input.wake_picker = Some(WakePicker {
                selected: timer.invocation,
                confirmation: None,
            });
            self.status.clear();
            self.input.menu.close();
            self.focus = None;
            self.agent_panel.focus = None;
            self.reset_selection();
        } else {
            self.status = "No active wake timers in this chat.".into();
        }
    }

    fn cancel_wake(
        &mut self,
        invocation: ToolInvocationId,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        if self.pending
            || self.switching
            || self.ephemeral
            || session.parent_id.is_some()
            || !self
                .wake_timers()
                .iter()
                .any(|timer| timer.invocation == invocation)
        {
            self.status = "The chat or timer changed. Check /timers before cancelling.".into();
            return false;
        }
        let timer = Timer {
            session_id: session.id,
            invocation,
        };
        if !self.send(actions, Action::CancelWakeTimer(timer)) {
            return false;
        }
        self.pending = true;
        self.status = "Cancelling wake timer…".into();
        true
    }

    pub(super) fn wake_cancelled(&mut self, timer: Timer, cancelled: bool) {
        if self
            .session
            .as_ref()
            .is_none_or(|s| s.id != timer.session_id)
        {
            return;
        }
        self.pending = false;
        if let Some(mailbox) = &mut self.mailbox {
            mailbox
                .wake_timers
                .retain(|t| t.invocation != timer.invocation);
        }
        self.status = if cancelled {
            "Wake timer cancelled."
        } else {
            "That wake timer is no longer active. Check /timers."
        }
        .into();
    }

    /// Rebuild from the latest mailbox, following an invocation through
    /// reordering as recurring timers fire and move to their next deadline.
    fn wake_choices(&self, selected: ToolInvocationId) -> SelectList {
        let now = self.clock.now_ms();
        let rows = self
            .wake_timers()
            .iter()
            .map(|timer| {
                let label = format!("{} · {} · {}", timer.name, next(timer, now), cadence(timer));
                SelectItem::new(timer.invocation.to_string(), label, "")
            })
            .collect();
        let mut list = SelectList::new(rows, 6);
        list.select_value(&selected.to_string());
        list
    }

    pub(super) fn wake_picker_rows(
        &self,
        picker: &WakePicker,
        width: u16,
        rows: usize,
    ) -> Vec<Line<'static>> {
        if let Some(confirm) = &picker.confirmation {
            return confirm.render_with(width, &self.keymap);
        }
        let list = self.wake_choices(picker.selected);
        let mut frame = dialog::Frame::menu(
            "Wake timers",
            &list,
            "No active wake timers in this chat.",
            "review cancellation",
            "close",
            &self.keymap,
        );
        if let Some(timer) = self.wake_timers().get(list.selected_index()) {
            let prompt = dialog::joined_lines(&timer.prompt);
            let columns = usize::from(width.saturating_sub(2));
            frame
                .details
                .push(truncate(&format!("Prompt · {prompt}"), columns * 2, "…"));
            frame
                .footer
                .insert(0, dialog::Hint::new(self.keymap.navigation(), "choose"));
        }
        let rendered = frame.render_within(width, rows);
        // On a short terminal keep the selected schedule on screen even
        // when the frame decorations alone take more than the available rows.
        if rendered.len() > rows && !list.items().is_empty() {
            return list
                .render_within(width, rows)
                .0
                .into_iter()
                .take(rows.max(1))
                .collect();
        }
        rendered
    }

    pub(super) fn wake_picker_wheel(&mut self, down: bool) -> bool {
        let Some(picker) = self.input.wake_picker.as_ref() else {
            return false;
        };
        if picker.confirmation.is_some() {
            return false;
        }
        let mut list = self.wake_choices(picker.selected);
        if list.wheel(down) {
            let selected = self.wake_timers()[list.selected_index()].invocation;
            self.input.wake_picker = Some(WakePicker {
                selected,
                confirmation: None,
            });
            return true;
        }
        false
    }

    pub(super) fn wake_picker_key(
        &mut self,
        key: KeyEvent,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(mut picker) = self.input.wake_picker.take() else {
            return false;
        };
        if self.keymap.first_match(order::SELECT, &key).is_none()
            && (self.keymap.matches(AppClear, &key) || self.keymap.matches(AppInterrupt, &key))
        {
            return true;
        }
        if let Some(confirm) = &mut picker.confirmation {
            match confirm.key_with(key, &self.keymap) {
                dialog::SelectorKey::Cancel => return true,
                dialog::SelectorKey::Confirm if key.kind == KeyEventKind::Press => {
                    if confirm.selected_index() == 1 {
                        self.cancel_wake(picker.selected, actions);
                    }
                    return true;
                }
                _ => {}
            }
        } else {
            let mut list = self.wake_choices(picker.selected);
            let effect = list.key_with(key, &self.keymap);
            if effect == ListKey::Cancel {
                return true;
            }
            if let Some(timer) = self.wake_timers().get(list.selected_index()) {
                if effect == ListKey::Confirm && timer.invocation != picker.selected {
                    self.status = "The selected wake timer changed. Check /timers.".into();
                    return true;
                }
                picker.selected = timer.invocation;
                if effect == ListKey::Confirm && key.kind == KeyEventKind::Press {
                    picker.confirmation = Some(dialog::Selector::new(
                        format!("Cancel wake timer “{}”?", dialog::joined_lines(&timer.name)),
                        vec!["Keep timer".into(), "Cancel timer".into()],
                    ));
                }
            }
        }
        self.input.wake_picker = Some(picker);
        true
    }
}
