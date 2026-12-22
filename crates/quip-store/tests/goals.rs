use quip_store::{
    BlobStore, CommandDisposition, GOAL_EVENT_MEDIA_TYPE, GOAL_STATE_MEDIA_TYPE,
    GoalOperationExecution, GoalTransaction, MAX_RECORD_BYTES, Result, Store, StoreError,
};
use quip_types::*;
use std::{
    fs::Permissions,
    io::{Seek, SeekFrom},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
};

struct Fixture {
    _directory: tempfile::TempDir,
    path: PathBuf,
    blobs: BlobStore,
    store: Store,
    session: SessionId,
    branch: BranchId,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let path = directory.path().join("journal.sqlite3");
        let blobs = BlobStore::open(directory.path().join("blobs")).unwrap();
        let mut store = Store::open(&path).unwrap();
        let session = SessionId::new();
        let branch = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session,
                    branch_id: branch,
                    parent_id: None,
                    cwd: "/tmp".into(),
                    name: "Goal fixture".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        Self {
            _directory: directory,
            path,
            blobs,
            store,
            session,
            branch,
        }
    }

    fn operation(
        &mut self,
        now: TimestampMs,
        action: impl FnOnce(&mut GoalTransaction<'_>) -> Result<()>,
    ) -> Result<GoalOperationExecution> {
        self.store
            .execute_goal_operation(&self.blobs, CommandId::new(), &"fixture", now, action)
    }

    fn reopen(&mut self) {
        self.store = Store::open(&self.path).unwrap();
    }

    fn create_goal(&mut self, slot: GoalSlot, now: TimestampMs) -> GoalRecord {
        let id = GoalId::new();
        let session = self.session;
        let wake_at = (slot == GoalSlot::Active).then_some(now);
        let state = checkpoint(&self.blobs, 1, GoalStatusKind::Running, wake_at, None);
        self.operation(now, |tx| {
            tx.create_goal(id, session, slot, state)?;
            Ok(())
        })
        .unwrap();
        self.store.get_goal(id).unwrap()
    }

    fn claim(&mut self, goal: GoalRecord, now: TimestampMs) -> GoalAttempt {
        let (request, lease) = begin(self.session, self.branch);
        let attempt = GoalAttempt { item: 1, lease };
        let claimed = checkpoint(
            &self.blobs,
            goal.checkpoint.controller_revision + 1,
            GoalStatusKind::Running,
            None,
            Some(attempt),
        );
        let detail = detail(&self.blobs, "claim");
        self.operation(now, |tx| {
            assert_eq!(
                tx.execute_command(&request)?.disposition,
                CommandDisposition::Applied
            );
            tx.checkpoint_goal(goal.id, goal.revision, claimed, detail)?;
            Ok(())
        })
        .unwrap();
        attempt
    }
}

fn blob(blobs: &BlobStore, bytes: &[u8], media_type: &str) -> BlobRef {
    blobs.put(bytes, media_type, bytes.len() as u64).unwrap()
}

fn detail(blobs: &BlobStore, label: &str) -> BlobRef {
    blob(
        blobs,
        &serde_json::to_vec(label).unwrap(),
        GOAL_EVENT_MEDIA_TYPE,
    )
}

fn checkpoint(
    blobs: &BlobStore,
    revision: Revision,
    status: GoalStatusKind,
    wake_at: Option<TimestampMs>,
    attempt: Option<GoalAttempt>,
) -> GoalCheckpoint {
    let serialized = serde_json::to_vec(&(revision, status, wake_at, attempt)).unwrap();
    GoalCheckpoint {
        controller_revision: revision,
        status,
        wake_at,
        attempt,
        state: blob(blobs, &serialized, GOAL_STATE_MEDIA_TYPE),
    }
}

fn begin(session: SessionId, branch: BranchId) -> (CommandRequest, RunLease) {
    let id = RunId::new();
    let request = CommandRequest::new(Command::BeginTurn {
        id,
        session_id: session,
        branch_id: branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Continue the goal"),
        from_queue: None,
        supersede: None,
    });
    (
        request,
        RunLease {
            run_id: id,
            epoch: 1,
        },
    )
}

#[test]
fn activity_shows_one_row_for_an_active_goal_and_its_running_attempt() {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 17);
    fixture.create_goal(GoalSlot::Queued, 18);
    let rows = fixture.store.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, fixture.session);
    assert_eq!(rows[0].state, "Goal");
    assert_eq!(rows[0].started_at, Some(17));
    let attempt = fixture.claim(goal, 19);
    let rows = fixture.store.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].run_id, Some(attempt.lease.run_id));
    assert_eq!(rows[0].started_at, Some(19));
}

#[test]
fn goal_receipts_replay_without_reexecuting_and_large_state_stays_out_of_events() {
    let mut fixture = Fixture::new();
    let goal = GoalId::new();
    let request = CommandId::new();
    let intent = (goal, fixture.session, "objective");
    let mut state = checkpoint(&fixture.blobs, 1, GoalStatusKind::Running, Some(1), None);
    let bytes = serde_json::to_vec(&"a".repeat(MAX_RECORD_BYTES + 100)).unwrap();
    state.state = blob(&fixture.blobs, &bytes, GOAL_STATE_MEDIA_TYPE);
    let first = fixture
        .store
        .execute_goal_operation(&fixture.blobs, request, &intent, 1, |tx| {
            tx.create_goal(goal, fixture.session, GoalSlot::Active, state.clone())?;
            Ok(())
        })
        .unwrap();
    assert_eq!(first.disposition, CommandDisposition::Applied);
    assert_eq!(first.outcome.first_event, first.outcome.last_event);

    fixture.reopen();
    let replay = fixture
        .store
        .execute_goal_operation(&fixture.blobs, request, &intent, 2, |_| {
            panic!("a replay must not call back or reacquire a run")
        })
        .unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert!(matches!(
        fixture
            .store
            .replay_goal_operation(request, &(goal, fixture.session, "changed")),
        Err(StoreError::Conflict(_))
    ));
    let events = fixture
        .store
        .read_events(first.outcome.first_event - 1, 10)
        .unwrap();
    assert_eq!(events.len(), 1);
    let Event::GoalChanged(version) = &events[0].event else {
        panic!("expected a goal checkpoint")
    };
    assert_eq!(version.goal.checkpoint, state);
    assert_eq!(version.kind, GoalRevisionKind::Created);
    assert!(serde_json::to_vec(&events[0]).unwrap().len() < 2_048);
    assert_eq!(
        fixture
            .blobs
            .open_reader(&state.state)
            .unwrap()
            .seek(SeekFrom::End(0))
            .unwrap(),
        bytes.len() as u64
    );
}

