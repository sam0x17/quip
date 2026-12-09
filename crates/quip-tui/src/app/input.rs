//! Pi 1.8.0 keyboard actions and editor dispatch.

use super::{Action, App, QueuedInputKind, Screen, completion::Menu};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Style, text::Line};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const DOUBLE_INTERRUPT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct Input {
    pub(super) menu: Menu,
    pub(super) edit_external: bool,
    last_clear: Option<Instant>,
    jump_forward: Option<bool>,
}

impl App {
    pub(super) fn completion_rows(
        &self,
        width: u16,
        accent: Style,
        muted: Style,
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
        if self.restoring_inputs && !(control && !alt && key.code == KeyCode::Char('c')) {
            return false;
        }
        if self.switching && !matches!(key.code, KeyCode::Esc | KeyCode::Char('c' | 'd')) {
            self.status = "Opening chat; your draft is preserved.".into();
            return false;
        }
        if let Some(modal) = &mut self.settings {
            match modal.key(key) {
                super::settings::Effect::Stay => {}
                super::settings::Effect::Close => self.settings = None,
                super::settings::Effect::Appearance => {
                    self.settings = None;
                    let _ = self.editor.set_text("/pi-settings");
                }
            }
            return false;
        }
        if let Some(editor) = &mut self.rename_dialog {
            let interrupt = control && !alt && key.code == KeyCode::Char('c');
            if interrupt {
                let now = Instant::now();
                if self
                    .input
                    .last_clear
                    .replace(now)
                    .is_some_and(|last| now.duration_since(last) < DOUBLE_INTERRUPT)
                {
                    return true;
                }
            }
            if self.pending {
                return false;
            }
            if key.code == KeyCode::Esc || interrupt {
                self.rename_dialog = None;
                self.status.clear();
            } else if dialog_key(editor, key, true) {
                let name = editor.text().trim().to_owned();
                if name.is_empty() {
                    self.rename_dialog = None;
                    self.notice("Enter a nonempty chat name.".into());
                } else if let Some(session) = self.session.clone() {
                    self.pending = self.send(
                        actions,
                        Action::Rename {
                            session,
                            name,
                            ephemeral: self.ephemeral,
                        },
                    );
                }
            }
            return false;
        }
        if self.screen == Screen::Picker {
            return self.picker_key(key, actions);
        }
        if key.code == KeyCode::Esc && self.compaction.is_some() {
            self.cancel_compaction(actions);
            return false;
        }
        if self.tree.is_some() && (!self.branch_summary_working() || key.code == KeyCode::Esc) {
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
                self.tree_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), actions);
            } else {
                self.tree_key(key, actions);
            }
            return false;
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
        let input_kind = if alt {
            QueuedInputKind::FollowUp
        } else {
            QueuedInputKind::Steering
        };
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
                        return self.submit(actions, input_kind);
                    }
                    return false;
                }
                _ => {}
            }
        }
        let menu_was_open = self.input.menu.open();
        match key.code {
            KeyCode::Esc if self.is_working() => self.pause(actions),
            KeyCode::Esc if self.running_shell().is_some() => self.cancel_shell(actions),
            KeyCode::Esc if self.editor.text().trim_start().starts_with('!') => self.editor.clear(),
            KeyCode::Esc => self.pause(actions),
            KeyCode::Char('x') if control && !alt => {
                self.copy_last_assistant(actions);
            }
            KeyCode::Char('g') if control && !alt => {
                self.input.menu.close();
                self.input.edit_external = true;
                return false;
            }
            KeyCode::Char('t') if control && !alt => {
                self.thinking = !self.thinking;
                self.transcript.set_visibility(self.thinking, self.tools);
                self.transcript.add_notice(
                    if self.thinking {
                        "Thinking blocks: visible".into()
                    } else {
                        "Thinking blocks: hidden".into()
                    },
                    true,
                );
            }
            KeyCode::Char('o') if control && !alt => {
                self.tools = !self.tools;
                self.transcript.set_visibility(self.thinking, self.tools);
                let state = if self.tools { "expanded" } else { "collapsed" };
                self.transcript
                    .add_notice(format!("Tool output: {state}"), true);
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
            KeyCode::Enter => return self.submit(actions, input_kind),
            KeyCode::Up if alt => self.restore_queued_inputs(actions),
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

    pub(super) fn refresh_completion(&mut self) {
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
}

pub(super) fn dialog_key(
    editor: &mut crate::editor::Editor,
    key: KeyEvent,
    single_line: bool,
) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let insert_line = !single_line && (key.modifiers.contains(KeyModifiers::SHIFT) || alt);
    let width = editor.layout_width();
    match key.code {
        KeyCode::Enter if insert_line => {
            let _ = editor.insert("\n");
        }
        KeyCode::Enter => return true,
        KeyCode::Up => editor.navigate_up(width),
        KeyCode::Down => editor.navigate_down(width),
        KeyCode::Left if ctrl || alt => editor.word_left(),
        KeyCode::Right if ctrl || alt => editor.word_right(),
        KeyCode::Left => editor.left(),
        KeyCode::Right => editor.right(),
        KeyCode::Char('a') if ctrl => editor.home(),
        KeyCode::Char('e') if ctrl => editor.end(),
        KeyCode::Char('u') if ctrl => editor.kill_to_start(),
        KeyCode::Char('k') if ctrl => editor.kill_to_end(),
        KeyCode::Char('w') if ctrl => editor.kill_word_left(),
        KeyCode::Char('d') if ctrl => editor.delete(),
        KeyCode::Char('y') if ctrl => {
            let _ = editor.yank();
        }
        KeyCode::Home => editor.home(),
        KeyCode::End => editor.end(),
        KeyCode::Backspace => editor.backspace(),
        KeyCode::Delete => editor.delete(),
        KeyCode::Char(ch) if !ctrl && !alt => {
            let _ = editor.type_character(ch);
        }
        _ => {}
    }
    false
}
