//! Goal checkpoints and their corresponding run and mailbox mutations commit
//! together. The controller and its authorization live in the runtime.

mod queries;

use crate::*;
use queries::{active_goal, get_goal, next_queued_goal};

pub(super) fn has_active_goal(connection: &Connection, session: SessionId) -> Result<bool> {
    Ok(active_goal(connection, session)?.is_some())
}

pub const GOAL_STATE_MEDIA_TYPE: &str = "application/vnd.quip.goal-state+json";
pub const GOAL_EVENT_MEDIA_TYPE: &str = "application/vnd.quip.goal-event+json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoalOperationExecution {
    pub outcome: GoalOperationOutcome,
    pub disposition: CommandDisposition,
}

pub struct GoalTransaction<'a> {
    connection: &'a rusqlite::Transaction<'a>,
    path: Option<&'a Path>,
    limits: crate::MailLimits,
    process_exited: Option<&'a ExitCheck>,
    blobs: &'a BlobStore,
    now: TimestampMs,
    unclaimed: Vec<RunLease>,
    wrote_goal: bool,
    failed: bool,
}

impl Store {
    /// A mail answer can temporarily borrow a stopped run, including
    /// one previously used by this goal. Only its own controller may
    /// release it. All independent turns defer automatic goal wakes.
    pub fn has_chat_turn(&self, id: SessionId) -> Result<bool> {
        let Some(run) = self.active_run(id)? else {
            return Ok(false);
        };
        Ok(self.answer_run(run.id)?.is_some()
            || supersede::goal_run(&self.connection, run.id)?.is_none())
    }

    /// Only a stopped ordinary chat turn can yield to an explicit resume.
    pub fn stopped_chat_turn(&self, id: SessionId) -> Result<Option<RunLease>> {
        let Some(run) = self.active_run(id)? else {
            return Ok(None);
        };
        Ok((matches!(
            run.state,
            RunState::Paused | RunState::Blocked | RunState::Interrupted
        ) && self.answer_run(run.id)?.is_none()
            && supersede::goal_run(&self.connection, run.id)?.is_none())
        .then(|| run.lease()))
    }

    /// Apply an authenticated request, with its original canonical intent.
    /// The callback reads current state under the write reservation and may
    /// advance more than one goal (for example, cancel then promote).
    ///
    /// A historical receipt never calls the callback or authorizes dispatch.
    /// A failed mutation poisons the transaction even if the callback catches
    /// the error. Unreferenced prepared blobs may remain after an abort.
    pub fn execute_goal_operation(
        &mut self,
        blobs: &BlobStore,
        id: CommandId,
        intent: &impl Serialize,
        now: TimestampMs,
        action: impl FnOnce(&mut GoalTransaction<'_>) -> Result<()>,
    ) -> Result<GoalOperationExecution> {
        let hash = intent_hash(intent)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(outcome) = goal_receipt(&tx, id, &hash)? {
            return Ok(GoalOperationExecution {
                outcome,
                disposition: CommandDisposition::Replayed,
            });
        }
        sql_integer(now)?;
        let before = last_sequence(&tx)?;
        let mut goal_tx = GoalTransaction {
            connection: &tx,
            path: self.path.as_deref(),
            limits: self.limits,
            process_exited: self.process_exited.as_deref(),
            blobs,
            now,
            unclaimed: Vec::new(),
            wrote_goal: false,
            failed: false,
        };
        action(&mut goal_tx)?;
        if goal_tx.failed || !goal_tx.wrote_goal || !goal_tx.unclaimed.is_empty() {
            return Err(StoreError::Invalid(
                "goal operation must commit its goal changes together with every acquired run lease".into(),
            ));
        }
        let outcome = GoalOperationOutcome {
            command_id: id,
            first_event: increment(before)?,
            last_event: last_sequence(&tx)?,
        };
        tx.execute(
            "INSERT INTO goal_operation_receipts(id, request_hash, first_event, last_event)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                id.to_string(),
                hash,
                sql_integer(outcome.first_event)?,
                sql_integer(outcome.last_event)?
            ],
        )?;
        crate::txn::commit(tx, "goal.operation", self.path.as_deref())?;
        Ok(GoalOperationExecution {
            outcome,
            disposition: CommandDisposition::Applied,
        })
    }

    /// Inspect a receipt before admission checks. Only execution can return
    /// a newly applied disposition.
    pub fn replay_goal_operation(
        &self,
        id: CommandId,
        intent: &impl Serialize,
    ) -> Result<Option<GoalOperationOutcome>> {
        goal_receipt(&self.connection, id, &intent_hash(intent)?)
    }
}