#[test]
fn stale_checkpoint_rolls_back_run_receipt_even_when_a_callback_catches_the_error() {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let (start, lease) = begin(fixture.session, fixture.branch);
    let attempted = checkpoint(
        &fixture.blobs,
        2,
        GoalStatusKind::Running,
        None,
        Some(GoalAttempt { lease, item: 1 }),
    );
    let detail = detail(&fixture.blobs, "claim");
    let cursor = fixture.store.last_event_sequence().unwrap();
    let result = fixture.operation(3, |tx| {
        tx.execute_command(&start)?;
        let stale = tx.checkpoint_goal(
            goal.id,
            goal.revision + 1,
            attempted.clone(),
            detail.clone(),
        );
        assert!(matches!(stale, Err(StoreError::Conflict(_))));
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fixture.store.last_event_sequence().unwrap(), cursor);
    assert_eq!(fixture.store.get_goal(goal.id).unwrap(), goal);
    assert!(fixture.store.replay_command(&start).unwrap().is_none());
    assert!(fixture.store.active_run(fixture.session).unwrap().is_none());

    let claimed = fixture
        .operation(3, |tx| {
            tx.execute_command(&start)?;
            tx.checkpoint_goal(goal.id, goal.revision, attempted, detail)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        fixture.store.goal_attempts(None, 16).unwrap()[0].id,
        goal.id
    );
    let events = fixture
        .store
        .read_events(claimed.outcome.first_event - 1, 16)
        .unwrap();
    assert!(matches!(&events[0].event, Event::RunChanged(run) if run.lease() == lease));
    assert!(matches!(
        &events.last().unwrap().event,
        Event::GoalChanged(_)
    ));
}

#[test]
fn a_historical_run_receipt_cannot_authorize_a_goal_claim() {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 1);
    let (start, lease) = begin(fixture.session, fixture.branch);
    fixture.store.execute(&start, 2).unwrap();
    let claimed = checkpoint(
        &fixture.blobs,
        2,
        GoalStatusKind::Running,
        None,
        Some(GoalAttempt { lease, item: 1 }),
    );
    let detail = detail(&fixture.blobs, "stale");
    let result = fixture.operation(3, |tx| {
        assert_eq!(
            tx.execute_command(&start)?.disposition,
            CommandDisposition::Replayed
        );
        tx.checkpoint_goal(goal.id, goal.revision, claimed, detail)?;
        Ok(())
    });
    assert!(matches!(result, Err(StoreError::Conflict(_))));
    assert!(fixture.store.goal_attempts(None, 16).unwrap().is_empty());
}

#[test]
fn a_waiting_goals_timer_is_controlled_by_the_goal_only() {
    let mut f = Fixture::new();
    let goal = f.create_goal(GoalSlot::Active, 2);
    let lease = f.claim(goal.clone(), 3).lease;
    let id = ToolInvocationId::new();
    let timer = AgentWait::Timer { timeout_seconds: 1 };
    for command in [
        Command::PrepareTool {
            lease,
            id,
            call_id: id.to_string(),
            name: "agent_wait".into(),
            arguments: serde_json::json!(timer),
            effect: EffectKind::ReadOnly,
        },
        Command::StartTool { lease, id },
    ] {
        f.store.execute(&CommandRequest::new(command), 4).unwrap();
    }
    assert!(f.store.register_agent_wait(lease, id, &timer, 5).unwrap());
    let waiting = checkpoint(&f.blobs, 3, GoalStatusKind::Waiting, None, None);
    let detail = detail(&f.blobs, "waiting on timer");
    f.operation(6, |tx| {
        tx.execute_command(&CommandRequest::new(Command::SettleTool {
            lease,
            id,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text("Waiting for timer.")],
                is_error: false,
                structured_content: serde_json::Value::Null,
            },
        }))?;
        tx.execute_command(&CommandRequest::new(Command::SetRunState {
            lease,
            state: RunState::Completed,
            reason: None,
        }))?;
        tx.checkpoint_goal(goal.id, 2, waiting, detail)?;
        Ok(())
    })
    .unwrap();
    let view = quip_store::MailView::running(PausedRootMail::Hold);
    assert_eq!(
        f.store.mailbox_summary(f.session, view, 7).unwrap().timer,
        None
    );
    assert!(!f.store.cancel_timer(f.session, id).unwrap());
    assert_eq!(f.store.agent_wait(f.session).unwrap(), Some(timer));
    assert!(
        f.store
            .session_card(f.session)
            .unwrap()
            .background
            .is_empty()
    );
    let rows = f.store.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "Waiting");
    assert_eq!(f.store.send_due_agent_notices(8).unwrap(), Some(1005));
}

#[test]
fn settle_and_backoff_requires_the_attempt_run_to_stop_and_survives_reopen() {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let attempt = fixture.claim(goal.clone(), 3);
    let wake_at = 1_004;
    let waiting = checkpoint(
        &fixture.blobs,
        3,
        GoalStatusKind::Waiting,
        Some(wake_at),
        None,
    );
    let detail = detail(&fixture.blobs, "settlement");
    let result = fixture.operation(4, |tx| {
        tx.checkpoint_goal(goal.id, 2, waiting.clone(), detail.clone())?;
        Ok(())
    });
    assert!(matches!(result, Err(StoreError::Conflict(_))));
    assert_eq!(
        fixture.store.get_goal(goal.id).unwrap().checkpoint.attempt,
        Some(attempt)
    );
    assert_eq!(fixture.store.next_goal_wake().unwrap(), None);

    let settle = CommandRequest::new(Command::SetRunState {
        lease: attempt.lease,
        state: RunState::Completed,
        reason: None,
    });
    fixture
        .operation(4, |tx| {
            tx.execute_command(&settle)?;
            tx.checkpoint_goal(goal.id, 2, waiting.clone(), detail.clone())?;
            Ok(())
        })
        .unwrap();
    fixture.reopen();
    assert_eq!(fixture.store.next_goal_wake().unwrap(), Some(wake_at));
    assert!(fixture.store.goal_attempts(None, 16).unwrap().is_empty());
    assert!(
        fixture
            .store
            .ready_goals(wake_at - 1, None, 16)
            .unwrap()
            .is_empty()
    );
    let ready = fixture.store.ready_goals(wake_at, None, 1).unwrap();
    assert_eq!(ready[0].id, goal.id);
    assert_eq!(ready[0].checkpoint, waiting);
    let after = GoalWakeCursor {
        wake_at,
        id: ready[0].id,
    };
    assert!(
        fixture
            .store
            .ready_goals(wake_at, Some(after), 16)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        fixture.store.goal_revision(goal.id, 3).unwrap().detail,
        Some(detail)
    );
}

