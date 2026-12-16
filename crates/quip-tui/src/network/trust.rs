//! Project trust in the terminal. An attach whose chat folder has MCP
//! servers or extensions waiting for a decision stops after it binds the
//! chat, before anything of the chat is shown, and asks the user. While it
//! asks, the worker reads the folder's trust again every second, so a
//! decision saved elsewhere closes the question and a folder whose resources
//! changed draws it again. The same reads keep the worker's connection, and
//! with it an ephemeral chat, inside the daemon's idle limit. `/reload` asks
//! the same question in a chat already shown, and `/trust` reads and saves
//! the chat's decision. The views these read also give the chat's warning
//! lines and the startup listing's lines for resources that do not start.
//!
//! Every request goes on the worker's own connection, which is bound to an
//! ephemeral chat, the only connection whose requests find that chat's own
//! decision.

use super::*;
use std::collections::HashSet;

/// The daemon scans the folder for each read and may hash its files.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A waiting question reads the folder again every fourth 250 ms tick.
const POLL_TICKS: u8 = 4;

/// The status when the daemon cannot read or save project trust.
pub(crate) const UNAVAILABLE: &str =
    "Project trust is unavailable from this daemon. Run quip restart after updating.";
/// The status when a choice reached a folder whose resources, or whose
/// path, changed after the dialog showed them.
pub(crate) const CHANGED: &str = "Project resources changed; review them again.";
/// The status for `/trust` in a child agent's chat.
pub(crate) const CHILD: &str = "Child agents use the root chat's project trust.";

/// Only an uninterrupted project check may release a prompt entered
/// before startup. Choosing an untrusted folder is still a valid decision.
pub(crate) fn checked_for_send(view: &ProjectTrustView) -> bool {
    view.prompt.is_none() && view.store_problem.is_none() && view.child_of.is_none()
}

/// What a chat's trust was read for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Read {
    /// The chat was shown: the warning lines for resources that do not start.
    Attached,
    /// A run of the chat ended: a warning for resources that changed during it.
    RunEnded,
    /// `/reload` finished: a question when resources wait for review.
    Reloaded,
    /// A choice was saved, or a question closed: the listing's lines only.
    Saved,
    /// `/settings` saved a new `default_project_trust`: the listing's lines,
    /// and a warning line when resources that had started stop.
    Fallback,
}

/// A choice from the question or `/trust`, for the folder and the resources
/// the dialog showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) session_id: SessionId,
    pub(crate) choice: ProjectTrustChoice,
    /// The `root` of the view the dialog showed.
    pub(crate) root: String,
    /// The `manifest_digest` of the view the dialog showed.
    pub(crate) digest: String,
}

/// The worker's project trust state.
#[derive(Default)]
pub(super) struct State {
    /// The process's `--approve` (`true`) or `--no-approve` (`false`),
    /// applied once to each chat the client opens.
    approve: Option<bool>,
    /// The chats the flags were applied to on this client.
    flagged: HashSet<SessionId>,
    question: Option<Question>,
    /// Questions cancelled on this client, by chat and manifest digest,
    /// which are not asked again.
    dismissed: HashSet<(SessionId, String)>,
}

impl State {
    pub(super) fn new(approve: Option<bool>) -> Self {
        Self {
            approve,
            ..Self::default()
        }
    }

    /// The flags for a chat the client opens, until they applied to it or
    /// it was shown. A chat shown again, after `/tree`, a branch summary or
    /// an agent's chat, keeps any decision saved since, such as with
    /// `/trust`, and resources that changed since stay waiting for review.
    pub(super) fn approve_for(&self, session_id: SessionId) -> Option<bool> {
        self.approve.filter(|_| !self.flagged.contains(&session_id))
    }

    /// The launch approval was for the original folder only. The negative
    /// flag still applies to the new folder.
    pub(super) fn moved_draft(&mut self, id: SessionId) {
        if self.approve == Some(true) {
            self.flags_applied(id);
        }
    }

    /// Notes that the flags applied to a chat, or that it was shown after
    /// they were tried, so they are not applied to it again.
    pub(super) fn flags_applied(&mut self, session_id: SessionId) {
        if self.approve.is_some() {
            self.flagged.insert(session_id);
        }
    }