impl GoalTransaction<'_> {
    pub fn get_goal(&self, id: GoalId) -> Result<GoalRecord> {
        get_goal(self.connection, id)
    }

    pub fn active_goal(&self, session_id: SessionId) -> Result<Option<GoalRecord>> {
        active_goal(self.connection, session_id)
    }

    pub fn agent_wait(&self, session_id: SessionId) -> Result<Option<AgentWait>> {
        agents::turns::wait_condition(self.connection, session_id)
    }

    /// Claim a coordinated dependency wake inside the goal scheduler's
    /// existing transaction, so a racing goal update cannot consume it.
    pub fn take_agent_wake(&self, session_id: SessionId) -> Result<Option<AgentTurnTrigger>> {
        agents::turns::take_agent_wake(self.connection, &self.limits, session_id, self.now)
    }

    /// A background job of the session that still runs, if any.
    pub fn running_job(&self, session_id: SessionId) -> Result<Option<JobId>> {
        agents::jobs::running_job(self.connection, session_id)
    }

    pub fn unresolved_goal_children(&self, id: GoalId) -> Result<Vec<AgentId>> {
        agents::unresolved_goal_children(self.connection, id)
    }

    pub fn goal_child_states(&self, id: GoalId) -> Result<Vec<(AgentId, AgentState)>> {
        agents::goal_child_states(self.connection, id)
    }

    pub fn coordinated_child(&self, id: AgentId) -> Result<Option<AgentRecord>> {
        agents::find_agent(self.connection, id)
    }

    pub fn cancel_goal_children(&self, id: GoalId) -> Result<()> {
        agents::cancel_children(self.connection, None, Some(id), self.now)
    }

    pub fn next_queued_goal(&self, session_id: SessionId) -> Result<Option<GoalRecord>> {
        next_queued_goal(self.connection, session_id)
    }

    pub fn get_session(&self, id: SessionId) -> Result<Session> {
        session(self.connection, id)
    }

    pub fn get_branch(&self, id: BranchId) -> Result<Branch> {
        branch(self.connection, id)
    }

    pub fn get_run(&self, id: RunId) -> Result<Run> {
        run(self.connection, id)
    }

    pub fn active_run(&self, id: SessionId) -> Result<Option<Run>> {
        commands::live_run(self.connection, id)
    }

    /// Does this session have an ordinary running chat that can yield to
    /// the first queued goal at its next request boundary? A paused turn,
    /// an answer borrowed from an agent or a stopped goal keeps its owner.
    pub fn chat_can_yield_to_goal(&self, session: SessionId) -> Result<bool> {
        let Some(run) = self.active_run(session)? else {
            return Ok(false);
        };
        Ok(matches!(run.state, RunState::Running | RunState::Waiting)
            && !run.pause_requested
            && run.branch_id == self.get_session(session)?.active_branch
            && agents::answer_record(self.connection, run.id)?.is_none()
            && supersede::goal_run(self.connection, run.id)?.is_none()
            && !self.session_has_unknown_tool_effects(session)?)
    }

    /// A previous daemon could wake a root for a child report it had
    /// already answered. Only the user's explicit new goal may replace
    /// the paused continuation they saw. A normal prompt, an answer,
    /// or a turn that already used tools keeps the chat.
    pub fn yield_paused_child_wake(
        &mut self,
        session_id: SessionId,
        lease: RunLease,
    ) -> Result<()> {
        if self.active_goal(session_id)?.is_none()
            && let Some(run) = self.active_run(session_id)?
            && run.lease() == lease
            && run.state == RunState::Paused
            && run.final_response.is_none()
            && agents::turns::settled_child_wake(self.connection, run.id)?
            && self.list_run_tools(run.id, None, 1)?.is_empty()
        {
            return self.yield_chat_turn(session_id, lease);
        }
        Err(StoreError::Conflict(
            "Finish the current chat turn before starting a goal.".into(),
        ))
    }

    /// End only the stopped ordinary turn named by the caller. This
    /// shares the resume transaction and the normal tool safety checks.
    pub fn yield_chat_turn(&mut self, session_id: SessionId, lease: RunLease) -> Result<()> {
        let result = (|| {
            if supersede::goal_run(self.connection, lease.run_id)?.is_some() {
                return Err(StoreError::Conflict(
                    "the goal cannot replace another goal's turn".into(),
                ));
            }
            let branch = self.get_branch(self.get_session(session_id)?.active_branch)?;
            supersede::end_replaced_run(
                self.connection,
                session_id,
                branch.id,
                branch.context_revision,
                lease,
                self.now,
                self.process_exited,
            )?;
            if commands::session_has_unknown(self.connection, session_id)? {
                return Err(StoreError::Conflict(
                    "another turn still has an unresolved tool".into(),
                ));
            }
            Ok(())
        })();
        self.failed |= result.is_err();
        result
    }

    /// Close an interrupted group before a user resumes or cancels the goal.
    /// A cancellation settling after a stop must still be able to release the
    /// attempt when the evidence for automatic recovery is incomplete.
    pub fn recover_goal_turn(&mut self, goal_id: GoalId, lease: RunLease) -> Result<()> {
        let result = self.recover_stopped_goal(goal_id, lease, false);
        self.failed |= result.is_err();
        result
    }

    /// Unlike ordinary resume, cancellation must close the group even
    /// when no call has started yet. A later prompt would otherwise
    /// follow an assistant request with no corresponding results.
    pub fn cancel_goal_turn(&mut self, goal_id: GoalId, lease: RunLease) -> Result<()> {
        let result = self.recover_stopped_goal(goal_id, lease, true);
        self.failed |= result.is_err();
        result
    }

    fn recover_stopped_goal(&self, id: GoalId, lease: RunLease, cancel: bool) -> Result<()> {
        let c = self.connection;
        let goal = get_goal(c, id)?;
        let chat = self.get_session(goal.session_id)?;
        let Some(mut run) = self.active_run(chat.id)? else {
            return Err(StoreError::Conflict("the goal turn has ended".into()));
        };
        let cancelling = goal.checkpoint.status == GoalStatusKind::Cancelled
            && goal.checkpoint.attempt.is_some_and(|a| {
                a.lease.run_id == lease.run_id && a.lease.epoch.checked_add(1) == Some(lease.epoch)
            });
        if goal.slot != GoalSlot::Active
            || !(cancel && cancelling
                || goal.checkpoint.attempt.is_none()
                    && (cancel
                        || matches!(
                            goal.checkpoint.status,
                            GoalStatusKind::Blocked | GoalStatusKind::Paused
                        )))
            || run.lease() != lease
            || run.branch_id != chat.active_branch
            || !matches!(
                run.state,
                RunState::Blocked | RunState::Interrupted | RunState::Paused
            )
            || !self.goal_owns_run(id, run.id)?
        {
            return Err(StoreError::Conflict("the stopped goal turn changed".into()));
        }
        if chat.parent_id.is_some()
            || agents::answer_record(c, run.id)?.is_some()
            || (!cancel && !commands::has_unknown(c, run.id)?)
            || !supersede::recover_open_group(c, &run, self.now, self.process_exited)?
        {
            return Ok(());
        }
        let reason = if cancel {
            Some("goal cancelled".into())
        } else {
            run.reason.clone()
        };
        supersede::finish(c, &mut run, reason, self.now)
    }

    /// The last settled attempt, even if the user has had ordinary
    /// conversation in the same chat since the goal stopped.
    pub fn last_settled_goal_run(&self, id: GoalId) -> Result<Option<Run>> {
        let saved: Option<String> = self
            .connection
            .query_row(
                "SELECT r.record FROM goal_attempts a JOIN runs r ON r.id = a.run_id
             WHERE a.goal_id = ?1 AND a.settled_revision IS NOT NULL
             ORDER BY a.started_revision DESC LIMIT 1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        saved
            .map(|text| {
                check_record(&text)?;
                Ok(serde_json::from_str(&text)?)
            })
            .transpose()
    }

    pub fn goal_started_on_branch(&self, id: GoalId, branch_id: BranchId) -> Result<bool> {
        started_on_branch(self.connection, id, branch_id)
    }

    pub fn goal_owns_run(&self, goal: GoalId, id: RunId) -> Result<bool> {
        if !schema_available(self.connection)?
            || agents::answer_record(self.connection, id)?.is_some()
        {
            return Ok(false);
        }
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_attempts WHERE goal_id = ?1 AND run_id = ?2)",
            params![goal.to_string(), id.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Journal sequence at which this lease took ownership. A resumed
    /// goal can have earlier receipts under the very same run ID.
    pub fn goal_attempt_start_sequence(
        &self,
        goal: GoalId,
        lease: RunLease,
    ) -> Result<EventSequence> {
        Ok(self.connection.query_row(
            "SELECT r.event_sequence FROM goal_attempts a JOIN goal_revisions r
             ON r.goal_id = a.goal_id AND r.revision = a.started_revision
             WHERE a.goal_id = ?1 AND a.run_id = ?2 AND a.epoch = ?3",
            params![
                goal.to_string(),
                lease.run_id.to_string(),
                sql_integer(lease.epoch)?
            ],
            |row| read_u64(row, 0),
        )?)
    }

    /// Has a user message reached this goal run without an assistant reply?
    /// Read back to its first lease. Repeated engine stops can resume the
    /// same run without another queue delivery or a new user node.
    pub fn goal_run_awaits_reply(&self, goal: GoalId, run: &Run) -> Result<bool> {
        Ok(self
            .connection
            .query_row(
                "SELECT json_extract(event, '$.data.node.payload.data.role') = 'user'
             FROM events
             WHERE session_id = ?1 AND sequence > (
                 SELECT r.event_sequence FROM goal_attempts a JOIN goal_revisions r
                 ON r.goal_id = a.goal_id AND r.revision = a.started_revision
                 WHERE a.goal_id = ?2 AND a.run_id = ?3
                 ORDER BY a.epoch LIMIT 1
             )
             AND json_extract(event, '$.type') = 'node_appended'
             AND json_extract(event, '$.data.node.branch_id') = ?4
             AND json_extract(event, '$.data.node.payload.type') = 'message'
             AND json_extract(event, '$.data.node.payload.data.role') IN ('user', 'assistant')
             ORDER BY sequence DESC LIMIT 1",
                params![
                    run.session_id.to_string(),
                    goal.to_string(),
                    run.id.to_string(),
                    run.branch_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Did a human message reach this goal without a parent reply?
    /// The first claim on a branch appends one user-role objective just
    /// before the claim receipt. Later attempts can resume that same run
    /// or acquire another lease without appending a new objective.
    /// Unlike [`Self::goal_run_awaits_reply`], which controls recovery
    /// even for pending Observer questions, this checks the parent only.
    pub fn goal_needs_parent_reply(&self, goal: GoalId, run: &Run) -> Result<bool> {
        let boundary: i64 = self.connection.query_row(
            "SELECT CASE WHEN prior.id IS NULL THEN first.event_sequence ELSE 0 END
             FROM goal_revisions first
             JOIN goal_revisions created ON created.goal_id = first.goal_id AND created.revision = 1
             LEFT JOIN runs prior ON prior.id = json_extract(created.record, '$.handoff_from')
                                  AND prior.branch_id = ?2
             WHERE first.goal_id = ?1 AND first.revision = (
                 SELECT min(a.started_revision) FROM goal_attempts a JOIN runs r ON r.id = a.run_id
                 WHERE a.goal_id = ?1 AND r.branch_id = ?2
             )",
            params![goal.to_string(), run.branch_id.to_string()],
            |row| row.get(0),
        )?;
        // Only a handoff from this branch can inherit earlier chat input.
        // Read newest first. Each first claim marks the preceding message
        // as a scheduled objective. Several goals can queue behind one chat
        // and be cancelled before replying. Skip all their objectives, even
        // when the user and controller chose identical text.
        let mut messages = self.connection.prepare(
            "SELECT g.goal_id IS NOT NULL, CASE
                 WHEN json_extract(event, '$.data.node.payload.data.role') = 'assistant' THEN NULL
                 WHEN json_array_length(event, '$.data.node.payload.data.content') = 1
                   AND json_extract(event, '$.data.node.payload.data.content[0].type') = 'text'
                 THEN json_extract(event, '$.data.node.payload.data.content[0].text')
                 ELSE '' END
             FROM events e LEFT JOIN goal_revisions g ON g.event_sequence = e.sequence
             WHERE e.session_id = ?1 AND e.sequence > ?2 AND (
                 (json_extract(event, '$.type') = 'node_appended'
                  AND json_extract(event, '$.data.node.branch_id') = ?3
                  AND json_extract(event, '$.data.node.payload.type') = 'message'
                  AND json_extract(event, '$.data.node.payload.data.role') IN ('user', 'assistant'))
                 OR (g.goal_id IS NOT NULL AND g.revision = (
                     SELECT min(a.started_revision) FROM goal_attempts a JOIN runs r ON r.id = a.run_id
                     WHERE a.goal_id = g.goal_id AND r.branch_id = ?3
                 ))
             ) ORDER BY e.sequence DESC",
        )?;
        let mut rows = messages.query(params![
            run.session_id.to_string(),
            boundary,
            run.branch_id.to_string()
        ])?;
        let mut skip_objective = false;
        while let Some(row) = rows.next()? {
            if row.get::<_, bool>(0)? {
                skip_objective = true;
                continue;
            }
            if std::mem::take(&mut skip_objective) {
                continue;
            }
            let Some(text) = row.get::<_, Option<String>>(1)? else {
                return Ok(false);
            };
            if !input_queue::asks_observer(&text) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Find the last assistant node owned by a completed goal attempt. The
    /// terminal run event fences out unrelated appends after the attempt.
    pub fn completed_goal_message(
        &self,
        goal: GoalId,
        lease: RunLease,
    ) -> Result<Option<ConversationNode>> {
        let run = self.get_run(lease.run_id)?;
        if run.state != RunState::Completed || run.epoch <= lease.epoch {
            return Ok(None);
        }
        let start = sql_integer(self.goal_attempt_start_sequence(goal, lease)?)?;
        let end: i64 = self.connection.query_row(
            "SELECT sequence FROM events WHERE session_id = ?1 AND sequence > ?2
             AND json_extract(event, '$.type') = 'run_changed'
             AND json_extract(event, '$.data.id') = ?3
             AND json_extract(event, '$.data.state') = 'completed'
             ORDER BY sequence LIMIT 1",
            params![run.session_id.to_string(), start, run.id.to_string()],
            |row| row.get(0),
        )?;
        let node: Option<String> = self
            .connection
            .query_row(
                "SELECT json_extract(event, '$.data.node') FROM events
             WHERE session_id = ?1 AND sequence > ?2 AND sequence < ?3
             AND json_extract(event, '$.type') = 'node_appended'
             AND json_extract(event, '$.data.node.branch_id') = ?4
             AND json_extract(event, '$.data.node.payload.type') = 'message'
             AND json_extract(event, '$.data.node.payload.data.role') = 'assistant'
             ORDER BY sequence DESC LIMIT 1",
                params![
                    run.session_id.to_string(),
                    start,
                    end,
                    run.branch_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        node.map(|value| {
            check_record(&value)?;
            Ok(serde_json::from_str(&value)?)
        })
        .transpose()
    }

    /// The last settled journal event for an invocation, for proof ordering.
    pub fn tool_settlement_sequence(&self, tool: &ToolInvocation) -> Result<EventSequence> {
        Ok(self.connection.query_row(
            "SELECT sequence FROM events WHERE session_id = ?1
             AND json_extract(event, '$.type') = 'tool_changed'
             AND json_extract(event, '$.data.id') = ?2
             AND json_extract(event, '$.data.state') = 'settled'
             ORDER BY sequence DESC LIMIT 1",
            params![tool.session_id.to_string(), tool.id.to_string()],
            |row| read_u64(row, 0),
        )?)
    }

    pub fn get_tool(&self, id: ToolInvocationId) -> Result<ToolInvocation> {
        tool(self.connection, id)
    }

    pub fn list_run_tools(
        &self,
        run_id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> Result<Vec<ToolInvocation>> {
        list_run_tools(self.connection, run_id, after, limit)
    }

    pub fn read_mail(
        &self,
        id: SessionId,
        after: MailSequence,
        limit: u32,
    ) -> Result<Vec<MailItem>> {
        read_mail(self.connection, id, after, limit)
    }

    pub fn mailbox_cursor(&self, id: SessionId) -> Result<MailboxCursor> {
        mailbox(self.connection, id)
    }

    pub fn session_has_unknown_tool_effects(&self, id: SessionId) -> Result<bool> {
        commands::session_has_unknown(self.connection, id)
    }

    pub fn replay_command(&self, request: &CommandRequest) -> Result<Option<CommandOutcome>> {
        command_receipt(self.connection, request.id, &request_hash(request)?)?
            .map(|outcome| input_queue::bodies::restore_outcome(outcome, Some(self.blobs)))
            .transpose()
    }

    /// Confirm that this receipt names the exact reconciliation of the
    /// given invocation. A normal tool settlement is insufficient.
    pub fn has_reconciliation(&self, id: CommandId, invocation: ToolInvocationId) -> Result<bool> {
        let tool = self.get_tool(invocation)?;
        let Some(outcome) = tool.outcome.filter(|_| tool.state == ToolState::Settled) else {
            return Ok(false);
        };
        let request = CommandRequest {
            step_ms: None,
            id,
            command: Command::ReconcileTool {
                id: invocation,
                outcome,
            },
        };
        match self.replay_command(&request) {
            Ok(receipt) => Ok(receipt.is_some()),
            Err(StoreError::Conflict(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Look up the reconciliation receipt for the invocation's exact
    /// settled result. The ordinary settlement request has a different hash.
    pub fn reconciliation_receipt(
        &self,
        invocation: ToolInvocationId,
    ) -> Result<Option<CommandId>> {
        let tool = self.get_tool(invocation)?;
        let Some(outcome) = tool.outcome.filter(|_| tool.state == ToolState::Settled) else {
            return Ok(None);
        };
        let hash = intent_hash(&Command::ReconcileTool {
            id: invocation,
            outcome,
        })?;
        let id: Option<String> = self
            .connection
            .query_row(
                "SELECT id FROM commands WHERE request_hash = ?1 ORDER BY id LIMIT 1",
                [hash],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|value| {
            value.parse().map_err(|_| {
                StoreError::Corrupt(
                    "reconciliation receipt has an invalid command identifier".into(),
                )
            })
        })
        .transpose()
    }

    /// Related commands have their normal receipts. Any newly applied run
    /// acquisition must become a goal attempt before this transaction commits.
    pub fn execute_command(&mut self, request: &CommandRequest) -> Result<CommandExecution> {
        let result = request_hash(request).and_then(|hash| {
            execute_command(
                self.connection,
                self.path,
                CommandIntent::Ordinary(request),
                &hash,
                self.now,
                self.process_exited,
                Some(self.blobs),
            )
        });
        self.failed |= result.is_err();
        let execution = result?;
        if execution.disposition == CommandDisposition::Applied
            && matches!(
                request.command,
                Command::BeginRun { .. }
                    | Command::BeginTurn { .. }
                    | Command::ResumeRun { .. }
                    | Command::BeginGoalContinuation { .. }
            )
            && let CommandResult::Run(run) = &execution.outcome.result
        {
            self.unclaimed.push(run.lease());
        }
        Ok(execution)
    }

    /// Publish the first goal and its new root in this operation. The
    /// controller validates the objective before any optional schema step.
    pub fn create_first_goal(
        &mut self,
        first: &FirstTurnRequest<GoalRequest>,
        checkpoint: impl FnOnce(GoalId, &Session, GoalSlot, &GoalSpec) -> Result<GoalCheckpoint>,
    ) -> Result<GoalRecord> {
        let request = &first.turn;
        let result = first_turn::create_root(
            self.connection,
            self.path,
            first,
            self.now,
            request.session_id,
            None,
        )
        .and_then(|settings| {
            let (slot, spec) = match &request.command {
                GoalUserCommand::Create { spec } => (GoalSlot::Active, spec),
                GoalUserCommand::Queue { spec } => (GoalSlot::Queued, spec),
                _ => {
                    return Err(StoreError::Invalid(
                        "expected a new goal for this chat".into(),
                    ));
                }
            };
            let id = GoalId(request.id.0);
            let session = self.get_session(request.session_id)?;
            let initial = checkpoint(id, &session, slot, spec)?;
            // Take the highest required schema step first. A second
            // backup could only see the pre-transaction schema on disk.
            settings.save(self.connection, self.path, self.now)?;
            self.create(id, session.id, slot, initial)
        });
        self.failed |= result.is_err();
        result
    }

    /// Create revision one in a session's active slot or explicit queue.
    pub fn create_goal(
        &mut self,
        id: GoalId,
        session_id: SessionId,
        slot: GoalSlot,
        checkpoint: GoalCheckpoint,
    ) -> Result<GoalRecord> {
        let result = self.create(id, session_id, slot, checkpoint);
        self.failed |= result.is_err();
        result
    }

    /// Record a controller transition. A terminal goal releases its active
    /// slot only after any attached attempt has settled.
    pub fn checkpoint_goal(
        &mut self,
        id: GoalId,
        expected: Revision,
        checkpoint: GoalCheckpoint,
        detail: BlobRef,
    ) -> Result<GoalRecord> {
        let result = self.checkpoint(id, expected, checkpoint, detail, false);
        self.failed |= result.is_err();
        result
    }

    /// A user-authorized reopen restores a completed goal to the active slot.
    pub fn reopen_goal(
        &mut self,
        id: GoalId,
        expected: Revision,
        checkpoint: GoalCheckpoint,
        detail: BlobRef,
    ) -> Result<GoalRecord> {
        let result = self.checkpoint(id, expected, checkpoint, detail, true);
        self.failed |= result.is_err();
        result
    }

    /// Move the oldest queued goal into a vacant active slot without changing
    /// the goal controller's revision or reconstructing its state.
    pub fn promote_goal(
        &mut self,
        id: GoalId,
        expected: Revision,
        wake_at: Option<TimestampMs>,
    ) -> Result<GoalRecord> {
        let result = self.promote(id, expected, wake_at);
        self.failed |= result.is_err();
        result
    }

    fn create(
        &mut self,
        id: GoalId,
        session_id: SessionId,
        slot: GoalSlot,
        checkpoint: GoalCheckpoint,
    ) -> Result<GoalRecord> {
        let chat = session(self.connection, session_id)?;
        if chat.archived {
            return Err(StoreError::Conflict("session is archived".into()));
        }
        if slot == GoalSlot::History
            || checkpoint.controller_revision != 1
            || checkpoint.attempt.is_some()
            || checkpoint.status.is_terminal()
        {
            return Err(StoreError::Invalid(
                "invalid initial goal checkpoint".into(),
            ));
        }
        validate_checkpoint(slot, &checkpoint)?;
        verify_blob(self.blobs, &checkpoint.state, GOAL_STATE_MEDIA_TYPE)?;
        if !schema_available(self.connection)? {
            schema::activate_goals(self.connection, self.path)?;
        }
        if self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_heads WHERE id = ?1)",
            [id.to_string()],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(StoreError::Conflict(
                "goal identifier already exists".into(),
            ));
        }
        require_slot(self.connection, session_id, id, slot)?;
        let queue_order = if slot == GoalSlot::Queued {
            Some(increment(last_sequence(self.connection)?)?)
        } else {
            None
        };
        let goal = GoalRecord {
            id,
            session_id,
            revision: 1,
            slot,
            queue_order,
            checkpoint,
        };
        self.publish(goal, GoalRevisionKind::Created, None, None)
    }

    fn checkpoint(
        &mut self,
        id: GoalId,
        expected: Revision,
        checkpoint: GoalCheckpoint,
        detail: BlobRef,
        reopen: bool,
    ) -> Result<GoalRecord> {
        let previous = get_goal(self.connection, id)?;
        check_revision(previous.revision, expected)?;
        check_revision(
            checkpoint.controller_revision,
            increment(previous.checkpoint.controller_revision)?,
        )?;
        let slot = if reopen {
            if previous.slot != GoalSlot::History
                || !previous.checkpoint.status.is_terminal()
                || checkpoint.status.is_terminal()
                || checkpoint.attempt.is_some()
            {
                return Err(StoreError::Invalid(
                    "only a terminal goal can be reopened".into(),
                ));
            }
            GoalSlot::Active
        } else if checkpoint.status.is_terminal() && checkpoint.attempt.is_none() {
            if previous.slot == GoalSlot::History && checkpoint.status != previous.checkpoint.status
            {
                return Err(StoreError::Invalid(
                    "historical goal status cannot be replaced".into(),
                ));
            }
            GoalSlot::History
        } else {
            previous.slot
        };
        validate_checkpoint(slot, &checkpoint)?;
        require_slot(self.connection, previous.session_id, id, slot)?;
        if checkpoint.state.sha256 == previous.checkpoint.state.sha256 {
            return Err(StoreError::Invalid(
                "controller transition must publish a new state".into(),
            ));
        }
        verify_blob(self.blobs, &checkpoint.state, GOAL_STATE_MEDIA_TYPE)?;
        verify_blob(self.blobs, &detail, GOAL_EVENT_MEDIA_TYPE)?;
        if checkpoint.status == GoalStatusKind::Complete
            && self.session_has_unknown_tool_effects(previous.session_id)?
        {
            return Err(StoreError::Conflict(
                "uncertain tool effects prevent goal completion".into(),
            ));
        }
        let goal = GoalRecord {
            revision: increment(previous.revision)?,
            queue_order: previous.queue_order.filter(|_| slot == GoalSlot::Queued),
            slot,
            checkpoint,
            ..previous.clone()
        };
        let kind = if reopen {
            GoalRevisionKind::Reopened
        } else {
            GoalRevisionKind::Transition
        };
        if previous.slot == GoalSlot::Active && slot == GoalSlot::History {
            // An older daemon may have handled the report while the
            // ordinary wait was hidden. Remove it from scheduler polling.
            agents::turns::retire_read_wait(self.connection, previous.session_id, None)?;
        }
        self.publish(goal, kind, Some(detail), Some(&previous))
    }

    fn promote(
        &mut self,
        id: GoalId,
        expected: Revision,
        wake_at: Option<TimestampMs>,
    ) -> Result<GoalRecord> {
        let previous = get_goal(self.connection, id)?;
        check_revision(previous.revision, expected)?;
        if previous.slot != GoalSlot::Queued
            || next_queued_goal(self.connection, previous.session_id)?.map(|goal| goal.id)
                != Some(id)
        {
            return Err(StoreError::Conflict(
                "goal is not at the head of the queue".into(),
            ));
        }
        require_slot(self.connection, previous.session_id, id, GoalSlot::Active)?;
        let goal = GoalRecord {
            revision: increment(previous.revision)?,
            slot: GoalSlot::Active,
            queue_order: None,
            checkpoint: GoalCheckpoint {
                wake_at,
                ..previous.checkpoint.clone()
            },
            ..previous.clone()
        };
        validate_checkpoint(goal.slot, &goal.checkpoint)?;
        self.publish(goal, GoalRevisionKind::Promoted, None, Some(&previous))
    }

    fn publish(
        &mut self,
        goal: GoalRecord,
        kind: GoalRevisionKind,
        detail: Option<BlobRef>,
        previous: Option<&GoalRecord>,
    ) -> Result<GoalRecord> {
        // Attribute any legacy messages before changing which goal
        // owns the chat, including cancellation followed by promotion.
        let ownership_changed = previous.is_some_and(|record| record.slot == GoalSlot::Active)
            != (goal.slot == GoalSlot::Active);
        if ownership_changed && input_queue::has_legacy_inputs(self.connection, goal.session_id)? {
            schema::activate_goal_inputs(self.connection, self.path)?;
        }
        if ownership_changed
            || (goal.slot == GoalSlot::Active
                && matches!(
                    goal.checkpoint.status,
                    GoalStatusKind::Paused | GoalStatusKind::Blocked
                ))
        {
            agents::turns::retire_timer(self.connection, goal.session_id)?;
        }
        self.update_attempt(previous.and_then(|record| record.checkpoint.attempt), &goal)?;
        let handoff_from = if kind == GoalRevisionKind::Created
            && goal.slot == GoalSlot::Queued
            && self.active_goal(goal.session_id)?.is_none()
        {
            self.active_run(goal.session_id)?.map(|run| run.id)
        } else {
            None
        };
        let version = GoalRevision {
            goal: goal.clone(),
            kind,
            handoff_from,
            detail,
        };
        let sequence = emit(
            self.connection,
            goal.session_id,
            Event::GoalChanged(version.clone()),
            self.now,
        )?;
        let lease = goal.checkpoint.attempt.map(|attempt| attempt.lease);
        self.connection.execute(
            "INSERT INTO goal_heads(id, session_id, revision, slot, status, queue_order, wake_at, attempt_run_id, attempt_epoch)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                revision = excluded.revision, slot = excluded.slot, status = excluded.status,
                queue_order = excluded.queue_order, wake_at = excluded.wake_at,
                attempt_run_id = excluded.attempt_run_id, attempt_epoch = excluded.attempt_epoch",
            params![
                goal.id.to_string(), goal.session_id.to_string(), sql_integer(goal.revision)?,
                slot_name(goal.slot), status_name(goal.checkpoint.status),
                integer_option(goal.queue_order)?, integer_option(goal.checkpoint.wake_at)?,
                lease.map(|lease| lease.run_id.to_string()),
                integer_option(lease.map(|lease| lease.epoch))?,
            ],
        )?;
        self.connection.execute(
            "INSERT INTO goal_revisions(goal_id, revision, event_sequence, record) VALUES (?1, ?2, ?3, ?4)",
            params![goal.id.to_string(), sql_integer(goal.revision)?, sql_integer(sequence)?, json(&version)?],
        )?;
        self.wrote_goal = true;
        Ok(goal)
    }

    fn update_attempt(&mut self, before: Option<GoalAttempt>, goal: &GoalRecord) -> Result<()> {
        match (before, goal.checkpoint.attempt) {
            (None, Some(next)) => self.claim(next, goal),
            (Some(old), None) => self.settle(old, goal),
            (before, after) if before == after => Ok(()),
            _ => Err(StoreError::Invalid(
                "an outstanding attempt cannot be replaced".into(),
            )),
        }
    }

    fn claim(&mut self, attempt: GoalAttempt, goal: &GoalRecord) -> Result<()> {
        let run = run(self.connection, attempt.lease.run_id)?;
        let Some(fresh) = self
            .unclaimed
            .iter()
            .position(|lease| *lease == attempt.lease)
        else {
            return Err(StoreError::Conflict(
                "goal claim requires a freshly acquired run lease".into(),
            ));
        };
        if run.session_id != goal.session_id
            || run.lease() != attempt.lease
            || run.state != RunState::Running
            || goal.checkpoint.status != GoalStatusKind::Running
        {
            return Err(StoreError::Conflict(
                "run is not executing this goal's attempt".into(),
            ));
        }
        self.connection.execute(
            "INSERT INTO goal_attempts(goal_id, session_id, run_id, epoch, item, started_revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                goal.id.to_string(),
                goal.session_id.to_string(),
                run.id.to_string(),
                sql_integer(run.epoch)?,
                sql_integer(attempt.item)?,
                sql_integer(goal.revision)?,
            ],
        )?;
        self.unclaimed.swap_remove(fresh);
        Ok(())
    }

    fn settle(&mut self, attempt: GoalAttempt, goal: &GoalRecord) -> Result<()> {
        let current = run(self.connection, attempt.lease.run_id)?;
        if current.session_id != goal.session_id || current.epoch < attempt.lease.epoch {
            return Err(StoreError::Corrupt(
                "goal attempt refers to an unrelated run".into(),
            ));
        }
        if current.epoch == attempt.lease.epoch
            && matches!(current.state, RunState::Running | RunState::Waiting)
        {
            return Err(StoreError::Conflict(
                "goal attempt is still executing".into(),
            ));
        }
        let changed = self.connection.execute(
            "UPDATE goal_attempts SET settled_revision = ?1
             WHERE goal_id = ?2 AND run_id = ?3 AND epoch = ?4 AND item = ?5 AND settled_revision IS NULL",
            params![
                sql_integer(goal.revision)?, goal.id.to_string(), attempt.lease.run_id.to_string(),
                sql_integer(attempt.lease.epoch)?, sql_integer(attempt.item)?,
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::Corrupt(
                "outstanding goal attempt is missing".into(),
            ));
        }
        Ok(())
    }
}

fn validate_checkpoint(slot: GoalSlot, checkpoint: &GoalCheckpoint) -> Result<()> {
    let live = checkpoint.attempt.is_some();
    if (slot == GoalSlot::History) != (checkpoint.status.is_terminal() && !live)
        || live && slot != GoalSlot::Active
        || checkpoint
            .attempt
            .is_some_and(|attempt| attempt.item == 0 || attempt.lease.epoch == 0)
        || checkpoint.wake_at.is_some()
            && (slot != GoalSlot::Active
                || live
                || !matches!(
                    checkpoint.status,
                    GoalStatusKind::Running | GoalStatusKind::Waiting
                ))
        || slot == GoalSlot::Active
            && checkpoint.status == GoalStatusKind::Running
            && !live
            && checkpoint.wake_at.is_none()
    {
        return Err(StoreError::Invalid(
            "goal status, slot, attempt, and wake time disagree".into(),
        ));
    }
    Ok(())
}

fn require_slot(c: &Connection, session_id: SessionId, id: GoalId, slot: GoalSlot) -> Result<()> {
    if slot == GoalSlot::Active {
        if let Some(goal) = active_goal(c, session_id)? {
            if goal.id != id {
                return Err(StoreError::Conflict(
                    "session already has an active goal".into(),
                ));
            }
        } else if input_queue::workspace::waiting(c, session(c, session_id)?.active_branch)? {
            return Err(StoreError::Conflict(
                "Finish or edit the messages waiting for the working directory before starting a goal.".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn require_settled_attempt(c: &Connection, session_id: SessionId) -> Result<()> {
    if !schema_available(c)? {
        return Ok(());
    }
    let pending = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_heads
         WHERE session_id = ?1 AND slot = 'active' AND attempt_run_id IS NOT NULL)",
        [session_id.to_string()],
        |row| row.get::<_, bool>(0),
    )?;
    if pending {
        return Err(StoreError::Busy(
            "the previous goal attempt must settle first".into(),
        ));
    }
    Ok(())
}

fn started_on_branch(c: &Connection, goal: GoalId, branch: BranchId) -> Result<bool> {
    if !schema_available(c)? {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_attempts a JOIN runs r ON r.id = a.run_id
         WHERE a.goal_id = ?1 AND r.branch_id = ?2)",
        params![goal.to_string(), branch.to_string()],
        |row| row.get(0),
    )?)
}

pub(super) fn require_continuation(
    c: &Connection,
    id: GoalId,
    session: SessionId,
    branch: BranchId,
) -> Result<()> {
    if active_goal(c, session)?.is_none_or(|goal| goal.id != id)
        || !started_on_branch(c, id, branch)?
    {
        return Err(StoreError::Conflict(
            "goal continuation requires its prior native turn on this branch".into(),
        ));
    }
    Ok(())
}

fn check_revision(actual: Revision, expected: Revision) -> Result<()> {
    if actual != expected {
        return Err(StoreError::Conflict(format!(
            "expected goal revision {expected}, received {actual}"
        )));
    }
    Ok(())
}

fn verify_blob(blobs: &BlobStore, reference: &BlobRef, media_type: &str) -> Result<()> {
    if reference.media_type != media_type || reference.byte_length == 0 {
        return Err(StoreError::Invalid("invalid goal blob reference".into()));
    }
    blobs.open_reader(reference)?;
    Ok(())
}

fn integer_option(value: Option<u64>) -> Result<Option<i64>> {
    value.map(sql_integer).transpose()
}

fn goal_receipt(c: &Connection, id: CommandId, hash: &str) -> Result<Option<GoalOperationOutcome>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let row: Option<(String, u64, u64)> = c.query_row(
        "SELECT request_hash, first_event, last_event FROM goal_operation_receipts WHERE id = ?1",
        [id.to_string()],
        |row| Ok((row.get(0)?, read_u64(row, 1)?, read_u64(row, 2)?)),
    ).optional()?;
    row.map(|(saved, first_event, last_event)| {
        if saved != hash {
            return Err(StoreError::Conflict(
                "goal command ID was already used with another request".into(),
            ));
        }
        Ok(GoalOperationOutcome {
            command_id: id,
            first_event,
            last_event,
        })
    })
    .transpose()
}

fn schema_available(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::GOAL_SCHEMA_VERSION)
}

pub(super) fn available(c: &Connection) -> Result<bool> {
    schema_available(c)
}

/// Deletion cancels goals through the runtime controller first, because only
/// the controller can write the cancelled goal state.
pub(super) fn require_no_unfinished_goals(c: &Connection, session_id: SessionId) -> Result<()> {
    if !schema_available(c)? {
        return Ok(());
    }
    let (attempt, unfinished) = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_heads WHERE session_id = ?1 AND attempt_run_id IS NOT NULL),
                EXISTS(SELECT 1 FROM goal_heads WHERE session_id = ?1 AND slot != 'history')",
        [session_id.to_string()],
        |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
    )?;
    if attempt {
        return Err(StoreError::Busy(
            "This chat's goal turn is still finishing. Try again in a moment.".into(),
        ));
    }
    if unfinished {
        return Err(StoreError::Conflict(
            "Cancel this chat's goals before deleting it.".into(),
        ));
    }
    Ok(())
}

pub(super) fn parent_goal(c: &Connection, id: GoalId) -> Result<GoalRecord> {
    get_goal(c, id)
}

/// Whether the goal that lent this run to a mail answer was cancelled.
pub(super) fn cancelled_run(c: &Connection, run: &Run) -> Result<bool> {
    let Some(owner) = supersede::goal_run(c, run.id)? else {
        return Ok(false);
    };
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_heads WHERE id = ?1 AND session_id = ?2
         AND status = 'cancelled' AND slot = 'history' AND attempt_run_id IS NULL)",
        params![owner, run.session_id.to_string()],
        |row| row.get(0),
    )?)
}

pub(super) fn goal_for_executor(
    c: &Connection,
    id: SessionId,
    lease: RunLease,
) -> Result<Option<GoalId>> {
    Ok(active_goal(c, id)?
        .filter(|goal| {
            goal.checkpoint
                .attempt
                .is_some_and(|attempt| attempt.lease == lease)
        })
        .map(|goal| goal.id))
}

pub(super) fn blocks_coordination(c: &Connection, id: SessionId) -> Result<bool> {
    Ok(active_goal(c, id)?.is_some_and(|goal| {
        matches!(
            goal.checkpoint.status,
            GoalStatusKind::Paused | GoalStatusKind::Cancelled
        )
    }))
}

pub(super) fn active(c: &Connection, id: SessionId) -> Result<Option<GoalRecord>> {
    active_goal(c, id)
}

/// A successor behind an existing goal must never end that goal's attempt.
pub(super) fn waiting_for_chat(c: &Connection, session: SessionId) -> Result<Option<GoalId>> {
    if let Some(next) = next_queued_goal(c, session)?
        && active_goal(c, session)?.is_none()
    {
        return Ok(Some(next.id));
    }
    Ok(None)
}

/// Check the immutable creation record so editing the objective does
/// not lose or confer permission to finish the current chat.
pub(super) fn should_yield(c: &Connection, run: &Run) -> Result<bool> {
    let Some(next) = waiting_for_chat(c, run.session_id)? else {
        return Ok(false);
    };
    Ok(queries::goal_revision(c, next, 1)?.handoff_from == Some(run.id))
}

pub(super) fn active_id(c: &Connection, id: SessionId) -> Result<Option<GoalId>> {
    Ok(active_goal(c, id)?.map(|goal| goal.id))
}

fn slot_name(slot: GoalSlot) -> &'static str {
    match slot {
        GoalSlot::Active => "active",
        GoalSlot::Queued => "queued",
        GoalSlot::History => "history",
    }
}

fn status_name(status: GoalStatusKind) -> &'static str {
    match status {
        GoalStatusKind::Running => "running",
        GoalStatusKind::Waiting => "waiting",
        GoalStatusKind::Paused => "paused",
        GoalStatusKind::Blocked => "blocked",
        GoalStatusKind::Complete => "complete",
        GoalStatusKind::Cancelled => "cancelled",
    }
}