#[test]
fn recovery_fences_the_old_epoch_but_preserves_durable_user_pause_and_exact_attempt() {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let attempt = fixture.claim(goal.clone(), 3);
    let paused = checkpoint(
        &fixture.blobs,
        3,
        GoalStatusKind::Paused,
        None,
        Some(attempt),
    );
    let paused_event = detail(&fixture.blobs, "pause");
    let pause = CommandRequest::new(Command::RequestRunPause {
        lease: attempt.lease,
    });
    fixture
        .operation(4, |tx| {
            tx.execute_command(&pause)?;
            tx.checkpoint_goal(goal.id, 2, paused, paused_event)?;
            Ok(())
        })
        .unwrap();

    fixture.reopen();
    let recovered = fixture.store.recover_interrupted(5).unwrap();
    assert_eq!(recovered[0].epoch, attempt.lease.epoch + 1);
    assert_eq!(recovered[0].state, RunState::Paused);
    let early_resume = CommandRequest::new(Command::ResumeRun {
        run_id: attempt.lease.run_id,
        expected_epoch: recovered[0].epoch,
    });
    assert!(matches!(
        fixture.store.execute(&early_resume, 5),
        Err(StoreError::Busy(_))
    ));
    assert_eq!(
        fixture.store.goal_attempts(None, 16).unwrap()[0]
            .checkpoint
            .attempt,
        Some(attempt)
    );
    let paused = checkpoint(&fixture.blobs, 4, GoalStatusKind::Paused, None, None);
    let settled_event = detail(&fixture.blobs, "paused recovery settlement");
    fixture
        .operation(6, |tx| {
            tx.checkpoint_goal(goal.id, 3, paused, settled_event)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        fixture
            .store
            .active_goal(fixture.session)
            .unwrap()
            .unwrap()
            .checkpoint
            .status,
        GoalStatusKind::Paused
    );
    assert!(fixture.store.goal_attempts(None, 16).unwrap().is_empty());
    assert!(
        fixture
            .store
            .ready_goals(30_000, None, 16)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn finishing_releases_the_slot_and_promotes_the_oldest_queued_goal_atomically() {
    let mut fixture = Fixture::new();
    let active = fixture.create_goal(GoalSlot::Active, 2);
    let queued = fixture.create_goal(GoalSlot::Queued, 3);
    let later = fixture.create_goal(GoalSlot::Queued, 4);
    let session = fixture.session;
    let another = GoalId::new();
    let runnable = checkpoint(&fixture.blobs, 1, GoalStatusKind::Running, Some(5), None);
    assert!(matches!(
        fixture.operation(5, |tx| {
            tx.create_goal(another, session, GoalSlot::Active, runnable)?;
            Ok(())
        }),
        Err(StoreError::Conflict(_))
    ));
    let complete = checkpoint(&fixture.blobs, 2, GoalStatusKind::Complete, None, None);
    let complete_event = detail(&fixture.blobs, "complete");
    let blocked = fixture.operation(5, |tx| {
        tx.checkpoint_goal(active.id, 1, complete.clone(), complete_event.clone())?;
        tx.promote_goal(later.id, 1, Some(5))?;
        Ok(())
    });
    assert!(matches!(blocked, Err(StoreError::Conflict(_))));
    assert_eq!(fixture.store.get_goal(active.id).unwrap(), active);

    fixture
        .operation(6, |tx| {
            tx.checkpoint_goal(active.id, 1, complete, complete_event)?;
            tx.promote_goal(queued.id, 1, Some(6))?;
            Ok(())
        })
        .unwrap();
    fixture.reopen();
    assert_eq!(
        fixture.store.get_goal(active.id).unwrap().slot,
        GoalSlot::History
    );
    assert_eq!(
        fixture.store.next_queued_goal(session).unwrap(),
        Some(later)
    );
    let promoted = fixture.store.active_goal(session).unwrap().unwrap();
    assert_eq!(promoted.id, queued.id);
    assert_eq!(promoted.revision, queued.revision + 1);
    assert_eq!(
        promoted.checkpoint.controller_revision,
        queued.checkpoint.controller_revision
    );
    assert_eq!(promoted.checkpoint.state, queued.checkpoint.state);
    assert_eq!(
        fixture.store.active_goals(None, 16).unwrap(),
        vec![promoted]
    );
}

#[test]
fn uncertain_effects_block_completion_and_need_the_exact_reconciliation_receipt() {
    check_reconciliation("fixture_write", serde_json::Value::Null, "lost receipt");
}

#[test]
fn an_older_goal_edit_keeps_manual_reconciliation_before_and_after_settlement() {
    check_reconciliation(
        "edit",
        serde_json::json!({"path":"sample","edits":[{"oldText":"stale","newText":"new"}]}),
        "invalid tool input: edits[0].oldText does not exactly match the original file",
    );
}

fn check_reconciliation(name: &str, arguments: serde_json::Value, reason: &str) {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let attempt = fixture.claim(goal.clone(), 3);
    let tool = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease: attempt.lease,
            id: tool,
            call_id: "fixture".into(),
            name: name.into(),
            arguments,
            effect: if name == "bash" {
                EffectKind::Unknown
            } else {
                EffectKind::Mutating
            },
        },
        Command::StartTool {
            lease: attempt.lease,
            id: tool,
        },
        Command::MarkToolUncertain {
            lease: attempt.lease,
            id: tool,
            reason: reason.into(),
        },
    ] {
        fixture
            .store
            .execute(&CommandRequest::new(command), 4)
            .unwrap();
    }
    fixture.store.recover_interrupted(4).unwrap();
    assert_eq!(
        fixture.store.get_tool(tool).unwrap().state,
        ToolState::OutcomeUnknown
    );
    let complete = checkpoint(&fixture.blobs, 3, GoalStatusKind::Complete, None, None);
    let rejected = detail(&fixture.blobs, "premature completion");
    assert!(matches!(
        fixture.operation(5, |tx| {
            tx.checkpoint_goal(goal.id, 2, complete, rejected)?;
            Ok(())
        }),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        fixture.store.get_goal(goal.id).unwrap().checkpoint.attempt,
        Some(attempt)
    );

    let blocked = checkpoint(&fixture.blobs, 3, GoalStatusKind::Blocked, None, None);
    let block_event = detail(&fixture.blobs, "await reconciliation");
    fixture
        .operation(6, |tx| {
            assert!(tx.session_has_unknown_tool_effects(goal.session_id)?);
            assert!(!tx.has_reconciliation(CommandId::new(), tool)?);
            tx.checkpoint_goal(goal.id, 2, blocked, block_event)?;
            Ok(())
        })
        .unwrap();

    fixture.store.recover_interrupted(6).unwrap();
    assert_eq!(
        fixture.store.get_tool(tool).unwrap().state,
        ToolState::OutcomeUnknown
    );
    let reconciliation = CommandRequest::new(Command::ReconcileTool {
        id: tool,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("Verified the file was changed")],
            is_error: false,
            structured_content: serde_json::Value::Null,
        },
    });
    let resumed = checkpoint(&fixture.blobs, 4, GoalStatusKind::Running, Some(7), None);
    let resumed_event = detail(&fixture.blobs, "confirmed tool effect");
    fixture
        .operation(7, |tx| {
            tx.execute_command(&reconciliation)?;
            assert!(tx.has_reconciliation(reconciliation.id, tool)?);
            assert!(!tx.has_reconciliation(CommandId::new(), tool)?);
            assert!(!tx.session_has_unknown_tool_effects(goal.session_id)?);
            tx.checkpoint_goal(goal.id, 3, resumed, resumed_event)?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn deleting_a_chat_waits_for_its_goal_turn_and_requires_its_goals_cancelled() {
    let mut fixture = Fixture::new();
    let archive = |fixture: &mut Fixture| {
        let session = fixture.store.get_session(fixture.session).unwrap();
        fixture.store.execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: fixture.session,
                expected_revision: session.metadata_revision,
            }),
            10,
        )
    };
    // A deleted chat must not hold a goal the scheduler could wake.
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    assert!(matches!(
        archive(&mut fixture),
        Err(StoreError::Conflict(message)) if message == "Cancel this chat's goals before deleting it."
    ));

    // A goal turn whose run has stopped still holds its attempt until the
    // controller settles it.
    let attempt = fixture.claim(goal, 3);
    let settle = CommandRequest::new(Command::SetRunState {
        lease: attempt.lease,
        state: RunState::Completed,
        reason: None,
    });
    fixture.store.execute(&settle, 4).unwrap();
    assert!(matches!(
        archive(&mut fixture),
        Err(StoreError::Busy(message))
            if message == "This chat's goal turn is still finishing. Try again in a moment."
    ));
    assert!(!fixture.store.get_session(fixture.session).unwrap().archived);
}

