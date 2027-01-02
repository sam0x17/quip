use super::*;

#[cfg(test)]
mod tests;

impl Executor {
    pub(super) async fn load_context(
        &self,
        branch_id: BranchId,
        previous: Option<&mut LoadedContext>,
    ) -> Result<LoadedContext, ExecutorError> {
        let mut span = perf::span(perf::Kind::LoadContext);
        let mut loaded = load_projected(
            self.journal.as_ref(),
            branch_id,
            &self.request_options,
            previous,
        )
        .await?;
        span.items(loaded.projection.messages.len());
        span.finish();
        // A section whose blob is missing or corrupt stays unread and
        // matches no desired text, so the run's system patch stores the
        // text it holds again, or replaces the section without reading it.
        // A blob that still cannot be stored or read blocks the run with
        // the section's name and digest.
        let _unreadable = loaded
            .projection
            .system
            .resolve(&self.blobs, Some(&self.section_texts));
        Ok(loaded)
    }

    pub(super) async fn reload_context(
        &self,
        loaded: &mut LoadedContext,
    ) -> Result<(), ExecutorError> {
        *loaded = self.load_context(loaded.branch.id, Some(loaded)).await?;
        Ok(())
    }

    pub(super) async fn command(
        &self,
        command: Command,
    ) -> Result<CommandExecution, ExecutorError> {
        self.command_timed(command, None).await
    }

    pub(super) async fn command_timed(
        &self,
        command: Command,
        step_ms: Option<u64>,
    ) -> Result<CommandExecution, ExecutorError> {
        let mut request = CommandRequest::new(command);
        request.step_ms = step_ms;
        // The journal's future is boxed, so the closure holds only its box.
        let execution = self.journal.execute_with_disposition(request);
        Ok(perf::timed(perf::Kind::Commit, || execution).await?)
    }
    pub(super) async fn append(
        &self,
        lease: RunLease,
        branch: &Branch,
        payload: NodePayload,
    ) -> Result<Branch, ExecutorError> {
        self.append_with_mail(lease, branch, payload, None).await
    }

    pub(super) async fn append_with_mail(
        &self,
        lease: RunLease,
        branch: &Branch,
        payload: NodePayload,
        consume_mail: Option<MailConsumption>,
    ) -> Result<Branch, ExecutorError> {
        self.append_node(lease, branch, NodeId::new(), payload, consume_mail, None)
            .await
    }

    pub(super) async fn append_timed(
        &self,
        lease: RunLease,
        branch: &Branch,
        payload: NodePayload,
        step_ms: Option<u64>,
    ) -> Result<Branch, ExecutorError> {
        self.append_node(lease, branch, NodeId::new(), payload, None, step_ms)
            .await
    }

    /// Appends `payload` as node `id`, consuming `consume_mail` with it. A
    /// system section longer than
    /// [`MAX_INLINE_SECTION_BYTES`](quip_types::MAX_INLINE_SECTION_BYTES),
    /// in a system patch or a compaction checkpoint, is stored as a blob
    /// first, so the record holds its reference.
    pub(super) async fn append_node(
        &self,
        lease: RunLease,
        branch: &Branch,
        id: NodeId,
        mut payload: NodePayload,
        consume_mail: Option<MailConsumption>,
        step_ms: Option<u64>,
    ) -> Result<Branch, ExecutorError> {
        if let NodePayload::SystemPatch(patch)
        | NodePayload::Compaction {
            system_checkpoint: patch,
            ..
        } = &mut payload
        {
            crate::context::store_large_sections(patch, &self.blobs)?;
        }
        let execution = self
            .append_receipt(lease, branch, id, payload, consume_mail, step_ms)
            .await?;
        match execution.outcome.result {
            CommandResult::Node { branch, .. } => Ok(branch),
            _ => Err(ExecutorError::Invariant("append returned no branch".into())),
        }
    }

    pub(super) async fn append_receipt(
        &self,
        lease: RunLease,
        branch: &Branch,
        id: NodeId,
        payload: NodePayload,
        consume_mail: Option<MailConsumption>,
        step_ms: Option<u64>,
    ) -> Result<CommandExecution, ExecutorError> {
        self.command_timed(
            Command::AppendNode {
                session_id: branch.session_id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id,
                payload,
                lease: Some(lease),
                consume_mail,
            },
            step_ms,
        )
        .await
    }
    pub(super) async fn transition(
        &self,
        lease: RunLease,
        state: RunState,
        reason: Option<String>,
    ) -> Result<Run, ExecutorError> {
        self.settle_memory().await;
        let execution = self
            .command(Command::SetRunState {
                lease,
                state,
                reason,
            })
            .await?;
        match execution.outcome.result {
            CommandResult::Run(run) => Ok(run),
            _ => Err(ExecutorError::Invariant(
                "state transition returned no run".into(),
            )),
        }
    }
    pub(super) async fn block(
        &self,
        lease: RunLease,
        reason: impl Into<String>,
    ) -> Result<TurnOutcome, ExecutorError> {
        let mut reason = reason.into();
        if let Some(secrets) = self.secrets.as_deref() {
            secrets.scrub_active(&mut reason);
        }
        self.transition(lease, RunState::Blocked, Some(reason.clone()))
            .await?;
        Ok(TurnOutcome::Blocked { reason })
    }
    pub(super) async fn pause(
        &self,
        lease: RunLease,
        reason: impl Into<String>,
    ) -> Result<TurnOutcome, ExecutorError> {
        let mut reason = reason.into();
        if let Some(secrets) = self.secrets.as_deref() {
            secrets.scrub_active(&mut reason);
        }
        self.transition(lease, RunState::Paused, Some(reason.clone()))
            .await?;
        Ok(TurnOutcome::Paused { reason })
    }
}

