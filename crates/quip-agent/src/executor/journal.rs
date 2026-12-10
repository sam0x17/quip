use super::*;

impl Executor {
    pub(super) async fn load_context(
        &self,
        branch_id: BranchId,
    ) -> Result<LoadedContext, ExecutorError> {
        load_context(self.journal.as_ref(), branch_id, &self.request_options).await
    }

    pub(super) async fn command(
        &self,
        command: Command,
    ) -> Result<CommandExecution, ExecutorError> {
        Ok(self
            .journal
            .execute_with_disposition(CommandRequest::new(command))
            .await?)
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
        let execution = self
            .command(Command::AppendNode {
                session_id: branch.session_id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload,
                lease: Some(lease),
                consume_mail,
            })
            .await?;
        match execution.outcome.result {
            CommandResult::Node { branch, .. } => Ok(branch),
            _ => Err(ExecutorError::Invariant("append returned no branch".into())),
        }
    }
    pub(super) async fn transition(
        &self,
        lease: RunLease,
        state: RunState,
        reason: Option<String>,
    ) -> Result<Run, ExecutorError> {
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
        let reason = reason.into();
        self.transition(lease, RunState::Blocked, Some(reason.clone()))
            .await?;
        Ok(TurnOutcome::Blocked { reason })
    }
    pub(super) async fn pause(
        &self,
        lease: RunLease,
        reason: impl Into<String>,
    ) -> Result<TurnOutcome, ExecutorError> {
        let reason = reason.into();
        self.transition(lease, RunState::Paused, Some(reason.clone()))
            .await?;
        Ok(TurnOutcome::Paused { reason })
    }
}

/// Project the current checkpoint and retained history from a stable branch.
pub async fn load_context(
    journal: &dyn Journal,
    branch_id: BranchId,
    options: &RequestOptions,
) -> Result<LoadedContext, ExecutorError> {
    Ok(load_context_with_times(journal, branch_id, options)
        .await?
        .0)
}

/// As [`load_context`], also giving when each node the projection selected
/// was appended, by node ID.
pub async fn load_context_with_times(
    journal: &dyn Journal,
    branch_id: BranchId,
    options: &RequestOptions,
) -> Result<(LoadedContext, BTreeMap<NodeId, TimestampMs>), ExecutorError> {
    let branch = journal.get_branch(branch_id).await?;
    let mut before = None;
    let mut tail = Vec::new();
    let mut retained = Vec::new();
    let mut checkpoint = None;
    let mut first_kept = None;
    let mut initialized = false;
    let mut bytes = 0;
    'pages: loop {
        let page = journal
            .read_branch(branch_id, before, MAX_QUERY_ITEMS)
            .await?;
        if page.is_empty() {
            break;
        }
        before = page.last().map(|node| node.id);
        for node in page {
            if node.payload.is_excluded_user_shell() {
                if first_kept == Some(node.id) {
                    break 'pages;
                }
                continue;
            }
            bytes = serialized_size(&node, options.max_text_bytes.saturating_sub(bytes))
                .and_then(|length| bytes.checked_add(length))
                .ok_or_else(|| {
                    ExecutorError::Invariant(
                        "active context exceeds the projection memory bound".into(),
                    )
                })?;
            if tail.len() + retained.len() >= options.max_messages {
                return Err(ExecutorError::Invariant(
                    "active context exceeds the message bound".into(),
                ));
            }
            // A compaction that recorded no system state, as in an imported
            // chat, leaves the local system prompt to be applied.
            initialized |= match &node.payload {
                NodePayload::SystemPatch(_)
                | NodePayload::Message(Message {
                    role: Role::System, ..
                }) => true,
                NodePayload::Compaction {
                    system_checkpoint, ..
                } => *system_checkpoint != SystemPatch::default(),
                _ => false,
            };
            if checkpoint.is_none() {
                if let NodePayload::Compaction {
                    first_kept: keep, ..
                } = &node.payload
                {
                    first_kept = *keep;
                    checkpoint = Some(node);
                    if first_kept.is_none() {
                        break 'pages;
                    }
                } else {
                    tail.push(node);
                }
            } else {
                let at_boundary = Some(node.id) == first_kept;
                if !matches!(
                    &node.payload,
                    NodePayload::SystemPatch(_)
                        | NodePayload::Compaction { .. }
                        | NodePayload::Message(Message {
                            role: Role::System,
                            ..
                        })
                ) {
                    retained.push(node);
                }
                if at_boundary {
                    break 'pages;
                }
            }
        }
    }
    let mut builder = ProjectionBuilder::new();
    let mut times = BTreeMap::new();
    for node in checkpoint
        .iter()
        .chain(retained.iter().rev())
        .chain(tail.iter().rev())
    {
        builder.push_selected(node);
        times.insert(node.id, node.created_at);
    }
    let projection = builder
        .finish_unchecked()
        .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
    let current = journal.get_branch(branch_id).await?;
    if current.context_revision != branch.context_revision {
        return Err(StoreError::Conflict("branch changed while projecting context".into()).into());
    }
    Ok((
        LoadedContext {
            branch,
            projection,
            initialized,
        },
        times,
    ))
}