/// The daemon deletes a chat that still has goals in one goal operation that
/// cancels them first. The deletion takes its schema step there too, so a
/// build that cannot read deletion events refuses the journal by its version.
#[test]
fn deleting_a_chat_inside_a_goal_operation_takes_the_deletion_schema_step() {
    const DELETION_SCHEMA: u32 = 11;
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let version = |path: &std::path::Path| -> u32 {
        rusqlite::Connection::open(path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    };
    let before = version(&fixture.path);
    assert!(before < DELETION_SCHEMA);
    let cancelled = checkpoint(&fixture.blobs, 2, GoalStatusKind::Cancelled, None, None);
    let detail = detail(&fixture.blobs, "cancel");
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: fixture.session,
        expected_revision: 0,
    });
    fixture
        .operation(3, |tx| {
            tx.checkpoint_goal(goal.id, goal.revision, cancelled, detail)?;
            tx.execute_command(&archive)?;
            Ok(())
        })
        .unwrap();
    assert!(fixture.store.get_session(fixture.session).unwrap().archived);
    assert_eq!(version(&fixture.path), DELETION_SCHEMA);
    let backups: Vec<String> = std::fs::read_dir(fixture.path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".pre-v"))
        .collect();
    assert!(
        backups
            .iter()
            .any(|name| name.starts_with(&format!("journal.sqlite3.pre-v{before}-"))),
        "{backups:?}"
    );
}

/// A goal's paused turn is not replaced by a new user turn: the goal's own
/// controls resume it.
#[test]
fn a_goals_paused_turn_is_not_replaced_by_a_new_turn() {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let attempt = fixture.claim(goal, 3);
    let CommandResult::Run(paused) = fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: attempt.lease,
                state: RunState::Paused,
                reason: Some("user requested pause".into()),
            }),
            4,
        )
        .unwrap()
        .result
    else {
        panic!("expected the paused run");
    };
    let before = fixture.store.last_event_sequence().unwrap();
    let replace = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: fixture.session,
        branch_id: fixture.branch,
        expected_revision: fixture
            .store
            .get_branch(fixture.branch)
            .unwrap()
            .context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Something else"),
        from_queue: None,
        supersede: Some(paused.lease()),
    });
    let refused = fixture.store.execute(&replace, 5);
    assert!(
        matches!(&refused, Err(StoreError::Conflict(message)) if message.contains("a goal's turn")),
        "{refused:?}"
    );
    assert_eq!(fixture.store.last_event_sequence().unwrap(), before);
    assert_eq!(fixture.store.get_run(paused.id).unwrap(), paused);
}

#[test]
fn stale_goal_guidance_neither_spills_into_another_turn_nor_makes_a_backup() {
    let mut fixture = Fixture::new();
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let goal_id = goal.id;
    let attempt = fixture.claim(goal, 3);
    let before = || {
        std::fs::read_dir(fixture.path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|file| file.file_name().to_string_lossy().contains(".pre-v"))
            .count()
    };
    let backups = before();
    let request = |goal_id| {
        CommandRequest::new(Command::QueueGoalInput {
            goal_id,
            session_id: fixture.session,
            branch_id: fixture.branch,
            input: QueuedInput {
                id: NodeId::new(),
                kind: QueuedInputKind::Steering,
                text: "Add a second check".into(),
                expanded: None,
                attachments: Vec::new(),
            },
        })
    };
    assert!(matches!(
        fixture.store.execute(&request(GoalId::new()), 4),
        Err(StoreError::Conflict(_))
    ));
    // Final delivery has committed, but the controller has not settled
    // the goal yet. This guidance cannot reach that attempt.
    fixture.store.advance_input(attempt.lease, true, 5).unwrap();
    assert!(matches!(
        fixture.store.execute(&request(goal_id), 6),
        Err(StoreError::Conflict(_))
    ));
    assert!(
        fixture
            .store
            .queued_inputs(fixture.session, fixture.branch)
            .unwrap()
            .is_empty()
    );
    assert_eq!(before(), backups);
}