    /// Whether an attach waits for the user's answer.
    pub(super) fn holds_attach(&self) -> bool {
        self.question
            .as_ref()
            .is_some_and(|question| question.attach.is_some())
    }

    /// A deliberate Enter may proceed after Escape on this exact manifest.
    /// The early startup shortcut still requires an uninterrupted check.
    pub(super) fn ready_for_first_input(&self, view: &ProjectTrustView) -> bool {
        view.store_problem.is_none() && view.child_of.is_none() && !self.asks(view)
    }

    /// A first submission changes the chat ID. Keep Escape local to this
    /// client and this manifest across the bind, including after a retry.
    pub(super) fn saved_draft(
        &mut self,
        draft: SessionId,
        target: SessionId,
        trust: &FirstTurnTrust,
    ) {
        if trust.prompt.is_some()
            && self
                .dismissed
                .remove(&(draft, trust.manifest_digest.clone()))
        {
            self.dismissed
                .insert((target, trust.manifest_digest.clone()));
        }
        self.flags_applied(target);
    }

    fn asks(&self, view: &ProjectTrustView) -> bool {
        view.prompt.is_some()
            && view.child_of.is_none()
            && !self
                .dismissed
                .contains(&(view.session_id, view.manifest_digest.clone()))
    }
}

/// A question on screen.
struct Question {
    /// The view the dialog shows, which a choice names.
    view: ProjectTrustView,
    /// The attach that waits for the answer; `None` for `/reload`'s.
    attach: Option<Held>,
    ticks: u8,
}

/// A bound chat that is not shown yet.
pub(super) struct Held {
    pub(super) session: Session,
    pub(super) ephemeral: bool,
    /// Why the chat flags after the tool selection did not apply, shown
    /// once the chat is.
    pub(super) flags_error: Option<(super::chat_flags::Application, TuiError)>,
    /// Why `--approve` or `--no-approve` did not apply, shown once the chat
    /// is.
    pub(super) setup_error: Option<TuiError>,
}

/// Whether a decision was saved elsewhere between the question's read and
/// `now`: the folder's saved decision, the chat's own, the policy or what
/// governs the folder changed, or a resource the question did not see
/// started now, as when a trusted folder's changed resources are approved
/// again, which keeps the saved decision's path and value. Resources that
/// were removed or became invalid end the question too, with no decision.
fn decided_elsewhere(asked: &ProjectTrustView, now: &ProjectTrustView) -> bool {
    asked.saved != now.saved
        || asked.session_grant != now.session_grant
        || asked.policy != now.policy
        || asked.folder != now.folder
        || now.resources.iter().any(|resource| {
            resource.admitted
                && !asked
                    .resources
                    .iter()
                    .any(|old| old.id == resource.id && old.admitted)
        })
}

/// What was decided elsewhere, for the status after the chat is shown.
fn decided(view: &ProjectTrustView) -> String {
    format!(
        "Trust decision saved elsewhere: {}.",
        if view.effective_trusted {
            "trusted"
        } else {
            "untrusted"
        }
    )
}

impl Worker {
    pub(super) async fn read_trust(
        &mut self,
        session_id: SessionId,
    ) -> Result<ProjectTrustView, TuiError> {
        match self
            .ask_within(ClientAction::GetProjectTrust { session_id }, READ_TIMEOUT)
            .await?
        {
            ServerResult::ProjectTrust(view) if view.session_id == session_id => Ok(*view),
            _ => Err(TuiError::Message(
                "unexpected project trust response".into(),
            )),
        }
    }

