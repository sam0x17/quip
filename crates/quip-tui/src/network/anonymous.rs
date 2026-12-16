//! The anonymous chat lives in the connection itself. Its creation,
//! unlike a durable command, must never enter the replay queue.
use super::*;
use std::sync::Arc;

/// Keep a single request pinned through the slow-response warning.
/// Closing the UI drops the owner even when the daemon never replies.
pub(super) async fn owner_exchange(
    client: &mut Client,
    action: ClientAction,
    updates: &mpsc::Sender<Update>,
) -> Result<ServerResult, TuiError> {
    let exchange = async {
        let since = quip_runtime::now_ms();
        let request = client.request(action);
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => return result,
            _ = tokio::time::sleep(REQUEST_TIMEOUT) => {}
        }
        let _ = updates.send(Update::AnonymousWait(Some(since))).await;
        let result = request.await;
        let _ = updates.send(Update::AnonymousWait(None)).await;
        result
    };
    tokio::select! {
        result = exchange => Ok(result?),
        _ = updates.closed() => Err(TuiError::Message("Anonymous chat closed.".into())),
    }
}

impl Worker {
    pub(super) async fn open_anonymous(
        &mut self,
        cwd: PathBuf,
        source: Option<Branch>,
    ) -> Result<(), TuiError> {
        if self.anonymous.is_some()
            || source.as_ref().is_some_and(|branch| {
                self.attached.as_ref().is_none_or(|session| {
                    session.id != branch.session_id || session.active_branch != branch.id
                })
            })
        {
            return Err(TuiError::Message(
                "The source chat changed. Open /anon again to choose the current context.".into(),
            ));
        }
        let id = SessionId::new();
        let action = EnvironmentStore::create_anonymous(
            &self.paths.state,
            &cwd,
            SessionCreation {
                id: Some(id),
                tools: self.chat_flags.creation_tools(),
                ..SessionCreation::default()
            },
            source,
        )?;
        let ClientAction::OpenAnonymous { ref request, .. } = action else {
            unreachable!("expected anonymous creation")
        };
        let command = request.id;
        // A large history copy may outlast a regular two-second poll.
        let response = self.ask_within(action, Duration::from_secs(60)).await;
        match response {
            Ok(ServerResult::Command(receipt))
                if receipt.command_id == command
                    && matches!(&receipt.result, CommandResult::Session(session) if session.id == id) =>
                {}
            // A refusal keeps the old binding, so keep the original chat.
            Err(TuiError::Runtime(RuntimeError::Remote(error))) => {
                self.emit(Update::Error {
                    message: format!("Could not open anonymous chat. {}", error.message),
                    draft: None,
                })
                .await;
                return Ok(());
            }
            // A disconnect, timeout or malformed receipt leaves the
            // binding uncertain. Drop the socket and end this client.
            _ => {
                self.anonymous = Some(id);
                self.client = None;
                return Ok(());
            }
        }
        self.anonymous = Some(id);
        self.private_scope = Some(id);
        self.opened = None;
        let _ = self.forget_attached();
        self.unread_images = Default::default();
        self.patches = Default::default();
        self.resources = Default::default();
        self.provider_checks = Default::default();
        self.launch_prompt = None;
        self.deferred_prompt = None;
        self.launch_prefix = None;
        self.deferred_tree = None;
        self.chat_flags.user_opens();
        self.chat_flags.created(id);
        self.emit(Update::AnonymousOpened(id)).await;
        // This may wait at a trust question. A failed initial attach
        // must never leave the old editor talking to a new binding.
        if self.attach(id).await.is_err() {
            self.client = None;
        }
        Ok(())
    }

    /// A normal patch task opens a separate socket. An anonymous
    /// invocation is visible only to this one.
    pub(super) async fn anonymous_patches(&mut self, ids: Vec<ToolInvocationId>, mut seen: u64) {
        for tool_id in ids {
            let response = self
                .ask(ClientAction::GetToolPatch {
                    tool_id,
                    max_bytes: patches::MAX_PATCH_BYTES,
                })
                .await;
            if let Ok(ServerResult::ToolPatch {
                patch,
                truncated,
                blob,
                display,
            }) = response
            {
                let view = patch.map(|patch| {
                    Arc::new(crate::transcript::DiffView::new(
                        &patch,
                        truncated,
                        blob.as_ref().map(|blob| blob.sha256.as_str()),
                        display
                            .as_ref()
                            .and_then(crate::transcript::EditFile::from_display),
                    ))
                });
                seen = seen.saturating_add(1);
                self.emit(Update::ToolPatch {
                    tool_id,
                    view,
                    serial: seen,
                })
                .await;
            } else if self.client.is_none() {
                return;
            } else {
                self.emit(Update::ToolPatchFailed(tool_id)).await;
            }
        }
    }
}
