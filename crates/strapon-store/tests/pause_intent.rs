use rusqlite::Connection;
use serde_json::json;
use strapon_store::{CommandDisposition, Store, StoreError};
use strapon_types::*;

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 10)
        .unwrap()
        .result
}
fn run(result: CommandResult) -> Run {
    let CommandResult::Run(run) = result else {
        panic!("expected run")
    };
    run
}
fn fixture() -> (tempfile::TempDir, Store, Run) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    execute(
        &mut store,
        Command::CreateSession {
            id: session_id,
            branch_id,
            parent_id: None,
            cwd: "/tmp".into(),
            name: "pause".into(),
            environment: None,
        },
    );
    let owned = run(execute(
        &mut store,
        Command::BeginRun {
            id: RunId::new(),
            session_id,
            branch_id,
        },
    ));
    (directory, store, owned)
}
fn prepare(store: &mut Store, run: &Run, start: bool) -> ToolInvocationId {
    let id = ToolInvocationId::new();
    execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id,
            call_id: id.to_string(),
            name: "test".into(),
            arguments: json!({}),
            effect: EffectKind::Mutating,
        },
    );
    if start {
        execute(
            store,
            Command::StartTool {
                lease: run.lease(),
                id,
            },
        );
    }
    id
}
fn outcome() -> ToolOutcome {
    ToolOutcome {
        content: vec![ContentBlock::text("cleanup completed")],
        is_error: false,
        structured_content: json!({"exit_code":0}),
    }
}

#[test]
fn pause_keeps_cleanup_authority_and_wins_the_completion_race() {
    let (_directory, mut store, owned) = fixture();
    let tool = prepare(&mut store, &owned, true);
    let prepared = prepare(&mut store, &owned, false);
    let request = CommandRequest::new(Command::RequestRunPause {
        lease: owned.lease(),
    });
    let accepted = store.execute_with_disposition(&request, 11).unwrap();
    assert_eq!(accepted.disposition, CommandDisposition::Applied);
    let pausing = run(accepted.outcome.result.clone());
    assert!(pausing.pause_requested);
    assert_eq!(pausing.epoch, owned.epoch);
    assert_eq!(pausing.state, RunState::Running);
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::StartTool {
                lease: owned.lease(),
                id: prepared
            }),
            12
        ),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::PrepareTool {
                lease: owned.lease(),
                id: ToolInvocationId::new(),
                call_id: "new".into(),
                name: "new".into(),
                arguments: json!({}),
                effect: EffectKind::ReadOnly,
            }),
            12
        ),
        Err(StoreError::Conflict(_))
    ));
    execute(
        &mut store,
        Command::AppendNode {
            session_id: owned.session_id,
            branch_id: owned.branch_id,
            expected_revision: 0,
            id: NodeId::new(),
            payload: NodePayload::InterruptedAssistant {
                run_id: owned.id,
                content: vec![ContentBlock::text("partial")],
                model: None,
                usage: None,
                reason: "user requested pause".into(),
                partial_response: json!({}),
            },
            lease: Some(owned.lease()),
            consume_mail: None,
        },
    );
    execute(
        &mut store,
        Command::SettleToolAndAppend {
            lease: owned.lease(),
            id: tool,
            outcome: outcome(),
            expected_revision: 1,
            node_id: NodeId::new(),
        },
    );
    let paused = run(execute(
        &mut store,
        Command::SetRunState {
            lease: owned.lease(),
            state: RunState::Completed,
            reason: None,
        },
    ));
    assert_eq!(paused.state, RunState::Paused);
    assert!(paused.pause_requested);
    assert!(paused.epoch > owned.epoch);
    assert_eq!(paused.reason.as_deref(), Some("user requested pause"));
    assert_eq!(store.get_tool(prepared).unwrap().state, ToolState::Prepared);
    let resumed = run(execute(
        &mut store,
        Command::ResumeRun {
            run_id: owned.id,
            expected_epoch: paused.epoch,
        },
    ));
    assert!(!resumed.pause_requested);
    assert_eq!(resumed.state, RunState::Running);
    let sequence = store.last_event_sequence().unwrap();
    let replay = store.execute_with_disposition(&request, 99).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, accepted.outcome);
    assert_eq!(
        store.replay_command(&request).unwrap(),
        Some(accepted.outcome)
    );
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    assert_eq!(store.get_run(owned.id).unwrap(), resumed);
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::RequestRunPause {
                lease: owned.lease()
            }),
            100
        ),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn durable_pause_survives_recovery_with_unknown_effects() {
    let (directory, mut store, owned) = fixture();
    let started = prepare(&mut store, &owned, true);
    let prepared = prepare(&mut store, &owned, false);
    execute(
        &mut store,
        Command::RequestRunPause {
            lease: owned.lease(),
        },
    );
    drop(store);
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let recovered = store.recover_interrupted(20).unwrap();
    assert_eq!(recovered.len(), 1);
    let paused = &recovered[0];
    assert_eq!(paused.state, RunState::Paused);
    assert!(paused.pause_requested);
    assert!(paused.epoch > owned.epoch);
    assert_eq!(paused.reason.as_deref(), Some("tool_outcome_unknown"));
    assert_eq!(
        store.get_tool(started).unwrap().state,
        ToolState::OutcomeUnknown
    );
    assert_eq!(store.get_tool(prepared).unwrap().state, ToolState::Prepared);
    assert!(store.recover_interrupted(21).unwrap().is_empty());
    let resume = CommandRequest::new(Command::ResumeRun {
        run_id: owned.id,
        expected_epoch: paused.epoch,
    });
    assert!(matches!(
        store.execute(&resume, 22),
        Err(StoreError::Conflict(_))
    ));
    assert!(store.replay_command(&resume).unwrap().is_none());
    execute(
        &mut store,
        Command::ReconcileTool {
            id: started,
            outcome: outcome(),
        },
    );
    let resumed = run(store.execute(&resume, 23).unwrap().result);
    assert_eq!(resumed.state, RunState::Running);
    assert!(!resumed.pause_requested);
}