/// Enter and a goal going on hold can cross on the wire. The refusal
/// names exactly what the terminal can try even after reconnecting.
#[test]
fn held_turn_rechecks_the_goal_and_branch_then_delivers_once() {
    for status in [GoalStatusKind::Paused, GoalStatusKind::Blocked] {
        let mut fixture = Fixture::new();
        let goal = fixture.create_goal(GoalSlot::Active, 2);
        let held = checkpoint(&fixture.blobs, 2, status, None, None);
        let event = detail(&fixture.blobs, "held");
        fixture
            .operation(3, |tx| {
                tx.checkpoint_goal(goal.id, goal.revision, held, event)?;
                Ok(())
            })
            .unwrap();
        let session_id = fixture.session;
        let branch_id = fixture.branch;
        let queue = |kind| {
            CommandRequest::new(Command::QueueGoalInput {
                session_id,
                branch_id,
                goal_id: goal.id,
                input: QueuedInput {
                    id: NodeId::new(),
                    kind,
                    text: "Check the build".into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            })
        };
        fixture
            .store
            .execute(&queue(QueuedInputKind::FollowUp), 4)
            .unwrap();
        let rejected = queue(QueuedInputKind::Steering);
        let before = fixture.store.last_event_sequence().unwrap();
        let Err(StoreError::GoalOnHold {
            status: held_status,
            stopped_goal: None,
            target,
            context_revision,
        }) = fixture.store.execute(&rejected, 5)
        else {
            panic!("missing held goal")
        };
        assert_eq!(
            target,
            GoalTarget {
                id: goal.id,
                revision: 2
            }
        );
        assert_eq!(held_status, status);
        assert_eq!(context_revision, 0);
        assert!(fixture.store.replay_command(&rejected).unwrap().is_none());
        let Command::QueueGoalInput { input, .. } = rejected.command else {
            unreachable!()
        };
        let start = CommandRequest {
            id: rejected.id,
            step_ms: None,
            command: Command::BeginTurn {
                id: RunId::new(),
                session_id,
                branch_id,
                expected_revision: context_revision,
                user_node_id: input.id,
                message: input.into_message().unwrap(),
                from_queue: None,
                supersede: None,
            },
        };
        for changed in [
            GoalTarget {
                id: GoalId::new(),
                ..target
            },
            GoalTarget {
                revision: 3,
                ..target
            },
        ] {
            assert!(matches!(
                fixture.store.start_held_turn(&start, 6, changed),
                Err(StoreError::Conflict(_))
            ));
        }
        let mut stale = start.clone();
        let Command::BeginTurn {
            expected_revision, ..
        } = &mut stale.command
        else {
            unreachable!()
        };
        *expected_revision += 1;
        assert!(matches!(
            fixture.store.start_held_turn(&stale, 6, target),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(before, fixture.store.last_event_sequence().unwrap());
        let first = fixture.store.start_held_turn(&start, 7, target).unwrap();
        assert_eq!(first.disposition, CommandDisposition::Applied);
        let after = fixture.store.last_event_sequence().unwrap();
        fixture.reopen();
        let replay = fixture.store.start_held_turn(&start, 8, target).unwrap();
        assert_eq!(replay.disposition, CommandDisposition::Replayed);
        assert_eq!(replay.outcome, first.outcome);
        assert!(matches!(
            fixture
                .store
                .start_held_turn(&begin(session_id, branch_id).0, 9, target),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            fixture.store.execute(&queue(QueuedInputKind::Steering), 9),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(fixture.store.last_event_sequence().unwrap(), after);
        assert_eq!(
            fixture.store.get_goal(goal.id).unwrap().checkpoint.status,
            status
        );
        let queued = fixture.store.queued_inputs(session_id, branch_id).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].kind, QueuedInputKind::FollowUp);
    }
}

#[test]
fn replacing_a_blocked_chat_delivers_shared_steering_even_after_the_goal_ends() {
    check_chat_queue(GoalStatusKind::Complete, true);
}

#[test]
fn replacing_a_blocked_chat_deduplicates_a_retyped_held_goal_message() {
    check_chat_queue(GoalStatusKind::Blocked, true);
}

#[test]
fn a_mixed_final_delivery_leaves_the_goal_follow_up_queued() {
    check_chat_queue(GoalStatusKind::Blocked, false);
}

fn check_chat_queue(status: GoalStatusKind, replace_blocked: bool) {
    let mut fixture = Fixture::new();
    let session_id = fixture.session;
    let branch_id = fixture.branch;
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let input = |kind, text: &str| QueuedInput {
        id: NodeId::new(),
        kind,
        text: text.into(),
        expanded: None,
        attachments: Vec::new(),
    };
    let shared = input(QueuedInputKind::Steering, "for the branch");
    let retyped = input(QueuedInputKind::Steering, "next");
    for item in [
        input(QueuedInputKind::FollowUp, "for the goal"),
        shared.clone(),
        retyped.clone(),
    ] {
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::QueueGoalInput {
                    session_id,
                    branch_id,
                    goal_id: goal.id,
                    input: item,
                }),
                3,
            )
            .unwrap();
    }
    let checkpoint = checkpoint(&fixture.blobs, 2, status, None, None);
    let event = detail(&fixture.blobs, "settled");
    fixture
        .operation(3, |tx| {
            tx.checkpoint_goal(goal.id, goal.revision, checkpoint, event)?;
            Ok(())
        })
        .unwrap();
    let (start, lease) = begin(session_id, branch_id);
    fixture.store.execute(&start, 4).unwrap();
    let ordinary = input(QueuedInputKind::FollowUp, "for the chat");
    let ordinary_id = ordinary.id;
    let mut execute = |command| {
        fixture
            .store
            .execute(&CommandRequest::new(command), 5)
            .unwrap()
            .result
    };
    execute(Command::QueueInput {
        session_id,
        branch_id,
        lease,
        input: ordinary,
    });
    let mut expected = vec![shared.id];
    if replace_blocked {
        let CommandResult::Run(blocked) = execute(Command::SetRunState {
            lease,
            state: RunState::Blocked,
            reason: Some("model unavailable".into()),
        }) else {
            unreachable!()
        };
        let prompt = NodeId::new();
        execute(Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision: 1,
            user_node_id: prompt,
            message: Message::text(Role::User, "next"),
            from_queue: None,
            supersede: Some(blocked.lease()),
        });
        if status == GoalStatusKind::Complete {
            // Only a held goal deduplicates retyped plain text.
            expected.push(retyped.id);
        }
        expected.extend([ordinary_id, prompt]);
    } else {
        let delivery = QueueDelivery {
            steering: QueueMode::All,
            follow_up: QueueMode::All,
            max_batch_bytes: u64::MAX,
        };
        assert!(matches!(
            fixture
                .store
                .advance_input_with(lease, quip_store::InputBoundary::Final, delivery, 6)
                .unwrap(),
            quip_store::InputAdvance::Appended
        ));
        expected.extend([retyped.id, ordinary_id]);
    }
    let nodes = fixture.store.read_branch(branch_id, None, 10).unwrap();
    let delivered: Vec<_> = nodes.iter().rev().skip(1).map(|node| node.id).collect();
    assert_eq!(delivered, expected);
    let pending = fixture.store.queued_inputs(session_id, branch_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].goal_id, Some(goal.id));
    assert_eq!(pending[0].preview, "for the goal");
}