    /// A move with `--no-approve` must leave the destination disabled.
    /// Normal launch setup skips a grant for an empty project under Ask
    /// or Never. Inherited folder trust can still be active in that case.
    pub(super) async fn disable_moved_project(
        &mut self,
        session_id: SessionId,
    ) -> Result<ProjectTrustView, TuiError> {
        let unconfirmed = || {
            TuiError::Message(
                "Could not confirm that project resources are disabled. Try again.".into(),
            )
        };
        self.apply_trust_flags(session_id, false)
            .await
            .map_err(|_| unconfirmed())?;
        let mut view = self.read_trust(session_id).await?;
        if view.folder.trusted {
            if view.child_of.is_some() || view.store_problem.is_some() {
                return Err(unconfirmed());
            }
            let root = view.root;
            let update = ProjectTrustUpdate {
                session_id,
                root: root.clone(),
                expected_manifest_digest: view.manifest_digest,
                choice: ProjectTrustChoice::UntrustSession,
            };
            let result = self
                .ask_within(
                    ClientAction::SetProjectTrust(Box::new(update)),
                    READ_TIMEOUT,
                )
                .await?;
            if !matches!(result, ServerResult::ProjectTrust(receipt)
                if receipt.session_id == session_id && receipt.root == root && receipt.session_grant == Some(false))
            {
                return Err(unconfirmed());
            }
            view = self.read_trust(session_id).await?;
            if view.root != root
                || view.session_grant != Some(false)
                || view.folder.source != DecisionSource::Grant
                || view.effective_trusted
            {
                return Err(unconfirmed());
            }
        }
        if !checked_for_send(&view)
            || view.folder.trusted
            || view.resources.iter().any(|resource| resource.admitted)
        {
            return Err(unconfirmed());
        }
        Ok(view)
    }

    /// The attach's trust step, after the chat is bound and before it is
    /// shown. Returns the chat with its view, or `None` when the folder's
    /// resources wait for the user and the attach waits with them. A daemon
    /// that serves no project trust, refuses the read or does not answer in
    /// time shows the chat without a view, and so without warnings.
    pub(super) async fn trust_gate(
        &mut self,
        held: Held,
        verified: Option<ProjectTrustView>,
    ) -> Option<(Held, Option<ProjectTrustView>)> {
        if let Some(question) = self.trust.question.take() {
            // Another chat opened while a question waited; it is gone.
            self.emit(Update::TrustAnswered(question.view.session_id))
                .await;
        }
        // A moved draft's strict readback is also the view the editor sees.
        let view = match verified {
            Some(view) => Some(view),
            None => self.read_trust(held.session.id).await.ok(),
        };
        match view {
            Some(view) if self.trust.asks(&view) => {
                self.trust.question = Some(Question {
                    view: view.clone(),
                    attach: Some(held),
                    ticks: 0,
                });
                self.emit(Update::TrustQuestion {
                    view: Box::new(view),
                    status: None,
                })
                .await;
                None
            }
            view => Some((held, view)),
        }
    }

    /// Reads a waiting question's folder again every second.
    pub(super) async fn poll_trust(&mut self) -> Result<(), TuiError> {
        let Some(question) = self.trust.question.as_mut() else {
            return Ok(());
        };
        question.ticks = question.ticks.wrapping_add(1);
        if question.ticks % POLL_TICKS != 0 {
            return Ok(());
        }
        let session_id = question.view.session_id;
        match self.read_trust(session_id).await {
            Ok(view) => self.question_view(view, None).await,
            // The chat is gone, or the daemon no longer serves trust: the
            // question cannot be answered, and the attach goes on.
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if matches!(error.code, ErrorCode::NotFound | ErrorCode::InvalidRequest) =>
            {
                self.close_question(None, None).await
            }
            // The next read connects again.
            Err(_) => Ok(()),
        }
    }

    /// A question's folder as read now: closed when nothing waits for the
    /// user any more, as after a decision saved elsewhere, and drawn again
    /// when the folder or its resources changed, so that the dialog never
    /// names a folder other than the one a choice carries.
    async fn question_view(
        &mut self,
        view: ProjectTrustView,
        status: Option<String>,
    ) -> Result<(), TuiError> {
        let Some(question) = self.trust.question.as_mut() else {
            return Ok(());
        };
        if view.prompt.is_none() || view.child_of.is_some() {
            let status = decided_elsewhere(&question.view, &view).then(|| decided(&view));
            return self.close_question(Some(view), status).await;
        }
        let changed = question.view != view;
        question.view = view.clone();
        if changed || status.is_some() {
            self.emit(Update::TrustQuestion {
                view: Box::new(view),
                status,
            })
            .await;
        }
        Ok(())
    }

