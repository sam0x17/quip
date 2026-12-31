//! The upstream question for a chat whose working directory is missing. In a chat it
//! replaces the editor dock, as `/import`'s questions do. At launch the
//! client shows only the question, as the upstream startup selector does, and then
//! nothing until the chosen chat is shown.

use super::{
    App, Screen,
    dialog::{Selector, SelectorKey},
};
use crate::{
    TerminalMode, TuiError,
    editor::QueuedText,
    network::{Action, DirectoryChoice, DirectoryQuestion, Refused},
    palette::role,
    terminal::TerminalGuard,
    transcript::safe_text,
};
use crossterm::event::KeyEvent;
use quip_runtime::prompt::Attachment;
use quip_types::{QueuedInputKind, SessionId};
use ratatui::text::Line;
use tokio::sync::mpsc;

pub(super) struct Prompt {
    question: Box<DirectoryQuestion>,
    selector: Selector,
    queued: Option<QueuedText>,
    files: Vec<Attachment>,
    next_files: Option<Vec<Attachment>>,
}

/// A refused command waiting for the chat a choice opens.
pub(super) struct Resend {
    source: SessionId,
    queued: Option<QueuedText>,
    files: Vec<Attachment>,
    next_files: Option<Vec<Attachment>>,
    refused: Refused,
    shown: bool,
}

/// How a launch that asked about a missing directory ends before any chat
/// is shown.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LaunchEnd {
    /// Cancel: exit 0 with nothing left on the screen, as upstream does.
    Cancelled,
    /// The upstream red error, and exit 1.
    Failed(String),
}

impl Prompt {
    pub(super) fn rows(&self, width: u16, keymap: &crate::keymap::Keymap) -> Vec<Line<'static>> {
        self.selector.render_with(width, keymap)
    }
}

impl App {
    /// The question's part in the client's loop, after each event or update.
    /// A refused command goes again once the chat chosen for it is shown. A
    /// launch the question ended clears the question from the screen, as upstream
    /// does, and the client exits: quietly after Cancel, otherwise with the upstream
    /// error. Returns whether the client exits.
    pub(super) fn directory_step(
        &mut self,
        actions: &mpsc::Sender<Action>,
        terminal: &mut TerminalGuard,
        layout: TerminalMode,
    ) -> Result<bool, TuiError> {
        self.resend_after_directory(actions);
        let Some(end) = self.launch_end.take() else {
            return Ok(false);
        };
        if layout == TerminalMode::Regular && self.startup_surface() {
            let size = terminal.terminal.size()?;
            terminal.draw_inline(size.width, size.height, Vec::new())?;
        }
        match end {
            LaunchEnd::Cancelled => Ok(true),
            LaunchEnd::Failed(message) => Err(TuiError::Failure(message)),
        }
    }

    /// Whether the launch surface holds only the question, or nothing before
    /// it and while the chat chosen there opens. A launch error with no
    /// question open and no choice on its way shows the chat surface
    /// instead, where it can be retried or the client closed.
    pub(super) fn startup_surface(&self) -> bool {
        self.directory_startup
            && self.session.is_none()
            && (self.directory_prompt.is_some()
                || self.pending
                || !super::render::visible_status(&self.status))
    }