#[test]
fn queued_draft_survives_reopen_and_is_taken_only_when_the_edit_commits() {
    check_queued_draft(false);
}

#[test]
fn a_large_queued_draft_survives_reopen_and_is_taken_only_when_the_edit_commits() {
    check_queued_draft(true);
}

fn check_queued_draft(large: bool) {
    let mut fixture = Fixture::new();
    let bind = |f: &mut Fixture| {
        let blobs = BlobStore::open(f._directory.path().join("blobs")).unwrap();
        f.store.set_queue_blobs(std::sync::Arc::new(blobs));
    };
    bind(&mut fixture);
    let session_id = fixture.session;
    let branch_id = fixture.branch;
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let attempt = fixture.claim(goal.clone(), 3);
    let text = if large {
        "λ".repeat(1 << 20)
    } else {
        "Add a chart.".to_owned()
    };
    let body = if large {
        let source = fixture
            .blobs
            .put(text.as_bytes(), "text/plain", MAX_STORED_TEXT_BYTES as u64)
            .unwrap();
        QueuedBody::Stored {
            source: Box::new(source),
            preview: QueuedBody::preview(&text),
        }
    } else {
        text.as_str().into()
    };
    let queued = QueuedInput {
        id: NodeId::new(),
        kind: QueuedInputKind::Steering,
        text: body,
        expanded: None,
        attachments: Vec::new(),
    };
    let enqueue = |input| {
        if large {
            return CommandRequest::new(Command::QueueGoalInput {
                session_id,
                branch_id,
                goal_id: goal.id,
                input,
            });
        }
        CommandRequest::new(Command::QueueInput {
            session_id,
            branch_id,
            lease: attempt.lease,
            input,
        })
    };
    fixture.store.execute(&enqueue(queued.clone()), 4).unwrap();
    let held = checkpoint(&fixture.blobs, 3, GoalStatusKind::Blocked, None, None);
    let event = detail(&fixture.blobs, "blocked");
    fixture
        .operation(5, |tx| {
            tx.execute_command(&CommandRequest::new(Command::SetRunState {
                lease: attempt.lease,
                state: RunState::Blocked,
                reason: Some("output limit".into()),
            }))?;
            tx.checkpoint_goal(goal.id, 2, held.clone(), event)?;
            Ok(())
        })
        .unwrap();
    fixture.reopen();
    bind(&mut fixture);
    let draft = QueuedDraftId {
        goal_id: goal.id,
        input_id: queued.id,
    };
    let mut restored = queued.clone();
    if large {
        restored.text = QueuedBody::Restored { text_base64: text };
    }
    let read = |store: &Store| store.queued_draft(session_id, branch_id, draft).unwrap();
    assert_eq!(read(&fixture.store), Some(restored.clone()));
    fixture.reopen();
    bind(&mut fixture);
    assert_eq!(read(&fixture.store), Some(restored.clone()));
    let prompt = Message::text(Role::User, "Add a progress bar instead.");
    let supersede = Some(fixture.store.get_run(attempt.lease.run_id).unwrap().lease());
    let request = |expected_revision| {
        CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision,
            user_node_id: NodeId::new(),
            message: prompt.clone(),
            from_queue: Some(draft),
            supersede,
        })
    };
    let pending = |store: &Store| store.queued_inputs(session_id, branch_id).unwrap();
    assert!(matches!(
        fixture.store.execute(&request(0), 6),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(pending(&fixture.store)[0].id, Some(queued.id));
    let accepted = request(1);
    let receipt = fixture.store.execute(&accepted, 7).unwrap();
    fixture.reopen();
    bind(&mut fixture);
    assert_eq!(fixture.store.execute(&accepted, 8).unwrap(), receipt);
    assert!(pending(&fixture.store).is_empty());
    assert_eq!(read(&fixture.store), None);
    assert!(fixture.store.execute(&request(1), 8).is_err());
    assert_eq!(fixture.store.get_goal(goal.id).unwrap().checkpoint, held);
    let events = fixture
        .store
        .read_events(receipt.first_event - 1, 100)
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|item| matches!(item.event, Event::InputQueueChanged { .. })
                && item.sequence <= receipt.last_event)
            .count(),
        1
    );
    let CommandResult::Run(run) = receipt.result else {
        panic!("missing run")
    };
    assert!(matches!(
        fixture.store.advance_input(run.lease(), false, 9).unwrap(),
        quip_store::InputAdvance::Empty
    ));
    let history = fixture.store.read_branch(branch_id, None, 100).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].payload, NodePayload::Message(prompt));
}