    /// Closes the question and shows the chat its attach holds, with `view`
    /// for its warnings and `status` after it.
    async fn close_question(
        &mut self,
        view: Option<ProjectTrustView>,
        status: Option<String>,
    ) -> Result<(), TuiError> {
        let Some(question) = self.trust.question.take() else {
            return Ok(());
        };
        let session_id = question.view.session_id;
        self.emit(Update::TrustAnswered(session_id)).await;
        match question.attach {
            Some(held) => {
                let result = Box::pin(self.finish_attach(held, view, status)).await;
                self.finish_switch(result).await
            }
            None => {
                if let Some(view) = view {
                    self.trust_saved(view, Read::Saved).await;
                }
                if let Some(status) = status {
                    self.emit(Update::Status(status)).await;
                }
                Ok(())
            }
        }
    }

    /// The listing and the slash menu follow a decision, or a fallback,
    /// saved for the attached chat, since the daemon starts or stops its
    /// project extensions with it.
    async fn trust_saved(&mut self, view: ProjectTrustView, read: Read) {
        let session_id = view.session_id;
        self.emit(Update::Trust {
            view: Box::new(view),
            read,
        })
        .await;
        if self
            .attached
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            self.read_resources(session_id).await;
            self.refresh_extension_commands(session_id);
        }
    }

    /// Sends a choice from the question or `/trust`. A choice for a folder
    /// or resources that changed after the dialog showed them is refused
    /// with `Conflict`; the dialog then shows them again.
    pub(super) async fn trust_choice(&mut self, choice: Choice) -> Result<(), TuiError> {
        let asked = self
            .trust
            .question
            .as_ref()
            .is_some_and(|question| question.view.session_id == choice.session_id);
        // A connection that closed since the dialog's view was read may
        // reach a daemon that restarted meanwhile: the view is read again
        // before anything is saved.
        if asked && self.client.is_none() {
            match self.read_trust(choice.session_id).await {
                Ok(view)
                    if view.root == choice.root
                        && view.manifest_digest == choice.digest
                        && self.trust.asks(&view) =>
                {
                    if let Some(question) = self.trust.question.as_mut() {
                        question.view = view;
                    }
                }
                Ok(view) => return self.question_view(view, Some(CHANGED.into())).await,
                Err(error) => {
                    let message = self.trust_failure(error).await;
                    return self.question_failed(message).await;
                }
            }
        }
        let trusted = choice.choice.approves_resources();
        let update = ProjectTrustUpdate {
            session_id: choice.session_id,
            choice: choice.choice,
            root: choice.root,
            expected_manifest_digest: choice.digest,
        };
        let result = self
            .ask_within(
                ClientAction::SetProjectTrust(Box::new(update)),
                READ_TIMEOUT,
            )
            .await;
        match result {
            Ok(ServerResult::ProjectTrust(view)) if view.session_id == choice.session_id => {
                if asked {
                    self.close_question(Some(*view), None).await
                } else {
                    self.emit(Update::TrustSaved {
                        session_id: choice.session_id,
                        trusted,
                    })
                    .await;
                    self.trust_saved(*view, Read::Saved).await;
                    Ok(())
                }
            }
            Ok(_) => {
                self.trust_refused(asked, "unexpected project trust response".into())
                    .await
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if error.code == ErrorCode::Conflict =>
            {
                match self.read_trust(choice.session_id).await {
                    Ok(view) if asked => self.question_view(view, Some(CHANGED.into())).await,
                    Ok(view) => {
                        self.emit(Update::TrustDialog {
                            view: Box::new(view),
                            status: Some(CHANGED.into()),
                        })
                        .await;
                        Ok(())
                    }
                    Err(error) => {
                        let message = self.trust_failure(error).await;
                        self.trust_refused(asked, message).await
                    }
                }
            }
            Err(error) => {
                let message = self.trust_failure(error).await;
                self.trust_refused(asked, message).await
            }
        }
    }

    /// What a trust request the user made shows when it failed: the
    /// service's state while the daemon updates or restarts, as other
    /// requests show it, or else the daemon's refusal or the error.
    async fn trust_failure(&mut self, error: TuiError) -> String {
        if let Some(away) = self.away(&error).await {
            return away;
        }
        match error {
            TuiError::Runtime(RuntimeError::Remote(error)) => refusal(&error),
            error => error.to_string(),
        }
    }

    /// A choice that was not saved: the question shows why and takes keys
    /// again; `/trust`, already closed, says why in the status.
    async fn trust_refused(&mut self, asked: bool, message: String) -> Result<(), TuiError> {
        if asked {
            return self.question_failed(message).await;
        }
        self.emit(Update::Status(message)).await;
        Ok(())
    }

    async fn question_failed(&mut self, message: String) -> Result<(), TuiError> {
        if let Some(question) = &self.trust.question {
            self.emit(Update::TrustQuestion {
                view: Box::new(question.view.clone()),
                status: Some(message),
            })
            .await;
        }
        Ok(())
    }

    /// Escape at the question saves nothing. The chat is shown, with its
    /// approved resources started and the others not, and this client does
    /// not ask again about the same resources.
    pub(super) async fn trust_cancel(
        &mut self,
        session_id: SessionId,
        digest: String,
    ) -> Result<(), TuiError> {
        let Some(question) = self
            .trust
            .question
            .as_ref()
            .filter(|question| question.view.session_id == session_id)
        else {
            return Ok(());
        };
        let view = question.view.clone();
        self.trust.dismissed.insert((session_id, digest));
        self.close_question(Some(view), None).await
    }

    /// `/trust`: reads the chat's trust for the dialog. A child agent's chat
    /// follows its root chat and gets no dialog.
    pub(super) async fn open_trust(&mut self, session_id: SessionId) {
        let update = match self.read_trust(session_id).await {
            Ok(view) if view.child_of.is_some() => Update::Status(CHILD.into()),
            Ok(view) => Update::TrustDialog {
                view: Box::new(view),
                status: None,
            },
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if error.code == ErrorCode::InvalidRequest =>
            {
                Update::Status(UNAVAILABLE.into())
            }
            Err(error) => Update::Status(self.trust_failure(error).await),
        };
        self.emit(update).await;
    }

    /// Reads the attached chat's trust after a run ended, `/reload`, or a
    /// new `default_project_trust` saved from `/settings`. After `/reload`,
    /// resources waiting for review raise the question in the chat; after a
    /// run, they only add a warning line; after a save, the listing and the
    /// slash menu follow, as after a decision, with no question. A failed
    /// read says nothing.
    pub(super) async fn reread_trust(&mut self, session_id: SessionId, read: Read) {
        if self.trust.question.is_some()
            || self
                .attached
                .as_ref()
                .is_none_or(|session| session.id != session_id)
        {
            return;
        }
        let Ok(view) = self.read_trust(session_id).await else {
            return;
        };
        if read == Read::Fallback {
            self.trust_saved(view, read).await;
            return;
        }
        if read == Read::Reloaded && self.trust.asks(&view) {
            self.trust.question = Some(Question {
                view: view.clone(),
                attach: None,
                ticks: 0,
            });
            self.emit(Update::TrustQuestion {
                view: Box::new(view.clone()),
                status: None,
            })
            .await;
        }
        self.emit(Update::Trust {
            view: Box::new(view),
            read,
        })
        .await;
    }

    /// Closes the question for a chat that was deleted, which nothing can
    /// answer any more.
    pub(super) async fn forget_trust(&mut self, session_id: SessionId) {
        if self
            .trust
            .question
            .as_ref()
            .is_some_and(|question| question.view.session_id == session_id)
        {
            self.trust.question = None;
            self.emit(Update::TrustAnswered(session_id)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_follows_only_the_reviewed_draft_into_its_saved_binding() {
        for reason in [TrustPromptReason::FirstSeen, TrustPromptReason::Changed] {
            let mut state = State::default();
            let draft = SessionId::new();
            let target = SessionId::new();
            let ServerResult::ProjectTrust(mut view) = super::super::tests::quiet_trust(draft)
            else {
                unreachable!()
            };
            view.prompt = Some(reason);
            assert!(!state.ready_for_first_input(&view));
            state
                .dismissed
                .insert((draft, view.manifest_digest.clone()));
            assert!(state.ready_for_first_input(&view));
            assert!(!checked_for_send(&view));

            let reviewed = FirstTurnTrust::from(view.as_ref());
            state.saved_draft(draft, target, &reviewed);
            assert!(!state.ready_for_first_input(&view));
            view.session_id = target;
            assert!(!state.asks(&view));
            assert!(State::default().asks(&view));
            view.manifest_digest.push('1');
            assert!(state.asks(&view));
            assert!(!state.ready_for_first_input(&view));
        }
    }
}
