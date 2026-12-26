//! When the checkout is busy a fresh chat prompt can wait in the
//! daemon's queue. Never turn a dropped connection into a second send.
use super::*;

/// Keep the original template expansion and attachment labels until
/// admission. The uploads themselves precede StartTurn.
pub(super) struct Source {
    expanded: Option<String>,
    files: Vec<InputAttachment>,
}

impl Source {
    pub(super) fn new(prompt: &UserPrompt, expanded: Option<&str>) -> Result<Self, TuiError> {
        Ok(Self {
            expanded: freeze_template(prompt, expanded)?,
            files: prompt
                .attachments
                .iter()
                .map(|file| file.item.clone())
                .collect(),
        })
    }
}

pub(super) fn refused(pending: &Pending, error: &ProtocolError) -> bool {
    matches!(
        pending.action,
        ClientAction::StartTurn(_)
            | ClientAction::StartHeldTurn { .. }
            | ClientAction::ResumeTurn(_)
            | ClientAction::Execute(_)
    ) && matches!(error.code, ErrorCode::Conflict | ErrorCode::Busy)
        && (matches!(error.detail, Some(ErrorDetail::WorkspaceBusy))
            || refusal(error) == "a shared child is still working in this directory")
}

impl Worker {
    pub(super) async fn workspace_refused(
        &mut self,
        pending: Pending,
        error: &ProtocolError,
    ) -> bool {
        let mut message =
            "A shared agent is writing in this directory. Try again when it finishes.".to_owned();
        if error.code == ErrorCode::Conflict
            && matches!(error.detail, Some(ErrorDetail::WorkspaceBusy))
            && let Some(queued) = self.queue_for_workspace(&pending)
        {
            match queued {
                Ok(queued) => {
                    self.pending = Some(queued);
                    return true;
                }
                Err(error) => message = error.to_string(),
            }
        }
        let draft = pending.rejected_draft();
        if draft.is_some() {
            message = format!("Message not sent. {message} Your draft is preserved.");
        }
        self.emit(Update::Error { message, draft }).await;
        false
    }

    fn queue_for_workspace(&self, pending: &Pending) -> Option<Result<Pending, TuiError>> {
        let Pending {
            action: ClientAction::StartTurn(request),
            after:
                After::Submit {
                    draft,
                    queue_source: Some(source),
                },
        } = pending
        else {
            return None;
        };
        let Command::BeginTurn {
            session_id,
            branch_id,
            expected_revision,
            user_node_id,
            from_queue: None,
            supersede: None,
            ..
        } = request.command
        else {
            return None;
        };
        let chat = self.attached.as_ref()?;
        if self.private_scope.is_some()
            || self.anonymous.is_some()
            || chat.id != session_id
            || chat.active_branch != branch_id
            || chat.parent_id.is_some()
            || chat.archived
            || self.agent_card.is_some()
        {
            return None;
        }
        let prompt = UserPrompt::new(
            draft.clone(),
            source
                .files
                .iter()
                .cloned()
                .map(Attachment::stored)
                .collect(),
        );
        Some(
            prompt
                .prepare_queued(QueuedInputKind::Steering, source.expanded.as_deref())
                .map(|(mut input, uploads)| {
                    // A rejected start has no receipt. Reuse both IDs so a
                    // late copy of the original cannot commit independently.
                    input.id = user_node_id;
                    Pending {
                        action: ClientAction::Execute(Box::new(CommandRequest {
                            id: request.id,
                            step_ms: None,
                            command: Command::QueueWorkspaceInput {
                                expected_metadata_revision: chat.metadata_revision,
                                session_id,
                                branch_id,
                                expected_revision,
                                input,
                            },
                        })),
                        after: After::QueueInput {
                            draft: draft.clone(),
                            steering: Some(branch_id),
                            uncertain: false,
                        },
                    }
                    .with_uploads(uploads.into())
                })
                .map_err(Into::into),
        )
    }
}
