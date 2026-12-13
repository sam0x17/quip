//! Stable ancestry for branch summarization and atomic navigation receipts.

use crate::*;

/// Read the abandoned path from `from` back to, but excluding, `common_ancestor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BranchSummaryPlan {
    pub from: Option<NodeId>,
    pub common_ancestor: Option<NodeId>,
}

impl Store {
    pub fn prepare_branch_summary(
        &self,
        request: &BranchSummaryRequest,
    ) -> Result<BranchSummaryPlan> {
        let tx = self.connection.unchecked_transaction()?;
        let (_, active, target) = summary_source(&tx, request)?;
        let plan = BranchSummaryPlan {
            from: active.head,
            common_ancestor: common_ancestor(&tx, active.session_id, active.head, target)?,
        };
        tx.commit()?;
        Ok(plan)
    }

    /// Return the committed session for this exact operation, even after the
    /// active branch has changed again. This is an acknowledgement only.
    pub fn replay_branch_summary(&self, request: &BranchSummaryRequest) -> Result<Option<Session>> {
        let hash = summary_hash(request)?;
        replay(&self.connection, request.id, &hash)
    }

    /// Page the old immutable branch, starting at `before` inclusively. The
    /// next cursor is the parent of the last returned node, if any.
    pub fn read_branch_summary_entries(
        &self,
        session_id: SessionId,
        before: Option<NodeId>,
        common_ancestor: Option<NodeId>,
        limit: u32,
    ) -> Result<Vec<ConversationNode>> {
        query_limit(limit)?;
        read_history_page(&self.connection, session_id, before, common_ancestor, limit)
    }

    /// Publish the navigation, optional summary, and replay receipt together.
    pub fn commit_branch_summary(
        &mut self,
        request: &BranchSummaryRequest,
        summary: Option<&str>,
        now: TimestampMs,
    ) -> Result<Session> {
        let hash = summary_hash(request)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(previous) = replay(&tx, request.id, &hash)? {
            return Ok(previous);
        }

        sql_integer(now)?;
        let (session, active, target) = summary_source(&tx, request)?;
        let before = last_sequence(&tx)?;
        let chat = match summary {
            Some(summary) => {
                let from = active
                    .head
                    .ok_or_else(|| StoreError::Invalid("the abandoned branch is empty".into()))?;
                if is_ancestor(&tx, active.session_id, target, from)? {
                    return Err(StoreError::Invalid(
                        "the branch change would abandon no history".into(),
                    ));
                }
                append_at_target(&tx, request, from, target, summary, now)?
            }
            None => {
                let result = session_tree::navigate(
                    &tx,
                    &session,
                    &active,
                    request.node_id,
                    request.branch_id,
                    now,
                )?;
                session_result(result)?
            }
        };
        let after = last_sequence(&tx)?;
        record_command_receipt(
            &tx,
            request.id,
            &hash,
            before,
            after,
            CommandResult::Session(chat.clone()),
        )?;
        crate::txn::commit(tx, "branch.summary", self.path.as_deref())?;
        Ok(chat)
    }
}

fn validate_instructions(request: &BranchSummaryRequest) -> Result<()> {
    if request.instructions.as_ref().is_some_and(|instructions| {
        instructions.len() > MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES || instructions.contains('\0')
    }) {
        return Err(StoreError::Invalid(format!(
            "branch summary instructions must be valid text of at most {MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES} bytes"
        )));
    }
    Ok(())
}

fn summary_hash(request: &BranchSummaryRequest) -> Result<String> {
    validate_instructions(request)?;
    intent_hash(&("branch_summary_v1", request))
}

fn replay(c: &Connection, id: CommandId, hash: &str) -> Result<Option<Session>> {
    command_receipt(c, id, hash)?
        .map(|receipt| session_result(receipt.result))
        .transpose()
}

fn session_result(result: CommandResult) -> Result<Session> {
    match result {
        CommandResult::Session(session) => Ok(session),
        _ => Err(StoreError::Corrupt(
            "branch summary did not produce a session receipt".into(),
        )),
    }
}