/// The paged Journal fallback can race a branch write. Check the revision
/// even on a failed page, so a new head is a conflict, not corrupt history.
pub(super) async fn read_context_pages(
    journal: &(impl Journal + ?Sized),
    request: quip_store::ContextRequest,
) -> quip_store::Result<quip_store::ContextRead> {
    let id = request.branch_id;
    let branch = journal.get_branch(id).await?;
    let mut reader = quip_store::ContextReader::new(request, branch.clone())?;
    let result = async {
        let mut before = None;
        while reader.next_id().is_some() {
            let page = journal.read_branch(id, before, MAX_QUERY_ITEMS).await?;
            if page.is_empty() {
                break;
            }
            before = page.last().map(|node| node.id);
            for node in page {
                if reader.next_id().is_none() {
                    break;
                }
                reader.push(node)?;
            }
        }
        reader.finish()
    }
    .await;
    if journal.get_branch(id).await? != branch {
        return Err(StoreError::Conflict(
            "branch changed while projecting context".into(),
        ));
    }
    result
}

/// Project the current checkpoint and retained history from a stable branch.
/// System sections stored as blobs are not read; a caller that needs their
/// text calls [`SystemState::resolve`](crate::context::SystemState::resolve).
pub async fn load_context(
    journal: &dyn Journal,
    branch_id: BranchId,
    options: &RequestOptions,
) -> Result<LoadedContext, ExecutorError> {
    load_projected(journal, branch_id, options, None).await
}

async fn load_projected(
    journal: &dyn Journal,
    branch_id: BranchId,
    options: &RequestOptions,
    previous: Option<&mut LoadedContext>,
) -> Result<LoadedContext, ExecutorError> {
    use quip_store::{ContextRead, ContextRequest};
    let after = previous
        .as_deref()
        .filter(|context| context.projection.can_extend())
        .map(|context| context.cursor.clone());
    let request = ContextRequest {
        branch_id,
        max_messages: options.max_messages,
        max_text_bytes: options.max_text_bytes,
        after,
    };
    match journal.read_context_pages(request).await? {
        ContextRead::Complete(pages) => project_pages(pages, previous),
        ContextRead::TextLimit => Err(ExecutorError::Context(format!(
            "The active history exceeds Quip's {}-byte text limit. Start from an earlier branch point or continue in a new chat.",
            options.max_text_bytes
        ))),
        ContextRead::MessageLimit => Err(ExecutorError::Context(format!(
            "The active history exceeds Quip's {}-message limit. Start from an earlier branch point or continue in a new chat.",
            options.max_messages
        ))),
    }
}

fn project_pages(
    pages: quip_store::ContextPages,
    previous: Option<&mut LoadedContext>,
) -> Result<LoadedContext, ExecutorError> {
    let mut recovery_start = None;
    let (mut projection, mut initialized, importing) = if pages.appended {
        let previous = previous.ok_or_else(|| {
            ExecutorError::Invariant("context suffix without a matching projection".into())
        })?;
        recovery_start = previous.recovery_start;
        (
            std::mem::take(&mut previous.projection),
            previous.initialized,
            previous.importing,
        )
    } else {
        if let Some(previous) = previous {
            // Release abandoned history before materializing the new projection.
            previous.projection = NativeProjection::default();
        }
        (NativeProjection::default(), false, false)
    };

    let mut nodes = pages.nodes;
    // An imported checkpoint without system state leaves the local
    // system prompt to be applied.
    initialized |= nodes.iter().any(|node| match &node.payload {
        NodePayload::SystemPatch(_)
        | NodePayload::Message(Message {
            role: Role::System, ..
        }) => true,
        NodePayload::Compaction {
            system_checkpoint, ..
        } => *system_checkpoint != SystemPatch::default(),
        _ => false,
    });
    // Ordinary loads and deltas only reverse the journal's vector.
    // When there is a checkpoint, it replaces the earlier system state
    // and comes first in the selection, ahead of retained messages.
    if let Some(index) = nodes
        .iter()
        .position(|node| matches!(node.payload, NodePayload::Compaction { .. }))
    {
        let checkpoint = nodes.remove(index);
        let retained = nodes.split_off(index);
        nodes.extend(retained.into_iter().filter(|node| {
            !matches!(
                node.payload,
                NodePayload::SystemPatch(_)
                    | NodePayload::Compaction { .. }
                    | NodePayload::Message(Message {
                        role: Role::System,
                        ..
                    })
            )
        }));
        nodes.push(checkpoint);
        // Pages arrive newest first. The first index nodes are the only
        // ones written after this checkpoint, even when it retained a tail.
        recovery_start = Some(nodes.len() - index);
    }
    nodes.reverse();
    if let Some(start) = recovery_start {
        let new = start.saturating_sub(projection.selected_node_ids.len());
        if nodes[new..].iter().any(|node| match &node.payload {
            NodePayload::Message(message) => {
                message.role == Role::User
                    || (message.role == Role::Assistant
                        && !message
                            .content
                            .iter()
                            .any(|block| matches!(block, ContentBlock::ToolCall { .. })))
            }
            _ => false,
        }) {
            recovery_start = None;
        }
    }
    let importing = ProjectionBuilder::from_selected(nodes)
        .extend_projection(&mut projection, importing)
        .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
    // Both fresh and incremental request loads use the effective prompt.
    // Replay and import comparisons still project the literal history.
    projection.system.use_request_defaults();
    Ok(LoadedContext {
        branch: pages.cursor.branch().clone(),
        projection,
        initialized,
        cursor: pages.cursor,
        recovery_start,
        importing,
    })
}