#[test]
fn retyping_held_goal_steering_after_reopen_delivers_the_prompt_once() {
    let mut fixture = Fixture::new();
    let session_id = fixture.session;
    let branch_id = fixture.branch;
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let attempt = fixture.claim(goal.clone(), 3);
    let text = "Add a chart.";
    let queued = QueuedInput {
        id: NodeId::new(),
        kind: QueuedInputKind::Steering,
        text: text.into(),
        expanded: None,
        attachments: Vec::new(),
    };
    let enqueue = |input| {
        CommandRequest::new(Command::QueueInput {
            session_id,
            branch_id,
            lease: attempt.lease,
            input,
        })
    };
    fixture.store.execute(&enqueue(queued.clone()), 4).unwrap();
    let later = NodeId::new();
    fixture
        .store
        .execute(
            &enqueue(QueuedInput {
                id: later,
                kind: QueuedInputKind::FollowUp,
                ..queued.clone()
            }),
            4,
        )
        .unwrap();
    let held = checkpoint(&fixture.blobs, 3, GoalStatusKind::Blocked, None, None);
    let event = detail(&fixture.blobs, "blocked");
    fixture
        .operation(5, |tx| {
            tx.execute_command(&CommandRequest::new(Command::SetRunState {
                lease: attempt.lease,
                state: RunState::Blocked,
                reason: Some("output limit".into()),
            }))?;
            tx.checkpoint_goal(goal.id, 2, held.clone(), event)?;
            Ok(())
        })
        .unwrap();
    fixture.reopen();
    let prompt = Message::text(Role::User, text);
    let supersede = Some(fixture.store.get_run(attempt.lease.run_id).unwrap().lease());
    let request = |expected_revision| {
        CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision,
            user_node_id: NodeId::new(),
            message: prompt.clone(),
            from_queue: None,
            supersede,
        })
    };
    let pending = |store: &Store| store.queued_inputs(session_id, branch_id).unwrap();
    assert!(matches!(
        fixture.store.execute(&request(0), 6),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(pending(&fixture.store)[0].id, Some(queued.id));
    let accepted = request(1);
    let receipt = fixture.store.execute(&accepted, 7).unwrap();
    fixture.reopen();
    assert_eq!(fixture.store.execute(&accepted, 8).unwrap(), receipt);
    let remaining = pending(&fixture.store);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, Some(later));
    assert_eq!(remaining[0].goal_id, Some(goal.id));
    assert_eq!(fixture.store.get_goal(goal.id).unwrap().checkpoint, held);
    let events = fixture
        .store
        .read_events(receipt.first_event - 1, 100)
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|item| matches!(item.event, Event::InputQueueChanged { .. })
                && item.sequence <= receipt.last_event)
            .count(),
        1
    );
    let CommandResult::Run(run) = receipt.result else {
        panic!("missing run")
    };
    assert!(matches!(
        fixture.store.advance_input(run.lease(), false, 9).unwrap(),
        quip_store::InputAdvance::Empty
    ));
    let history = fixture.store.read_branch(branch_id, None, 100).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].payload, NodePayload::Message(prompt));
}

#[test]
fn retyping_steering_preserves_other_drafts_and_intentional_repeats() {
    let mut fixture = Fixture::new();
    let session_id = fixture.session;
    let branch_id = fixture.branch;
    let goal = fixture.create_goal(GoalSlot::Active, 2);
    let text = "Review chart.png";
    let plain = || QueuedInput {
        id: NodeId::new(),
        kind: QueuedInputKind::Steering,
        text: text.into(),
        expanded: None,
        attachments: Vec::new(),
    };
    let inputs = [
        QueuedInput {
            text: format!("{text} ").into(),
            ..plain()
        },
        QueuedInput {
            expanded: Some("Another instruction".into()),
            ..plain()
        },
        QueuedInput {
            attachments: vec![InputAttachment {
                label: "chart.png".into(),
                source: blob(&fixture.blobs, b"chart", "image/png"),
            }],
            ..plain()
        },
        plain(),
        plain(),
    ];
    for input in &inputs {
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::QueueGoalInput {
                    goal_id: goal.id,
                    session_id,
                    branch_id,
                    input: input.clone(),
                }),
                3,
            )
            .unwrap();
    }
    let held = checkpoint(&fixture.blobs, 2, GoalStatusKind::Paused, None, None);
    let event = detail(&fixture.blobs, "pause");
    fixture
        .operation(4, |tx| {
            tx.checkpoint_goal(goal.id, 1, held, event)?;
            Ok(())
        })
        .unwrap();
    let prompt = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id,
        branch_id,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, text),
        from_queue: None,
        supersede: None,
    });
    // A stale steering fallback cannot take an identical pending
    // message. The subsequent intentional ordinary prompt can.
    let target = GoalTarget {
        id: goal.id,
        revision: 2,
    };
    assert!(matches!(
        fixture.store.start_held_turn(&prompt, 5, target),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        fixture
            .store
            .queued_inputs(session_id, branch_id)
            .unwrap()
            .len(),
        inputs.len()
    );
    let receipt = fixture.store.execute(&prompt, 5).unwrap();
    assert_eq!(fixture.store.execute(&prompt, 6).unwrap(), receipt);
    let pending: Vec<_> = fixture
        .store
        .queued_inputs(session_id, branch_id)
        .unwrap()
        .into_iter()
        .map(|item| item.id.unwrap())
        .collect();
    assert_eq!(
        pending,
        [inputs[0].id, inputs[1].id, inputs[2].id, inputs[4].id]
    );
}

#[test]
fn a_prompt_after_legacy_goal_cancellation_preserves_the_unknown_result() {
    let mut f = Fixture::new();
    let goal = f.create_goal(GoalSlot::Active, 2);
    let lease = f.claim(goal.clone(), 3).lease;
    let id = ToolInvocationId::new();
    let arguments = serde_json::json!({"path":"target","content":"change"});
    let mut group = Message::text(Role::Assistant, "Updating");
    group
        .content
        .push(ContentBlock::tool_call("call", "write", arguments.clone()));
    for command in [
        Command::AppendNode {
            session_id: f.session,
            branch_id: f.branch,
            expected_revision: 1,
            id: NodeId::new(),
            payload: NodePayload::Message(group),
            lease: Some(lease),
            consume_mail: None,
        },
        Command::PrepareTool {
            lease,
            id,
            call_id: "call".into(),
            name: "write".into(),
            arguments,
            effect: EffectKind::Mutating,
        },
        Command::StartTool { lease, id },
        Command::SetRunState {
            lease,
            state: RunState::Cancelled,
            reason: Some("goal cancelled".into()),
        },
    ] {
        f.store.execute(&CommandRequest::new(command), 4).unwrap();
    }
    let state = checkpoint(&f.blobs, 3, GoalStatusKind::Cancelled, None, None);
    let event = detail(&f.blobs, "legacy cancel");
    f.operation(5, |tx| {
        tx.checkpoint_goal(goal.id, 2, state, event)?;
        Ok(())
    })
    .unwrap();
    f.reopen();
    assert!(f.store.session_has_unknown_tool_effects(f.session).unwrap());
    let (mut prompt, _) = begin(f.session, f.branch);
    assert!(matches!(
        f.store.execute(&prompt, 6),
        Err(StoreError::Conflict(_))
    ));
    assert!(f.store.session_has_unknown_tool_effects(f.session).unwrap());
    if let Command::BeginTurn {
        expected_revision, ..
    } = &mut prompt.command
    {
        *expected_revision = f.store.get_branch(f.branch).unwrap().context_revision;
    }
    let receipt = f.store.execute(&prompt, 7).unwrap();
    assert_eq!(receipt, f.store.execute(&prompt, 8).unwrap());
    let call = f.store.get_tool(id).unwrap();
    assert!(call.result_node_id.is_some());
    assert_eq!(
        call.outcome.unwrap().structured_content["outcome_unknown"],
        true
    );
    assert_eq!(f.store.get_goal(goal.id).unwrap().slot, GoalSlot::History);
    assert_eq!(
        f.store.get_run(lease.run_id).unwrap().state,
        RunState::Cancelled
    );
}

