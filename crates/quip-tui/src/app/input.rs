//! Upstream 1.8.0 keyboard actions and editor dispatch.

use super::{
    Action, App, QueuedInputKind, Screen,
    completion::{self, Menu},
    patches::Change,
    search, tree,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::DoubleEscapeAction;
use ratatui::{style::Style, text::Line};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const DOUBLE_INTERRUPT: Duration = Duration::from_millis(500);
/// Upstream scrolls a fullscreen page by the viewport height less this overlap.
const PAGE_OVERLAP: usize = 4;
const REGULAR_PAGE: isize = 12;

#[derive(Default)]
pub(super) struct Input {
    pub(super) menu: Menu,
    pub(super) edit_external: bool,
    pub(super) suspend: bool,
    pub(super) close_hint_until: Option<Instant>,
    jump_forward: Option<bool>,
    /// The idle Escape on an empty editor that a second one within
    /// [`DOUBLE_INTERRUPT`] completes. The upstream `lastEscapeTime`.
    last_escape: Option<Instant>,
}

impl Input {
    pub(super) fn press_ctrl_c(&mut self, now: Instant) -> bool {
        if self.close_hint_until.take().is_some_and(|end| now < end) {
            return true;
        }
        self.close_hint_until = Some(now + DOUBLE_INTERRUPT);
        false
    }

    pub(super) async fn wait_for_close_hint(until: Option<Instant>) {
        match until {
            Some(end) => tokio::time::sleep_until(end.into()).await,
            None => std::future::pending().await,
        }
    }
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
        let ctrl_c = control && !alt && !other && key.code == KeyCode::Char('c');
        if !ctrl_c {
            self.input.close_hint_until = None;
        }
        // A visible mouse selection takes its copy keys, Cmd+C among them, and Esc.
        if self.selection_key(key, actions) {
            return false;
        }
        if other {
            return false;
        }
        // The upstream TUI's global debug key comes before search, modals and the focused component. Upstream's
        // `--resume` selector sets no debug handler, and upstream has no screen without a session, so
        // without an attached chat the key does nothing.
        if super::debug::is_key(&key, &self.keymap.platform()) {
            if self.session.is_some() {
                self.write_debug_log();
            }
            return false;
        }
        // The project trust dialogs, and the missing-directory question,
        // take every other key before search and pause (env-robustness 4.5).
        if self.trust_open() {
            return self.trust_key(key, actions);
        }
        if self.directory_prompt.is_some() {
            return self.directory_key(key, ctrl_c, actions);
        }
        // Alt+O's item focus takes its keys first, and gives up any other.
        if self.focus.is_some() && self.focus_key(key) {
            return false;
        }
        if search::toggle_key(key) {
            if self.fullscreen {
                self.toggle_search();
                return false;
            }
            // Only the fullscreen viewport binds it; the upstream editor ignores
            // Ctrl+Shift+F, while Ctrl+F still moves the cursor.
            if shift {
                return false;
            }
        }
        if self.search.is_some() {
            self.search_key(key);
            return false;
        }
        if self.restoring_inputs && !(control && !alt && key.code == KeyCode::Char('c')) {
            return false;
        }
        if self.switching && !matches!(key.code, KeyCode::Esc | KeyCode::Char('c' | 'd')) {
            self.status = "Opening chat; your draft is preserved.".into();
            return false;
        }
        // The picker draws over both modals, so it also takes their keys.
        let picker = self.screen == Screen::Picker;
        if self.probe.modal.is_some() && !picker {
            match self.probe.key(key) {
                super::probe::Effect::Send(command) => {
                    self.probe.requests.push(command);
                    self.send_probe_requests(actions);
                }
                super::probe::Effect::Close | super::probe::Effect::Hide => self.status.clear(),
                super::probe::Effect::Stay => {}
            }
            return false;
        }
        // An install screen draws over `/model` and takes its keys. Ctrl+C
        // closes it, or keeps its job in the background, so a second one
        // quits as from the editor.
        if self.models.installs.screen.is_some() && !picker {
            if ctrl_c && self.input.press_ctrl_c(Instant::now()) {
                return true;
            }
            self.install_key(key, actions);
            return false;
        }
        if self.models.modal.is_some() && !picker {
            self.model_key(key, actions);
            return false;
        }
        if self.permissions.selector.is_some() && !picker {
            self.permissions_key(key);
            return false;
        }
        if let Some(modal) = self.settings.as_mut().filter(|_| !picker) {
            let effect = modal.key(key);
            self.settings_effect(effect, actions);
            return false;
        }
        if let Some(editor) = &mut self.rename_dialog {
            if ctrl_c && self.input.press_ctrl_c(Instant::now()) {
                return true;
            }
            if self.pending {
                return false;
            }
            if key.code == KeyCode::Esc || ctrl_c {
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
        if self.delete_dialog.is_some() {
            return self.delete_dialog_key(key, ctrl_c, actions);
        }
        if self.import_prompt.is_some() {
            if ctrl_c && self.input.press_ctrl_c(Instant::now()) {
                return true;
            }
            self.import_prompt_key(key, actions);
            return false;
        }
        if self.login.dialog.is_some() && !picker {
            if ctrl_c && self.input.press_ctrl_c(Instant::now()) {
                return true;
            }
            self.login_key(key, actions);
            return false;
        }
        // The reference agent's manager and selector replace the editor and
        // take every key while they are on screen, also over a branch summary's
        // progress; Ctrl+C goes back or closes them, as Escape does.
        if self.mcp_shown() {
            self.mcp_key(key, actions);
            return false;
        }
        // The reference agent's reload box takes the editor's place and every
        // key until the reload ends; a double Ctrl+C still exits.
        if self.reload_shown() {
            return ctrl_c && self.input.press_ctrl_c(Instant::now());
        }
        if self.screen == Screen::Picker {
            return self.picker_key(key, actions);
        }
        if key.code == KeyCode::Esc && self.compaction.is_some() {
            self.cancel_compaction(actions);
            return false;
        }
        if self.tree.is_some() && (!self.branch_summary_working() || key.code == KeyCode::Esc) {
            if ctrl_c {
                if self.input.press_ctrl_c(Instant::now()) {
                    return true;
                }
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
        if ctrl_c {
            if self.input.press_ctrl_c(Instant::now()) {
                return true;
            }
            self.input.menu.close();
            self.editor.clear();
            return false;
        }
        if control && !alt && key.code == KeyCode::Char('d') && self.editor.is_empty() {
            return true;
        }
        if control && !alt && key.code == KeyCode::Char('v') {
            if self.session.is_some() && !self.switching {
                self.attachments.paste = Some(super::attachments::Paste::Clipboard);
            }
            return false;
        }
        // The upstream fullscreen viewport sees these keys before the editor, except
        // while the completion menu is open: like the upstream
        // `Editor.capturesViewportInput`, the menu keeps PageUp/PageDown.
        if !self.input.menu.open() && self.viewport_key(key) {
            return false;
        }
        let input_kind = if alt {
            QueuedInputKind::FollowUp
        } else {
            QueuedInputKind::Steering
        };
        if key.code == KeyCode::Esc && self.input.menu.active() {
            self.input.menu.close();
            return false;
        }
        if self.input.menu.open() {
            match key.code {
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
        let menu_was_active = self.input.menu.active();
        match key.code {
            KeyCode::Esc if self.is_working() => self.interrupt(actions),
            KeyCode::Esc if self.running_shell().is_some() => self.cancel_shell(actions),
            KeyCode::Esc if self.extension_running.is_some() => {
                self.cancel_extension_command(actions);
            }
            // The banner takes an Escape nothing above wants, as the
            // reference agent's aborts come first.
            KeyCode::Esc if self.probe.banner.is_some() && self.editor.text().is_empty() => {
                self.probe.dismiss_banner();
            }
            KeyCode::Esc if self.editor.text().trim_start().starts_with('!') => self.editor.clear(),
            // A command still waiting for its receipt keeps the pause
            // status, and the tree must not replace its pending request.
            KeyCode::Esc if self.pending || self.switching => self.pause(actions),
            KeyCode::Esc if self.editor.text().trim().is_empty() => {
                self.double_escape(Instant::now(), actions);
            }
            // As upstream does, Escape does nothing in an idle editor with a draft.
            KeyCode::Esc => {}
            KeyCode::BackTab if !control && !alt => {
                self.request_chat_model(actions, super::models::Request::CycleThinking);
            }
            KeyCode::Tab if shift && !control && !alt => {
                self.request_chat_model(actions, super::models::Request::CycleThinking);
            }
            KeyCode::Char('l') if control && !alt => {
                self.request_chat_model(actions, super::models::Request::Model(String::new()));
            }
            KeyCode::Char(ch @ ('p' | 'P')) if control && !alt => {
                self.request_chat_model(
                    actions,
                    super::models::Request::CycleModel {
                        backwards: shift || ch == 'P',
                    },
                );
            }
            KeyCode::Char('x') if control && !alt => {
                if !self.copy_selection_key(actions) {
                    self.copy_last_assistant(actions, self.fullscreen);
                }
            }
            KeyCode::Char('g') if control && !alt => {
                self.input.menu.close();
                self.input.edit_external = true;
                return false;
            }
            KeyCode::Char('t') if control && !alt => {
                self.thinking = !self.thinking;
                self.transcript.set_visibility(self.thinking, self.tools);
                self.save_hide_thinking(!self.thinking);
                self.transcript.add_notice(
                    if self.thinking {
                        "Thinking blocks: visible".into()
                    } else {
                        "Thinking blocks: hidden".into()
                    },
                    true,
                );
            }
            KeyCode::Char('o') if alt && !control => {
                self.start_focus();
                return false;
            }
            KeyCode::Char('o') if control && !alt => self.toggle_tool_output(),
            KeyCode::PageUp if !control => self.scroll.scroll_by(-REGULAR_PAGE),
            KeyCode::PageDown if !control => self.scroll.scroll_by(REGULAR_PAGE),
            KeyCode::PageUp | KeyCode::PageDown => {
                self.editor
                    .page(key.code == KeyCode::PageDown, self.editor.layout_width(), 5);
            }
            KeyCode::Enter if shift => self.insert("\n"),
            KeyCode::Char('j') if control && !alt => self.insert("\n"),
            // Upstream accepts backslash + Enter when the terminal can't report Shift+Enter.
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
                self.refresh_completion_mode(true, false);
                return false;
            }
            KeyCode::Char(ch) if !control && !alt => {
                if let Err(error) = self.editor.type_character(ch) {
                    self.status = error.to_string();
                }
                let arguments = menu_was_active || completion::triggers_arguments(ch);
                self.refresh_completion_mode(false, arguments);
                return false;
            }
            _ => {}
        }
        // The reference TUI's editor reopens a closed menu after deleting one
        // character either way (Backspace, Delete, Ctrl+D), but not after
        // deleting a word.
        let deleted_character = match key.code {
            KeyCode::Backspace | KeyCode::Delete => !alt,
            KeyCode::Char('d') => control && !alt,
            _ => false,
        };
        if menu_was_active || deleted_character {
            self.refresh_completion();
        }
        false
    }

    /// The upstream double Escape: on an idle, empty editor, a second Escape within
    /// [`DOUBLE_INTERRUPT`] of the first runs `[ui].double_escape_action`,
    /// `/tree` or `/fork`, and starts the count again. Other keys leave the
    /// first Escape's time alone, as upstream does.
    fn double_escape(&mut self, now: Instant, actions: &mpsc::Sender<Action>) {
        let mode = match self.preferences.ui.double_escape_action {
            DoubleEscapeAction::None => return,
            DoubleEscapeAction::Tree => tree::Mode::Tree,
            DoubleEscapeAction::Fork => tree::Mode::Fork,
        };
        match self.input.last_escape.take() {
            Some(first) if now.saturating_duration_since(first) < DOUBLE_INTERRUPT => {
                self.open_tree(mode, actions);
            }
            _ => self.input.last_escape = Some(now),
        }
    }

    /// The transcript is on screen unless the standalone picker owns it.
    fn transcript_visible(&self) -> bool {
        !(self.screen == Screen::Picker && self.session.is_none())
    }

    /// Ctrl+O, which the upstream agent's questions in a chat and its extension
    /// selector pass on too, and in fullscreen a click on a startup listing
    /// row. It expands or collapses the startup header and listing, and sets
    /// the tool output to match, so with `expand_tool_output` on, the first
    /// press expands the header and leaves the tool output expanded.
    pub(super) fn toggle_tool_output(&mut self) {
        // A second Ctrl+O while the first waits for patches leaves the
        // transcript as it is.
        match self.prefetch.as_ref().map(|prefetch| &prefetch.change) {
            Some(Change::Tools(_)) => self.prefetch = None,
            _ => self.change_display(Change::Tools(!self.startup_expanded)),
        }
    }

    fn toggle_search(&mut self) {
        self.search = match self.search.take() {
            Some(_) => None,
            None if self.transcript_visible() && !self.dialog_open() => {
                Some(search::Search::default())
            }
            None => None,
        };
    }

    /// Whether a question, a dialog, a modal or the tree is open. Each takes
    /// Escape before transcript search (env-robustness 4.5), so search does
    /// not open over it.
    fn dialog_open(&self) -> bool {
        self.trust_open()
            || self.directory_prompt.is_some()
            || self.import_prompt.is_some()
            || self.login.dialog.is_some()
            || self.probe.modal.is_some()
            || self.mcp_shown()
            || self.reload_shown()
            || self.rename_dialog.is_some()
            || self.delete_dialog.is_some()
            || self.picker_delete.is_some()
            || self.settings.is_some()
            || self.models.modal.is_some()
            || self.models.installs.screen.is_some()
            || self.permissions.selector.is_some()
            || self.tree.is_some()
    }

    /// While search is open, upstream routes navigation and viewport keys first and
    /// gives every other key to the search input, never to the chat draft.
    fn search_key(&mut self, key: KeyEvent) {
        match search::command(key) {
            Some(search::Command::Close) => self.search = None,
            Some(search::Command::Navigate(direction)) => {
                if let Some(search) = &mut self.search {
                    search.navigate(direction);
                }
            }
            None if self.viewport_key(key) => {}
            None => {
                if let Some(search) = &mut self.search {
                    search.key(key);
                }
            }
        }
    }

    /// Upstream 1.8.0 `tui.altScreen` page, top/bottom and prompt keys. Plain
    /// Home/End and Ctrl+PageUp/PageDown stay with the editor.
    fn viewport_key(&mut self, key: KeyEvent) -> bool {
        if !self.fullscreen {
            return false;
        }
        let page = self.scroll.height().saturating_sub(PAGE_OVERLAP).max(1) as isize;
        match (key.code, key.modifiers) {
            (KeyCode::PageUp, KeyModifiers::NONE) => self.scroll.scroll_by(-page),
            (KeyCode::PageDown, KeyModifiers::NONE) => self.scroll.scroll_by(page),
            (KeyCode::Home, KeyModifiers::CONTROL) => self.scroll.scroll_to_start(),
            (KeyCode::End, KeyModifiers::CONTROL) => self.scroll.scroll_to_end(),
            _ => match search::prompt_jump(key) {
                Some(direction) => self.jump_to_prompt(direction),
                None => return false,
            },
        }
        true
    }

    /// Scroll the nearest prompt above or below the top row to the top, as
    /// the upstream `scrollToPrompt` does with OSC 133 marks. A prompt on the last
    /// page lands there and follows output again.
    fn jump_to_prompt(&mut self, direction: search::Direction) {
        let top = self.scroll.top();
        let prompts = &self.view.prompts;
        let target = match direction {
            search::Direction::Previous => prompts.iter().rev().find(|&&row| row < top),
            search::Direction::Next => prompts.iter().find(|&&row| row > top),
        };
        if let Some(&row) = target {
            self.scroll.scroll_to(row, false);
        }
    }

    pub(super) fn refresh_completion(&mut self) {
        self.refresh_completion_mode(false, true);
    }

    /// Tab forces path completion. A slash command's argument menu opens when
    /// `arguments` allows it.
    fn refresh_completion_mode(&mut self, explicit_tab: bool, arguments: bool) {
        let before = &self.editor.text()[..self.editor.cursor()];
        let forced = explicit_tab || self.input.menu.forced_paths();
        let opening = !self.input.menu.open();
        self.input.menu.refresh(before);
        if arguments
            && !forced
            && !self.input.menu.open()
            && let Some(found) = completion::Arguments::find(before)
        {
            let items = self.argument_items(found.command, found.text);
            self.input.menu.set_arguments(&found, items);
        }
        if opening && self.input.menu.open() {
            // The menu lists extension commands, which the permissions decide.
            self.watch_permissions();
        } else if !self.input.menu.open() {
            let cwd = self
                .session
                .as_ref()
                .map_or(self.launch_cwd.as_path(), |session| {
                    std::path::Path::new(session.effective_cwd())
                });
            self.input
                .menu
                .refresh_paths(before, cwd, forced, explicit_tab);
        }
    }

    pub(super) fn complete_selection(&mut self) -> bool {
        match self.input.menu.apply(&mut self.editor) {
            Ok(submit) => submit,
            Err(error) => {
                self.status = error.to_string();
                false
            }
        }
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

#[cfg(test)]
mod close_hint_tests {
    use super::*;

    #[test]
    fn second_press_must_precede_the_displayed_deadline() {
        let now = Instant::now();
        let mut input = Input::default();
        assert!(!input.press_ctrl_c(now));
        let end = now + DOUBLE_INTERRUPT;
        assert_eq!(input.close_hint_until, Some(end));
        assert!(!input.press_ctrl_c(end));
        assert_eq!(input.close_hint_until, Some(end + DOUBLE_INTERRUPT));
        assert!(input.press_ctrl_c(end + DOUBLE_INTERRUPT - Duration::from_millis(1)));
        assert!(input.close_hint_until.is_none());
    }
}

#[cfg(test)]
mod double_escape_tests {
    use super::*;
    use crate::app::tests::{attached, key, running};

    const MS: Duration = Duration::from_millis(1);

    fn escape(app: &mut App, actions: &mpsc::Sender<Action>) {
        assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), actions));
    }

    fn opened(app: &App, receiver: &mut mpsc::Receiver<Action>) -> Option<tree::Mode> {
        let tree = app.tree.as_ref()?;
        assert!(app.pending);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Action::ReadTree { after: None, .. })
        ));
        Some(tree.mode)
    }

    #[test]
    fn a_second_idle_escape_within_500_ms_opens_the_tree() {
        let mut app = attached();
        let (actions, mut receiver) = mpsc::channel(4);
        let first = Instant::now();
        app.double_escape(first, &actions);
        assert!(app.tree.is_none());
        app.double_escape(first + 499 * MS, &actions);
        assert!(opened(&app, &mut receiver) == Some(tree::Mode::Tree));
        // The action starts the count again.
        assert!(app.input.last_escape.is_none());

        let mut app = attached();
        app.double_escape(first, &actions);
        app.double_escape(first + 501 * MS, &actions);
        assert!(app.tree.is_none());
        assert!(receiver.try_recv().is_err());
        // The late Escape is a first Escape of its own.
        app.double_escape(first + 900 * MS, &actions);
        assert!(opened(&app, &mut receiver) == Some(tree::Mode::Tree));

        // Upstream compares `now - lastEscapeTime < 500`.
        let mut app = attached();
        app.double_escape(first, &actions);
        app.double_escape(first + 500 * MS, &actions);
        assert!(app.tree.is_none());
    }

    #[test]
    fn the_saved_action_picks_fork_or_nothing() {
        let (actions, mut receiver) = mpsc::channel(4);
        let first = Instant::now();
        let mut app = attached();
        app.preferences.ui.double_escape_action = DoubleEscapeAction::Fork;
        app.double_escape(first, &actions);
        app.double_escape(first + 100 * MS, &actions);
        assert!(opened(&app, &mut receiver) == Some(tree::Mode::Fork));

        let mut app = attached();
        app.preferences.ui.double_escape_action = DoubleEscapeAction::None;
        for offset in [0, 100, 200] {
            app.double_escape(first + offset * MS, &actions);
        }
        assert!(app.tree.is_none());
        assert!(app.input.last_escape.is_none());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn two_escapes_from_the_keyboard_open_the_tree_only_on_an_idle_empty_editor() {
        let (actions, mut receiver) = mpsc::channel(4);
        let mut app = attached();
        escape(&mut app, &actions);
        // Other keys leave the first Escape armed, as upstream does.
        assert!(!app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions));
        escape(&mut app, &actions);
        assert!(opened(&app, &mut receiver) == Some(tree::Mode::Tree));

        // Whitespace counts as empty; a draft does not.
        let mut app = attached();
        app.editor.set_text("  \n").unwrap();
        escape(&mut app, &actions);
        escape(&mut app, &actions);
        assert!(opened(&app, &mut receiver) == Some(tree::Mode::Tree));
        let mut app = attached();
        app.editor.set_text("draft").unwrap();
        escape(&mut app, &actions);
        escape(&mut app, &actions);
        assert!(app.tree.is_none());
        assert_eq!(app.editor.text(), "draft");
        assert!(app.input.last_escape.is_none());

        // A running turn pauses instead, and never arms the tree.
        let mut app = attached();
        app.run = Some(running(&app));
        escape(&mut app, &actions);
        assert!(matches!(receiver.try_recv(), Ok(Action::Pause(_))));
        assert_eq!(app.status, "Requesting pause; waiting for tool cleanup.");
        escape(&mut app, &actions);
        assert!(app.tree.is_none());
        assert!(app.input.last_escape.is_none());
        assert_eq!(app.status, "Waiting for the command receipt.");

        // A pending command keeps its status, and bash mode clears the draft.
        let mut app = attached();
        app.pending = true;
        escape(&mut app, &actions);
        escape(&mut app, &actions);
        assert!(app.tree.is_none());
        assert_eq!(app.status, "Waiting for the command receipt.");
        let mut app = attached();
        app.editor.set_text("!ls").unwrap();
        escape(&mut app, &actions);
        assert!(app.editor.is_empty());
        assert!(app.input.last_escape.is_none());

        // An Escape that closes the completion menu does not count.
        let mut app = attached();
        app.editor.set_text("/tr").unwrap();
        app.refresh_completion();
        assert!(app.input.menu.open());
        escape(&mut app, &actions);
        assert!(!app.input.menu.open());
        assert!(app.input.last_escape.is_none());
        assert!(receiver.try_recv().is_err());
    }
}
