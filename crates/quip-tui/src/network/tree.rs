//! Session tree mutations and complete text retrieval.

use super::*;

pub(super) struct SummaryJob {
    request: SummaryRequest,
    cancel_pending: bool,
}

enum SummaryRequest {
    Branch {
        request: BranchSummaryRequest,
        draft: Option<String>,
    },
    Compaction(CompactionRequest),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SummaryAction {
    Start,
    Inspect,
    Cancel,
}

impl SummaryRequest {
    fn id(&self) -> CommandId {
        match self {
            Self::Branch { request, .. } => request.id,
            Self::Compaction(request) => request.id,
        }
    }

    fn action(&self, action: SummaryAction) -> ClientAction {
        match self {
            Self::Branch { request, .. } => {
                let request = request.clone();
                ClientAction::BranchSummary(Box::new(match action {
                    SummaryAction::Start => BranchSummaryAction::Start(request),
                    SummaryAction::Inspect => BranchSummaryAction::Inspect(request),
                    SummaryAction::Cancel => BranchSummaryAction::Cancel(request),
                }))
            }
            Self::Compaction(request) => {
                let request = request.clone();
                ClientAction::Compact(Box::new(match action {
                    SummaryAction::Start => CompactionAction::Start(request),
                    SummaryAction::Inspect => CompactionAction::Inspect(request),
                    SummaryAction::Cancel => CompactionAction::Cancel(request),
                }))
            }
        }
    }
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
                let message = self.said(&error).await;
                self.summary_update(false, id, SummaryUpdate::Failed(message))
                    .await;
                return Ok(());
            }
        };
        self.start_summary(SummaryRequest::Branch { request, draft })
            .await
    }

    pub(super) async fn start_compaction(
        &mut self,
        request: CompactionRequest,
    ) -> Result<(), TuiError> {
        self.start_summary(SummaryRequest::Compaction(request))
            .await
    }

    async fn start_summary(&mut self, request: SummaryRequest) -> Result<(), TuiError> {
        self.summary = Some(SummaryJob {
            request,
            cancel_pending: false,
        });
        // A transport error may hide a successful Start reply. Inspect the
        // same operation on reconnect so a cancelled or lost job stays closed.
        self.request_summary(SummaryAction::Start).await
    }

    pub(super) async fn cancel_summary(&mut self, id: CommandId) -> Result<(), TuiError> {
        let Some(job) = self.summary.as_mut().filter(|job| job.request.id() == id) else {
            return Ok(());
        };
        job.cancel_pending = true;
        self.poll_summary().await
    }

    pub(super) async fn poll_summary(&mut self) -> Result<(), TuiError> {
        let Some(job) = &self.summary else {
            return Ok(());
        };
        let action = if job.cancel_pending {
            SummaryAction::Cancel
        } else {
            SummaryAction::Inspect
        };
        self.request_summary(action).await
    }

    async fn request_summary(&mut self, action: SummaryAction) -> Result<(), TuiError> {
        let job = self.summary.as_ref().expect("summary job");
        let id = job.request.id();
        let compaction = matches!(job.request, SummaryRequest::Compaction(_));
        let response = match self.ask(job.request.action(action)).await {
            Ok(reply) => Ok(reply),
            // A daemon that drains to stop took nothing; the job ends with
            // what the service is doing, and can be started again.
            Err(error)
                if action == SummaryAction::Start
                    && self.is_outage(&error)
                    && matches!(error, TuiError::Runtime(RuntimeError::Remote(_))) =>
            {
                Err(self.away(&error).await.unwrap_or_default())
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if action == SummaryAction::Start || error.code != ErrorCode::Busy =>
            {
                Err(error.to_string())
            }
            Err(_) => {
                self.summary_update(compaction, id, SummaryUpdate::Reconnecting)
                    .await;
                return Ok(());
            }
        };
        if matches!(
            (&response, compaction),
            (
                Ok(ServerResult::BranchSummary(BranchSummaryStatus::Running)),
                false
            ) | (
                Ok(ServerResult::Compaction(CompactionStatus::Running)),
                true
            )
        ) {
            if action == SummaryAction::Cancel {
                self.summary.as_mut().expect("summary job").cancel_pending = false;
            }
            self.summary_update(compaction, id, SummaryUpdate::Running)
                .await;
            return Ok(());
        }

        let job = self.summary.take().expect("summary job");
        let mut refresh = false;
        let update = match (job.request, response) {
            (
                SummaryRequest::Branch { request, draft },
                Ok(ServerResult::BranchSummary(BranchSummaryStatus::Completed(session))),
            ) => {
                self.summary_update(false, id, SummaryUpdate::Opening).await;
                self.deferred_tree =
                    Some((session.id, TreeMutation::Navigate(request.node_id), draft));
                return self.attach(session.id).await;
            }
            (SummaryRequest::Branch { .. }, Ok(ServerResult::BranchSummary(state))) => {
                match state {
                    BranchSummaryStatus::Cancelled => SummaryUpdate::Cancelled,
                    BranchSummaryStatus::Failed(message) => SummaryUpdate::Failed(message),
                    BranchSummaryStatus::Interrupted => SummaryUpdate::Interrupted,
                    _ => unreachable!("running and completed states handled above"),
                }
            }
            (SummaryRequest::Compaction(request), Ok(ServerResult::Compaction(state))) => {
                match state {
                    CompactionStatus::Cancelled => SummaryUpdate::Cancelled,
                    CompactionStatus::Failed(message) => SummaryUpdate::Failed(message),
                    CompactionStatus::Interrupted => SummaryUpdate::Interrupted,
                    CompactionStatus::NothingToCompact => {
                        SummaryUpdate::Finished("Nothing to compact (session too small)")
                    }
                    CompactionStatus::AlreadyCompacted => {
                        SummaryUpdate::Finished("Already compacted")
                    }
                    CompactionStatus::Completed(session) if request.session_id == session.id => {
                        self.viewing_older = false;
                        // Refresh in place so text entered while compacting stays in the editor.
                        refresh = true;
                        SummaryUpdate::Finished("Context compacted")
                    }
                    CompactionStatus::Completed(_) => SummaryUpdate::Failed(
                        "daemon returned a checkpoint for another chat".into(),
                    ),
                    CompactionStatus::Running => unreachable!("running state handled above"),
                }
            }
            (_, Err(error)) => SummaryUpdate::Failed(error),
            _ => SummaryUpdate::Failed("daemon returned an unexpected summary response".into()),
        };
        let result = if refresh {
            self.refresh().await
        } else {
            Ok(())
        };
        self.summary_update(compaction, id, update).await;
        // The completion notice releases Enter before the worker loop
        // sees this result. A failed history read belongs to that refresh.
        self.report_refresh(result).await
    }

    async fn summary_update(&self, compaction: bool, id: CommandId, state: SummaryUpdate) {
        self.emit(if compaction {
            Update::Compaction { id, state }
        } else {
            Update::BranchSummary { id, state }
        })
        .await;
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
                        cwd: None,
                        environment: None,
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

    pub(super) async fn last_assistant_text(
        &mut self,
        branch: BranchId,
    ) -> Result<Option<String>, TuiError> {
        // A completed reply can be visible before its tool group closes.
        // Empty markers share a later reply. The worker caches the original
        // text, so apply the display's privacy check before copying it.
        if let Some((shown, items)) = &self.input_queue
            && *shown == branch
            && let Some(text) = items
                .iter()
                .rev()
                // Observer notes become custom messages in settled history.
                .filter(|item| item.kind == QueuedInputKind::Steering && !item.observer_reply)
                .filter_map(|item| item.reply_during_tool.as_deref())
                .find(|text| !text.is_empty())
        {
            if text.len() > MAX_STORED_TEXT_BYTES {
                return Err(TuiError::Message(
                    "selected message exceeds the text limit".into(),
                ));
            }
            if crate::terminal::markers::marked(text) {
                return Err(TuiError::Message(
                    "Cannot copy a reply containing hidden text.".into(),
                ));
            }
            return Ok(Some(text.to_owned()));
        }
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
                if let Some(text) = self.tree_text(message.content).await?
                    && !text.trim().is_empty()
                {
                    // Indentation and trailing spaces can be Markdown syntax.
                    return Ok(Some(text));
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
        visible_text(blocks, self).await
    }
}

/// A tree read uses the current worker. A cancellable inspection of a
/// saved chat gets its own client and cannot delay the worker's commands.
pub(super) trait Reader {
    async fn read(&mut self, request: ClientAction) -> Result<ServerResult, TuiError>;
}

impl Reader for Worker {
    async fn read(&mut self, request: ClientAction) -> Result<ServerResult, TuiError> {
        self.ask(request).await
    }
}

impl Reader for Client {
    async fn read(&mut self, request: ClientAction) -> Result<ServerResult, TuiError> {
        exchange(self, request).await
    }
}

impl Reader for (&mut Worker, &tokio::sync::oneshot::Sender<Option<String>>) {
    async fn read(&mut self, request: ClientAction) -> Result<ServerResult, TuiError> {
        if self.1.is_closed() {
            return Err(TuiError::Message("Inspection closed".into()));
        }
        self.0.ask(request).await
    }
}

/// Resolve only the visible text of the named immutable message. Thinking,
/// tool calls, files, skills and other attachments stay out of this read.
pub(super) async fn saved_text(
    session_id: SessionId,
    node_id: NodeId,
    reader: &mut impl Reader,
) -> Option<String> {
    let ServerResult::SessionNode(node) = reader
        .read(ClientAction::GetSessionNode {
            session_id,
            node_id,
        })
        .await
        .ok()?
    else {
        return None;
    };
    if node.id != node_id || node.session_id != session_id {
        return None;
    }
    let NodePayload::Message(message) = node.payload else {
        return None;
    };
    if !matches!(message.role, Role::Assistant | Role::User) {
        return None;
    }
    visible_text(message.content, reader).await.ok().flatten()
}

async fn visible_text(
    blocks: Vec<ContentBlock>,
    reader: &mut impl Reader,
) -> Result<Option<String>, TuiError> {
    let mut draft = String::new();
    let too_large = || TuiError::Message("selected message exceeds the text limit".into());
    for block in blocks {
        match block {
            ContentBlock::Text { text, .. } => {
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
                    let length =
                        (source.byte_length - offset).min(u64::from(MAX_BLOB_CHUNK_BYTES)) as u32;
                    let ServerResult::BlobChunk {
                        reference,
                        offset: actual_offset,
                        bytes: chunk,
                    } = reader
                        .read(ClientAction::ReadBlob {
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Replies {
        node: ConversationNode,
        session_id: SessionId,
        offset: u64,
    }

    impl Reader for Replies {
        async fn read(&mut self, request: ClientAction) -> Result<ServerResult, TuiError> {
            match request {
                ClientAction::GetSessionNode { .. } => {
                    Ok(ServerResult::SessionNode(Box::new(self.node.clone())))
                }
                ClientAction::ReadBlob { reference, .. } => {
                    assert_eq!(self.session_id, self.node.session_id);
                    assert_eq!(reference.sha256, "a".repeat(64));
                    Ok(ServerResult::BlobChunk {
                        reference,
                        offset: self.offset,
                        bytes: b"abcd".to_vec(),
                    })
                }
                _ => panic!("unexpected request"),
            }
        }
    }

    #[tokio::test]
    async fn saved_inspection_reads_only_visible_blobs_and_rejects_stale_or_mismatched_replies() {
        let session_id = SessionId::new();
        let node_id = NodeId::new();
        let mut msg = Message::text(Role::Assistant, "");
        let blob = |name: &str, kind| ContentBlock::TextBlob {
            source: BlobRef {
                sha256: name.repeat(64),
                byte_length: 4,
                media_type: "text/plain".into(),
            },
            preview: "a".into(),
            kind,
            item: None,
            seal: None,
        };
        msg.content = vec![
            blob("b", TextBlobKind::Thinking),
            ContentBlock::text("first "),
            blob("a", TextBlobKind::Text),
        ];
        let node = ConversationNode {
            id: node_id,
            session_id,
            branch_id: BranchId::new(),
            parent: None,
            created_at: 1,
            step_ms: None,
            payload: NodePayload::Message(msg),
        };
        for (id, offset, expected) in [
            (session_id, 0, Some("first abcd")),
            (session_id, 1, None),
            (SessionId::new(), 0, None),
        ] {
            let mut replies = Replies {
                node: node.clone(),
                session_id: id,
                offset,
            };
            let result = saved_text(id, node_id, &mut replies).await;
            assert_eq!(result.as_deref(), expected);
        }
    }
}
