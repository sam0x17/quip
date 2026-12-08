//! Pi 1.8.0 keyboard actions and editor dispatch.

use super::{Action, App, Screen, completion::Menu};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Color, text::Line};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const DOUBLE_INTERRUPT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct Input {
    pub(super) menu: Menu,
    last_clear: Option<Instant>,
    jump_forward: Option<bool>,
    pub(super) picker_all: bool,
}

impl App {
    pub(super) fn completion_rows(
        &self,
        width: u16,
        accent: Color,
        muted: Color,
    ) -> Vec<Line<'static>> {
        self.input.menu.render(width, accent, muted)
    }

    pub(super) fn key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let modifiers = key.modifiers;
        let control = modifiers.contains(KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        let shift = modifiers.contains(KeyModifiers::SHIFT);
        let other =
            modifiers.intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META);
        if other {
            return false;
        }
        if self.switching && !matches!(key.code, KeyCode::Esc | KeyCode::Char('c' | 'd')) {
            self.status = "Opening chat; your draft is preserved.".into();
            return false;
        }
        if self.screen == Screen::Picker {
            return self.picker_key(key, actions);
        }
        if let Some(forward) = self.input.jump_forward.take() {
            if let KeyCode::Char(ch) = key.code
                && !control
                && !alt
            {
                self.editor.jump(ch, forward);
            }
            return false;
        }
        if control && !alt && key.code == KeyCode::Char('c') {
            let now = Instant::now();
            if self
                .input
                .last_clear
                .is_some_and(|last| now.duration_since(last) < DOUBLE_INTERRUPT)
            {
                return true;
            }
            self.input.last_clear = Some(now);
            self.input.menu.close();
            self.editor.clear();
            return false;
        }
        if control && !alt && key.code == KeyCode::Char('d') && self.editor.is_empty() {
            return true;
        }
        if self.input.menu.open() {
            match key.code {
                KeyCode::Esc => {
                    self.input.menu.close();
                    return false;
                }
                KeyCode::Up | KeyCode::Down if !control && !alt => {
                    self.input
                        .menu
                        .move_selection(key.code == KeyCode::Down, false);
                    return false;
                }
                KeyCode::PageUp | KeyCode::PageDown if !alt => {
                    self.input
                        .menu
                        .move_selection(key.code == KeyCode::PageDown, true);
                    return false;
                }
                KeyCode::Tab if !shift => {
                    self.complete_selection();
                    return false;
                }
                KeyCode::Enter if !shift && !control => {
                    if self.complete_selection() {
                        return self.submit(actions);
                    }
                    return false;
                }
                _ => {}
            }
        }
        let menu_was_open = self.input.menu.open();
        match key.code {
            KeyCode::Esc => self.pause(actions),
            KeyCode::Char('t') if control && !alt => {
                self.thinking = !self.thinking;
                self.transcript.set_visibility(self.thinking, self.tools);
                self.status = if self.thinking {
                    "Thinking blocks: visible"
                } else {
                    "Thinking blocks: hidden"
                }
                .into();
            }
            KeyCode::Char('o') if control && !alt => {
                self.tools = !self.tools;
                self.transcript.set_visibility(self.thinking, self.tools);
            }
            KeyCode::PageUp if !control => self.scroll = self.scroll.saturating_add(12),
            KeyCode::PageDown if !control => self.scroll = self.scroll.saturating_sub(12),
            KeyCode::PageUp | KeyCode::PageDown => {
                self.editor
                    .page(key.code == KeyCode::PageDown, self.editor.layout_width(), 5);
            }
            KeyCode::Enter if shift => self.insert("\n"),
            KeyCode::Char('j') if control && !alt => self.insert("\n"),
            // Pi accepts backslash + Enter when the terminal can't report Shift+Enter.
            KeyCode::Enter
                if !alt && self.editor.text()[..self.editor.cursor()].ends_with('\\') =>
            {
                self.editor.backspace();
                self.insert("\n");
            }
            KeyCode::Enter => return self.submit(actions),
            KeyCode::Up if alt => self.status = "No queued messages to restore".into(),
            KeyCode::Up => self.editor.navigate_up(self.editor.layout_width()),
            KeyCode::Down if !alt => self.editor.navigate_down(self.editor.layout_width()),
            KeyCode::Left if alt || control => self.editor.word_left(),
            KeyCode::Right if alt || control => self.editor.word_right(),
            KeyCode::Char('b') if alt && !control => self.editor.word_left(),
            KeyCode::Char('f') if alt && !control => self.editor.word_right(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Char('b') if control && !alt => self.editor.left(),
            KeyCode::Char('f') if control && !alt => self.editor.right(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Char('a') if control && !alt => self.editor.home(),
            KeyCode::Char('e') if control && !alt => self.editor.end(),
            KeyCode::Char('w') if control && !alt => self.editor.kill_word_left(),
            KeyCode::Backspace if alt => self.editor.kill_word_left(),
            KeyCode::Char('d') if alt && !control => self.editor.kill_word_right(),
            KeyCode::Delete if alt => self.editor.kill_word_right(),
            KeyCode::Char('u') if control && !alt => self.editor.kill_to_start(),
            KeyCode::Char('k') if control && !alt => self.editor.kill_to_end(),
            KeyCode::Char('d') if control && !alt => self.editor.delete(),
            KeyCode::Char('-' | '_') if control && !alt => self.editor.undo(),
            KeyCode::Char('y') if control ^ alt => {
                let result = if control {
                    self.editor.yank()
                } else {
                    self.editor.yank_pop()
                };
                if let Err(error) = result {
                    self.status = error.to_string();
                }
            }
            KeyCode::Char(']') if control => self.input.jump_forward = Some(!alt),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Tab if !shift => {
                self.refresh_completion();
                return false;
            }
            KeyCode::Char(ch) if !control && !alt => {
                if let Err(error) = self.editor.type_character(ch) {
                    self.status = error.to_string();
                }
                self.refresh_completion();
                return false;
            }
            _ => {}
        }
        if menu_was_open {
            self.refresh_completion();
        }
        false
    }

    fn refresh_completion(&mut self) {
        self.input
            .menu
            .refresh(&self.editor.text()[..self.editor.cursor()]);
    }

    fn complete_selection(&mut self) -> bool {
        let Some((start, name)) = self.input.menu.take_selection() else {
            return false;
        };
        if let Err(error) = self.editor.complete(start, &format!("/{name} ")) {
            self.status = error.to_string();
            return false;
        }
        true
    }

    fn picker_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c')) {
            let Some(session) = &self.session else {
                return true;
            };
            let draft = self.drafts.remove(&session.id).unwrap_or_default();
            let _ = self.editor.set_text(&draft);
            self.screen = Screen::Chat;
            return false;
        }
        match key.code {
            KeyCode::Enter => {
                if let Some(id) = self
                    .filtered_rows()
                    .get(self.selected)
                    .map(|row| row.session.id)
                {
                    self.send(actions, Action::Attach(id));
                }
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected =
                    (self.selected + 1).min(self.filtered_rows().len().saturating_sub(1))
            }
            KeyCode::Tab => {
                self.input.picker_all = !self.input.picker_all;
                self.selected = 0;
            }
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Backspace => {
                self.editor.backspace();
                self.selected = 0;
            }
            KeyCode::Delete => {
                self.editor.delete();
                self.selected = 0;
            }
            KeyCode::Char(ch) if !control && !alt => self.insert(&ch.to_string()),
            _ => {}
        }
        false
    }
}
