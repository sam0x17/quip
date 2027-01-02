//! Revision fences and receipts for manual checkpoints.

use crate::*;

/// The exact stopped work observed while preparing a manual checkpoint.
/// Never grant a write lease to an interrupted executor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ManualCompactionFence {
    run: Option<(RunLease, RunState, Option<NodeId>)>,
    goal: Option<(GoalId, Revision)>,
}

impl ManualCompactionFence {
    pub fn stopped(&self) -> bool {
        self.run.is_some() || self.goal.is_some()
    }

    pub fn final_response(&self) -> Option<NodeId> {
        self.run.and_then(|(_, _, response)| response)
    }
}

impl Store {
    pub fn replay_compaction(
        &self,
        request: &CompactionRequest,
    ) -> Result<Option<CompactionStatus>> {
        replay(&self.connection, request.id, &compaction_hash(request)?)
    }

    /// Pin the active branch and check whether its head is already a checkpoint.
    pub fn prepare_compaction(&self, request: &CompactionRequest) -> Result<(Branch, bool)> {
        validate_instructions(request)?;
        let tx = self.connection.unchecked_transaction()?;
        let (branch, checkpoint_at_head, _) = source(&tx, request, false)?;
        tx.commit()?;
        Ok((branch, checkpoint_at_head))
    }

    /// Manual compaction can run between execution attempts. Review and
    /// import callers keep the original idle-only contract.
    pub fn prepare_manual_compaction(
        &self,
        request: &CompactionRequest,
    ) -> Result<(Branch, bool, ManualCompactionFence)> {
        validate_instructions(request)?;
        let tx = self.connection.unchecked_transaction()?;
        let result = source(&tx, request, true)?;
        tx.commit()?;
        Ok(result)
    }

    /// Publish a checkpoint and its receipt in one transaction without starting
    /// a turn. An unchanged result gets a receipt as well.
    pub fn commit_compaction(
        &mut self,
        request: &CompactionRequest,
        prepared: Option<NodePayload>,
        now: TimestampMs,
    ) -> Result<CompactionStatus> {
        self.commit_compaction_timed(request, prepared, now, None)
    }

    /// Publish a manual checkpoint with its measured duration.
    pub fn commit_compaction_timed(
        &mut self,
        request: &CompactionRequest,
        prepared: Option<NodePayload>,
        now: TimestampMs,
        step_ms: Option<u64>,
    ) -> Result<CompactionStatus> {
        self.publish_checkpoint(request, prepared, now, step_ms, None, None)
    }

    pub fn commit_manual_compaction(
        &mut self,
        request: &CompactionRequest,
        prepared: Option<NodePayload>,
        now: TimestampMs,
        step_ms: u64,
        fence: ManualCompactionFence,
    ) -> Result<CompactionStatus> {
        self.publish_checkpoint(request, prepared, now, Some(step_ms), None, Some(fence))
    }

    /// An approved history review may refresh the checkpoint it reviewed.
    /// It cannot supersede a newer checkpoint or bypass normal idle checks.
    pub fn commit_review_checkpoint(
        &mut self,
        request: &CompactionRequest,
        reviewed_head: NodeId,
        prepared: NodePayload,
        now: TimestampMs,
    ) -> Result<CompactionStatus> {
        self.publish_checkpoint(
            request,
            Some(prepared),
            now,
            None,
            Some(reviewed_head),
            None,
        )
    }

