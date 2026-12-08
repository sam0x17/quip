//! Session tree mutations and complete text retrieval.

use super::*;

pub(super) struct SummaryJob {
    request: BranchSummaryRequest,
    draft: Option<String>,
    cancel_pending: bool,
}

impl Worker {
    pub(super) async fn start_branch_summary(
        &mut self,
        request: BranchSummaryRequest,
    ) -> Result<(), TuiError> {
        let id = request.id;
        let draft = match self.tree_draft(request.session_id, request.node_id).await {
            Ok(draft) => draft,
            Err(error) => {
                self.summary_update(id, SummaryUpdate::Failed(error.to_string()))
                    .await;
                return Ok(());
            }
        };
        self.branch_summary = Some(SummaryJob {
            request: request.clone(),
            draft,
            cancel_pending: false,
        });
        // A transport error may hide a successful Start reply. Inspect the
        // same operation on reconnect so a cancelled or lost job stays closed.
        self.request_branch_summary(BranchSummaryAction::Start(request))
            .await
    }

    pub(super) async fn cancel_branch_summary(&mut self, id: CommandId) -> Result<(), TuiError> {
        let Some(job) = self
            .branch_summary
            .as_mut()
            .filter(|job| job.request.id == id)
        else {
            return Ok(());
        };
        job.cancel_pending = true;
        self.poll_branch_summary().await
    }

    pub(super) async fn poll_branch_summary(&mut self) -> Result<(), TuiError> {
        let Some(job) = &self.branch_summary else {
            return Ok(());
        };
        let action = if job.cancel_pending {
            BranchSummaryAction::Cancel(job.request.clone())
        } else {
            BranchSummaryAction::Inspect(job.request.clone())
        };
        self.request_branch_summary(action).await
    }

    async fn request_branch_summary(
        &mut self,
        action: BranchSummaryAction,
    ) -> Result<(), TuiError> {
        let id = self
            .branch_summary
            .as_ref()
            .expect("branch summary job")
            .request
            .id;
        let starting = matches!(action, BranchSummaryAction::Start(_));
        let cancelling = matches!(action, BranchSummaryAction::Cancel(_));
        let state = match self
            .ask(ClientAction::BranchSummary(Box::new(action)))
            .await
        {
            Ok(ServerResult::BranchSummary(state)) => state,
            Ok(_) => {
                BranchSummaryStatus::Failed("daemon returned an unexpected summary response".into())
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if starting || error.code != ErrorCode::Busy =>
            {
                BranchSummaryStatus::Failed(error.to_string())
            }
            Err(_) => {
                self.summary_update(id, SummaryUpdate::Reconnecting).await;
                return Ok(());
            }
        };
        if matches!(state, BranchSummaryStatus::Running) {
            if cancelling {
                self.branch_summary
                    .as_mut()
                    .expect("branch summary job")
                    .cancel_pending = false;
            }
            self.summary_update(id, SummaryUpdate::Running).await;
            return Ok(());
        }

        let job = self.branch_summary.take().expect("branch summary job");
        let update = match state {
            BranchSummaryStatus::Completed(session) => {
                self.summary_update(id, SummaryUpdate::Opening).await;
                self.deferred_tree = Some((
                    session.id,
                    TreeMutation::Navigate(job.request.node_id),
                    job.draft,
                ));
                return self.attach(session.id).await;
            }
            BranchSummaryStatus::Cancelled => SummaryUpdate::Cancelled,
            BranchSummaryStatus::Failed(message) => SummaryUpdate::Failed(message),
            BranchSummaryStatus::Interrupted => SummaryUpdate::Interrupted,
            BranchSummaryStatus::Running => unreachable!("handled before terminal states"),
        };
        self.summary_update(id, update).await;
        Ok(())
    }

    async fn summary_update(&self, id: CommandId, state: SummaryUpdate) {
        self.emit(Update::BranchSummary { id, state }).await;
    }

    pub(super) async fn apply_tree(
        &mut self,
        session: Session,
        branch: Branch,
        mutation: TreeMutation,
    ) -> Result<(), TuiError> {
        if branch.session_id != session.id || branch.id != session.active_branch {
            return Err(TuiError::Message(
                "session branch changed; reopen the tree".into(),
            ));
        }
        let (command, draft) = match mutation {
            TreeMutation::Navigate(node_id) => (
                Command::NavigateTree {
                    session_id: session.id,
                    expected_revision: session.metadata_revision,
                    expected_context_revision: branch.context_revision,
                    node_id,
                    branch_id: BranchId::new(),
                },
                self.tree_draft(session.id, node_id).await?,
            ),
            TreeMutation::Fork(_) | TreeMutation::Clone => {
                let (target, draft) = match mutation {
                    TreeMutation::Fork(node) => (
                        SessionForkTarget::BeforeUser(node),
                        self.tree_draft(session.id, node).await?,
                    ),
                    _ => (SessionForkTarget::ActiveLeaf, None),
                };
                (
                    Command::ForkSession {
                        source_session_id: session.id,
                        expected_revision: session.metadata_revision,
                        expected_context_revision: branch.context_revision,
                        target,
                        id: SessionId::new(),
                        branch_id: BranchId::new(),
                    },
                    draft,
                )
            }
        };
        self.pending = Some(Pending {
            action: ClientAction::Execute(Box::new(CommandRequest::new(command))),
            after: After::Tree { mutation, draft },
        });
        self.finish_pending().await
    }

    async fn tree_draft(
        &mut self,
        session_id: SessionId,
        node_id: NodeId,
    ) -> Result<Option<String>, TuiError> {
        let entry = self.tree_entry(session_id, node_id).await?;
        let blocks = match entry.payload {
            NodePayload::Message(message) if message.role == Role::User => message.content,
            NodePayload::CustomMessage { content, .. } => content,
            _ => return Ok(None),
        };
        self.tree_text(blocks).await
    }

    pub(super) async fn tree_entry(
        &mut self,
        session_id: SessionId,
        node_id: NodeId,
    ) -> Result<ConversationNode, TuiError> {
        let ServerResult::SessionNode(node) = self
            .ask(ClientAction::GetSessionNode {
                session_id,
                node_id,
            })
            .await?
        else {
            return Err(TuiError::Message(
                "unexpected session tree entry response".into(),
            ));
        };
        Ok(*node)
    }

    pub(super) async fn copy_text(&self, text: Option<String>, copied: &str, empty: &str) {
        let notice = match text {
            Some(text) => match crate::terminal::copy_to_clipboard(&text).await {
                Ok(()) => copied.to_owned(),
                Err(error) => format!("Clipboard write failed: {error}"),
            },
            None => empty.to_owned(),
        };
        self.emit(Update::Clipboard(notice)).await;
    }

    pub(super) async fn last_assistant_text(
        &mut self,
        branch: BranchId,
    ) -> Result<Option<String>, TuiError> {
        let mut before = None;
        loop {
            let page = self.history(branch, before).await?;
            before = page
                .first()
                .filter(|node| node.parent.is_some())
                .map(|node| node.id);
            for node in page.into_iter().rev() {
                let NodePayload::Message(message) = node.payload else {
                    continue;
                };
                if message.role != Role::Assistant {
                    continue;
                }
                let calls_tools = message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
                if let Some(text) = self.tree_text(message.content).await? {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Ok(Some(text.to_owned()));
                    }
                }
                if !calls_tools {
                    return Ok(None);
                }
            }
            if before.is_none() {
                return Ok(None);
            }
        }
    }

