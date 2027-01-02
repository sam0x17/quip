//! Upstream 1.8.0 keyboard actions and editor dispatch.

#[cfg(test)]
mod tests;

use super::{
    Action, App, QueuedInputKind, Screen,
    completion::{self, Menu},
    patches::Change,
    search, tree,
};
use crate::{
    editor::{EditError, Editor},
    keymap::{Action as KeyAction, Action::*, Keymap, actions::Context, order},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use quip_types::DoubleEscapeAction;
use ratatui::{style::Style, text::Line};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const DOUBLE_INTERRUPT: Duration = Duration::from_millis(500);
/// Upstream scrolls a fullscreen page by the viewport height less this overlap.
const PAGE_OVERLAP: usize = 4;

#[derive(Default)]
pub(super) struct Input {
    pub(super) menu: Menu,
    pub(super) queue_picker: Option<super::queued_draft::QueuePicker>,
    pub(super) wake_picker: Option<super::timers::WakePicker>,
    pub(super) observer: Option<super::observer::Dialog>,
    pub(super) goal_commands: super::goal_commands::Queue,
    pub(super) goal_pause: Option<super::interrupt::GoalPause>,
    pub(super) edit_external: bool,
    pub(super) suspend: bool,
    /// First the window for a second clear, then a single deadline covering
    /// the pending command, pause and any child cancellations.
    pub(super) close_deadline: Option<Instant>,
    pub(super) close_target: super::close::Target,
    pub(super) close_agents: Option<super::close::Agents>,
    pub(super) interrupt_agents: Option<super::close::Agents>,
    pub(super) closing: bool,
    jump_forward: Option<bool>,
    /// The idle Escape on an empty editor that a second one within
    /// [`DOUBLE_INTERRUPT`] completes. The upstream `lastEscapeTime`.
    last_escape: Option<Instant>,
}

impl Input {
    pub(super) fn disarm_close(&mut self) {
        self.close_deadline = None;
        self.close_target = super::close::Target::Idle;
        self.close_agents = None;
        self.closing = false;
    }

    pub(super) fn press_clear(&mut self, now: Instant) -> bool {
        if self.close_deadline.take().is_some_and(|end| now < end) {
            return true;
        }
        self.disarm_close();
        self.close_deadline = Some(now + DOUBLE_INTERRUPT);
        false
    }

    pub(super) fn close_deadline_elapsed(&mut self) -> bool {
        if self.closing {
            return true;
        }
        self.disarm_close();
        false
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

    #[cfg(test)]
    pub(super) fn key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        !self.public_event(&crossterm::event::Event::Key(key)) && self.dispatch_key(key, actions)
    }

    pub(super) fn dispatch_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        if key.kind == KeyEventKind::Release
            || key
                .modifiers
                .intersects(KeyModifiers::HYPER | KeyModifiers::META)
        {
            return false;
        }
        // A held Escape should dismiss only the foreground menu. A
        // remapped interrupt can also be a repeatable menu navigation key.
        if key.kind == KeyEventKind::Repeat
            && ((key.code == KeyCode::Char('x') && self.keymap.matches(AppMessageCopy, &key))
                || self.keymap.matches(AppImagesView, &key)
                || (key.code == KeyCode::Esc
                    && (self.keymap.matches(AppInterrupt, &key)
                        || self.keymap.matches(TuiSelectCancel, &key))))
        {
            return false;
        }
        self.cancel_early_enter();
        if self.loading_settings.is_some() {
            if self.keymap.matches(TuiSelectCancel, &key) {
                self.loading_settings = None;
                self.status.clear();
            }
            return false;
        }
        if self.image_viewer_key(key) {
            return false;
        }
        let clear = self.keymap.matches(AppClear, &key);
        if clear && key.kind == KeyEventKind::Repeat {
            return false;
        }
        // The ordinary detach key may still exit while awaiting a receipt.
        // Keep its warning intact. Other edits withdraw the local exit.
        let detach =
            self.input.closing && self.editor.is_empty() && self.keymap.matches(AppExit, &key);
        if !clear && !detach {
            self.input.disarm_close();
        }
        // A visible mouse selection takes its copy keys, Cmd+C among them, and Esc.
        if self.selection_key(key, actions) {
            return false;
        }
        // Unmatched Super events must not become typed text, confirm a question or
        // dismiss a modal. The terminal's native copy keys have already had priority.
        if key.modifiers.contains(KeyModifiers::SUPER) {
            // Questions only take explicit selection bindings. A Super
            // shortcut in the chat must not reach an unrelated confirmation.
            let question = self.trust_open()
                || self.anonymous.prompt.is_some()
                || self.directory_prompt.is_some()
                || self.import_prompt.is_some()
                || self.models.removal.is_some()
                || self.restart.open()
                || self.reduction_open()
                || self.delete_dialog.is_some()
                || self.picker_delete.is_some();
            if (question && !clear && self.keymap.first_match(order::SELECT, &key).is_none())
                || self.keymap.first_match(KeyAction::ALL, &key).is_none()
            {
                return false;
            }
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
            return self.directory_key(key, clear, actions);
        }
        if self.anonymous.prompt.is_some() {
            self.anonymous_key(key, actions);
            return false;
        }
        if self.restart.open() {
            self.restart_key(key, actions);
            return false;
        }
        if self.reduction_key(key, actions) || self.agent_key(key, actions) {
            return false;
        }
        // Alt+O's item focus takes its keys first, and gives up any other.
        if self.focus.is_some() && self.focus_key(key) {
            self.sync_saved(actions);
            return false;
        }
        if self.fullscreen
            && self.screen == Screen::Chat
            && !self.dialog_open()
            && self.keymap.matches(TuiAltScreenSearch, &key)
        {
            self.toggle_search();
            return false;
        }
        if self.search.is_some() {
            self.search_key(key);
            return false;
        }
        if self.restoring_inputs && !clear {
            return false;
        }
        let interrupt = self.keymap.matches(AppInterrupt, &key);
        // A first submission can wait for a daemon receipt. Keep local
        // /close available, while the pending guard blocks a second send.
        let first_turn = self.fresh.has_first_turn();
        if self.switching
            && !first_turn
            && !(clear
                || interrupt
                || (self.editor.is_empty() && self.keymap.matches(AppExit, &key)))
        {
            self.status = "Opening chat; your draft is preserved.".into();
            return false;
        }
        // The picker draws over both modals, so it also takes their keys.
        let picker = self.screen == Screen::Picker;
        if self.models.removal.is_some() && !picker {
            if clear && self.clear_dialog(actions) {
                return true;
            }
            self.removal_key(key, actions);
            return false;
        }
        if self.probe.modal.is_some() && !picker {
            match self.probe.key(key, &self.keymap) {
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
        if self.models.install_open() && !picker {
            if clear && !self.downloading_in_terminal() && self.clear_dialog(actions) {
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
        if self.input.observer.is_some() && !picker {
            self.observer_key(key, actions);
            return false;
        }
        if let Some(modal) = self.settings.as_mut().filter(|_| !picker) {
            let effect = modal.key_with(key, &self.keymap);
            self.settings_effect(effect, actions);
            return false;
        }
        if clear && self.rename_dialog.is_some() && self.clear_dialog(actions) {
            return true;
        }
        if let Some(editor) = &mut self.rename_dialog {
            if self.pending {
                return false;
            }
            if clear || self.keymap.matches(TuiSelectCancel, &key) {
                self.rename_dialog = None;
                self.status.clear();
            } else if dialog_key(editor, key, &self.keymap, true) {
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
            // A search shortcut is inert over this dialog. Sending it to the
            // confirmation would cancel it, since any other key means no.
            if self.fullscreen
                && self.keymap.matches(TuiAltScreenSearch, &key)
                && !clear
                && !self.keymap.matches(TuiSelectCancel, &key)
            {
                return false;
            }
            return self.delete_dialog_key(key, clear, actions);
        }
        if self.import_prompt.is_some() {
            if clear && self.clear_dialog(actions) {
                return true;
            }
            self.import_prompt_key(key, actions);
            return false;
        }
        if self.login.dialog.is_some() && !picker {
            if clear && self.clear_dialog(actions) {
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
            return clear && self.clear_dialog(actions);
        }
        if self.screen == Screen::Picker {
            return self.picker_key(key, actions);
        }
        if self.media_key(key, actions)
            || self.migration_key(key, actions)
            || self.wake_picker_key(key, actions)
            || self.queue_picker_key(key, actions)
        {
            return false;
        }
        // Both kinds of summary leave the composer visible. Dismiss its
        // completion menu before passing an interrupt to the summary.
        let menu_active = self.input.menu.active();
        if interrupt && !menu_active && self.compaction.is_some() {
            self.cancel_compaction(actions);
            return false;
        }
        if self.tree.is_some()
            && (!self.branch_summary_working()
                || clear
                || (!menu_active && (interrupt || self.keymap.matches(TuiSelectCancel, &key))))
        {
            if clear && self.clear_dialog(actions) {
                return true;
            }
            self.tree_key(key, actions);
            return false;
        }
        if let Some(forward) = self.input.jump_forward.take() {
            if self
                .keymap
                .first_match(&[TuiEditorJumpForward, TuiEditorJumpBackward], &key)
                .is_some()
            {
                return false;
            }
            if let Some(ch) = printable(key) {
                self.editor.jump(ch, forward);
                return false;
            }
            // A non-printable key cancels a jump and still performs its normal action.
        }
        let menu_open = self.input.menu.open();
        let matched = self
            .keymap
            .first_enabled(order::CHAT, &key, |action| match action {
                // Suspend and search are handled before the editor.
                AppSshLogin | AppSuspend | TuiAltScreenSearch => false,
                _ if self.restoring_inputs => action == AppClear,
                AppExit => self.editor.is_empty(),
                _ if self.switching => {
                    matches!(action, AppInterrupt | AppClear)
                        || (first_turn
                            && matches!(action, TuiInputSubmit | TuiEditorDeleteCharBackward))
                }
                AppAgentsFocus => self.can_focus_agents(),
                AppDismissUpdateNotes => self.can_dismiss_update_notes(),
                AppMemoryMigration => self.migration_available() && self.can_open_delayed_dialog(),
                AppEditQueued => !menu_active && self.editable_queue().is_some(),
                TuiSelectCancel => menu_active,
                _ => match action.info().context {
                    Context::AltScreen => self.fullscreen && !menu_open,
                    Context::Select => menu_open,
                    _ => true,
                },
            });
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected_key(key, matched) {
            return false;
        }
        let Some(action) = matched else {
            // Explicit bindings, including Shift+Left for a queued
            // message, take priority over extending a draft selection.
            if key.modifiers == KeyModifiers::SHIFT && !self.switching && !self.restoring_inputs {
                let movement: Option<fn(&mut Editor)> = match key.code {
                    KeyCode::Left => Some(Editor::left),
                    KeyCode::Right => Some(Editor::right),
                    KeyCode::Home => Some(Editor::home),
                    KeyCode::End => Some(Editor::end),
                    _ => None,
                };
                if let Some(movement) = movement {
                    self.selection.clear();
                    self.input.menu.close();
                    self.editor.extend_selection(movement);
                    return false;
                }
            }
            if let Some(ch) = printable(key) {
                if let Err(error) = self.editor.type_character(ch) {
                    self.status = error.to_string();
                }
                self.refresh_completion_mode(
                    false,
                    menu_active || completion::triggers_arguments(ch),
                );
            } else if raw_newline(key) {
                self.insert("\n");
            }
            return false;
        };
        // Completing a menu item can change the selection before submit.
        if menu_open
            && matches!(action, TuiSelectConfirm | AppMessageFollowUp)
            && self.cut_blocks_submit()
        {
            return false;
        }
        match action {
            _ if self.viewport_action(action) => return false,
            AppClipboardPasteImage => {
                if self.session.is_some() && !self.switching {
                    self.attachments.paste = Some(super::attachments::Paste::Clipboard);
                } else if self.fresh.opening.is_some() {
                    self.paste_before_open();
                }
                return false;
            }
            AppInterrupt if menu_active => {
                self.input.menu.close();
                return false;
            }
            AppInterrupt if self.saved.open() => self.close_saved(),
            AppInterrupt if self.stream.open() => self.close_stream(),
            AppInterrupt if self.is_working() => self.interrupt_or_steer(actions),
            AppInterrupt if self.standalone_timer().is_some() => {
                self.interrupt_with_agents(actions)
            }
            AppInterrupt if self.running_shell().is_some() => self.cancel_shell(actions),
            AppInterrupt if self.extension_running.is_some() => {
                self.cancel_extension_command(actions)
            }
            AppInterrupt if self.probe.banner.is_some() && self.editor.is_empty() => {
                self.probe.dismiss_banner()
            }
            AppInterrupt if self.shell_draft() => self.editor.cancel_recall_or_clear(),
            AppInterrupt if self.pending || self.switching => self.pause(actions),
            AppInterrupt if !self.active_agents().is_empty() => {
                self.cancel_shown_agents(actions, None);
            }
            AppInterrupt if self.show_ssh_tip() => self.ssh_tip = false,
            AppInterrupt if self.editor.text().trim().is_empty() => {
                self.double_escape(Instant::now(), actions)
            }
            AppInterrupt => {}
            AppExit => return true,
            AppMessageFollowUp => {
                if menu_open && !self.complete_selection() {
                    return false;
                }
                return self.submit(actions, QueuedInputKind::FollowUp);
            }
            AppClear => return self.clear_chat(actions),
            AppThinkingCycle => {
                self.request_chat_model(actions, super::models::Request::CycleThinking)
            }
            AppModelSelect => {
                self.request_chat_model(actions, super::models::Request::Model(String::new()))
            }
            AppModelCycleForward | AppModelCycleBackward => self.request_chat_model(
                actions,
                super::models::Request::CycleModel {
                    backwards: action == AppModelCycleBackward,
                },
            ),
            AppMessageCopy => {
                if !self.copy_selection_key(actions) {
                    self.copy_last_assistant(actions, self.fullscreen);
                }
            }
            AppEditorExternal => {
                self.input.menu.close();
                self.input.edit_external = true;
                return false;
            }
            AppThinkingToggle => {
                self.thinking = !self.thinking;
                self.transcript.set_visibility(self.thinking, self.tools);
                self.save_hide_thinking(!self.thinking);
                self.transcript.add_notice(
                    if self.thinking {
                        "Thinking blocks: visible".into()
                    } else {
                        "Long Thinking entries collapsed".into()
                    },
                    true,
                );
            }
            AppAgentsFocus => self.toggle_agents(),
            AppImagesView => self.enlarge_image(None),
            AppDismissUpdateNotes => {
                if key.kind == KeyEventKind::Press {
                    self.dismiss_update_notes();
                }
                return false;
            }
            AppMemoryMigration => {
                if key.kind == KeyEventKind::Press {
                    self.open_migration();
                }
                return false;
            }
            AppItemsInspect => {
                self.start_focus();
                return false;
            }
            AppToolsExpand if self.toggle_stream(actions) => {}
            AppToolsExpand => self.toggle_tool_output(),
            AppMessageDequeue => self.restore_queued_inputs(actions, None),
            AppEditQueued => self.edit_queued(actions),
            AppSessionNew | AppSessionTree | AppSessionFork | AppSessionResume => {
                // Share command handlers, without recording a synthetic command or taking
                // the draft. A chat switch saves it through the normal send path.
                if self.pending {
                    self.status =
                        "Waiting for the command receipt; your draft is preserved.".into();
                    return false;
                }
                self.input.menu.close();
                match action {
                    AppSessionNew => {
                        self.new_chat(actions, None);
                    }
                    AppSessionTree => self.open_tree(tree::Mode::Tree, actions),
                    AppSessionFork => self.open_tree(tree::Mode::Fork, actions),
                    AppSessionResume => {
                        self.send(actions, Action::Picker);
                    }
                    _ => unreachable!(),
                }
                return false;
            }
            TuiInputCopy => return false,
            TuiSelectCancel => {
                self.input.menu.close();
                return false;
            }
            TuiSelectUp | TuiSelectDown | TuiSelectPageUp | TuiSelectPageDown => {
                self.input.menu.move_selection(
                    matches!(action, TuiSelectDown | TuiSelectPageDown),
                    matches!(action, TuiSelectPageUp | TuiSelectPageDown),
                );
                return false;
            }
            TuiInputTab => {
                if menu_open {
                    self.complete_selection();
                } else if !menu_active
                    && self.is_working()
                    && self.agent.is_none()
                    && !self.editor.text().trim().is_empty()
                    && !self.editor.text().trim_start().starts_with(['/', '!'])
                {
                    return self.submit(actions, QueuedInputKind::Steering);
                } else {
                    self.refresh_completion_mode(true, false);
                }
                return false;
            }
            TuiSelectConfirm => {
                return self.complete_selection()
                    && self.submit(actions, QueuedInputKind::Steering);
            }
            TuiInputNewLine => self.insert("\n"),
            // Backslash + submit works even when a terminal cannot report Shift+Enter.
            TuiInputSubmit if self.editor.text()[..self.editor.cursor()].ends_with('\\') => {
                self.editor.backspace();
                self.insert("\n");
            }
            TuiInputSubmit => return self.submit(actions, QueuedInputKind::Steering),
            TuiEditorJumpForward | TuiEditorJumpBackward => {
                self.input.jump_forward = Some(action == TuiEditorJumpForward);
            }
            _ => {
                if let Err(error) = edit(&mut self.editor, action) {
                    self.status = error.to_string();
                }
            }
        }
        // Deleting one character reopens closed completions. Deleting a word does not.
        if menu_active
            || matches!(
                action,
                TuiEditorDeleteCharBackward | TuiEditorDeleteCharForward
            )
        {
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
        if self.search.take().is_none() {
            self.search = Some(search::Search::new(&self.keymap));
        }
    }

    /// Whether a question, a dialog, a modal or the tree is open. Each takes
    /// Escape before transcript search (env-robustness 4.5), so search does
    /// not open over it.
    pub(super) fn dialog_open(&self) -> bool {
        self.tree.is_some() || self.modal_open() || self.viewing_image()
    }

    /// A running branch summary keeps the tree state, but displays the
    /// composer and its menus. All other tree screens replace the composer.
    pub(super) fn menu_shown(&self) -> bool {
        self.screen == Screen::Picker
            || self.input.menu.active()
            || self
                .tree
                .as_ref()
                .is_some_and(|tree| !tree.summary_running())
            || self.modal_open()
    }

    /// A late reply must not open a second dialog behind the current one
    /// or take the keys meant for a newer interaction.
    pub(super) fn can_open_delayed_dialog(&self) -> bool {
        self.screen == Screen::Chat
            && !self.switching
            && !self.input.closing
            && self.search.is_none()
            // A paste can have Enter buffered for the composer.
            && !self.attachments.reading
            && self.attachments.paste.is_none()
            && !self.dialog_open()
            && !self.input.menu.active()
    }

    fn modal_open(&self) -> bool {
        self.trust_open()
            || self.input.queue_picker.is_some()
            || self.input.wake_picker.is_some()
            || self.input.observer.is_some()
            || self.media.open()
            || self.migration.review.is_some()
            || self.anonymous.prompt.is_some()
            || self.directory_prompt.is_some()
            || self.import_prompt.is_some()
            || self.login.dialog.is_some()
            || self.probe.modal.is_some()
            || self.mcp_shown()
            || self.reload_shown()
            || self.rename_dialog.is_some()
            || self.restart.open()
            || self.delete_dialog.is_some()
            || self.picker_delete.is_some()
            || self.settings.is_some()
            || self.models.shown()
            || self.permissions.selector.is_some()
    }

    /// Search navigation and viewport keys take precedence over the query input.
    fn search_key(&mut self, key: KeyEvent) {
        let action = self.keymap.first_match(order::SEARCH, &key);
        match action {
            Some(TuiAltScreenSearchClose) => self.search = None,
            Some(action) if self.viewport_action(action) => {}
            _ => {
                if let Some(search) = &mut self.search {
                    match action {
                        Some(TuiAltScreenSearchNext) => search.navigate(search::Direction::Next),
                        Some(TuiAltScreenSearchPrevious) => {
                            search.navigate(search::Direction::Previous)
                        }
                        _ => search.key(key, action),
                    }
                }
            }
        }
    }

    fn viewport_action(&mut self, action: KeyAction) -> bool {
        let page = self.scroll.height().saturating_sub(PAGE_OVERLAP).max(1) as isize;
        let half = (self.scroll.height() / 2).max(1) as isize;
        match action {
            TuiAltScreenPageUp => self.scroll.scroll_by(-page),
            TuiAltScreenPageDown => self.scroll.scroll_by(page),
            TuiAltScreenHalfPageUp => self.scroll.scroll_by(-half),
            TuiAltScreenHalfPageDown => self.scroll.scroll_by(half),
            TuiAltScreenLineUp => self.scroll.scroll_by(-1),
            TuiAltScreenLineDown => self.scroll.scroll_by(1),
            TuiAltScreenTop => self.scroll.scroll_to_start(),
            TuiAltScreenBottom => self.scroll.scroll_to_end(),
            TuiAltScreenPreviousPrompt => self.jump_to_prompt(search::Direction::Previous),
            TuiAltScreenNextPrompt => self.jump_to_prompt(search::Direction::Next),
            _ => return false,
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
        if self.editor.queued.is_some() {
            self.input.menu.close();
        } else {
            self.input.menu.refresh(before);
        }
        if self.editor.queued.is_none()
            && arguments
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
                .filter(|_| {
                    !self
                        .paths
                        .as_ref()
                        .is_some_and(quip_runtime::RuntimePaths::is_remote)
                })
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
            Err(EditError::Protected) => {
                self.discard_public_input();
                false
            }
            Err(error) => {
                self.status = error.to_string();
                false
            }
        }
    }
}

/// Crossterm decodes a legacy ESC CR as Alt+Enter. Let a named binding
/// (usually follow-up) take it first. A literal line feed can also reach the editor.
pub(super) fn raw_newline(key: KeyEvent) -> bool {
    matches!(
        (key.code, key.modifiers),
        (KeyCode::Char('\n'), KeyModifiers::NONE) | (KeyCode::Enter, KeyModifiers::ALT)
    )
}

pub(super) fn printable(key: KeyEvent) -> Option<char> {
    if let KeyCode::Char(ch) = key.code
        && !ch.is_control()
        && (key.modifiers - KeyModifiers::SHIFT).is_empty()
    {
        Some(ch)
    } else {
        None
    }
}

/// Editor operations shared by the chat draft, search, and dialog fields.
fn edit(editor: &mut Editor, action: KeyAction) -> Result<(), EditError> {
    let width = editor.layout_width();
    match action {
        TuiEditorHistoryPrevious => editor.history_previous(),
        TuiEditorHistoryNext => editor.history_next(),
        TuiEditorCursorUp => editor.navigate_up(width),
        TuiEditorCursorDown => editor.navigate_down(width),
        TuiEditorPageUp | TuiEditorPageDown => editor.page(action == TuiEditorPageDown, width, 5),
        TuiEditorCursorWordLeft => editor.word_left(),
        TuiEditorCursorWordRight => editor.word_right(),
        TuiEditorCursorLeft => editor.left(),
        TuiEditorCursorRight => editor.right(),
        TuiEditorCursorLineStart => editor.home(),
        TuiEditorCursorLineEnd => editor.end(),
        TuiEditorDeleteWordBackward => editor.kill_word_left(),
        TuiEditorDeleteWordForward => editor.kill_word_right(),
        TuiEditorDeleteToLineStart => editor.kill_to_start(),
        TuiEditorDeleteToLineEnd => editor.kill_to_end(),
        TuiEditorDeleteCharBackward => editor.backspace(),
        TuiEditorDeleteCharForward => editor.delete(),
        TuiEditorUndo => editor.undo(),
        TuiEditorYank => editor.yank()?,
        TuiEditorYankPop => editor.yank_pop()?,
        TuiInputNewLine => editor.insert("\n")?,
        _ => {}
    }
    Ok(())
}

pub(super) fn edit_field(editor: &mut Editor, key: KeyEvent, action: Option<KeyAction>) {
    if let Some(action) = action {
        let _ = edit(editor, action);
    } else if let Some(ch) = printable(key) {
        let _ = editor.type_character(ch);
    }
}

/// Tree and picker fields have tighter byte budgets than the main composer. An
/// insertion from the kill ring can be larger than a single keypress.
pub(super) fn edit_bounded(
    editor: &mut Editor,
    key: KeyEvent,
    action: Option<KeyAction>,
    limit: usize,
) {
    if matches!(action, Some(TuiEditorYank | TuiEditorYankPop)) {
        let before = editor.clone();
        edit_field(editor, key, action);
        if editor.text().len() > limit {
            *editor = before;
        }
        return;
    }
    let extra = match action {
        None => printable(key).map_or(0, char::len_utf8),
        Some(TuiInputNewLine) => 1,
        _ => 0,
    };
    if editor.text().len() + extra <= limit {
        edit_field(editor, key, action);
    }
}

/// A single-line input has its own deletion and movement priority. Multiline fields
/// use editor priority, without the app or its completion menu.
pub(super) fn dialog_key(
    editor: &mut Editor,
    key: KeyEvent,
    keymap: &Keymap,
    single_line: bool,
) -> bool {
    let action = if single_line {
        keymap.first_match(order::INPUT, &key)
    } else {
        keymap.first_enabled(order::CHAT, &key, |action| {
            matches!(action.info().context, Context::Editor | Context::Input)
        })
    };
    if action == Some(TuiInputSubmit)
        || (single_line && key.code == KeyCode::Char('\n') && key.modifiers.is_empty())
    {
        return true;
    }
    if !single_line && action.is_none() && raw_newline(key) {
        let _ = editor.insert("\n");
    } else {
        edit_field(editor, key, action);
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
        assert!(!input.press_clear(now));
        let end = now + DOUBLE_INTERRUPT;
        assert_eq!(input.close_deadline, Some(end));
        assert!(!input.press_clear(end));
        assert_eq!(input.close_deadline, Some(end + DOUBLE_INTERRUPT));
        assert!(input.press_clear(end + DOUBLE_INTERRUPT - Duration::from_millis(1)));
        assert!(input.close_deadline.is_none());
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