    /// The startup surface: the question, else the worker's status while a
    /// choice is retried.
    pub(super) fn startup_rows(&self, width: u16) -> Vec<Line<'static>> {
        match &self.directory_prompt {
            Some(prompt) => prompt.rows(width, &self.keymap),
            None if super::render::visible_status(&self.status) => {
                vec![Line::styled(safe_text(&self.status), role("muted"))]
            }
            None => Vec::new(),
        }
    }

    /// The worker found the chat's directory missing. A question asked from
    /// the session picker returns to the chat shown, with its draft.
    pub(super) fn ask_directory(&mut self, question: Box<DirectoryQuestion>) {
        let mut queued = None;
        let mut files = Vec::new();
        let mut next_files = None;
        if let Some(refused) = &question.refused {
            // A refusal from a chat no longer shown has nothing to resend.
            if self
                .session
                .as_ref()
                .is_none_or(|session| session.id != question.session_id())
            {
                return;
            }
            // The new draft can quote the same path, or contain a newer
            // snapshot. Keep the original selection, even when empty.
            let text = self.editor.unfinished_draft().0;
            if !text.is_empty() {
                next_files = Some(self.attachments.selected(question.session_id(), text));
            }
            if matches!(refused, Refused::Turn(_)) {
                queued = self.submitted_queue_source.take();
            }
            files = self.take_back(refused, queued);
        }
        self.leave_picker_for_question();
        self.directory_startup = question.startup;
        let selector = Selector::new(question.title.clone(), question.options());
        self.directory_prompt = Some(Prompt {
            question,
            selector,
            queued,
            files,
            next_files,
        });
    }

    /// No choice could be made. At launch the client exits with the error;
    /// in a chat it is the status, and the chat shown stays.
    pub(super) fn directory_failed(&mut self, message: String, startup: bool) {
        if startup {
            self.launch_end = Some(LaunchEnd::Failed(message));
            return;
        }
        self.leave_picker_for_question();
        self.status = safe_text(&message);
    }

    /// The refused command no longer runs: its text returns to the editor,
    /// behind the question, with a prompt's files.
    fn take_back(&mut self, refused: &Refused, queued: Option<QueuedText>) -> Vec<Attachment> {
        let mut submitted = Vec::new();
        match refused {
            Refused::Turn(_) => {
                if let Some((id, files)) = self.attachments.submitted.take() {
                    if self.session.as_ref().is_some_and(|chat| chat.id == id) {
                        submitted.clone_from(&files);
                    }
                    self.attachments.restore(id, files);
                }
            }
            Refused::RunResume => {}
            Refused::Shell(request) => self.shells.retain(|shell| shell.request.id != request.id),
            Refused::Extension(request) => {
                if self.extension_running.as_deref() == Some(request.command.as_str()) {
                    self.extension_running = None;
                }
            }
        }
        let draft = refused.draft();
        if self.editor.is_empty() {
            let _ = self.editor.set_draft(&draft, queued);
        } else {
            self.editor.record_recovered(&draft, queued);
        }
        submitted
    }

    fn leave_picker_for_question(&mut self) {
        self.pending = false;
        self.switching = false;
        self.status.clear();
        self.input.menu.close();
        if self.screen == Screen::Picker {
            if let Some(session) = &self.session {
                self.restore_chat_draft(session.id);
            }
            self.screen = Screen::Chat;
        }
    }

    /// Every key goes to the open question. Returns whether the client exits
    /// at once, as after a second Ctrl+C in a chat; Cancel at launch ends the
    /// client through [`Self::directory_step`].
    pub(super) fn directory_key(
        &mut self,
        key: KeyEvent,
        clear: bool,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        if clear
            && self
                .directory_prompt
                .as_ref()
                .is_some_and(|prompt| !prompt.question.startup)
            && self.clear_dialog(actions)
        {
            return true;
        }
        let Some(prompt) = self.directory_prompt.as_mut() else {
            return false;
        };
        let startup = prompt.question.startup;
        match prompt.selector.key_with(key, &self.keymap) {
            SelectorKey::Confirm => match prompt.selector.selected_index() {
                0 => self.answer_directory(DirectoryChoice::Continue, actions),
                1 => self.answer_directory(DirectoryChoice::Fork, actions),
                _ => self.cancel_directory(),
            },
            SelectorKey::Cancel => self.cancel_directory(),
            SelectorKey::ToggleTools if !startup => self.toggle_tool_output(),
            SelectorKey::ToggleTools | SelectorKey::Moved | SelectorKey::Ignored => {}
        }
        false
    }

    fn answer_directory(&mut self, choice: DirectoryChoice, actions: &mpsc::Sender<Action>) {
        // The question stays open when the choice cannot be sent.
        if actions.capacity() == 0 {
            self.status = "Client queue is busy; try again shortly.".into();
            return;
        }
        if !self.save_draft() {
            return;
        }
        let Some(prompt) = self.directory_prompt.take() else {
            return;
        };
        self.status.clear();
        let resend = prompt.question.refused.clone().map(|refused| Resend {
            source: prompt.question.session_id(),
            queued: prompt.queued,
            files: prompt.files,
            next_files: prompt.next_files,
            refused,
            shown: false,
        });
        self.pending = self.send(
            actions,
            Action::AnswerDirectory {
                question: prompt.question,
                choice,
            },
        );
        self.directory_resend = resend.filter(|_| self.pending);
    }

    /// Upstream exits 0 at launch and keeps the chat shown otherwise.
    fn cancel_directory(&mut self) {
        let Some(prompt) = self.directory_prompt.take() else {
            return;
        };
        if prompt.question.startup {
            self.launch_end = Some(LaunchEnd::Cancelled);
            return;
        }
        // A refused command stays in the editor, with the refusal.
        if prompt.question.refused.is_some() {
            self.status = safe_text(&prompt.question.title);
            return;
        }
        self.status.clear();
        self.transcript.add_notice("Resume cancelled".into(), true);
        self.scroll.scroll_to_end();
    }

    /// A chat was shown: the launch surface is over, and a refused command
    /// waiting for this chat can be sent.
    pub(super) fn directory_attached(&mut self) {
        self.directory_startup = false;
        if let Some(resend) = &mut self.directory_resend {
            if resend.shown {
                // A later attachment cannot inherit a pending retry.
                self.directory_resend = None;
            } else {
                resend.shown = true;
            }
        }
    }

    /// Sends a refused command again once the chat chosen for it is shown:
    /// the same chat after Continue, the fork after Fork, where a prompt's
    /// files move with it. A fork has no run for `/run-resume`. A choice
    /// that failed leaves the command in the editor.
    ///
    /// The command keeps the meaning it had when it was refused. Showing a
    /// chat clears its extension commands and prompt templates until their
    /// lists arrive, so the text is not looked up among them again: a prompt
    /// is sent as a prompt, whose template the worker expands, and an
    /// extension command goes to the extension that was to run it.
    pub(super) fn resend_after_directory(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(resend) = &self.directory_resend else {
            return;
        };
        if !resend.shown {
            if !self.switching {
                self.directory_resend = None;
            }
            return;
        }
        if resend.queued.and_then(QueuedText::id).is_some()
            && self.session.as_ref().is_some_and(|s| s.id == resend.source)
        {
            // Attached resets both snapshots. A borrowed message is safe
            // to retry only once both have arrived for this attachment.
            // A new action or an edit of the refused text cancels the retry.
            let reviewing = if resend.next_files.is_some() {
                // Up can bring the refused message back over the next edit.
                self.editor.queued == resend.queued
            } else {
                self.editor.queued != resend.queued
                    || !matches!(&resend.refused, Refused::Turn(text) if text == self.editor.text())
            };
            if reviewing
                || self.editor.history_draft().is_some()
                || self.attachments.paste.is_some()
                || self.attachments.reading
                || self.input.edit_external
                || self.restoring_inputs
                || self.pending
                || self.switching
                || self.screen != Screen::Chat
            {
                self.directory_resend = None;
                self.transcript.add_notice(
                    "Automatic retry cancelled. Review the queued message before sending.".into(),
                    false,
                );
                return;
            }
            if !self.goal_loaded || self.input_queue.is_none() {
                return;
            }
        }
        let Some(Resend {
            source,
            refused,
            queued,
            files,
            next_files,
            ..
        }) = self.directory_resend.take()
        else {
            return;
        };
        let Some(target) = self.session.as_ref().map(|session| session.id) else {
            return;
        };
        let draft = refused.draft();
        if target != source {
            if queued.and_then(QueuedText::id).is_some() {
                self.transcript
                    .add_error("This message is still queued in the original chat.".into());
                return;
            }
            self.attachments
                .transfer_files(source, target, files.clone());
            if let Some(keep) = &next_files {
                self.attachments.replace(source, keep.clone());
            } else {
                self.attachments.forget(source);
                self.drafts.remove(&source);
                self.saved_queue_sources.remove(&source);
            }
            if refused == Refused::RunResume {
                return;
            }
        }
        // Continue reattaches the same chat. Resend just the refused
        // command, preserving the newer editor and its history.
        let next =
            (target == source && next_files.is_some()).then(|| std::mem::take(&mut self.editor));
        let _ = self.editor.set_draft(&draft, queued);
        match refused {
            Refused::Turn(_) => {
                let sent = self.resend_prompt(actions, files.clone());
                if sent && next.is_some() {
                    self.attachments.discard_submitted(
                        source,
                        &files,
                        next_files.as_deref().unwrap_or_default(),
                    );
                }
            }
            Refused::Extension(request) => {
                self.run_extension_command(
                    request.extension,
                    &request.command,
                    &request.arguments,
                    actions,
                );
            }
            Refused::RunResume | Refused::Shell(_) => {
                self.submit(actions, QueuedInputKind::Steering);
            }
        }
        if let Some(next) = next {
            self.editor = next;
        }
    }

    /// Sends the editor's text as the prompt it was before the refusal,
    /// queued if the chat shown has a turn running by now, or in place of
    /// one paused there, as `submit` does once it knows the text is a prompt.
    fn resend_prompt(&mut self, actions: &mpsc::Sender<Action>, files: Vec<Attachment>) -> bool {
        let (Some(session), Some(branch)) = (self.session.clone(), self.branch.clone()) else {
            return false;
        };
        if self.pending {
            self.transcript
                .add_error("Another command is pending. The prompt was not sent.".into());
            return false;
        }
        let text = self.editor.text().to_owned();
        let id = session.id;
        let submitted = (!files.is_empty()).then(|| (id, files.clone()));
        let action = match self.prompt_action(
            session,
            branch,
            QueuedInputKind::Steering,
            text,
            files,
            self.editor.queued,
        ) {
            Ok(action) => action,
            Err(status) => {
                self.transcript.add_error(status.into());
                return false;
            }
        };
        let queueing = matches!(action, Action::QueueInput { .. });
        if self.send(actions, action) {
            self.submitted_queue_source = self.editor.queued;
            self.attachments.submitted = submitted;
            let text = self.editor.take_prompt(self.editor.queued);
            self.prompt_in_transit = Some((id, text));
            self.pending = true;
            self.scroll.scroll_to_end();
            self.status = if queueing {
                "Queueing prompt..."
            } else if self.agent.is_some() {
                "Sending agent guidance..."
            } else {
                "Submitting prompt..."
            }
            .into();
            true
        } else {
            self.transcript.add_error(self.status.clone());
            false
        }
    }

    /// The upstream status after the chosen chat is shown.
    pub(super) fn directory_notice(&mut self, message: String) {
        self.status.clear();
        self.transcript.add_notice(message, true);
        self.scroll.scroll_to_end();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, drawn_screen, key};
    use super::*;
    use crate::network::Update;
    use crossterm::event::{Event, KeyCode, KeyModifiers};
    use quip_types::*;

    fn question(startup: bool) -> Box<DirectoryQuestion> {
        Box::new(DirectoryQuestion::for_tests(
            SessionId::new(),
            "/gone/project",
            "/here",
            startup,
        ))
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn at_launch_only_the_question_is_shown_and_cancel_exits_quietly() {
        let mut app = App {
            screen: Screen::Picker,
            ..App::default()
        };
        let (tx, mut rx) = mpsc::channel(4);
        app.update(Update::DirectoryMissing(question(true)));
        assert!(app.screen == Screen::Chat);
        let expected = Selector::new(
            "Session cwd does not exist: /gone/project",
            vec![
                "Continue in /here (asks again next time)".into(),
                "Fork into /here (new session ID, original kept)".into(),
                "Cancel".into(),
            ],
        )
        .render(60);
        assert_eq!(text(&app.inline_document(60, 30)), text(&expected));
        let shown = drawn_screen(&mut app, 60, 20);
        let rows: Vec<&str> = shown.lines().map(str::trim_end).collect();
        assert_eq!(rows[0], "─".repeat(60));
        assert_eq!(rows[2], " Session cwd does not exist: /gone/project");
        assert_eq!(rows[4], " → Continue in /here (asks again next time)");
        assert!(
            rows[expected.len()..].iter().all(|row| row.is_empty()),
            "{shown}"
        );

        // Ctrl+O and pastes do nothing at launch; Escape, Ctrl+C and Cancel
        // end the launch quietly, once the loop has cleared the question.
        app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
        app.event(Event::Paste("text".into()), &tx);
        assert!(app.directory_prompt.is_some());
        assert!(app.launch_end.is_none());
        let cancel = |app: &mut App, keys: &[KeyEvent]| {
            app.update(Update::DirectoryMissing(question(true)));
            for key in keys {
                assert!(!app.key(*key, &tx));
            }
            assert!(app.directory_prompt.is_none());
            assert!(app.startup_surface(), "the loop clears the question");
            assert_eq!(app.launch_end.take(), Some(LaunchEnd::Cancelled));
        };
        cancel(&mut app, &[key(KeyCode::Esc, KeyModifiers::NONE)]);
        cancel(&mut app, &[key(KeyCode::Char('c'), KeyModifiers::CONTROL)]);
        let mut keys = vec![key(KeyCode::Up, KeyModifiers::NONE)];
        keys.extend([key(KeyCode::Down, KeyModifiers::NONE); 3]);
        keys.push(key(KeyCode::Enter, KeyModifiers::NONE));
        cancel(&mut app, &keys);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn at_launch_a_choice_hides_the_question_until_the_chat_is_shown() {
        let mut app = App::default();
        let (tx, mut rx) = mpsc::channel(4);
        app.update(Update::DirectoryMissing(question(true)));
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        assert!(matches!(
            rx.try_recv().unwrap(),
            Action::AnswerDirectory { choice: DirectoryChoice::Fork, question } if question.startup
        ));
        assert!(app.pending && app.switching);
        assert!(app.inline_document(60, 30).is_empty());
        // A retried choice shows the worker's status alone.
        app.update(Update::Status(
            "daemon busy. Command receipt pending; reconnecting.".into(),
        ));
        assert_eq!(
            text(&app.inline_document(60, 30)),
            ["daemon busy. Command receipt pending; reconnecting."]
        );
        app.update(Update::DirectoryFailed {
            message:
                "Error: wait for the current response to finish before changing the session tree"
                    .into(),
            startup: true,
        });
        assert!(app.startup_surface(), "the loop clears the question");
        assert_eq!(
            app.launch_end,
            Some(LaunchEnd::Failed(
                "Error: wait for the current response to finish before changing the session tree"
                    .into()
            ))
        );

        let mut app = attached();
        app.update(Update::DirectoryMissing(question(true)));
        assert!(!app.startup_surface(), "a chat is already shown");
    }

    #[test]
    fn a_launch_that_will_ask_draws_nothing_until_the_question_or_an_error() {
        // As `run` starts a launch whose chat's directory is gone.
        let mut app = App {
            directory_startup: true,
            ..App::default()
        };
        app.status = "Connecting to daemon...".into();
        assert!(app.startup_surface());
        assert!(app.inline_document(60, 30).is_empty());
        app.update(Update::DirectoryMissing(question(true)));
        assert_eq!(
            text(&app.inline_document(60, 30))[2],
            " Session cwd does not exist: /gone/project"
        );

        // A launch error with no question shows the chat surface, where the
        // user can retry or leave.
        let mut app = App {
            directory_startup: true,
            ..App::default()
        };
        app.update(Update::Error {
            message: "daemon connection timed out; reconnecting".into(),
            draft: None,
        });
        assert!(!app.startup_surface());
        let shown = text(&app.inline_document(60, 30)).join("\n");
        assert!(
            shown.contains("daemon connection timed out; reconnecting"),
            "{shown}"
        );
        assert!(shown.contains(&format!("{}╮", "─".repeat(49))), "{shown}");
    }

    #[test]
    fn in_a_chat_the_question_replaces_the_editor_and_cancel_keeps_the_chat() {
        let mut app = attached();
        let shown_chat = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("half-written prompt").unwrap();
        app.command("/resume", &tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::Picker));
        app.update(Update::Picker(Vec::new()));
        assert!(app.screen == Screen::Picker);
        app.pending = true;
        app.switching = true;
        app.update(Update::DirectoryMissing(question(false)));
        assert!(app.screen == Screen::Chat);
        assert!(!app.pending && !app.switching);
        assert_eq!(app.editor.text(), "half-written prompt");
        let shown = drawn_screen(&mut app, 70, 24);
        assert!(
            shown.contains(" Session cwd does not exist: /gone/project"),
            "{shown}"
        );
        assert!(
            shown.contains(" → Continue in /here (asks again next time)"),
            "{shown}"
        );
        assert!(!shown.contains("half-written prompt"), "{shown}");

        // Ctrl+O still toggles tool output, as in the upstream in-chat selector.
        let tools = app.tools;
        app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
        assert_eq!(app.tools, !tools);
        for _ in 0..2 {
            app.key(key(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        }
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        assert!(rx.try_recv().is_err());
        assert!(app.directory_prompt.is_none());
        assert_eq!(app.session.as_ref().unwrap().id, shown_chat);
        assert_eq!(app.editor.text(), "half-written prompt");
        assert!(drawn_screen(&mut app, 70, 24).contains("Resume cancelled"));

        // Ctrl+C cancels, and a second one quits, as in the import question.
        app.update(Update::DirectoryMissing(question(false)));
        assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
        assert!(app.directory_prompt.is_none());
        assert!(app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
    }

    #[test]
    fn escape_closes_the_question_before_the_transcript_search() {
        let mut app = attached();
        let (tx, _rx) = mpsc::channel(4);
        app.fullscreen = true;
        app.key(
            key(
                KeyCode::Char('f'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            &tx,
        );
        assert!(app.search.is_some());
        app.update(Update::DirectoryMissing(question(false)));
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(app.directory_prompt.is_none());
        assert!(app.search.is_some());
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(app.search.is_none());
    }

    #[test]
    fn in_a_chat_a_choice_keeps_the_draft_and_its_outcome_is_the_status() {
        let mut app = attached();
        let shown_chat = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("keep me").unwrap();
        app.update(Update::DirectoryMissing(question(false)));
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        assert!(matches!(
            rx.try_recv().unwrap(),
            Action::AnswerDirectory { choice: DirectoryChoice::Continue, question } if !question.startup
        ));
        assert!(app.pending && app.switching);
        assert_eq!(
            app.drafts.get(&shown_chat).map(String::as_str),
            Some("keep me")
        );

        app.update(Update::DirectoryFailed {
            message: "branch contains unresolved read-only imported history".into(),
            startup: false,
        });
        assert!(app.launch_end.is_none());
        assert!(!app.pending && !app.switching);
        assert_eq!(
            app.status,
            "branch contains unresolved read-only imported history"
        );
        assert_eq!(app.editor.text(), "keep me");

        app.update(Update::StatusNotice("Resumed session in /here".into()));
        assert!(drawn_screen(&mut app, 70, 24).contains("Resumed session in /here"));

        // A full client queue keeps the question open.
        let (full, _rx) = mpsc::channel(1);
        full.try_send(Action::Picker).unwrap();
        app.update(Update::DirectoryMissing(question(false)));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &full);
        assert!(app.directory_prompt.is_some());
        assert_eq!(app.status, "Client queue is busy; try again shortly.");
    }

    /// The worker showing `session` after a choice.
    fn show(app: &mut App, session: Session, run: Option<Run>) {
        let branch = Branch {
            id: session.active_branch,
            session_id: session.id,
            head: None,
            context_revision: 1,
        };
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(session),
            branch,
            nodes: Vec::new(),
            run,
            summaries: Vec::new(),
            names: Default::default(),
        });
    }

    fn refused(app: &App, refused: Refused) -> Box<DirectoryQuestion> {
        Box::new(DirectoryQuestion::refused_for_tests(
            app.session.as_ref().unwrap().id,
            refused,
        ))
    }

    fn forked(app: &App) -> Session {
        let mut fork = app.session.clone().unwrap();
        fork.id = SessionId::new();
        fork.root_id = fork.id;
        fork.active_branch = BranchId::new();
        fork
    }

    #[test]
    fn a_refused_prompt_waits_in_the_editor_and_cancel_shows_the_refusal() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        app.editor.set_text("my prompt").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::Submit { .. }));
        assert!(app.pending && app.editor.is_empty());
        app.update(Update::DirectoryMissing(refused(
            &app,
            Refused::Turn("my prompt".into()),
        )));
        assert!(!app.pending);
        assert_eq!(app.editor.text(), "my prompt");
        assert!(app.directory_prompt.is_some());
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert_eq!(app.status, "Session cwd does not exist: /gone/project");
        assert_eq!(app.editor.text(), "my prompt");
        assert!(!drawn_screen(&mut app, 70, 24).contains("Resume cancelled"));
        assert!(rx.try_recv().is_err());

        // A refusal from a chat no longer shown asks nothing.
        let stale = DirectoryQuestion::refused_for_tests(SessionId::new(), Refused::RunResume);
        app.update(Update::DirectoryMissing(Box::new(stale)));
        assert!(app.directory_prompt.is_none());
    }

    /// The chat's `/hello` extension command and `/review` template, which
    /// showing a chat clears until its lists arrive again.
    fn with_commands(app: &mut App) {
        app.extension_commands = vec![ExtensionCommandInfo {
            extension: "greeter".into(),
            name: "hello".into(),
            description: "Say hello".into(),
            argument_hint: None,
        }];
        app.resources.templates = vec![PromptTemplateInfo {
            name: "review".into(),
            description: "Review changes".into(),
            argument_hint: None,
            path: "/project/.quip/prompts/review.md".into(),
            scope: Default::default(),
        }];
    }

    fn hello(session_id: SessionId) -> Refused {
        Refused::Extension(ExtensionCommandRequest {
            session_id,
            extension: "greeter".into(),
            command: "hello".into(),
            arguments: "Ada".into(),
        })
    }

    /// What a resent command sent, as `kind`, `session` and its text.
    fn resent(action: Action) -> (&'static str, SessionId, String) {
        match action {
            Action::Submit { session, text, .. } => ("prompt", session.id, text),
            Action::RunShell(request) => ("shell", request.session_id, request.command),
            Action::RunExtensionCommand(request) => (
                "extension",
                request.session_id,
                format!(
                    "{} {} {}",
                    request.extension, request.command, request.arguments
                ),
            ),
            _ => panic!("unexpected action"),
        }
    }

    #[test]
    fn after_continue_the_refused_prompt_is_sent_again_in_the_same_chat() {
        for (refusal, expected) in [
            (Refused::Turn("my prompt".into()), ("prompt", "my prompt")),
            (
                Refused::Turn("/review src".into()),
                ("prompt", "/review src"),
            ),
            (hello(SessionId::new()), ("extension", "greeter hello Ada")),
        ] {
            let mut app = attached();
            with_commands(&mut app);
            let session = app.session.clone().unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            app.update(Update::DirectoryMissing(refused(&app, refusal)));
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(
                rx.try_recv().unwrap(),
                Action::AnswerDirectory {
                    choice: DirectoryChoice::Continue,
                    ..
                }
            ));
            assert!(app.switching);
            app.resend_after_directory(&tx);
            assert!(
                rx.try_recv().is_err(),
                "nothing is sent before the chat is shown"
            );
            // Showing the chat clears its commands and templates until
            // their lists arrive again; the command keeps its meaning.
            show(&mut app, session.clone(), None);
            app.resend_after_directory(&tx);
            let (kind, target, text) = resent(rx.try_recv().unwrap());
            assert_eq!((kind, text.as_str()), expected, "{}", app.status);
            assert_eq!(target, session.id);
            assert!(app.editor.is_empty());
            assert!(app.directory_resend.is_none());
            app.resend_after_directory(&tx);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn reattaching_for_a_refusal_preserves_a_separate_draft_and_its_files() {
        for fork in [false, true] {
            let mut app = attached();
            let source = app.session.clone().unwrap();
            let first = Attachment::text("[first]".into(), "one".into());
            let second = Attachment::text("[second]".into(), "two".into());
            let (tx, mut rx) = mpsc::channel(4);
            app.attachments.submitted = Some((source.id, vec![first.clone()]));
            app.attachments.restore(source.id, vec![second.clone()]);
            app.editor.record_history("older");
            app.editor
                .set_draft("next [second]", Some(QueuedText::Literal))
                .unwrap();
            app.editor.history_previous();
            app.update(Update::DirectoryMissing(refused(
                &app,
                Refused::Turn("original [first]".into()),
            )));
            if fork {
                app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
            }
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::AnswerDirectory { .. })));
            let target = if fork { forked(&app) } else { source.clone() };
            show(&mut app, target.clone(), None);
            app.resend_after_directory(&tx);
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::Submit { session, text, attachments, .. })
                    if session.id == target.id && text == "original [first]" && attachments == vec![first]
            ));
            app.update(Update::Accepted);
            if fork {
                assert!(app.editor.is_empty());
                show(&mut app, source.clone(), None);
            }
            assert_eq!(app.editor.text(), "next [second]");
            assert_eq!(app.editor.queued, Some(QueuedText::Literal));
            assert!(app.attachments.selected(source.id, "both [first] [second]") == vec![second]);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn directory_retry_never_attaches_a_file_from_the_next_edit() {
        for fork in [false, true] {
            for had_file in [false, true] {
                let mut app = attached();
                let source = app.session.clone().unwrap();
                let (tx, mut rx) = mpsc::channel(4);
                let label = "/draft/readme.txt";
                let original: Vec<_> = had_file
                    .then(|| Attachment::text(label.into(), "old".into()))
                    .into_iter()
                    .collect();
                let recent = Attachment::text(label.into(), "new".into());
                if had_file {
                    app.attachments.submitted = Some((source.id, original.clone()));
                }
                app.attachments.restore(source.id, vec![recent.clone()]);
                app.editor.set_text("later /draft/readme.txt").unwrap();
                app.update(Update::DirectoryMissing(refused(
                    &app,
                    Refused::Turn("review /draft/readme.txt".into()),
                )));
                if fork {
                    app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
                }
                app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
                assert!(matches!(rx.try_recv(), Ok(Action::AnswerDirectory { .. })));
                let target = if fork { forked(&app) } else { source.clone() };
                show(&mut app, target.clone(), None);
                app.resend_after_directory(&tx);
                assert!(
                    matches!(rx.try_recv(), Ok(Action::Submit { session, attachments, .. })
                    if session.id == target.id && attachments == original)
                );
                app.update(Update::Accepted);
                if fork {
                    show(&mut app, source.clone(), None);
                }
                assert_eq!(app.editor.text(), "later /draft/readme.txt");
                assert!(app.attachments.selected(source.id, app.editor.text()) == vec![recent]);
                assert!(rx.try_recv().is_err());
            }
        }
    }

    #[test]
    fn borrowed_directory_retry_requires_the_same_goal_and_queue_on_reattachment() {
        for goal_first in [false, true] {
            for changed in [false, true] {
                let mut app = attached();
                let session = app.session.clone().unwrap();
                let (tx, mut rx) = mpsc::channel(4);
                let draft = QueuedDraftId {
                    input_id: NodeId::new(),
                    goal_id: GoalId::new(),
                };
                let borrowed = QueuedText::Borrowed(draft);
                app.submitted_queue_source = Some(borrowed);
                let later = Attachment::text("[second]".into(), "two".into());
                app.attachments.restore(session.id, vec![later.clone()]);
                app.editor.set_text("later [second]").unwrap();
                app.update(Update::DirectoryMissing(refused(
                    &app,
                    Refused::Turn("original".into()),
                )));
                app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
                assert!(matches!(rx.try_recv(), Ok(Action::AnswerDirectory { .. })));
                show(&mut app, session.clone(), None);
                app.resend_after_directory(&tx);
                assert!(rx.try_recv().is_err());
                app.update(Update::StatusNotice("Resumed session in /here".into()));
                app.resend_after_directory(&tx);
                let goal = Update::GoalCard {
                    session_id: session.id,
                    goal: Some(GoalCard {
                        id: Some(draft.goal_id),
                        status: GoalStatusKind::Blocked,
                        objective: "finish".into(),
                        blocked_on: None,
                    }),
                };
                let queue = Update::InputQueue {
                    branch_id: session.active_branch,
                    items: vec![QueuedInputPreview {
                        images: Vec::new(),
                        observer_reply: false,
                        reply_during_tool: None,
                        waiting_for_workspace: false,
                        id: Some(if changed {
                            NodeId::new()
                        } else {
                            draft.input_id
                        }),
                        goal_id: None,
                        kind: QueuedInputKind::Steering,
                        preview: "original".into(),
                    }],
                };
                let (first, second) = if goal_first {
                    (goal, queue)
                } else {
                    (queue, goal)
                };
                app.update(first);
                app.resend_after_directory(&tx);
                assert!(rx.try_recv().is_err());
                app.update(second);
                app.resend_after_directory(&tx);
                assert!(app.directory_resend.is_none());
                if changed {
                    app.update(Update::StatusNotice("Directory ready".into()));
                    assert!(drawn_screen(&mut app, 120, 24).contains("queue or goal changed"));
                } else {
                    assert!(
                        matches!(rx.try_recv(), Ok(Action::Submit { text, from_queue, attachments, .. })
                        if text == "original" && from_queue == Some(borrowed) && attachments.is_empty())
                    );
                    app.update(Update::Accepted);
                }
                app.resend_after_directory(&tx);
                assert!(rx.try_recv().is_err());
                assert_eq!(app.editor.text(), "later [second]");
                assert!(app.attachments.selected(session.id, app.editor.text()) == vec![later]);
            }
        }
    }

    #[test]
    fn reviewing_a_borrowed_message_or_adding_a_file_cancels_the_retry() {
        use super::super::attachments::Paste;
        for (recall, reading) in [(true, false), (false, false), (false, true)] {
            let mut app = attached();
            let session = app.session.clone().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let draft = QueuedDraftId {
                input_id: NodeId::new(),
                goal_id: GoalId::new(),
            };
            let borrowed = QueuedText::Borrowed(draft);
            app.submitted_queue_source = Some(borrowed);
            if recall {
                app.editor.set_text("next").unwrap();
            }
            app.update(Update::DirectoryMissing(refused(
                &app,
                Refused::Turn("original".into()),
            )));
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::AnswerDirectory { .. })));
            show(&mut app, session.clone(), None);
            app.resend_after_directory(&tx);
            assert!(app.directory_resend.is_some());
            if recall {
                app.editor.navigate_up(80);
                app.editor.navigate_up(80);
                assert_eq!(app.editor.text(), "original");
                app.editor.end();
                app.editor.insert(" revised").unwrap();
            } else if reading {
                app.attachments.reading = true;
            } else {
                app.attachments.paste = Some(Paste::Clipboard);
            }
            app.resend_after_directory(&tx);
            assert!(app.directory_resend.is_none());
            assert_eq!(app.editor.queued, Some(borrowed));
            let expected = if recall {
                "original revised"
            } else {
                "original"
            };
            assert_eq!(app.editor.text(), expected);
            app.attachments.paste = None;
            app.attachments.reading = false;
            app.update(Update::GoalCard {
                session_id: session.id,
                goal: Some(GoalCard {
                    id: Some(draft.goal_id),
                    status: GoalStatusKind::Blocked,
                    objective: "finish".into(),
                    blocked_on: None,
                }),
            });
            app.update(Update::InputQueue {
                branch_id: session.active_branch,
                items: vec![QueuedInputPreview {
                    images: Vec::new(),
                    observer_reply: false,
                    reply_during_tool: None,
                    waiting_for_workspace: false,
                    id: Some(draft.input_id),
                    goal_id: None,
                    kind: QueuedInputKind::Steering,
                    preview: "original".into(),
                }],
            });
            assert!(app.can_send_draft(session.active_branch, draft));
            app.resend_after_directory(&tx);
            assert!(rx.try_recv().is_err());
            assert_eq!(app.editor.text(), expected);
        }
    }

    #[test]
    fn a_fork_cannot_consume_a_borrowed_message_or_its_files() {
        let mut app = attached();
        let source = app.session.clone().unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let draft = QueuedDraftId {
            input_id: NodeId::new(),
            goal_id: GoalId::new(),
        };
        let borrowed = QueuedText::Borrowed(draft);
        let file = Attachment::text("[first]".into(), "data".into());
        app.attachments.submitted = Some((source.id, vec![file.clone()]));
        app.submitted_queue_source = Some(borrowed);
        app.update(Update::DirectoryMissing(refused(
            &app,
            Refused::Turn("review [first]".into()),
        )));
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::AnswerDirectory { .. })));
        let target = forked(&app);
        show(&mut app, target.clone(), None);
        app.resend_after_directory(&tx);
        app.update(Update::StatusNotice("Directory ready".into()));
        assert!(rx.try_recv().is_err());
        assert!(app.editor.is_empty());
        assert!(app.attachments.selected(target.id, "[first]").is_empty());
        assert!(drawn_screen(&mut app, 120, 24).contains("still queued in the original chat"));
        show(&mut app, source.clone(), None);
        assert_eq!(app.editor.queued, Some(borrowed));
        assert_eq!(app.editor.text(), "review [first]");
        assert!(app.attachments.selected(source.id, app.editor.text()) == vec![file]);
    }

    #[test]
    fn after_fork_the_refused_command_runs_in_the_fork() {
        for (refusal, expected) in [
            (Refused::Turn("my prompt".into()), "prompt"),
            (Refused::Turn("/review src".into()), "template"),
            (Refused::RunResume, "nothing"),
            (
                Refused::Shell(UserShellRequest {
                    id: CommandId::new(),
                    session_id: SessionId::new(),
                    branch_id: BranchId::new(),
                    command: "ls".into(),
                    exclude_from_context: false,
                }),
                "shell",
            ),
            (hello(SessionId::new()), "extension"),
        ] {
            let mut app = attached();
            with_commands(&mut app);
            let source = app.session.as_ref().unwrap().id;
            let (tx, mut rx) = mpsc::channel(8);
            app.update(Update::DirectoryMissing(refused(&app, refusal)));
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(
                rx.try_recv().unwrap(),
                Action::AnswerDirectory {
                    choice: DirectoryChoice::Fork,
                    ..
                }
            ));
            let fork = forked(&app);
            show(&mut app, fork.clone(), None);
            app.resend_after_directory(&tx);
            assert!(
                !app.drafts.contains_key(&source),
                "the draft moved to the fork"
            );
            match (expected, rx.try_recv()) {
                ("prompt", Ok(Action::Submit { session, text, .. })) => {
                    assert_eq!(session.id, fork.id);
                    assert_eq!(text, "my prompt");
                }
                ("template", Ok(Action::Submit { session, text, .. })) => {
                    assert_eq!(session.id, fork.id);
                    assert_eq!(text, "/review src");
                }
                ("nothing", Err(_)) => assert!(app.editor.is_empty()),
                ("shell", Ok(Action::RunShell(request))) => {
                    assert_eq!(request.session_id, fork.id);
                    assert_eq!(request.command, "ls");
                }
                ("extension", Ok(Action::RunExtensionCommand(request))) => {
                    assert_eq!(request.session_id, fork.id);
                    assert_eq!(request.extension, "greeter");
                    assert_eq!(request.command, "hello");
                    assert_eq!(request.arguments, "Ada");
                    assert_eq!(app.extension_running.as_deref(), Some("hello"));
                }
                (expected, _) => panic!("expected {expected}; status {:?}", app.status),
            }
            assert!(app.editor.is_empty(), "{expected}: {}", app.editor.text());
        }
    }

    #[test]
    fn continue_resumes_the_refused_run_and_a_failed_choice_keeps_the_command() {
        let mut app = attached();
        let session = app.session.clone().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let run = Run {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
            epoch: 2,
            state: RunState::Paused,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            attempt_started_at: None,
            model_retry: None,
            final_response: None,
        };
        app.update(Update::DirectoryMissing(refused(&app, Refused::RunResume)));
        assert_eq!(app.editor.text(), "/run-resume");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        rx.try_recv().unwrap();
        show(&mut app, session.clone(), Some(run.clone()));
        app.resend_after_directory(&tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::Resume(resumed) if resumed == run));

        // A refused choice drops the resend and leaves the command.
        app.update(Update::Accepted);
        app.update(Update::DirectoryMissing(refused(
            &app,
            Refused::Turn("again".into()),
        )));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        rx.try_recv().unwrap();
        app.update(Update::DirectoryFailed {
            message: "Session cwd does not exist: /gone/project".into(),
            startup: false,
        });
        app.resend_after_directory(&tx);
        assert!(app.directory_resend.is_none());
        show(&mut app, session, None);
        app.resend_after_directory(&tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_refused_shell_or_extension_command_drops_its_running_state() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        app.editor.set_text("!ls").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let Ok(Action::RunShell(request)) = rx.try_recv() else {
            panic!("expected a shell command");
        };
        assert!(app.running_shell().is_some());
        app.update(Update::DirectoryMissing(refused(
            &app,
            Refused::Shell(request),
        )));
        assert!(app.running_shell().is_none());
        assert_eq!(app.editor.text(), "!ls");
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);

        let session_id = app.session.as_ref().unwrap().id;
        app.extension_running = Some("hello".into());
        app.editor.clear();
        app.update(Update::DirectoryMissing(refused(
            &app,
            Refused::Extension(ExtensionCommandRequest {
                session_id,
                extension: "hello".into(),
                command: "hello".into(),
                arguments: "Ada".into(),
            }),
        )));
        assert!(app.extension_running.is_none());
        assert_eq!(app.editor.text(), "/hello Ada");
    }

    #[test]
    fn a_chat_continued_without_an_environment_shows_the_upstream_status_and_the_binding_hint() {
        let mut app = attached();
        let session = app.session.clone().unwrap();
        show(&mut app, session, None);
        app.update(Update::StatusNotice("Resumed session in /here".into()));
        app.update(Update::Status(
            "This chat has no captured environment. Use /env refresh to bind this terminal's environment."
                .into(),
        ));
        let shown = drawn_screen(&mut app, 110, 24);
        assert!(shown.contains("Resumed session in /here"), "{shown}");
        assert!(
            shown.contains(
                "This chat has no captured environment. Use /env refresh to bind this terminal's environment."
            ),
            "{shown}"
        );
    }
}
