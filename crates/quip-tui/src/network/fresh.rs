//! Let a blank local launch discover its models, permissions and resources
//! against an in-memory chat. Only an explicit first action creates a saved
//! identity and captures the environment on disk.
use super::*;
use quip_runtime::chat_setup::PreparedSetup;

#[derive(Default)]
pub(super) struct State {
    pub(super) id: Option<SessionId>,
    pub(super) target: Option<SessionId>,
    pub(super) previous: Option<Box<Previous>>,
    pub(super) approval: Option<ProjectTrustUpdate>,
    pub(super) changes: Vec<ChatModelChange>,
}

// Keep the original binding through setup and any trust question.
// Discard it only after the replacement history can be shown.
pub(super) struct Previous {
    id: SessionId,
    client: Option<Client>,
    opened: Option<(SessionId, CommandId)>,
    command: Option<String>,
}

impl State {
    pub(super) fn launch(mode: &LaunchMode, setup: &PreparedSetup, remote: bool) -> Self {
        let defer = !remote
            && setup.initial_id.is_none()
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

enum Destination<'a> {
    Preview(&'a mut Client),
    Saved(&'a mut Worker),
}

// A moved preview and a first save both start with the launch settings.
// Apply the user's later choices in order to that connection only.
async fn replay_models(
    id: SessionId,
    mut expected_revision: Revision,
    changes: &[ChatModelChange],
    mut destination: Destination<'_>,
) -> Result<(), TuiError> {
    for change in changes {
        let update = ChatModelUpdate {
            session_id: id,
            expected_revision,
            change: change.clone(),
        };
        let action = ClientAction::SetChatModels(update);
        let result = match &mut destination {
            Destination::Preview(client) => exchange(client, action).await,
            Destination::Saved(worker) => worker.ask(action).await,
        };
        match result {
            Ok(ServerResult::ChatModels(state)) if state.session_id == id => {
                expected_revision = state.preferences.revision;
            }
            _ => {
                return Err(TuiError::Message(
                    "Could not carry over model settings. Review them before sending your draft."
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

impl Worker {
    pub(super) fn retain_draft(
        &mut self,
        id: SessionId,
        client: Option<Client>,
        command: Option<String>,
    ) {
        self.fresh.previous = Some(Box::new(Previous {
            id,
            client,
            opened: self.opened,
            command,
        }));
    }

    pub(super) async fn finish_switch(
        &mut self,
        result: Result<(), TuiError>,
    ) -> Result<(), TuiError> {
        let Err(error) = result else { return Ok(()) };
        let Some(previous) = self.fresh.previous.take() else {
            return Err(error);
        };
        self.client = previous.client;
        self.private_scope = Some(previous.id);
        self.opened = previous.opened;
        self.pending_attach = None;
        self.directory.moved = None;
        self.fresh.target = None;
        self.fresh.approval = None;
        self.fresh.id = Some(previous.id);
        self.error(error, previous.command).await;
        Ok(())
    }

    pub(super) fn blank_draft(&self, id: SessionId) -> bool {
        self.fresh.id == Some(id)
            && self.private_scope == Some(id)
            && !self.ephemeral_launch
            && self.anonymous.is_none()
            && self.run.is_none()
            && self.attached.as_ref().is_some_and(|session| {
                session.id == id
                    && session.parent_id.is_none()
                    && self.branch.as_ref().is_some_and(|branch| {
                        branch.session_id == id
                            && branch.id == session.active_branch
                            && branch.head.is_none()
                    })
            })
    }

    // Prepare the replacement on its own socket. A refused creation or
    // model change must leave the current draft and its opener intact.
    pub(super) async fn moved_preview(
        &self,
        cwd: &str,
        name: &str,
    ) -> Result<(Client, SessionId, CommandId), TuiError> {
        let id = SessionId::new();
        let action = EnvironmentStore::create_session_with(
            &self.paths.state,
            std::path::Path::new(cwd),
            true,
            SessionCreation {
                id: Some(id),
                tools: self.chat_flags.creation_tools(),
                name: name.into(),
            },
        )?;
        let ClientAction::OpenEphemeral { ref request, .. } = action else {
            unreachable!("expected a temporary chat")
        };
        let creation = request.id;
        let Command::CreateSession { branch_id, .. } = request.command else {
            unreachable!("expected a new session")
        };
        let mut client = connect(&self.paths).await?;
        match exchange(&mut client, action).await? {
            ServerResult::Command(receipt)
                if receipt.command_id == creation
                    && matches!(&receipt.result, CommandResult::Session(s) if s.id == id
                    && s.root_id == id && s.parent_id.is_none() && s.active_branch == branch_id
                    && s.environment.is_none() && s.cwd == cwd && s.effective_cwd()==cwd && s.name == name) =>
                {}
            _ => {
                return Err(TuiError::Message(
                    "Unexpected draft creation receipt.".into(),
                ));
            }
        }
        let setup = PreparedSetup {
            models: self.chat_flags.setup.models.clone(),
            ..Default::default()
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            quip_runtime::chat_setup::apply_model_and_name(&mut client, id, &setup, false),
        )
        .await
        .map_err(|_| TuiError::Message("Model setup timed out.".into()))??;
        if !self.fresh.changes.is_empty() {
            let unexpected =
                || TuiError::Message("Could not confirm the draft model settings.".into());
            let expected_revision = match exchange(
                &mut client,
                ClientAction::GetChatModels { session_id: id },
            )
            .await?
            {
                ServerResult::ChatModels(state) if state.session_id == id => {
                    state.preferences.revision
                }
                _ => return Err(unexpected()),
            };
            replay_models(
                id,
                expected_revision,
                &self.fresh.changes,
                Destination::Preview(&mut client),
            )
            .await?;
        }
        Ok((client, id, creation))
    }

    pub(super) async fn save_first(
        &mut self,
        draft: SessionId,
        target: SessionId,
    ) -> Result<(), TuiError> {
        let Some(session) = self
            .attached
            .as_ref()
            .filter(|_| draft != target && self.blank_draft(draft))
            .cloned()
        else {
            return Err(TuiError::Message(
                "The chat changed. Review your draft before sending.".into(),
            ));
        };
        // No request is pending yet. A lost read must release the editor
        // here instead of waiting for a receipt that can never arrive.
        let view = match self.read_trust(draft).await {
            Ok(view) if view.child_of.is_none() && view.store_problem.is_none() => view,
            Ok(_) => {
                return Err(TuiError::Message(
                    "Review project trust before sending your draft.".into(),
                ));
            }
            Err(error) => {
                self.error(error, None).await;
                return Ok(());
            }
        };
        self.trust
            .moved_draft(target, view.session_grant == Some(false));
        // Never grant newly changed resources on the strength of a launch
        // flag. Only the exact resources approved in this draft may carry over.
        self.fresh.approval = (view.session_grant == Some(true)
            && view.prompt.is_none()
            && view.effective_trusted
            && self.trust.approve_for(target) != Some(false))
        .then_some(ProjectTrustUpdate {
            session_id: target,
            root: view.root,
            expected_manifest_digest: view.manifest_digest,
            choice: ProjectTrustChoice::TrustSession,
        });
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
            let expected_revision = self
                .chat_model_state
                .as_ref()
                .filter(|state| state.session_id == id)
                .ok_or_else(|| {
                    TuiError::Message("Check model settings before sending your draft.".into())
                })?
                .preferences
                .revision;
            let applied = replay_models(
                id,
                expected_revision,
                &fresh.changes,
                Destination::Saved(self),
            )
            .await;
            self.chat_models(id, None, false).await;
            applied?;
        }
        self.emit(Update::FirstReady(id)).await;
        Ok(())
    }
}
