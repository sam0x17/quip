//! Hold the parsed first action in the editor until the worker checks
//! the draft. Never reparse a file name, a literal slash prompt or a
//! shell command after reconnecting.
use super::*;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SessionId>,
    pub(super) moved_from: Option<SessionId>,
    pub(super) opening: Option<SessionId>,
    entered: Option<String>,
    unsent: Option<UnsentDraft>,
    early_save: Option<EarlySave>,
    first: Option<(SessionId, Box<Action>)>,
    first_branch: Option<BranchId>,
    pub(super) submitting: bool,
    shell: Option<(String, CancellationToken)>,
}

/// A retry hint only. Opening a saved chat has stricter cancellation
/// rules than waiting for a command in an already attached chat.
#[derive(Clone, Copy)]
struct UnsentDraft {
    session: SessionId,
    revision: u64,
    opening: bool,
}

/// A question during the draft's trust check permanently cancels an
/// early Enter, even if answered elsewhere.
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

    pub(super) fn has_first_turn(&self) -> bool {
        self.first.is_some()
    }

    fn clear_first(&mut self) {
        self.submitting = false;
        self.first = None;
        self.first_branch = None;
        self.early_save = None;
        self.shell = None;
    }

    pub(super) fn attaching_goal(&self, id: SessionId) -> bool {
        self.submitting
            && self.first.as_ref().is_some_and(|(target, action)| {
                *target == id && matches!(action.as_ref(), Action::Goal { .. })
            })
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
            if let Some(id) = self.opening_resume
                && self.session.is_none()
                && kind == QueuedInputKind::Steering
                && !input.starts_with(['/', '!'])
                && self.editor.queued.is_none()
                && self.attachments.is_empty()
            {
                self.remember_unsent(id);
                self.status = "Draft not sent. Wait for the chat to open.".into();
            } else {
                self.status = "Attach or create a chat before sending a prompt.".into();
            }
        } else if !self.defer_chat_switch() {
            self.fresh.entered = Some(text);
            self.status = OPENING.into();
        }
    }

    pub(super) fn remember_unsent(&mut self, session: SessionId) {
        self.fresh.unsent = Some(UnsentDraft {
            session,
            revision: self.editor.revision,
            opening: self.session.is_none(),
        });
    }

    pub(super) fn show_unsent_hint(&self) -> bool {
        self.fresh.unsent.is_some_and(|draft| {
            self.session
                .as_ref()
                .is_some_and(|chat| chat.id == draft.session)
                && !(draft.opening && self.ephemeral)
                && self.editor.revision == draft.revision
                && !self.pending
                && self.compaction.is_none()
                && self.screen == Screen::Chat
                && !self.dialog_open()
        })
    }

    pub(super) fn cancel_early_enter(&mut self) {
        if self.fresh.unsent.is_some_and(|draft| draft.opening) {
            self.fresh.unsent = None;
        }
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
        if let Some(draft) = self.fresh.unsent {
            match update {
                Update::Attached {
                    session, ephemeral, ..
                } if session.id != draft.session || (*ephemeral && draft.opening) => {
                    self.fresh.unsent = None;
                }
                Update::Picker(_) | Update::AnonymousOpened(_) | Update::Error { .. } => {
                    self.fresh.unsent = None;
                }
                _ => {}
            }
        }
        if self.fresh.early_save.is_some() {
            match update {
                Update::TrustQuestion { .. } => {
                    self.fresh.early_save = Some(EarlySave::Interrupted);
                }
                Update::Trust {
                    view,
                    read: network::trust::Read::Attached,
                } if self.fresh.id == Some(view.session_id)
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
            Update::Fresh {
                id, ready: true, ..
            } if *id == target && self.fresh.id.is_none() => {}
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
        self.switching || self.unsaved_chat_settings()
    }

    fn unsaved_chat_settings(&self) -> bool {
        self.model_changes_pending()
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
        let prepare = Action::PrepareFirstTurn {
            draft,
            target,
            revision: self.models.state().map(|state| state.preferences.revision),
        };
        if actions.try_send(prepare).is_err() {
            self.status = "Client queue is busy; try again shortly.".into();
            return false;
        }
        self.fresh.first_branch = self.branch.as_ref().map(|branch| branch.id);
        self.fresh.shell = matches!(action, Action::RunShell(_))
            .then(|| (self.editor.text().to_owned(), CancellationToken::new()));
        self.fresh.first = Some((target, Box::new(action)));
        self.pending = true;
        self.switching = true;
        true
    }

    fn transfer_unsent(&mut self, from: SessionId, to: SessionId, active: Option<&str>) {
        let keep = self.unsent_files(from, active);
        self.editor.rebind_drafts(from, to);
        self.attachments.transfer_files(from, to, keep);
    }

    pub(super) fn bind_first(&mut self, id: SessionId, ephemeral: bool) -> bool {
        let moved_from = self.fresh.moved_from.take();
        if self.fresh.id == Some(id) && ephemeral {
            if let Some(old) = moved_from
                && self.ephemeral
                && self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.id == old && old != id)
            {
                // A confirmed /move gives this preview a new ID. Keep the
                // active edit as well as any displaced edits in history.
                let draft = self.drafts.remove(&old);
                self.transfer_unsent(old, id, draft.as_deref());
                if let Some(text) = draft {
                    self.drafts.insert(id, text);
                    if let Some(source) = self.saved_queue_sources.remove(&old) {
                        self.saved_queue_sources.insert(id, source);
                    }
                }
            }
            return false;
        }
        let first = !ephemeral && self.fresh.saving(id);
        if let Some(draft) = self.fresh.id.take() {
            if first {
                // A prompt displaced during reopen can still be waiting
                // behind the first submitted turn. Only it owns these files.
                self.transfer_unsent(draft, id, None);
            }
            self.attachments.forget(draft);
            if first
                && let Some((submitted, _)) = &mut self.attachments.submitted
                && *submitted == draft
            {
                *submitted = id;
            }
        }
        if first && self.fresh.submitting {
            self.attachments.submitted = None;
            self.submitted_queue_source = None;
        }
        // Keep the provisional shell card and its Escape handle until the
        // worker reports the accepted request immediately after this bind.
        if !first || (self.fresh.submitting && self.fresh.shell.is_none()) {
            self.fresh.clear_first();
        }
        first
    }

    pub(super) fn reject_first(&mut self) -> Option<String> {
        let (_, action) = self.fresh.first.take()?;
        let shell = self.fresh.shell.take();
        self.fresh.clear_first();
        self.input.goal_pause = None;
        match *action {
            Action::Submit { text, .. } => Some(text),
            Action::Goal { draft, .. } => Some(draft),
            Action::RunShell(request) => {
                self.shells.retain(|shell| shell.request.id != request.id);
                shell.map(|(draft, _)| draft)
            }
            _ => None,
        }
    }

    /// A single reply releases the original input. The worker still holds
    /// the opener, and cannot save anything if the editor has gone away.
    pub(super) fn confirm_first_turn(
        &mut self,
        target: SessionId,
        trust: &FirstTurnTrust,
        revision: Revision,
        branch_id: BranchId,
        reply: tokio::sync::oneshot::Sender<network::FirstInput>,
    ) {
        let Some((id, action)) = &self.fresh.first else {
            return;
        };
        if target != *id || self.fresh.submitting {
            return;
        }
        let Some(draft) = owner(action) else {
            return;
        };
        let checked = self.trust.view.as_ref().is_some_and(|view| {
            view.session_id == draft
                && view.child_of.is_none()
                && view.store_problem.is_none()
                && (view.prompt.is_none() || self.fresh.early_save.is_none())
                && &FirstTurnTrust::from(view) == trust
        });
        let message = if !checked
            || matches!(
                self.fresh.early_save,
                Some(EarlySave::Waiting | EarlySave::Interrupted)
            ) {
            "Project trust needs review. Check /trust before sending your draft."
        } else if !self.pending
            || !self.switching
            || !self.ephemeral
            || self.fresh.id != Some(draft)
            || self.fresh.first_branch != Some(branch_id)
            || self.session.as_ref().is_none_or(|session| {
                session.id != draft
                    || session.root_id != draft
                    || session.parent_id.is_some()
                    || session.active_branch != branch_id
                    || session.archived
            })
            || self.branch.as_ref().is_none_or(|branch| {
                branch.id != branch_id || branch.session_id != draft || branch.head.is_some()
            })
            || self.run.is_some()
            || !self.nodes.is_empty()
            || self.unsaved_chat_settings()
            || self.models.state().is_none_or(|state| {
                state.session_id != draft || state.preferences.revision != revision
            })
        {
            "Chat settings changed. Review your draft before sending."
        } else {
            use network::FirstInput;
            let input = match action.as_ref() {
                Action::Submit {
                    #[cfg(test)]
                        review: None,
                    check_goal: None,
                    session,
                    branch,
                    text,
                    attachments,
                    from_queue,
                    supersede: None,
                } if self.session.as_ref() == Some(session)
                    && self.branch.as_ref() == Some(branch)
                    && from_queue.and_then(QueuedText::id).is_none() =>
                {
                    Some(FirstInput::Prompt {
                        prompt: UserPrompt::new(text.clone(), attachments.clone()),
                        literal: *from_queue == Some(QueuedText::Literal),
                    })
                }
                Action::Goal {
                    action: goal::Action::Create(spec),
                    ..
                } => Some(FirstInput::Create(spec.clone())),
                Action::Goal {
                    action: goal::Action::Queue(spec),
                    ..
                } => Some(FirstInput::Queue(spec.clone())),
                Action::RunShell(request) if request.branch_id == branch_id => self
                    .fresh
                    .shell
                    .as_ref()
                    .map(|(_, cancel)| FirstInput::Shell {
                        request: request.clone(),
                        cancel: cancel.clone(),
                    }),
                _ => None,
            };
            if input.is_some_and(|input| reply.send(input).is_ok()) {
                self.fresh.submitting = true;
                self.fresh.early_save = None;
                return;
            }
            "Could not send the request. Your draft is preserved."
        };
        self.update(Update::Error {
            message: message.into(),
            draft: None,
        });
    }

    pub(super) fn cancel_first_shell(&mut self) -> bool {
        let Some((_, cancel)) = &self.fresh.shell else {
            return false;
        };
        if self.fresh.submitting {
            // The request might already have committed. Let the worker
            // resolve the receipt and cancel only the accepted shell.
            cancel.cancel();
            self.status = "Cancelling shell command…".into();
        } else {
            // Dropping the staged action also denies a late confirmation.
            self.reject_first();
            self.pending = false;
            self.switching = false;
            self.status = "Shell command cancelled.".into();
        }
        true
    }

    pub(super) fn accept_first_shell(&mut self, request: &UserShellRequest) {
        let Some((target, action)) = &self.fresh.first else {
            return;
        };
        if self.fresh.submitting
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.id == *target)
            && request.session_id == *target
            && let Action::RunShell(original) = action.as_ref()
            && request.id == original.id
            && request.command == original.command
            && request.exclude_from_context == original.exclude_from_context
        {
            self.shells.retain(|shell| shell.request.id != request.id);
            self.fresh.clear_first();
            self.pending = false;
            self.switching = false;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::app::tests::{attached, chat_model_update, key, model_state, sent_change};
    use crate::network::SummaryUpdate;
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

    pub(in crate::app) fn blank() -> App {
        let mut app = attached();
        let id = SessionId::new();
        app.update(Update::Fresh {
            id,
            ready: true,
            moved_from: None,
        });
        bind(&mut app, id, true);
        app
    }

    fn enter(app: &mut App, text: &str, tx: &mpsc::Sender<Action>) {
        app.editor.set_text(text).unwrap();
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), tx));
    }

    fn saving(app: &App, rx: &mut mpsc::Receiver<Action>) -> SessionId {
        let Action::PrepareFirstTurn { draft, target, .. } = rx.try_recv().unwrap() else {
            panic!("expected the matching first action")
        };
        let (staged, action) = app.fresh.first.as_ref().unwrap();
        assert_eq!(*staged, target);
        assert_eq!(owner(action), Some(draft));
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

    fn confirm_input(
        app: &mut App,
        target: SessionId,
        revision: Revision,
    ) -> Option<network::FirstInput> {
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        app.update(Update::ConfirmFirstTurn {
            target,
            trust: Box::new(FirstTurnTrust::from(
                project(app.session.as_ref().unwrap().id, None).as_ref(),
            )),
            revision,
            branch: app.branch.as_ref().unwrap().id,
            reply,
        });
        rx.try_recv().ok()
    }

    fn confirm(app: &mut App, target: SessionId) -> Option<(UserPrompt, bool)> {
        let network::FirstInput::Prompt { prompt, literal } = confirm_input(app, target, 5)? else {
            panic!("expected a prompt")
        };
        Some((prompt, literal))
    }

    fn checked_blank() -> App {
        let mut app = blank();
        app.update(checked_project(app.fresh.id.unwrap()));
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        app
    }

    fn next_action(rx: &mut mpsc::Receiver<Action>) -> Option<Action> {
        // The ordinary attach step asks for visible patches even on an empty page.
        std::iter::from_fn(|| rx.try_recv().ok())
            .find(|action| !matches!(action, Action::ToolPatches { .. }))
    }

    #[test]
    fn enter_before_resume_needs_a_visible_retry_after_attachment() {
        use crate::app::tests::{drawn_screen, running};
        let id = SessionId::new();
        let mut app = App {
            opening_resume: Some(id),
            ..App::default()
        };
        let (tx, mut rx) = mpsc::channel(16);
        enter(&mut app, "Check later", &tx);
        assert!(app.status.contains("Draft not sent"));
        assert!(app.fresh.entered.is_none());
        app.worker_update(binding(id, false), &tx);
        let run = running(&app);
        app.observe_run(Some(run.clone()));
        app.worker_update(Update::Status("Answering mail".into()), &tx);
        assert!(next_action(&mut rx).is_none());
        let shown = drawn_screen(&mut app, 82, 24);
        assert!(
            shown.contains("Draft not sent. Press Enter again."),
            "{shown}"
        );
        assert!(shown.contains("Answering mail"));
        assert_eq!(app.editor.text(), "Check later");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(!app.show_unsent_hint());
        assert!(matches!(next_action(&mut rx), Some(Action::QueueInput {
            target: network::QueueTarget::Run(lease), text, ..
        }) if lease == run.lease() && text == "Check later"));
        assert!(next_action(&mut rx).is_none());
    }

    #[test]
    fn a_resume_retry_hint_belongs_only_to_the_unedited_draft_in_that_chat() {
        let (tx, mut rx) = mpsc::channel(16);
        for event in ["changed", "picker", "different", "ephemeral", "typed"] {
            let id = SessionId::new();
            let mut app = App {
                opening_resume: Some(id),
                ..App::default()
            };
            enter(&mut app, "Only here", &tx);
            match event {
                "changed" => app.editor.set_text("New draft").unwrap(),
                "picker" => {
                    app.worker_update(Update::Picker(Vec::new()), &tx);
                }
                "different" => {
                    app.worker_update(binding(SessionId::new(), false), &tx);
                }
                "ephemeral" => {
                    app.worker_update(binding(id, true), &tx);
                }
                _ => {
                    app.key(key(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
                }
            }
            app.worker_update(binding(id, false), &tx);
            assert!(!app.show_unsent_hint(), "{event}");
            assert!(next_action(&mut rx).is_none(), "{event}");
        }
    }

    #[test]
    fn a_compaction_retry_survives_cursor_motion_in_saved_and_ephemeral_chats() {
        for ephemeral in [false, true] {
            let mut app = App::default();
            bind(&mut app, SessionId::new(), ephemeral);
            let (tx, mut rx) = mpsc::channel(4);
            assert!(app.start_compaction("", &tx));
            let Action::Compact(request) = rx.try_recv().unwrap() else {
                panic!("expected a compaction request");
            };
            enter(&mut app, "Check this", &tx);
            app.key(key(KeyCode::Left, KeyModifiers::NONE), &tx);
            app.update_compaction(request.id, SummaryUpdate::Interrupted);
            assert!(app.show_unsent_hint());
            assert_eq!(app.editor.text(), "Check this");
            assert!(next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn a_compaction_retry_hint_expires_on_edits_or_chat_changes() {
        for switch in [false, true] {
            let mut app = attached();
            let id = app.session.as_ref().unwrap().id;
            let (tx, mut rx) = mpsc::channel(16);
            assert!(app.start_compaction("", &tx));
            let Action::Compact(request) = rx.try_recv().unwrap() else {
                panic!("expected a compaction request");
            };
            enter(&mut app, "Only here", &tx);
            assert!(app.fresh.unsent.is_some());
            if switch {
                app.worker_update(binding(SessionId::new(), false), &tx);
                app.worker_update(binding(id, false), &tx);
            } else {
                app.editor.set_text("New draft").unwrap();
            }
            app.update_compaction(request.id, SummaryUpdate::Finished("Context compacted"));
            assert!(!app.show_unsent_hint());
            assert!(next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn compaction_only_suggests_retrying_plain_prompt_submissions() {
        let borrowed = QueuedText::Borrowed(QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        });
        for (draft, modifiers, source) in [
            ("  ", KeyModifiers::NONE, None),
            (" /rename Before", KeyModifiers::NONE, None),
            (" !", KeyModifiers::NONE, None),
            ("Later", KeyModifiers::ALT, None),
            ("Queued", KeyModifiers::NONE, Some(borrowed)),
        ] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(4);
            assert!(app.start_compaction("", &tx));
            let Action::Compact(request) = rx.try_recv().unwrap() else {
                panic!("expected a compaction request");
            };
            app.editor.set_draft(draft, source).unwrap();
            app.key(key(KeyCode::Enter, modifiers), &tx);
            app.update_compaction(request.id, SummaryUpdate::Finished("Context compacted"));
            assert_eq!(app.editor.text(), draft);
            assert_eq!(app.editor.queued, source);
            assert!(!app.show_unsent_hint(), "{draft}");
            assert!(rx.try_recv().is_err(), "{draft}");
        }
    }

    #[test]
    fn early_enter_sends_once_before_during_or_after_a_fresh_bind() {
        for stage in 0..=2 {
            let id = SessionId::new();
            let mut app = opening(id);
            let (tx, mut rx) = mpsc::channel(8);
            if stage >= 1 {
                app.worker_update(
                    Update::Fresh {
                        id,
                        ready: true,
                        moved_from: None,
                    },
                    &tx,
                );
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
                    app.worker_update(
                        Update::Fresh {
                            id,
                            ready: true,
                            moved_from: None,
                        },
                        &tx,
                    );
                }
                app.worker_update(binding(id, true), &tx);
            }
            let Some(Action::PrepareFirstTurn { draft, target, .. }) = next_action(&mut rx) else {
                panic!("expected first save")
            };
            assert_eq!(draft, id);
            assert_ne!(target, id);
            assert!(app.pending && app.switching && app.editor.is_empty());
            assert!(next_action(&mut rx).is_none());
            app.worker_update(checked_project(id), &tx);
            let state = model_state(&app);
            chat_model_update(&mut app, &state, None);
            let (prompt, literal) = confirm(&mut app, target).unwrap();
            assert_eq!(prompt.text, message);
            assert!(!literal && prompt.attachments.is_empty());
            assert!(confirm(&mut app, target).is_none());
            assert!(app.pending && app.switching);
            app.worker_update(binding(target, false), &tx);
            assert!(!app.pending && !app.switching && app.fresh.first.is_none());
            assert!(confirm(&mut app, target).is_none());
            assert!(next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn early_enter_requires_uninterrupted_project_checks_on_the_draft() {
        for case in [
            "question",
            "unavailable",
            "wrong chat",
            "prompt",
            "read error",
            "changed manifest",
            "changed model",
        ] {
            let id = SessionId::new();
            let mut app = opening(id);
            let (tx, mut rx) = mpsc::channel(16);
            let draft = "early λ\nwith spaces  ";
            enter(&mut app, draft, &tx);
            app.worker_update(
                Update::Fresh {
                    id,
                    ready: true,
                    moved_from: None,
                },
                &tx,
            );
            app.worker_update(binding(id, true), &tx);
            let Some(Action::PrepareFirstTurn { target, .. }) = next_action(&mut rx) else {
                panic!("expected first save")
            };
            if case == "question" {
                app.worker_update(
                    Update::TrustQuestion {
                        view: project(id, Some(TrustPromptReason::FirstSeen)),
                        status: None,
                    },
                    &tx,
                );
                assert!(app.trust_open());
                assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx));
                assert!(
                    matches!(next_action(&mut rx),Some(Action::TrustCancel { session_id, .. }) if session_id == id)
                );
                app.worker_update(Update::TrustAnswered(id), &tx);
            }
            let mut state = model_state(&app);
            if case == "changed model" {
                state.preferences.revision += 1;
            }
            chat_model_update(&mut app, &state, None);
            if case != "unavailable" {
                let mut update = checked_project(if case == "wrong chat" { target } else { id });
                let Update::Trust { view, .. } = &mut update else {
                    unreachable!()
                };
                if case == "prompt" {
                    view.prompt = Some(TrustPromptReason::FirstSeen);
                }
                if case == "read error" {
                    view.store_problem = Some("unavailable".into());
                }
                if case == "changed manifest" {
                    view.manifest_digest = "changed".into();
                }
                app.worker_update(update, &tx);
            }
            assert!(confirm(&mut app, target).is_none(), "{case}");
            assert!(confirm(&mut app, target).is_none());
            assert!(next_action(&mut rx).is_none(), "{case}");
            assert_eq!(app.editor.text(), draft, "{case}");
            assert!(!app.pending && !app.switching && app.fresh.first.is_none());
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(
                matches!(next_action(&mut rx),Some(Action::PrepareFirstTurn { draft, target: new, .. }) if draft == id && new != target)
            );
            assert!(next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn only_a_new_enter_can_send_after_escaping_the_first_trust_question() {
        let id = SessionId::new();
        let mut app = opening(id);
        let (tx, mut rx) = mpsc::channel(16);
        let draft = "keep this message";
        enter(&mut app, draft, &tx);
        app.worker_update(
            Update::Fresh {
                id,
                ready: true,
                moved_from: None,
            },
            &tx,
        );
        app.worker_update(binding(id, true), &tx);
        let Some(Action::PrepareFirstTurn { target, .. }) = next_action(&mut rx) else {
            panic!("expected first save")
        };
        let view = project(id, Some(TrustPromptReason::FirstSeen));
        app.worker_update(
            Update::TrustQuestion {
                view: view.clone(),
                status: None,
            },
            &tx,
        );
        assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx));
        assert!(
            matches!(next_action(&mut rx), Some(Action::TrustCancel { session_id, .. }) if session_id == id)
        );
        app.worker_update(Update::TrustAnswered(id), &tx);
        app.worker_update(
            Update::Trust {
                view: view.clone(),
                read: network::trust::Read::Attached,
            },
            &tx,
        );
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let confirm = |app: &mut App, target| {
            let (reply, mut received) = tokio::sync::oneshot::channel();
            app.update(Update::ConfirmFirstTurn {
                target,
                trust: Box::new(FirstTurnTrust::from(view.as_ref())),
                revision: state.preferences.revision,
                branch: app.branch.as_ref().unwrap().id,
                reply,
            });
            received.try_recv().ok()
        };
        assert!(confirm(&mut app, target).is_none());
        assert_eq!(app.editor.text(), draft);
        assert!(next_action(&mut rx).is_none());
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let Some(Action::PrepareFirstTurn { target: next, .. }) = next_action(&mut rx) else {
            panic!("expected explicit retry")
        };
        assert_ne!(target, next);
        assert!(
            matches!(confirm(&mut app, next), Some(network::FirstInput::Prompt { prompt, .. }) if prompt.text == draft)
        );
        assert!(confirm(&mut app, next).is_none());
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
                        moved_from: None,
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
        app.worker_update(
            Update::Fresh {
                id,
                ready: true,
                moved_from: None,
            },
            &tx,
        );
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
            app.worker_update(
                Update::Fresh {
                    id,
                    ready: true,
                    moved_from: None,
                },
                &tx,
            );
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
    fn fresh_first_message_preserves_attachment_and_is_released_once() {
        let mut app = blank();
        let (tx, mut rx) = mpsc::channel(4);
        let draft = app.fresh.id.unwrap();
        app.update(checked_project(draft));
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let file = Attachment::text("/new".into(), "contents".into());
        app.attachments.restore(draft, vec![file.clone()]);
        enter(&mut app, "/new", &tx);
        let id = saving(&app, &mut rx);
        assert!(confirm(&mut app, SessionId::new()).is_none());
        let (input, literal) = confirm(&mut app, id).unwrap();
        // The attachment label must remain literal when recalled without the file.
        assert!(literal);
        assert_eq!(input.text, "/new");
        assert!(input.attachments == vec![file.clone()]);
        assert!(confirm(&mut app, id).is_none());
        assert!(rx.try_recv().is_err());
        app.update(Update::Error {
            message: "unrelated error".into(),
            draft: None,
        });
        app.update(Update::FirstTurnRefused {
            target: SessionId::new(),
            message: "late refusal".into(),
        });
        assert!(app.pending && app.switching && app.editor.is_empty());
        app.update(Update::FirstTurnRefused {
            target: id,
            message: "refused".into(),
        });
        assert_eq!(app.editor.text(), "/new");
        assert!(app.attachments.selected(draft, "/new") == vec![file]);
        assert!(!app.pending && !app.switching);
    }

    #[test]
    fn a_detour_through_a_blank_preview_preserves_saved_chats_displaced_edits() {
        let mut app = attached();
        let saved = app.session.as_ref().unwrap().id;
        let file = Attachment::text("[note]".into(), "keep".into());
        app.attachments.restore(saved, vec![file.clone()]);
        app.editor.remember_unsent(saved, "keep [note]", None);
        let preview = SessionId::new();
        app.update(Update::Fresh {
            id: preview,
            moved_from: None,
            ready: true,
        });
        bind(&mut app, preview, true);
        app.editor.history_previous();
        assert!(app.editor.is_empty());
        app.editor.remember_unsent(preview, "preview only", None);
        bind(&mut app, saved, false);
        assert_eq!(app.editor.unsent().count(), 1);
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "keep [note]");
        assert!(app.attachments.selected(saved, app.editor.text()) == vec![file]);
    }

    #[test]
    fn recalled_move_carries_the_edit_only_to_a_confirmed_preview() {
        for confirmed in [true, false] {
            let mut app = blank();
            let old = app.fresh.id.unwrap();
            let file = Attachment::text("[note]".into(), "snapshot".into());
            let text = "/resume [note]";
            app.attachments.restore(old, vec![file.clone()]);
            app.editor
                .set_draft(text, Some(QueuedText::Literal))
                .unwrap();
            app.editor.record_history("/move ..");
            app.editor.history_previous();
            let (tx, mut rx) = mpsc::channel(2);
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(
                matches!(rx.try_recv(), Ok(Action::Move { session_id, .. }) if session_id == old)
            );
            let target = SessionId::new();
            app.update(Update::Fresh {
                id: target,
                moved_from: confirmed.then_some(old),
                ready: true,
            });
            bind(&mut app, target, true);
            assert!(app.drafts.is_empty() && app.saved_queue_sources.is_empty());
            assert!(app.attachments.selected(old, text).is_empty());
            if confirmed {
                assert_eq!(app.editor.text(), text);
                assert_eq!(app.editor.queued, Some(QueuedText::Literal));
                assert!(app.attachments.selected(target, text) == vec![file]);
            } else {
                assert!(app.editor.is_empty() && app.editor.queued.is_none());
                assert!(app.attachments.selected(target, text).is_empty());
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn only_a_confirmed_preview_move_carries_displaced_edits_to_another_preview() {
        for confirmed in [true, false] {
            let mut app = blank();
            let old = app.fresh.id.unwrap();
            let file = Attachment::text("[note]".into(), "previous".into());
            let text = "!earlier [note]";
            app.attachments.restore(old, vec![file.clone()]);
            app.editor
                .remember_unsent(old, text, Some(QueuedText::Literal));
            let target = SessionId::new();
            app.update(Update::Fresh {
                id: target,
                moved_from: confirmed.then_some(old),
                ready: true,
            });
            bind(&mut app, target, true);
            app.editor.history_previous();
            assert_eq!(app.editor.unsent_for(old).count(), 0);
            assert!(app.attachments.selected(old, text).is_empty());
            if confirmed {
                assert_eq!(app.editor.text(), text);
                assert_eq!(app.editor.queued, Some(QueuedText::Literal));
                assert!(app.attachments.selected(target, text) == vec![file]);
            } else {
                assert!(app.editor.is_empty());
                assert!(app.attachments.selected(target, text).is_empty());
            }
        }
    }

    #[test]
    fn first_save_keeps_the_reopened_previews_displaced_draft_and_its_file() {
        let mut original = blank();
        let old = original.fresh.id.unwrap();
        let text = "!earlier [note]";
        let file = Attachment::text("[note]".into(), "original".into());
        original.attachments.restore(old, vec![file.clone()]);
        original
            .editor
            .set_draft(text, Some(QueuedText::Literal))
            .unwrap();

        let mut app = checked_blank();
        let preview = app.fresh.id.unwrap();
        assert_ne!(preview, old);
        app.editor.insert("first [sent]").unwrap();
        app.restore_after_update(original.snapshot_for_update().unwrap());
        let sent = Attachment::text("[sent]".into(), "submitted".into());
        app.attachments.restore(preview, vec![sent.clone()]);
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        let saved = saving(&app, &mut rx);
        let (prompt, _) = confirm(&mut app, saved).unwrap();
        assert_eq!(prompt.text, "first [sent]");
        assert!(prompt.attachments == vec![sent]);
        bind(&mut app, saved, false);
        app.update(Update::Accepted);
        assert!(app.attachments.selected(preview, text).is_empty());
        assert!(app.attachments.selected(saved, "[sent]").is_empty());
        assert!(app.attachments.selected(saved, text) == vec![file.clone()]);
        assert_eq!(app.editor.unsent_for(saved).count(), 1);

        // Check immediate recall and a replacement before the first recall.
        let bytes = serde_json::to_vec(&app.snapshot_for_update().unwrap()).unwrap();
        app.editor.history_previous();
        assert_eq!(app.editor.text(), prompt.text);
        app.editor.history_previous();
        assert_eq!(app.editor.text(), text);
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));

        let mut next = App::default();
        bind(&mut next, saved, false);
        next.restore_after_update(serde_json::from_slice(&bytes).unwrap());
        assert!(next.editor.is_empty());
        next.editor.history_previous();
        assert_eq!(next.editor.text(), text);
        assert_eq!(next.editor.queued, Some(QueuedText::Literal));
        assert!(next.attachments.selected(saved, text) == vec![file]);
        assert!(!next.pending && rx.try_recv().is_err());
    }

    #[test]
    fn deletion_before_the_first_bind_consumes_the_input_and_allows_another_choice() {
        for text in [
            "first prompt",
            "/goal first",
            "/goal queue first",
            "!echo first",
        ] {
            let mut app = checked_blank();
            let (tx, mut rx) = mpsc::channel(8);
            if text == "first prompt" {
                app.attachments.restore(
                    app.fresh.id.unwrap(),
                    vec![Attachment::text(text.into(), "contents".into())],
                );
            }
            enter(&mut app, text, &tx);
            let target = saving(&app, &mut rx);
            assert!(confirm_input(&mut app, target, 5).is_some());
            assert_eq!(app.attachments.submitted.is_some(), text == "first prompt");
            app.update(Update::FirstTurnDeleted {
                target: SessionId::new(),
                message: "Stale deletion".into(),
            });
            assert!(app.fresh.saving(target) && app.pending && app.switching);
            let message =
                format!("This chat was deleted. Restore it with quip session unarchive {target}.");
            assert!(!app.worker_update(
                Update::FirstTurnDeleted {
                    target,
                    message: message.clone()
                },
                &tx
            ));
            assert!(!app.fresh.has_first_turn() && !app.pending && !app.switching);
            assert!(app.editor.is_empty() && app.session.is_none() && app.branch.is_none());
            assert!(app.input.goal_pause.is_none() && app.shells.is_empty());
            assert!(app.attachments.is_empty() && app.submitted_queue_source.is_none());
            let session = attached().session.unwrap();
            let id = session.id;
            app.update(Update::Picker(vec![PickerRow {
                ephemeral: false,
                shell: None,
                session,
                run: None,
                goal: None,
                first_prompt: None,
                message_count: 1,
                coordination: Default::default(),
            }]));
            assert!(app.picker_all && app.screen == Screen::Picker);
            assert_eq!(app.status, message);
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            assert!(matches!(next_action(&mut rx), Some(Action::Attach(chosen)) if chosen == id));
            assert!(!app.worker_update(binding(id, false), &tx));
            assert!(app.editor.is_empty() && next_action(&mut rx).is_none());
        }
    }

    #[test]
    fn close_is_local_while_the_first_submission_waits_for_the_daemon() {
        for text in [
            "First prompt",
            "/goal first",
            "/goal queue first",
            "!echo first",
            "!!echo first",
        ] {
            for released in [false, true] {
                let mut app = checked_blank();
                let (tx, mut rx) = mpsc::channel(4);
                enter(&mut app, text, &tx);
                let target = saving(&app, &mut rx);
                if released {
                    assert!(confirm_input(&mut app, target, 5).is_some());
                }
                for ch in "/close".chars() {
                    assert!(!app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &tx));
                }
                assert!(app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
                assert!(rx.try_recv().is_err());
            }
        }
    }

    #[test]
    fn first_literal_refusal_and_full_queue_preserve_the_editor() {
        let mut app = blank();
        let draft = app.fresh.id.unwrap();
        app.update(checked_project(draft));
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (tx, mut rx) = mpsc::channel(1);
        let text = "/new";
        app.editor
            .set_draft(text, Some(QueuedText::Literal))
            .unwrap();
        tx.try_send(Action::Picker).unwrap();
        app.submit(&tx, QueuedInputKind::Steering);
        assert_eq!(app.editor.text(), text);
        assert!(!app.pending && !app.switching && app.fresh.first.is_none());
        assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
        app.submit(&tx, QueuedInputKind::Steering);
        let target = saving(&app, &mut rx);
        let (prompt, literal) = confirm(&mut app, target).unwrap();
        assert_eq!(prompt.text, text);
        assert!(literal);
        app.update(Update::FirstTurnRefused {
            target,
            message: "refused".into(),
        });
        assert_eq!(app.editor.text(), text);
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(rx.try_recv().is_err());
    }

    fn queued_first(tx: &mpsc::Sender<Action>, rx: &mut mpsc::Receiver<Action>) -> App {
        let mut app = checked_blank();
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
        let Action::PrepareFirstTurn {
            target,
            revision: Some(revision),
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected a first submission")
        };
        app.update(checked_project(app.fresh.id.unwrap()));
        assert!(matches!(confirm_input(app, target, revision),
            Some(network::FirstInput::Create(spec)) if spec.objective == "first"));
        assert!(confirm_input(app, target, revision).is_none());
        app.worker_update(binding(target, false), tx);
        assert!(app.pending);
        app.worker_update(Update::GoalStarted(target, GoalId::new()), tx);
        app.worker_update(Update::GoalNotice("Started".into()), tx);
        assert!(!app.pending && !app.switching);
        assert!(next_action(rx).is_none());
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
                            assignment_event: Some(1),
                            name: "Kant".into(),
                            model: None,
                            effort: None,
                            context_tokens: None,
                            run_id: None,
                            started_at_ms: 1,
                            model_wait_started_at_ms: None,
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
            if shortcut {
                assert!(matches!(rx.try_recv(), Ok(Action::AttachAgent(target)) if target == id));
            } else {
                assert!(matches!(rx.try_recv(), Ok(Action::Attach(target)) if target == id));
            }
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

    fn running_card(session_id: SessionId, id: GoalId) -> Update {
        Update::GoalCard {
            session_id,
            goal: Some(GoalCard {
                id: Some(id),
                objective: "check this repository".into(),
                status: GoalStatusKind::Running,
                blocked_on: None,
            }),
        }
    }

    #[test]
    fn fresh_first_goal_preserves_a_pause_requested_while_saving() {
        for queued in [false, true] {
            for double in [false, true] {
                let mut app = checked_blank();
                let (tx, mut rx) = mpsc::channel(4);
                let prefix = if queued { "/goal queue" } else { "/goal" };
                enter(
                    &mut app,
                    &format!("{prefix} check this repository\n- tests pass"),
                    &tx,
                );
                let target = saving(&app, &mut rx);
                let clear = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
                if !double {
                    assert!(!app.key(clear, &tx));
                }
                let input = confirm_input(&mut app, target, 5).unwrap();
                let spec = match (queued, input) {
                    (false, network::FirstInput::Create(spec))
                    | (true, network::FirstInput::Queue(spec)) => spec,
                    _ => panic!("wrong goal submission"),
                };
                assert_eq!(spec.objective, "check this repository");
                assert_eq!(spec.criteria, ["tests pass"]);
                if double {
                    assert!(!app.key(clear, &tx));
                    assert!(!app.key(clear, &tx));
                    assert!(app.input.closing);
                }
                assert!(!app.worker_update(Update::Status("Retrying saved chat".into()), &tx));
                if !double {
                    app.worker_update(
                        Update::TrustQuestion {
                            view: project(target, Some(TrustPromptReason::FirstSeen)),
                            status: None,
                        },
                        &tx,
                    );
                    app.worker_update(Update::TrustAnswered(target), &tx);
                }
                assert!(app.pending && app.switching);
                assert!(next_action(&mut rx).is_none());
                assert!(!app.worker_update(binding(target, false), &tx));
                assert!(app.pending && !app.switching);
                assert!(matches!(
                    app.input.goal_pause,
                    Some(interrupt::GoalPause::Starting { pause: true })
                ));
                let id = GoalId::new();
                if queued {
                    assert!(!app.worker_update(running_card(target, id), &tx));
                }
                assert!(!app.worker_update(Update::GoalStarted(target, id), &tx));
                assert!(next_action(&mut rx).is_none());
                if queued {
                    while tx.capacity() > 0 {
                        assert!(tx.try_send(Action::CapacityCheck).is_ok());
                    }
                }
                assert!(!app.worker_update(Update::GoalNotice("Started".into()), &tx));
                if queued {
                    assert!(!app.retry_goal_commands(&tx));
                    while let Ok(action) = rx.try_recv() {
                        assert!(matches!(action, Action::CapacityCheck));
                    }
                    assert!(app.retry_goal_commands(&tx));
                }
                assert!(
                    matches!(next_action(&mut rx), Some(Action::Goal {session_id, action: goal::Action::Change(Some(requested), goal::Change::Pause), ..}) if session_id == target && requested == id)
                );
                assert_eq!(
                    app.worker_update(Update::GoalNotice("Paused".into()), &tx),
                    double
                );
                assert!(next_action(&mut rx).is_none());
            }
        }
    }

    #[test]
    fn a_deferred_pause_never_targets_the_replacement_for_a_queued_first_goal() {
        let mut app = checked_blank();
        let (tx, mut rx) = mpsc::channel(4);
        enter(&mut app, "/goal queue first", &tx);
        let target = saving(&app, &mut rx);
        assert!(confirm_input(&mut app, target, 5).is_some());
        assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
        app.worker_update(binding(target, false), &tx);
        app.worker_update(running_card(target, GoalId::new()), &tx);
        app.worker_update(Update::GoalNotice("Queued".into()), &tx);
        assert!(!app.pending && app.input.goal_pause.is_none());
        assert!(next_action(&mut rx).is_none());
    }

    #[test]
    fn first_goal_requires_the_original_empty_branch_trust_and_settings() {
        for case in ["branch", "head", "trust", "settings"] {
            let mut app = checked_blank();
            let (tx, mut rx) = mpsc::channel(1);
            let text = "/goal queue first";
            assert!(tx.try_send(Action::CapacityCheck).is_ok());
            enter(&mut app, text, &tx);
            assert_eq!(app.editor.text(), text);
            assert!(!app.pending && !app.switching && app.input.goal_pause.is_none());
            assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
            enter(&mut app, text, &tx);
            let target = saving(&app, &mut rx);
            match case {
                "branch" => {
                    let branch = BranchId::new();
                    app.session.as_mut().unwrap().active_branch = branch;
                    app.branch.as_mut().unwrap().id = branch;
                }
                "head" => app.branch.as_mut().unwrap().head = Some(NodeId::new()),
                "trust" => app.trust.view.as_mut().unwrap().manifest_digest = "changed".into(),
                _ => {}
            }
            let revision = if case == "settings" { 6 } else { 5 };
            assert!(
                confirm_input(&mut app, target, revision).is_none(),
                "{case}"
            );
            assert_eq!(app.editor.text(), text);
            assert!(!app.pending && !app.switching);
            assert!(app.fresh.first.is_none() && app.input.goal_pause.is_none());
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn first_goal_or_shell_refusal_preserves_the_editor_and_stale_confirmation_cannot_send() {
        for text in [
            "/goal first",
            "/goal queue first",
            "  ! echo first  ",
            "!!  echo first  ",
        ] {
            for newer in ["", "still editing"] {
                let mut app = checked_blank();
                let draft = app.fresh.id;
                let (tx, mut rx) = mpsc::channel(4);
                enter(&mut app, text, &tx);
                let target = saving(&app, &mut rx);
                assert!(confirm_input(&mut app, target, 5).is_some());
                app.editor.set_text(newer).unwrap();
                assert!(confirm_input(&mut app, target, 5).is_none());
                app.worker_update(
                    Update::FirstTurnRefused {
                        target,
                        message: "Refused".into(),
                    },
                    &tx,
                );
                assert!(confirm_input(&mut app, target, 5).is_none());
                assert_eq!(
                    app.editor.text(),
                    if newer.is_empty() { text } else { newer }
                );
                if !newer.is_empty() {
                    app.editor.history_previous();
                    assert_eq!(app.editor.text(), text);
                    app.editor.history_next();
                    assert_eq!(app.editor.text(), newer);
                }
                assert_eq!(app.fresh.id, draft);
                assert!(app.running_shell().is_none());
                assert!(app.fresh.first.is_none() && app.input.goal_pause.is_none());
                assert!(!app.pending && !app.switching);
                assert!(next_action(&mut rx).is_none());
            }
        }
    }

    #[test]
    fn fresh_first_refusal_restores_input_and_stale_confirmation_cannot_send() {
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
            assert!(confirm_input(&mut app, id, 5).is_none());
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn fresh_first_shell_can_be_cancelled_before_the_save_finishes() {
        for text in ["!echo example", "!!echo example"] {
            let mut app = checked_blank();
            let draft = app.fresh.id;
            let (tx, mut rx) = mpsc::channel(4);
            enter(&mut app, text, &tx);
            let target = saving(&app, &mut rx);
            assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx));
            assert!(confirm_input(&mut app, target, 5).is_none());
            assert_eq!(app.fresh.id, draft);
            assert!(app.ephemeral && app.fresh.first.is_none());
            assert!(rx.try_recv().is_err());
            assert!(app.running_shell().is_none() && !app.pending && !app.switching);
            app.editor.history_previous();
            assert_eq!(app.editor.text(), text);
        }
    }

    #[test]
    fn first_shell_escape_uses_the_original_request_across_a_failed_binding() {
        for excluded in [false, true] {
            for phase in ["receipt", "bind", "attached"] {
                let mut app = checked_blank();
                let (tx, mut rx) = mpsc::channel(4);
                let text = if excluded {
                    "!!  echo example"
                } else {
                    "! echo example"
                };
                enter(&mut app, text, &tx);
                let target = saving(&app, &mut rx);
                let original = app.running_shell().unwrap().clone();
                let network::FirstInput::Shell { request, cancel } =
                    confirm_input(&mut app, target, 5).unwrap()
                else {
                    panic!("expected a first shell command")
                };
                assert_eq!(request, original.request);
                assert_eq!(request.exclude_from_context, excluded);
                assert_eq!(request.command, "echo example");
                assert!(confirm_input(&mut app, target, 5).is_none());
                app.editor.set_text("still editing").unwrap();
                let escape = key(KeyCode::Esc, KeyModifiers::NONE);
                if phase == "receipt" {
                    assert!(!app.key(escape, &tx));
                }
                app.worker_update(Update::Status("Reconnecting".into()), &tx);
                assert!(app.pending && app.switching);
                app.worker_update(binding(target, false), &tx);
                if phase == "bind" {
                    assert!(!app.key(escape, &tx));
                }
                assert_eq!(cancel.is_cancelled(), phase != "attached");
                assert!(app.pending && app.switching);
                let mut accepted = original;
                accepted.request.session_id = target;
                accepted.request.branch_id = app.branch.as_ref().unwrap().id;
                app.worker_update(Update::Shell(Box::new(accepted.clone())), &tx);
                assert_eq!(app.running_shell(), Some(&accepted));
                assert_eq!(app.shells.len(), 1);
                assert!(!app.pending && !app.switching && app.fresh.first.is_none());
                assert_eq!(app.editor.text(), "still editing");
                assert!(next_action(&mut rx).is_none());
                if phase == "attached" {
                    assert!(!app.key(escape, &tx));
                    assert!(
                        matches!(next_action(&mut rx), Some(Action::CancelShell { scope, id })
                        if scope == accepted.request.scope() && id == request.id)
                    );
                }
                accepted.status = UserShellStatus::Cancelled;
                app.worker_update(Update::Shell(Box::new(accepted)), &tx);
                assert!(app.running_shell().is_none());
                assert_eq!(app.editor.text(), "still editing");
                assert!(next_action(&mut rx).is_none());
            }
        }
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
