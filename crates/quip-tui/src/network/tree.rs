//! Session tree mutations and complete text retrieval.

use super::*;

impl Worker {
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
