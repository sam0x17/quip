//! Keep the already parsed first action in the editor process until the
//! worker confirms a saved session with its model settings applied. Never
//! reparse a file name, a literal slash prompt or a shell command.
use super::*;

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SessionId>,
    pub(super) opening: Option<SessionId>,
    entered: Option<String>,
    early_save: Option<EarlySave>,
    first: Option<(SessionId, Box<Action>)>,
    shell_cancelled: bool,
}

/// The saved chat has a separate trust check. A question during the
/// handoff permanently cancels this send, even if answered elsewhere.
enum EarlySave {
    Waiting,
    Checked,
    Interrupted,
}

impl State {
    pub(super) fn launch(opening: Option<SessionId>) -> Self {
        Self {
            opening,
            ..Self::default()
        }
    }

    pub(super) fn cancel_shell(&mut self) -> bool {
        if self
            .first
            .as_ref()
            .is_some_and(|(_, action)| matches!(action.as_ref(), Action::RunShell(_)))
        {
            self.shell_cancelled = true;
            return true;
        }
        false
    }

    pub(super) fn saving(&self, id: SessionId) -> bool {
        self.first.as_ref().is_some_and(|(target, _)| *target == id)
    }
}

pub(super) fn owner(action: &Action) -> Option<SessionId> {
    match action {
        Action::Submit { session, .. } => Some(session.id),
        Action::Goal {
            session_id,
            action: goal::Action::Create(_) | goal::Action::Queue(_),
            ..
        } => Some(*session_id),
        Action::RunShell(request) => Some(request.session_id),
        _ => None,
    }
}

const OPENING: &str = "Opening chat. Further input cancels the pending send.";

impl App {
    fn can_wait_for_open(&self) -> bool {
        self.fresh.opening.is_some()
            && self.session.is_none()
            && self.branch.is_none()
            && self.screen == Screen::Chat
            && !self.dialog_open()
            && self.search.is_none()
            && !self.pending
            && !self.switching
            && !self.restoring_inputs
            && self.editor.queued.is_none()
            && self.attachments.is_empty()
    }

    pub(super) fn enter_while_opening(&mut self, kind: QueuedInputKind, text: String) {
        let input = text.trim_start();
        if kind != QueuedInputKind::Steering
            || !self.can_wait_for_open()
            || input.starts_with(['/', '!'])
        {
            self.status = "Attach or create a chat before sending a prompt.".into();
        } else if !self.defer_chat_switch() {
            self.fresh.entered = Some(text);
            self.status = OPENING.into();
        }
    }

    pub(super) fn cancel_early_enter(&mut self) {
        if self.fresh.entered.take().is_some() && self.status == OPENING {
            self.status.clear();
        }
    }

    pub(super) fn paste_before_open(&mut self) {
        self.end_opening();
        self.status = "Paste the attachment again once the chat opens.".into();
    }

    pub(super) fn end_opening(&mut self) {
        self.cancel_early_enter();
        self.fresh.opening = None;
    }

    pub(super) fn submit_early(&mut self, actions: &mpsc::Sender<Action>) {
        self.submit(actions, QueuedInputKind::Steering);
        if self.fresh.first.is_some() {
            self.fresh.early_save = Some(EarlySave::Waiting);
        }
    }