#[test]
fn an_older_goal_timeout_stays_with_the_goal_controller() {
    check_reconciliation(
        "bash",
        serde_json::json!({"command":"echo sample","timeout":300}),
        "invalid tool input: timeout must be positive and at most 120 seconds",
    );
}

/// The ordinary chat has a completed edit and a shell refusal in the same
/// response. The blocked goal remains parked while the user continues.
#[test]
fn a_receipted_shell_timeout_recovers_once_for_resume_or_a_fresh_prompt() {
    for resume in [true, false] {
        let mut f = Fixture::new();
        let goal = f.create_goal(GoalSlot::Active, 2);
        let held = checkpoint(&f.blobs, 2, GoalStatusKind::Blocked, None, None);
        let event = detail(&f.blobs, "waiting");
        f.operation(3, |tx| {
            tx.checkpoint_goal(goal.id, goal.revision, held, event)?;
            Ok(())
        })
        .unwrap();
        let parked = f.store.active_goal(f.session).unwrap();
        let (request, lease) = begin(f.session, f.branch);
        f.store.execute(&request, 4).unwrap();
        let edit = ToolInvocationId::new();
        let shell = ToolInvocationId::new();
        let change = serde_json::json!({"path":"file","oldText":"old","newText":"new"});
        let args = serde_json::json!({"command":"echo sample","timeout":300.5});
        let mut group = Message::text(Role::Assistant, "Checking.");
        group
            .content
            .push(ContentBlock::tool_call("one", "edit", change.clone()));
        group
            .content
            .push(ContentBlock::tool_call("two", "bash", args.clone()));
        for command in [
            Command::AppendNode {
                session_id: f.session,
                branch_id: f.branch,
                expected_revision: 1,
                id: NodeId::new(),
                payload: NodePayload::Message(group),
                lease: Some(lease),
                consume_mail: None,
            },
            Command::PrepareTool {
                lease,
                id: edit,
                name: "edit".into(),
                call_id: "one".into(),
                arguments: change,
                effect: EffectKind::Mutating,
            },
            Command::StartTool { lease, id: edit },
            Command::SettleToolAndAppend {
                lease,
                id: edit,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Updated file.")],
                    is_error: false,
                    structured_content: serde_json::json!({"artifact_version":{"content_changed":true}}),
                },
                expected_revision: 2,
                node_id: NodeId::new(),
            },
            Command::PrepareTool {
                lease,
                id: shell,
                name: "bash".into(),
                call_id: "two".into(),
                arguments: args,
                effect: EffectKind::Unknown,
            },
            Command::StartTool { lease, id: shell },
            Command::MarkToolUncertain {
                lease,
                id: shell,
                reason: "invalid tool input: timeout must be positive and at most 120 seconds"
                    .into(),
            },
        ] {
            f.store.execute(&CommandRequest::new(command), 5).unwrap();
        }
        let sibling = f.store.get_tool(edit).unwrap();
        let blocked = f.store.get_run(lease.run_id).unwrap();
        let before = f.store.last_event_sequence().unwrap();
        f.reopen();
        f.store.recover_interrupted(6).unwrap();
        f.reopen();
        f.store.recover_interrupted(7).unwrap();
        assert_eq!(f.store.last_event_sequence().unwrap(), before + 1);
        assert_eq!(f.store.get_run(lease.run_id).unwrap(), blocked);
        assert_eq!(f.store.active_goal(f.session).unwrap(), parked);
        let recovered = f.store.get_tool(shell).unwrap();
        assert_eq!(recovered.state, ToolState::Settled);
        assert!(recovered.process.is_none() && recovered.result_node_id.is_none());
        let outcome = recovered.outcome.unwrap();
        assert!(outcome.is_error);
        assert!(
            matches!(outcome.content.as_slice(), [ContentBlock::Text { text, .. }]
            if text.contains("did not run") && text.contains("120 seconds"))
        );

        if resume {
            let CommandResult::Run(resumed) = f
                .store
                .execute(
                    &CommandRequest::new(Command::ResumeRun {
                        run_id: blocked.id,
                        expected_epoch: blocked.epoch,
                    }),
                    8,
                )
                .unwrap()
                .result
            else {
                panic!("missing resumed run");
            };
            // The executor appends the recovered result without dispatch.
            f.store
                .execute(
                    &CommandRequest::new(Command::SettleToolAndAppend {
                        lease: resumed.lease(),
                        id: shell,
                        outcome: outcome.clone(),
                        expected_revision: 3,
                        node_id: NodeId::new(),
                    }),
                    9,
                )
                .unwrap();
        } else {
            let prompt = CommandRequest::new(Command::BeginTurn {
                from_queue: None,
                id: RunId::new(),
                session_id: f.session,
                branch_id: f.branch,
                expected_revision: 3,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "Continue in chat."),
                supersede: Some(blocked.lease()),
            });
            let receipt = f.store.execute(&prompt, 8).unwrap();
            assert_eq!(f.store.execute(&prompt, 9).unwrap(), receipt);
        }
        let result = f.store.get_tool(shell).unwrap();
        assert!(result.result_node_id.is_some());
        assert_eq!(result.outcome, Some(outcome));
        assert_eq!(f.store.get_tool(edit).unwrap(), sibling);
        assert_eq!(f.store.active_goal(f.session).unwrap(), parked);
        assert_eq!(
            f.store
                .list_run_tools(lease.run_id, None, 10)
                .unwrap()
                .len(),
            2
        );
    }
}