fn summary_source(
    c: &Connection,
    request: &BranchSummaryRequest,
) -> Result<(Session, Branch, Option<NodeId>)> {
    validate_instructions(request)?;
    let chat = commands::writable_session(c, request.session_id)?;
    commands::revision(chat.metadata_revision, request.expected_revision)?;
    let active = commands::own_branch(c, chat.id, chat.active_branch)?;
    commands::revision(active.context_revision, request.expected_context_revision)?;
    let selected = commands::own_node(c, chat.id, request.node_id)?;
    let target = session_tree::navigation_target(selected);
    if goals::has_active_goal(c, chat.id)? {
        return Err(StoreError::Conflict(
            "finish or cancel this session's goal before summarizing a branch".into(),
        ));
    }
    if commands::live_run(c, chat.id)?.is_some() {
        return Err(StoreError::Conflict(
            "finish the unfinished turn before summarizing a branch".into(),
        ));
    }
    legacy_import::require_executable(c, &chat, &active)?;
    commands::unused(c, "branches", &request.branch_id.to_string())?;
    commands::unused(c, "nodes", &request.summary_node_id.to_string())?;
    legacy_import::require_editable(
        c,
        &Branch {
            id: request.branch_id,
            session_id: chat.id,
            head: target,
            context_revision: 0,
        },
    )?;
    Ok((chat, active, target))
}

fn common_ancestor(
    c: &Connection,
    session_id: SessionId,
    from: Option<NodeId>,
    target: Option<NodeId>,
) -> Result<Option<NodeId>> {
    if from == target {
        return Ok(from);
    }
    let (Some(from), Some(target)) = (from, target) else {
        return Ok(None);
    };
    let id: Option<String> = c
        .query_row(
            "WITH RECURSIVE
               source_path(id, parent_id, ordinal) AS (
                 SELECT id, parent_id, ordinal FROM nodes WHERE id = ?2 AND session_id = ?1
                 UNION ALL SELECT n.id, n.parent_id, n.ordinal FROM nodes n
                 JOIN source_path p ON n.id = p.parent_id WHERE n.session_id = ?1
               ),
               target_path(id, parent_id) AS (
                 SELECT id, parent_id FROM nodes WHERE id = ?3 AND session_id = ?1
                 UNION ALL SELECT n.id, n.parent_id FROM nodes n
                 JOIN target_path p ON n.id = p.parent_id WHERE n.session_id = ?1
               )
             SELECT source_path.id FROM source_path JOIN target_path USING (id)
             ORDER BY source_path.ordinal DESC LIMIT 1",
            params![session_id.to_string(), from.to_string(), target.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    id.map(|id| {
        id.parse()
            .map_err(|_| StoreError::Corrupt("invalid common ancestor ID".into()))
    })
    .transpose()
}

fn append_at_target(
    c: &Connection,
    request: &BranchSummaryRequest,
    from: NodeId,
    target: Option<NodeId>,
    summary: &str,
    now: TimestampMs,
) -> Result<Session> {
    if summary.trim().is_empty() {
        return Err(StoreError::Invalid("branch summary is empty".into()));
    }
    commands::apply(
        c,
        &Command::ForkBranch {
            session_id: request.session_id,
            id: request.branch_id,
            from: target,
        },
        now,
    )?;
    commands::apply(
        c,
        &Command::SelectBranch {
            session_id: request.session_id,
            expected_revision: request.expected_revision,
            branch_id: request.branch_id,
        },
        now,
    )?;
    commands::apply(
        c,
        &Command::AppendNode {
            session_id: request.session_id,
            branch_id: request.branch_id,
            expected_revision: 0,
            id: request.summary_node_id,
            payload: NodePayload::BranchSummary {
                from,
                summary: summary.to_owned(),
            },
            lease: None,
            consume_mail: None,
        },
        now,
    )?;
    session(c, request.session_id)
}