    pub(super) async fn tree_text(
        &mut self,
        blocks: Vec<ContentBlock>,
    ) -> Result<Option<String>, TuiError> {
        let mut draft = String::new();
        let too_large = || TuiError::Message("selected message exceeds the text limit".into());
        for block in blocks {
            match block {
                ContentBlock::Text { text } => {
                    if draft.len().saturating_add(text.len()) > MAX_STORED_TEXT_BYTES {
                        return Err(too_large());
                    }
                    draft.push_str(&text);
                }
                ContentBlock::TextBlob {
                    source,
                    kind: TextBlobKind::Text,
                    ..
                } => {
                    let cap = MAX_STORED_TEXT_BYTES.saturating_sub(draft.len()) as u64;
                    if source.byte_length > cap {
                        return Err(too_large());
                    }
                    let mut bytes = Vec::with_capacity(source.byte_length as usize);
                    while (bytes.len() as u64) < source.byte_length {
                        let offset = bytes.len() as u64;
                        let length = (source.byte_length - offset)
                            .min(u64::from(MAX_BLOB_CHUNK_BYTES))
                            as u32;
                        let ServerResult::BlobChunk {
                            reference,
                            offset: actual_offset,
                            bytes: chunk,
                        } = self
                            .ask(ClientAction::ReadBlob {
                                reference: source.clone(),
                                offset,
                                length,
                            })
                            .await?
                        else {
                            return Err(TuiError::Message("unexpected draft blob response".into()));
                        };
                        if reference != source
                            || actual_offset != offset
                            || chunk.len() != length as usize
                        {
                            return Err(TuiError::Message(
                                "draft blob did not match the selected message".into(),
                            ));
                        }
                        bytes.extend(chunk);
                    }
                    let text = std::str::from_utf8(&bytes)
                        .map_err(|_| TuiError::Message("selected message is not UTF-8".into()))?;
                    draft.push_str(text);
                }
                _ => {}
            }
        }
        Ok((!draft.is_empty()).then_some(draft))
    }
}