    /// Only a clean first attach for this launch can consume Enter. A
    /// refusal, trust question or change of target ends the opportunity
    /// even if a retry later attaches the very same chat.
    pub(super) fn opening_enter(&mut self, update: &Update) -> Option<String> {
        if self.fresh.early_save.is_some() {
            match update {
                Update::TrustQuestion { .. } => {
                    self.fresh.early_save = Some(EarlySave::Interrupted);
                }
                Update::Trust {
                    view,
                    read: network::trust::Read::Attached,
                } if self.fresh.saving(view.session_id)
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.id == view.session_id)
                    && matches!(self.fresh.early_save, Some(EarlySave::Waiting))
                    && network::trust::checked_for_send(view) =>
                {
                    self.fresh.early_save = Some(EarlySave::Checked);
                }
                _ => {}
            }
        }
        let target = self.fresh.opening?;
        match update {
            Update::Totals { session_id, .. } if *session_id == target => {}
            Update::ToolPatchSupport(_) | Update::ServiceNotice(_) | Update::Connection(None) => {}
            Update::Fresh { id, ready: true } if *id == target && self.fresh.id.is_none() => {}
            Update::Attached {
                session,
                branch,
                ephemeral: true,
                run: None,
                nodes,
                ..
            } if self.can_wait_for_open()
                && self.fresh.id == Some(target)
                && session.id == target
                && session.root_id == target
                && session.parent_id.is_none()
                && !session.archived
                && session.active_branch == branch.id
                && branch.session_id == target
                && branch.head.is_none()
                && nodes.is_empty() =>
            {
                self.fresh.opening = None;
                return self.fresh.entered.take();
            }
            _ => self.end_opening(),
        }
        None
    }

    /// Attaching a new chat drops the current model queue. A first save
    /// carries over only acknowledged changes, and an anonymous chat can
    /// open with the previous permissions if a revocation is still saving.
    pub(super) fn chat_settings_pending(&self) -> bool {
        self.chat_change_pending()
            || self.saving_permissions()
            || self.preference_writes.saving_chat_level()
    }

    pub(super) fn defer_chat_switch(&mut self) -> bool {
        if self.defer_for_first_goal() {
            return true;
        }
        if self.chat_settings_pending() {
            self.status =
                "Saving chat settings. Draft preserved. Press Enter again after the save.".into();
            return true;
        }
        false
    }

    pub(super) fn stage_first(
        &mut self,
        actions: &mpsc::Sender<Action>,
        draft: SessionId,
        action: Action,
    ) -> bool {
        if self.fresh.first.is_some() || self.session.as_ref().is_none_or(|s| s.id != draft) {
            self.status = "Waiting for the current chat to open.".into();
            return false;
        }
        if self.defer_chat_switch() {
            return false;
        }
        let target = SessionId::new();
        if actions
            .try_send(Action::SaveFirst { draft, target })
            .is_err()
        {
            self.status = "Client queue is busy; try again shortly.".into();
            return false;
        }
        self.fresh.first = Some((target, Box::new(action)));
        self.fresh.shell_cancelled = false;
        self.pending = true;
        self.switching = true;
        true
    }

    pub(super) fn bind_first(&mut self, id: SessionId, ephemeral: bool) -> bool {
        if self.fresh.id == Some(id) && ephemeral {
            return false;
        }
        let first = !ephemeral && self.fresh.saving(id);
        if let Some(draft) = self.fresh.id.take() {
            self.attachments.forget(draft);
            if first
                && let Some((submitted, _)) = &mut self.attachments.submitted
                && *submitted == draft
            {
                *submitted = id;
            }
        }
        if !first {
            self.fresh.first = None;
            self.fresh.early_save = None;
        }
        first
    }

    pub(super) fn reject_first(&mut self) -> Option<String> {
        let (_, action) = self.fresh.first.take()?;
        self.fresh.early_save = None;
        self.input.goal_pause = None;
        match *action {
            Action::Submit { text, .. } => Some(text),
            Action::Goal { draft, .. } => Some(draft),
            Action::RunShell(request) => {
                self.shells.retain(|shell| shell.request.id != request.id);
                let prefix = if request.exclude_from_context {
                    "!!"
                } else {
                    "!"
                };
                Some(format!("{prefix}{}", request.command))
            }
            _ => None,
        }
    }

    pub(super) fn send_first(&mut self, id: SessionId, actions: &mpsc::Sender<Action>) {
        if !self.fresh.saving(id) {
            return;
        }
        let (Some(session), Some(branch)) = (&self.session, &self.branch) else {
            return;
        };
        if self.ephemeral
            || session.id != id
            || session.active_branch != branch.id
            || branch.session_id != id
            || branch.head.is_some()
            || self.run.is_some()
        {
            self.update(Update::Error {
                message: "The chat changed. Review your draft before sending.".into(),
                draft: None,
            });
            return;
        }
        if matches!(
            self.fresh.early_save.take(),
            Some(EarlySave::Waiting | EarlySave::Interrupted)
        ) {
            self.update(Update::Error {
                message: "Project trust needs review. Press Enter again to send your draft.".into(),
                draft: None,
            });
            return;
        }
        let Some((target, action)) = self.fresh.first.take() else {
            return;
        };
        let mut action = *action;
        self.pending = true;
        self.switching = false;
        match &mut action {
            Action::Submit {
                session: saved,
                branch: active,
                ..
            } => {
                *saved = session.clone();
                *active = branch.clone();
            }
            Action::Goal { session_id, .. } => *session_id = id,
            Action::RunShell(request) => {
                if self.fresh.shell_cancelled {
                    self.shells.retain(|shell| shell.request.id != request.id);
                    self.pending = false;
                    self.status = "Shell command cancelled.".into();
                    return;
                }
                request.session_id = id;
                request.branch_id = branch.id;
                if let Some(card) = self
                    .shells
                    .iter_mut()
                    .find(|card| card.request.id == request.id)
                {
                    card.request = request.clone();
                }
                self.pending = false;
            }
            _ => unreachable!("only first actions can be staged"),
        }
        if let Err(error) = actions.try_send(action) {
            self.fresh.first = Some((target, Box::new(error.into_inner())));
            self.update(Update::Error {
                message: "Client queue is busy; try again shortly.".into(),
                draft: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{attached, chat_model_update, key, model_state, sent_change};
    use quip_runtime::prompt::Attachment;

    fn binding(id: SessionId, ephemeral: bool) -> Update {
        let mut session = attached().session.unwrap();
        session.id = id;
        session.root_id = id;
        session.active_branch = BranchId::new();
        let branch = Branch {
            id: session.active_branch,
            session_id: id,
            head: None,
            context_revision: 1,
        };
        Update::Attached {
            session: Box::new(session),
            branch,
            ephemeral,
            run: None,
            nodes: Vec::new(),
            names: Default::default(),
            summaries: Vec::new(),
        }
    }

    fn bind(app: &mut App, id: SessionId, ephemeral: bool) {
        app.update(binding(id, ephemeral));
    }

    fn blank() -> App {
        let mut app = attached();
        let id = SessionId::new();
        app.update(Update::Fresh { id, ready: true });
        bind(&mut app, id, true);
        app
    }

    fn enter(app: &mut App, text: &str, tx: &mpsc::Sender<Action>) {
        app.editor.set_text(text).unwrap();
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), tx));
    }

    fn saving(app: &App, rx: &mut mpsc::Receiver<Action>) -> SessionId {
        let Action::SaveFirst { draft, target } = rx.try_recv().unwrap() else {
            panic!("expected first save")
        };
        assert_eq!(Some(draft), app.fresh.id);
        assert_ne!(target, draft);
        assert!(app.pending && app.switching && app.editor.is_empty());
        assert!(rx.try_recv().is_err());
        target
    }

    fn opening(id: SessionId) -> App {
        App {
            fresh: State::launch(Some(id)),
            ..App::default()
        }
    }

    fn project(session_id: SessionId, prompt: Option<TrustPromptReason>) -> Box<ProjectTrustView> {
        Box::new(ProjectTrustView {
            session_id,
            root: "/project".into(),
            parent: None,
            saved: None,
            session_grant: None,
            folder: FolderDecision {
                trusted: false,
                source: DecisionSource::Undecided,
            },
            effective_trusted: false,
            child_of: None,
            policy: DefaultProjectTrust::Ask,
            prompt,
            manifest_digest: "test".into(),
            resources: vec![],
            omitted_resources: 0,
            diagnostics: vec![],
            store_problem: None,
        })
    }

    fn checked_project(id: SessionId) -> Update {
        Update::Trust {
            view: project(id, None),
            read: crate::network::trust::Read::Attached,
        }
    }

    fn next_action(rx: &mut mpsc::Receiver<Action>) -> Option<Action> {
        // The ordinary attach step asks for visible patches even on an empty page.
        std::iter::from_fn(|| rx.try_recv().ok())
            .find(|action| !matches!(action, Action::ToolPatches { .. }))
    }

    #[test]
    fn early_enter_sends_once_before_during_or_after_a_fresh_bind() {
        for stage in 0..=2 {
            let id = SessionId::new();
            let mut app = opening(id);
            let (tx, mut rx) = mpsc::channel(8);
            if stage >= 1 {
                app.worker_update(Update::Fresh { id, ready: true }, &tx);
            }
            if stage == 2 {
                app.worker_update(binding(id, true), &tx);
            }
            let message = "Explain src/lib.rs";
            for c in message.chars() {
                app.key(key(KeyCode::Char(c), KeyModifiers::NONE), &tx);
            }
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            if stage < 2 {
                assert_eq!(app.status, OPENING);
                assert_eq!(app.editor.text(), message);
                assert!(next_action(&mut rx).is_none());
                if stage == 1 {
                    // An extra Enter before binding cannot request another turn.
                    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
                } else {
                    app.worker_update(
                        Update::Totals {
                            session_id: id,
                            usage: None,
                            counting: false,
                        },
                        &tx,
                    );
                    app.worker_update(Update::Fresh { id, ready: true }, &tx);
                }
                app.worker_update(binding(id, true), &tx);
            }
            let Some(Action::SaveFirst { draft, target }) = next_action(&mut rx) else {
                panic!("expected first save")
            };
            assert_eq!(draft, id);
            assert_ne!(target, id);
            assert!(app.pending && app.switching && app.editor.is_empty());
            assert!(next_action(&mut rx).is_none());
            app.worker_update(binding(target, false), &tx);
            app.worker_update(checked_project(target), &tx);
            app.worker_update(Update::FirstReady(target), &tx);
            app.worker_update(Update::FirstReady(target), &tx);
            assert!(matches!(next_action(&mut rx), Some(Action::Submit {
                session, branch, text, attachments, from_queue: None, supersede: None,
            }) if session.id == target && branch.session_id == target
                && session.active_branch == branch.id && text == message && attachments.is_empty()));
            assert!(next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn early_enter_requires_uninterrupted_project_checks_on_the_saved_chat() {
        for case in [
            "question",
            "unavailable",
            "wrong chat",
            "prompt",
            "read error",
        ] {
            let id = SessionId::new();
            let mut app = opening(id);
            let (tx, mut rx) = mpsc::channel(16);
            let draft = "early λ\nwith spaces  ";
            enter(&mut app, draft, &tx);
            app.worker_update(Update::Fresh { id, ready: true }, &tx);
            app.worker_update(binding(id, true), &tx);
            let Some(Action::SaveFirst { target, .. }) = next_action(&mut rx) else {
                panic!("expected first save")
            };
            if case == "question" {
                app.worker_update(
                    Update::TrustQuestion {
                        view: project(target, Some(TrustPromptReason::FirstSeen)),
                        status: None,
                    },
                    &tx,
                );
                assert!(app.trust_open());
                assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx));
                assert!(
                    matches!(next_action(&mut rx),Some(Action::TrustCancel { session_id, .. }) if session_id == target)
                );
                app.worker_update(Update::TrustAnswered(target), &tx);
            }
            app.worker_update(binding(target, false), &tx);
            if case != "unavailable" {
                let mut update = checked_project(if case == "wrong chat" { id } else { target });
                let Update::Trust { view, .. } = &mut update else {
                    unreachable!()
                };
                if case == "prompt" {
                    view.prompt = Some(TrustPromptReason::FirstSeen);
                }
                if case == "read error" {
                    view.store_problem = Some("unavailable".into());
                }
                app.worker_update(update, &tx);
            }
            app.worker_update(Update::FirstReady(target), &tx);
            app.worker_update(Update::FirstReady(target), &tx);
            assert!(next_action(&mut rx).is_none(), "{case}");
            assert_eq!(app.editor.text(), draft, "{case}");
            assert!(!app.pending && !app.switching && app.fresh.first.is_none());
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(
                matches!(next_action(&mut rx),Some(Action::Submit { text, .. }) if text == draft)
            );
            assert!(next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn early_enter_does_not_replay_an_edit_cancelled_send_or_refused_attach() {
        for case in [
            "edit", "undo", "escape", "clear", "paste", "navigate", "error", "trust", "settings",
            "target", "branch", "child", "saved", "missing", "file", "reading",
        ] {
            let id = SessionId::new();
            let mut app = opening(id);
            let (tx, mut rx) = mpsc::channel(8);
            enter(&mut app, "early", &tx);
            assert_eq!(app.status, OPENING);
            let mut update = binding(id, case != "saved");
            let Update::Attached {
                session, branch, ..
            } = &mut update
            else {
                unreachable!()
            };
            match case {
                "edit" => app.editor.set_text("changed").unwrap(),
                "undo" => {
                    app.key(key(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
                    app.key(key(KeyCode::Backspace, KeyModifiers::NONE), &tx);
                    assert_eq!(app.editor.text(), "early");
                }
                "escape" => {
                    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
                }
                "clear" => {
                    app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx);
                }
                "paste" => {
                    app.event(Event::Paste(" updated".into()), &tx);
                }
                "navigate" => {
                    assert!(app.send(&tx, Action::Picker));
                    assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
                    app.switching = false;
                }
                "error" => {
                    app.worker_update(
                        Update::Error {
                            message: "attach refused".into(),
                            draft: None,
                        },
                        &tx,
                    );
                }
                "trust" => {
                    app.worker_update(
                        Update::TrustQuestion {
                            view: project(id, Some(TrustPromptReason::FirstSeen)),
                            status: None,
                        },
                        &tx,
                    );
                    assert!(app.trust_open());
                    app.worker_update(Update::TrustAnswered(id), &tx);
                }
                "target" => {
                    session.id = SessionId::new();
                    session.root_id = session.id;
                    branch.session_id = session.id;
                }
                "branch" => branch.head = Some(NodeId::new()),
                "child" => session.parent_id = Some(SessionId::new()),
                "file" => app.attachments.restore(
                    id,
                    vec![Attachment::text("hidden.txt".into(), "contents".into())],
                ),
                "reading" => app.attachments.reading = true,
                "missing" | "saved" | "settings" => {}
                _ => unreachable!(),
            }
            if case != "missing" {
                app.worker_update(
                    Update::Fresh {
                        id,
                        ready: case != "settings",
                    },
                    &tx,
                );
            }
            app.worker_update(update, &tx);
            assert!(next_action(&mut rx).is_none(), "{case}");
            assert!(!app.pending && app.fresh.entered.is_none(), "{case}");
            assert_eq!(
                app.editor.text(),
                match case {
                    "clear" => "",
                    "edit" => "changed",
                    "paste" => "early updated",
                    _ => "early",
                },
                "{case}"
            );
        }
    }

    #[test]
    fn early_enter_cannot_send_a_partial_message_after_a_file_drop() {
        let id = SessionId::new();
        let mut app = opening(id);
        let (tx, mut rx) = mpsc::channel(8);
        let file = tempfile::NamedTempFile::new().unwrap();
        enter(&mut app, "Explain this file", &tx);
        app.event(Event::Paste(file.path().display().to_string()), &tx);
        assert!(app.status.contains("Paste the attachment again"));
        assert_eq!(app.editor.text(), "Explain this file");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        app.worker_update(Update::Fresh { id, ready: true }, &tx);
        app.worker_update(binding(id, true), &tx);
        assert!(next_action(&mut rx).is_none());
        assert_eq!(app.editor.text(), "Explain this file");
    }

    #[test]
    fn early_enter_excludes_commands_queued_text_and_pastes() {
        for input in [
            "/rename Before",
            "!echo hello",
            "queued",
            "file",
            "upload",
            "follow up",
        ] {
            let id = SessionId::new();
            let mut app = opening(id);
            let (tx, mut rx) = mpsc::channel(8);
            app.editor.set_text(input).unwrap();
            match input {
                "queued" => app.editor.queued = Some(QueuedText::Literal),
                "file" => app
                    .attachments
                    .restore(id, vec![Attachment::text("file".into(), "contents".into())]),
                "upload" => app.attachments.paste = Some(attachments::Paste::Clipboard),
                _ => {}
            }
            if input == "follow up" {
                app.submit(&tx, QueuedInputKind::FollowUp);
            } else {
                app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            }
            assert!(app.fresh.entered.is_none());
            app.worker_update(Update::Fresh { id, ready: true }, &tx);
            app.worker_update(binding(id, true), &tx);
            assert_eq!(app.editor.text(), input);
            assert!(next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn fresh_first_send_keeps_the_draft_until_queued_model_changes_settle() {
        for text in [
            "first message",
            "/goal finish a fixture",
            "!echo example",
            "/anon",
        ] {
            let mut app = blank();
            let (tx, mut rx) = mpsc::channel(4);
            let mut state = model_state(&app);
            chat_model_update(&mut app, &state, None);
            enter(&mut app, "/model qwen-standard", &tx);
            let model = sent_change(&mut rx);
            enter(&mut app, "/effort low", &tx);
            enter(&mut app, text, &tx);
            assert_eq!(app.editor.text(), text);
            assert!(!app.pending && !app.switching && app.fresh.first.is_none());
            assert!(rx.try_recv().is_err());

            state.preferences.revision += 1;
            state.display.model = "qwen-standard".into();
            chat_model_update(&mut app, &state, Some(model));
            app.apply_requested_chat_model(&tx);
            let Action::SetChatModels(level) = rx.try_recv().unwrap() else {
                panic!("expected the queued effort");
            };
            assert_eq!(level.expected_revision, state.preferences.revision);
            assert_eq!(
                level.change,
                quip_types::ChatModelChange::Thinking(quip_types::ReasoningLevel::Low)
            );
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            assert_eq!(app.editor.text(), text);
            assert!(rx.try_recv().is_err());

            state.preferences.revision += 1;
            state.display.thinking = "low".into();
            chat_model_update(&mut app, &state, Some(level.change));
            app.apply_requested_chat_model(&tx);
            assert!(rx.try_recv().is_err(), "a receipt cannot submit a draft");
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            if text == "/anon" {
                assert!(matches!(rx.try_recv(), Ok(Action::Anonymous { .. })));
            } else {
                saving(&app, &mut rx);
            }
        }
    }

    #[test]
    fn fresh_first_message_preserves_attachment_and_is_sent_once_to_the_saved_branch() {
        let mut app = blank();
        let (tx, mut rx) = mpsc::channel(4);
        let draft = app.fresh.id.unwrap();
        let file = Attachment::text("/new".into(), "contents".into());
        app.attachments.restore(draft, vec![file.clone()]);
        enter(&mut app, "/new", &tx);
        let id = saving(&app, &mut rx);
        bind(&mut app, id, false);
        assert!(app.pending && app.switching);
        app.worker_update(Update::FirstReady(SessionId::new()), &tx);
        assert!(rx.try_recv().is_err());
        app.worker_update(Update::FirstReady(id), &tx);
        let Action::Submit {
            session,
            branch,
            text,
            attachments,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected prompt")
        };
        assert_eq!(session.id, id);
        assert_eq!(branch, app.branch.clone().unwrap());
        assert_eq!(text, "/new");
        assert!(attachments == vec![file.clone()]);
        app.worker_update(Update::FirstReady(id), &tx);
        assert!(rx.try_recv().is_err());
        app.update(Update::Error {
            message: "refused".into(),
            draft: Some(text),
        });
        assert_eq!(app.editor.text(), "/new");
        assert!(app.attachments.selected(id, "/new") == vec![file]);
    }

    fn queued_first(tx: &mpsc::Sender<Action>, rx: &mut mpsc::Receiver<Action>) -> App {
        let mut app = blank();
        crate::app::tests::prime_patch_subscription(&mut app);
        enter(&mut app, "/goal list", tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: goal::Action::List(_),
                ..
            })
        ));
        enter(&mut app, "/goal first", tx);
        assert_eq!(app.queued_goal_previews().count(), 1);
        app
    }

    fn finish_queued_first(
        app: &mut App,
        tx: &mpsc::Sender<Action>,
        rx: &mut mpsc::Receiver<Action>,
        draft: &str,
    ) {
        let Action::SaveFirst { target, .. } = rx.try_recv().unwrap() else {
            panic!("first save")
        };
        bind(app, target, false);
        app.worker_update(Update::FirstReady(target), tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::Goal { session_id, action: goal::Action::Create(spec), .. }) if session_id == target && spec.objective == "first")
        );
        assert_eq!(app.editor.text(), draft);
        assert!(app.queued_goal_previews().next().is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn queued_first_goal_keeps_its_place_when_the_sender_drains() {
        for draft in ["a new message", "/new", "/anon", "/resume", "!echo hello"] {
            let (tx, mut rx) = mpsc::channel(1);
            let mut app = queued_first(&tx, &mut rx);
            assert!(tx.try_send(Action::CapacityCheck).is_ok());
            app.worker_update(Update::GoalNotice("No goals".into()), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
            enter(&mut app, draft, &tx);
            assert_eq!(app.editor.text(), draft);
            assert!(rx.try_recv().is_err());
            assert!(app.retry_goal_commands(&tx));
            finish_queued_first(&mut app, &tx, &mut rx, draft);
        }
    }

    #[test]
    fn queued_first_goal_waits_for_the_settings_receipt() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut app = queued_first(&tx, &mut rx);
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        enter(&mut app, "/effort low", &tx);
        let change = sent_change(&mut rx);
        let draft = "still editing";
        app.editor.set_text(draft).unwrap();
        app.worker_update(Update::GoalNotice("No goals".into()), &tx);
        assert_eq!(app.queued_goal_previews().count(), 1);
        assert!(rx.try_recv().is_err());
        state.preferences.revision += 1;
        state.display.thinking = "low".into();
        app.worker_update(
            Update::ChatModels {
                session_id: state.session_id,
                state: Some(Box::new(state)),
                change: Some(change),
                error: None,
            },
            &tx,
        );
        finish_queued_first(&mut app, &tx, &mut rx, draft);
    }

    #[test]
    fn queued_model_change_stays_with_its_chat_until_saved() {
        for shortcut in [true, false] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(8);
            let mut state = model_state(&app);
            chat_model_update(&mut app, &state, None);
            enter(&mut app, "/model qwen-standard", &tx);
            let change = sent_change(&mut rx);
            enter(&mut app, "/effort low", &tx);
            let id = SessionId::new();
            if shortcut {
                app.update(Update::MailboxSummary {
                    session_id: state.session_id,
                    summary: Some(Box::new(quip_types::MailboxSummary {
                        active_agents: vec![quip_types::ActiveAgent {
                            agent_id: id,
                            name: "Kant".into(),
                            model: None,
                            effort: None,
                            run_id: None,
                            started_at_ms: 1,
                            phase: None,
                            state: quip_types::AgentState::Running,
                        }],
                        ..Default::default()
                    })),
                });
                app.toggle_agents();
            }
            let draft = format!("/resume {id}");
            let switch = |app: &mut App| {
                if shortcut {
                    app.editor.set_text("unfinished").unwrap();
                    assert!(app.agent_key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
                } else {
                    enter(app, &draft, &tx);
                }
            };
            switch(&mut app);
            assert!(!app.switching);
            assert_eq!(
                app.editor.text(),
                if shortcut { "unfinished" } else { &draft }
            );
            assert!(rx.try_recv().is_err());
            state.preferences.revision += 1;
            state.display.model = "qwen-standard".into();
            chat_model_update(&mut app, &state, Some(change));
            app.apply_requested_chat_model(&tx);
            let Action::SetChatModels(level) = rx.try_recv().unwrap() else {
                panic!("expected the queued effort")
            };
            assert_eq!(level.expected_revision, state.preferences.revision);
            assert_eq!(level.session_id, state.session_id);
            switch(&mut app);
            assert!(!app.switching && rx.try_recv().is_err());
            state.preferences.revision += 1;
            state.display.thinking = "low".into();
            chat_model_update(&mut app, &state, Some(level.change));
            app.apply_requested_chat_model(&tx);
            switch(&mut app);
            assert!(matches!(rx.try_recv(), Ok(Action::Attach(target)) if target == id));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn a_second_goal_stays_in_the_editor_while_the_first_save_is_queued() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut app = queued_first(&tx, &mut rx);
        let second = "/goal queue second";
        enter(&mut app, second, &tx);
        assert_eq!(app.editor.text(), second);
        assert_eq!(app.queued_goal_previews().count(), 1);
        app.worker_update(Update::GoalNotice("No goals".into()), &tx);
        finish_queued_first(&mut app, &tx, &mut rx, second);
    }

    #[test]
    fn fresh_first_goal_preserves_a_pause_requested_while_saving() {
        let mut app = blank();
        let (tx, mut rx) = mpsc::channel(4);
        enter(&mut app, "/goal check this repository", &tx);
        let id = saving(&app, &mut rx);
        assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
        bind(&mut app, id, false);
        app.worker_update(Update::FirstReady(id), &tx);
        assert!(
            matches!(rx.try_recv(),Ok(Action::Goal{session_id,action:goal::Action::Create(_),..}) if session_id==id)
        );
        assert!(matches!(
            app.input.goal_pause,
            Some(interrupt::GoalPause::Starting { pause: true })
        ));
    }

    #[test]
    fn fresh_first_refusal_restores_input_and_stale_ready_cannot_send() {
        for saved in [true, false] {
            let mut app = blank();
            let (tx, mut rx) = mpsc::channel(4);
            let original = "  λ first\nsecond line\n";
            enter(&mut app, original, &tx);
            let id = saving(&app, &mut rx);
            if saved {
                bind(&mut app, id, false);
            }
            app.update(Update::Error {
                message: "setup failed".into(),
                draft: None,
            });
            assert_eq!(app.editor.text(), original);
            assert!(!app.pending && !app.switching);
            app.worker_update(Update::FirstReady(id), &tx);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn fresh_first_shell_can_be_cancelled_before_the_save_finishes() {
        let mut app = blank();
        let (tx, mut rx) = mpsc::channel(4);
        enter(&mut app, "!echo example", &tx);
        let id = saving(&app, &mut rx);
        assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx));
        bind(&mut app, id, false);
        app.worker_update(Update::FirstReady(id), &tx);
        assert!(rx.try_recv().is_err());
        assert!(app.running_shell().is_none() && !app.pending && !app.switching);
    }

    #[test]
    fn a_move_checks_the_destination_before_any_first_save() {
        for command in ["/move", "/move 'new folder'", "/move ~/project"] {
            let mut app = blank();
            let id = app.fresh.id.unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            enter(&mut app, command, &tx);
            assert!(
                matches!(rx.try_recv(),Ok(Action::Move { session_id, draft, .. }) if session_id==id && draft==command)
            );
            assert!(app.pending && app.switching && app.fresh.first.is_none());
            app.update(Update::MoveUnchanged("Already here.".into()));
            assert!(!app.pending && !app.switching && rx.try_recv().is_err());
            assert_eq!(app.fresh.id, Some(id));
            enter(&mut app, "First prompt", &tx);
            saving(&app, &mut rx);
        }
    }

    #[test]
    fn refreshing_a_draft_does_not_create_a_saved_session() {
        let mut app = blank();
        let id = app.fresh.id;
        let (tx, mut rx) = mpsc::channel(4);
        enter(&mut app, "/env refresh", &tx);
        assert!(app.editor.is_empty());
        assert!(app.status.contains("when you save the chat"));
        assert_eq!(app.fresh.id, id);
        assert!(!app.pending && !app.switching && rx.try_recv().is_err());
        enter(&mut app, "First prompt", &tx);
        saving(&app, &mut rx);
    }

    #[test]
    fn naming_a_blank_chat_keeps_it_in_memory_until_the_first_prompt() {
        for command in ["/rename Notes", "/name Notes", "/rename"] {
            let mut app = blank();
            let id = app.fresh.id.unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            enter(&mut app, command, &tx);
            if command == "/rename" {
                assert!(rx.try_recv().is_err());
                app.event(Event::Paste("Notes".into()), &tx);
                app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            }
            let Ok(Action::Rename {
                mut session,
                name,
                ephemeral: true,
            }) = rx.try_recv()
            else {
                panic!("expected a rename in memory");
            };
            assert_eq!(session.id, id);
            assert_eq!(name, "Notes");
            session.name = name;
            session.metadata_revision += 1;
            app.update(Update::Renamed(session));
            app.update(Update::Accepted);
            assert_eq!(app.fresh.id, Some(id));
            assert!(app.fresh.first.is_none() && rx.try_recv().is_err());
            assert_eq!(app.session.as_ref().unwrap().name, "Notes");
            enter(&mut app, "First prompt", &tx);
            saving(&app, &mut rx);
        }
    }

    #[test]
    fn fresh_first_anon_and_explicit_switches_do_not_save_the_empty_chat() {
        for input in ["/anon", "/new", "/resume", "/goal help"] {
            let mut app = blank();
            let (tx, mut rx) = mpsc::channel(4);
            enter(&mut app, input, &tx);
            assert!(matches!(
                (input, rx.try_recv()),
                ("/anon", Ok(Action::Anonymous { source: None, .. }))
                    | ("/new", Ok(Action::New { prompt: None, .. }))
                    | ("/resume", Ok(Action::Picker))
                    | ("/goal help", Err(_))
            ));
            assert!(app.fresh.first.is_none());
        }
    }
}