#[test]
fn waiting_pause_survives_recovery_and_old_records_default_to_no_request() {
    let (directory, mut store, owned) = fixture();
    let old_record = serde_json::to_value(&owned).unwrap();
    assert!(old_record.get("pause_requested").is_none());
    assert!(
        !serde_json::from_value::<Run>(old_record)
            .unwrap()
            .pause_requested
    );
    execute(
        &mut store,
        Command::SetRunState {
            lease: owned.lease(),
            state: RunState::Waiting,
            reason: None,
        },
    );
    let pending = run(execute(
        &mut store,
        Command::RequestRunPause {
            lease: owned.lease(),
        },
    ));
    assert_eq!(pending.state, RunState::Waiting);
    assert_eq!(pending.epoch, owned.epoch);
    drop(store);
    let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
    let recovered = store.recover_interrupted(20).unwrap();
    assert_eq!(recovered[0].state, RunState::Paused);
    assert_eq!(recovered[0].reason.as_deref(), Some("user requested pause"));
    let resumed = run(execute(
        &mut store,
        Command::ResumeRun {
            run_id: owned.id,
            expected_epoch: recovered[0].epoch,
        },
    ));
    let completed = run(execute(
        &mut store,
        Command::SetRunState {
            lease: resumed.lease(),
            state: RunState::Completed,
            reason: None,
        },
    ));
    assert_eq!(completed.state, RunState::Completed);
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::RequestRunPause {
                lease: completed.lease()
            }),
            21
        ),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn pause_receipt_failure_rolls_back_intent_and_can_retry_same_command() {
    let (directory, mut store, owned) = fixture();
    let db = Connection::open(directory.path().join("journal.sqlite3")).unwrap();
    let request = CommandRequest::new(Command::RequestRunPause {
        lease: owned.lease(),
    });
    db.execute_batch(&format!("CREATE TRIGGER reject_pause BEFORE INSERT ON commands WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;", request.id)).unwrap();
    let sequence = store.last_event_sequence().unwrap();
    assert!(store.execute(&request, 11).is_err());
    assert_eq!(store.get_run(owned.id).unwrap(), owned);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    assert!(store.replay_command(&request).unwrap().is_none());
    db.execute_batch("DROP TRIGGER reject_pause").unwrap();
    assert!(run(store.execute(&request, 12).unwrap().result).pause_requested);
}

#[test]
fn pause_rejects_first_process_binding_but_allows_recording_cleanup() {
    let (_directory, mut store, owned) = fixture();
    let bound = prepare(&mut store, &owned, true);
    let unbound = prepare(&mut store, &owned, true);
    let identity = ProcessIdentity {
        pid: 1234,
        start_identity: "start".into(),
        boot_identity: "boot".into(),
        process_group: Some(1234),
    };
    execute(
        &mut store,
        Command::BindToolProcess {
            lease: owned.lease(),
            id: bound,
            process: identity.clone(),
        },
    );
    execute(
        &mut store,
        Command::SetRunState {
            lease: owned.lease(),
            state: RunState::Waiting,
            reason: None,
        },
    );
    execute(
        &mut store,
        Command::RequestRunPause {
            lease: owned.lease(),
        },
    );
    let before = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::BindToolProcess {
                lease: owned.lease(),
                id: unbound,
                process: identity.clone(),
            }),
            11
        ),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), before);
    assert!(store.get_tool(unbound).unwrap().process.is_none());
    execute(
        &mut store,
        Command::BindToolProcess {
            lease: owned.lease(),
            id: bound,
            process: identity.clone(),
        },
    );
    assert_eq!(store.get_tool(bound).unwrap().process, Some(identity));
    execute(
        &mut store,
        Command::AppendNode {
            session_id: owned.session_id,
            branch_id: owned.branch_id,
            expected_revision: 0,
            id: NodeId::new(),
            payload: NodePayload::InterruptedAssistant {
                run_id: owned.id,
                content: vec![ContentBlock::text("cleanup diagnostic")],
                model: None,
                usage: None,
                reason: "pause".into(),
                partial_response: json!({}),
            },
            lease: Some(owned.lease()),
            consume_mail: None,
        },
    );
    execute(
        &mut store,
        Command::SettleTool {
            lease: owned.lease(),
            id: bound,
            outcome: outcome(),
        },
    );
    execute(
        &mut store,
        Command::SettleTool {
            lease: owned.lease(),
            id: unbound,
            outcome: outcome(),
        },
    );
    assert_eq!(store.get_tool(bound).unwrap().state, ToolState::Settled);
    assert_eq!(store.get_tool(unbound).unwrap().state, ToolState::Settled);
}