    fn publish_checkpoint(
        &mut self,
        request: &CompactionRequest,
        prepared: Option<NodePayload>,
        now: TimestampMs,
        step_ms: Option<u64>,
        reviewed_head: Option<NodeId>,
        expected: Option<ManualCompactionFence>,
    ) -> Result<CompactionStatus> {
        let hash = match reviewed_head {
            Some(head) => intent_hash(&("review_checkpoint_v1", head, request))?,
            None => compaction_hash(request)?,
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(status) = replay(&tx, request.id, &hash)? {
            return Ok(status);
        }
        sql_integer(now)?;
        let (branch, checkpoint_at_head, current) = source(&tx, request, expected.is_some())?;
        if expected.is_some_and(|fence| fence != current) {
            return Err(StoreError::Conflict(
                "the interrupted turn or goal changed during compaction".into(),
            ));
        }
        let before = last_sequence(&tx)?;
        let refresh = reviewed_head.is_some() && branch.head == reviewed_head;
        let status = if checkpoint_at_head && !refresh {
            CompactionStatus::AlreadyCompacted
        } else if let Some(payload) = prepared {
            validate_checkpoint(&payload)?;
            // A request: a checkpoint holding a system section stored as a
            // blob takes the system-blobs step.
            commands::apply_request(
                &tx,
                self.path.as_deref(),
                &Command::AppendNode {
                    session_id: request.session_id,
                    branch_id: branch.id,
                    expected_revision: request.expected_context_revision,
                    id: request.summary_node_id,
                    payload,
                    lease: None,
                    consume_mail: None,
                },
                now,
                commands::RequestContext {
                    stopped_checkpoint: current.run.map(|(lease, _, _)| lease),
                    ..Default::default()
                },
                step_ms,
            )?;
            CompactionStatus::Completed(Box::new(session(&tx, request.session_id)?))
        } else {
            CompactionStatus::NothingToCompact
        };
        let after = last_sequence(&tx)?;
        record_command_receipt(
            &tx,
            request.id,
            &hash,
            before,
            after,
            CommandResult::Compaction(status.clone()),
        )?;
        crate::txn::commit(tx, "compact.checkpoint", self.path.as_deref())?;
        Ok(status)
    }
}

/// The checkpoint node a compaction appends. `source_revision` is the
/// branch's context revision before the checkpoint, and `first_kept` the
/// oldest node kept verbatim after it. Native compaction and imports both
/// build their checkpoints here.
pub fn checkpoint_payload(
    summary: String,
    first_kept: Option<NodeId>,
    source_revision: Revision,
    system_checkpoint: SystemPatch,
) -> Result<NodePayload> {
    // An imported chat has no agents or mail for notes to restate.
    let payload = NodePayload::Compaction {
        summary,
        first_kept,
        source_revision,
        system_checkpoint,
        controller_notes: None,
    };
    validate_checkpoint(&payload)?;
    Ok(payload)
}

fn validate_checkpoint(payload: &NodePayload) -> Result<()> {
    if !matches!(payload, NodePayload::Compaction { summary, .. } if !summary.trim().is_empty()) {
        return Err(StoreError::Invalid(
            "expected a nonempty compaction checkpoint".into(),
        ));
    }
    Ok(())
}

fn validate_instructions(request: &CompactionRequest) -> Result<()> {
    if request
        .instructions
        .as_ref()
        .is_some_and(|text| text.len() > MAX_COMPACTION_INSTRUCTIONS_BYTES || text.contains('\0'))
    {
        return Err(StoreError::Invalid(format!(
            "compaction instructions must be valid text of at most {MAX_COMPACTION_INSTRUCTIONS_BYTES} bytes"
        )));
    }
    Ok(())
}

fn compaction_hash(request: &CompactionRequest) -> Result<String> {
    validate_instructions(request)?;
    intent_hash(&("manual_compaction_v1", request))
}

fn replay(c: &Connection, id: CommandId, hash: &str) -> Result<Option<CompactionStatus>> {
    command_receipt(c, id, hash)?
        .map(|receipt| match receipt.result {
            CommandResult::Compaction(status) => Ok(status),
            _ => Err(StoreError::Corrupt("invalid compaction receipt".into())),
        })
        .transpose()
}

fn source(
    c: &Connection,
    request: &CompactionRequest,
    manual: bool,
) -> Result<(Branch, bool, ManualCompactionFence)> {
    let session = commands::writable_session(c, request.session_id)?;
    commands::revision(session.metadata_revision, request.expected_revision)?;
    let branch = commands::own_branch(c, session.id, session.active_branch)?;
    commands::revision(branch.context_revision, request.expected_context_revision)?;
    let mut fence = ManualCompactionFence::default();
    if commands::session_has_unknown(c, session.id)? {
        return Err(StoreError::Conflict(
            "Resolve the uncertain tool outcome before compacting.".into(),
        ));
    }
    if let Some(run) = commands::live_run(c, session.id)? {
        if !manual
            || run.branch_id != branch.id
            || !matches!(
                run.state,
                RunState::Paused | RunState::Blocked | RunState::Interrupted
            )
        {
            return Err(StoreError::Conflict(
                "Stop the current turn before compacting.".into(),
            ));
        }
        if commands::has_unsettled(c, run.id)? {
            return Err(StoreError::Conflict(
                "Resolve unfinished tool calls before compacting.".into(),
            ));
        }
        fence.run = Some((run.lease(), run.state, run.final_response));
    }
    if let Some(goal) = goals::active(c, session.id)? {
        if !manual
            || !matches!(
                goal.checkpoint.status,
                GoalStatusKind::Paused | GoalStatusKind::Blocked
            )
            || goal.checkpoint.attempt.is_some()
        {
            return Err(StoreError::Conflict(
                "Wait for the current goal attempt to stop before compacting.".into(),
            ));
        }
        fence.goal = Some((goal.id, goal.revision));
    }
    // A stopped turn retains its input queue. Compaction never takes a
    // batch or updates the run. Unowned inputs still require resolution.
    if !fence.stopped() && input_queue::has_queued_inputs(c, branch.id)? {
        return Err(StoreError::Conflict(
            "Resolve pending inputs before compacting.".into(),
        ));
    }
    legacy_import::require_executable(c, &session, &branch)?;
    legacy_import::require_editable(c, &branch)?;
    commands::unused(c, "nodes", &request.summary_node_id.to_string())?;
    let checkpoint_at_head = match branch.head {
        Some(id) => matches!(
            commands::own_node(c, session.id, id)?.payload,
            NodePayload::Compaction { .. }
        ),
        None => false,
    };
    Ok((branch, checkpoint_at_head, fence))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_compaction_cannot_publish_or_claim_a_receipt() {
        let mut store = Store::in_memory().unwrap();
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: "/tmp".into(),
                    name: String::new(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        let prepare = |expected_context_revision| CompactionRequest {
            id: CommandId::new(),
            session_id,
            expected_revision: 0,
            expected_context_revision,
            summary_node_id: NodeId::new(),
            instructions: None,
        };
        let stale = prepare(0);
        store.prepare_compaction(&stale).unwrap();
        store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id,
                    branch_id,
                    expected_revision: 0,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(Role::User, "durable history")),
                    lease: None,
                    consume_mail: None,
                }),
                2,
            )
            .unwrap();
        let checkpoint = |source_revision| NodePayload::Compaction {
            summary: "preserve the receipt".into(),
            first_kept: None,
            source_revision,
            system_checkpoint: SystemPatch::default(),
            controller_notes: None,
        };
        assert!(matches!(
            store.commit_compaction(&stale, Some(checkpoint(0)), 3),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(store.replay_compaction(&stale).unwrap(), None);

        let current = prepare(1);
        let complete = store
            .commit_compaction(&current, Some(checkpoint(1)), 4)
            .unwrap();
        assert!(matches!(complete, CompactionStatus::Completed(_)));
        assert_eq!(store.replay_compaction(&current).unwrap(), Some(complete));
        let already = prepare(2);
        let events = store.last_event_sequence().unwrap();
        assert_eq!(
            store.commit_compaction(&already, None, 5).unwrap(),
            CompactionStatus::AlreadyCompacted
        );
        assert_eq!(
            store.replay_compaction(&already).unwrap(),
            Some(CompactionStatus::AlreadyCompacted)
        );
        assert_eq!(store.last_event_sequence().unwrap(), events);
        assert_eq!(store.read_branch(branch_id, None, 10).unwrap().len(), 2);
        let review = prepare(2);
        let result = store
            .commit_review_checkpoint(&review, current.summary_node_id, checkpoint(2), 6)
            .unwrap();
        assert!(matches!(result, CompactionStatus::Completed(_)));
        assert_eq!(
            store
                .commit_review_checkpoint(&review, current.summary_node_id, checkpoint(2), 7)
                .unwrap(),
            result
        );
        assert_eq!(
            store
                .commit_review_checkpoint(&prepare(3), current.summary_node_id, checkpoint(3), 8)
                .unwrap(),
            CompactionStatus::AlreadyCompacted
        );
        assert_eq!(store.read_branch(branch_id, None, 10).unwrap().len(), 3);
        assert_eq!(store.active_run(session_id).unwrap(), None);
    }
}
