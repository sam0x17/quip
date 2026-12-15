//! Keep the already parsed first action in the editor process until the
//! worker confirms a saved session with its model settings applied. Never
//! reparse a file name, a literal slash prompt or a shell command.
use super::*;

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SessionId>,
    first: Option<(SessionId, Box<Action>)>,
    shell_cancelled: bool,
}

impl State {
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
        Action::Submit { session, .. } | Action::Rename { session, .. } => Some(session.id),
        Action::Goal {
            session_id,
            action: goal::Action::Create(_) | goal::Action::Queue(_),
            ..
        }
        | Action::Move { session_id, .. }
        | Action::RefreshEnvironment(session_id) => Some(*session_id),
        Action::RunShell(request) => Some(request.session_id),
        _ => None,
    }
}

impl App {
    /// Attaching a new chat drops the current model queue. A first save
    /// carries over only acknowledged changes, and an anonymous chat can
    /// open with the previous permissions if a revocation is still saving.
    pub(super) fn defer_chat_switch(&mut self) -> bool {
        if self.chat_change_pending()
            || self.saving_permissions()
            || self.preference_writes.saving_chat_level()
        {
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
        }
        first
    }

    pub(super) fn reject_first(&mut self) -> Option<String> {
        let (_, action) = self.fresh.first.take()?;
        self.input.goal_pause = None;
        match *action {
            Action::Submit { text, .. } => Some(text),
            Action::Goal { draft, .. } | Action::Move { draft, .. } => Some(draft),
            Action::RunShell(request) => {
                self.shells.retain(|shell| shell.request.id != request.id);
                let prefix = if request.exclude_from_context {
                    "!!"
                } else {
                    "!"
                };
                Some(format!("{prefix}{}", request.command))
            }
            Action::Rename { name, .. } => Some(format!("/rename {name}")),
            Action::RefreshEnvironment(_) => Some("/env refresh".into()),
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
            Action::Goal { session_id, .. } | Action::RefreshEnvironment(session_id) => {
                *session_id = id
            }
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
            Action::Rename {
                session: saved,
                ephemeral,
                ..
            } => {
                *saved = session.clone();
                *ephemeral = false;
            }
            Action::Move {
                session_id,
                revision,
                ..
            } => {
                *session_id = id;
                *revision = session.metadata_revision;
                self.switching = true;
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

    fn bind(app: &mut App, id: SessionId, ephemeral: bool) {
        let mut session = app.session.clone().unwrap();
        session.id = id;
        session.root_id = id;
        session.active_branch = BranchId::new();
        let branch = Branch {
            id: session.active_branch,
            session_id: id,
            head: None,
            context_revision: 1,
        };
        app.update(Update::Attached {
            session: Box::new(session),
            branch,
            ephemeral,
            run: None,
            nodes: Vec::new(),
            names: Default::default(),
            summaries: Vec::new(),
        });
    }

    fn blank() -> App {
        let mut app = attached();
        let id = SessionId::new();
        app.update(Update::Fresh(id));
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
