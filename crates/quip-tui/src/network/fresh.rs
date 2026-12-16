//! Let a blank local launch discover its models, permissions and resources
//! against an in-memory chat. Only an explicit first action creates a saved
//! identity and captures the environment on disk.
use super::*;
use quip_runtime::chat_setup::PreparedSetup;

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SessionId>,
    pub(super) target: Option<SessionId>,
    pub(super) changes: Vec<ChatModelChange>,
}

impl State {
    pub(super) fn launch(mode: &LaunchMode, setup: &PreparedSetup, remote: bool) -> Self {
        let defer = !remote
            && setup.initial_id.is_none()
            && setup.name.is_none()
            && matches!(
                mode,
                LaunchMode::New {
                    ephemeral: false,
                    initial_prompt: None,
                    ..
                }
            );
        Self {
            id: defer.then(SessionId::new),
            ..Self::default()
        }
    }
}

impl Worker {
    pub(super) async fn save_first(
        &mut self,
        draft: SessionId,
        target: SessionId,
    ) -> Result<(), TuiError> {
        let Some(session) = self.attached.as_ref().filter(|session| {
            session.id == draft
                && draft != target
                && self.private_scope == Some(draft)
                && self.fresh.id == Some(draft)
                && session.parent_id.is_none()
                && self.run.is_none()
                && self.branch.as_ref().is_some_and(|branch| {
                    branch.session_id == draft
                        && branch.id == session.active_branch
                        && branch.head.is_none()
                })
        }) else {
            return Err(TuiError::Message(
                "The chat changed. Review your draft before sending.".into(),
            ));
        };
        let action = EnvironmentStore::create_session_with(
            &self.paths.state,
            std::path::Path::new(session.effective_cwd()),
            false,
            SessionCreation {
                id: Some(target),
                tools: self.chat_flags.creation_tools(),
                name: session.name.clone(),
            },
        )?;
        self.fresh.target = Some(target);
        self.chat_flags.user_opens();
        self.pending = Some(Pending {
            action,
            after: After::Create {
                draft: false,
                prompt: None,
                uncertain: false,
            },
        });
        self.finish_pending().await
    }

    // A confirmed bind alone is not enough. The first request must run under
    // the user's selected settings. Reapply successful pre-send changes after
    // launch flags, checking the saved revision at every step.
    pub(super) async fn finish_first(
        &mut self,
        id: SessionId,
        ready: bool,
    ) -> Result<(), TuiError> {
        let fresh = std::mem::take(&mut self.fresh);
        if !ready {
            return Err(TuiError::Message(
                "Chat setup changed. Check the settings before sending your draft.".into(),
            ));
        }
        if !fresh.changes.is_empty() {
            let mut expected_revision = self
                .chat_model_state
                .as_ref()
                .filter(|state| state.session_id == id)
                .ok_or_else(|| {
                    TuiError::Message("Check model settings before sending your draft.".into())
                })?
                .preferences
                .revision;
            for change in fresh.changes {
                let update = ChatModelUpdate {
                    session_id: id,
                    expected_revision,
                    change,
                };
                match self.ask(ClientAction::SetChatModels(update)).await {
                    Ok(ServerResult::ChatModels(state)) if state.session_id == id => {
                        expected_revision = state.preferences.revision;
                    }
                    _ => {
                        self.chat_models(id, None, false).await;
                        return Err(TuiError::Message("Could not carry over model settings. Review them before sending your draft.".into()));
                    }
                }
            }
            self.chat_models(id, None, false).await;
        }
        self.emit(Update::FirstReady(id)).await;
        Ok(())
    }
}
