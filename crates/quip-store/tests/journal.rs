use quip_store::{
    CommandDisposition, MAX_PAGE_BYTES, MAX_RECORD_BYTES, SCHEMA_VERSION, Store, StoreError,
};
use quip_test_support::journal::TriggerFault;
use quip_types::*;
use rusqlite::Connection;
use serde_json::json;
use std::sync::{Arc, Barrier};

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1000)
        .unwrap()
        .result
}

fn create(store: &mut Store, parent: Option<SessionId>, name: &str) -> Session {
    match execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: parent,
            cwd: "/synthetic/project with spaces/🦀".into(),
            name: name.into(),
            environment: Some(EnvironmentId::new()),
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn append(
    store: &mut Store,
    session: &Session,
    branch: BranchId,
    text: &str,
    lease: Option<RunLease>,
) -> ConversationNode {
    let revision = store.get_branch(branch).unwrap().context_revision;
    match execute(
        store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: branch,
            expected_revision: revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, text)),
            lease,
            consume_mail: None,
        },
    ) {
        CommandResult::Node { node, .. } => node,
        other => panic!("unexpected {other:?}"),
    }
}

fn begin(store: &mut Store, session: &Session) -> Run {
    match execute(
        store,
        Command::BeginRun {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
        },
    ) {
        CommandResult::Run(run) => run,
        other => panic!("unexpected {other:?}"),
    }
}

fn state(store: &mut Store, run: &Run, state: RunState) -> Run {
    match execute(
        store,
        Command::SetRunState {
            lease: run.lease(),
            state,
            reason: Some("test transition".into()),
        },
    ) {
        CommandResult::Run(run) => run,
        other => panic!("unexpected {other:?}"),
    }
}

fn prepare(store: &mut Store, run: &Run, name: &str) -> ToolInvocation {
    match execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id: ToolInvocationId::new(),
            call_id: name.into(),
            name: "bash".into(),
            arguments: json!({"command":"synthetic, never executed"}),
            effect: EffectKind::Mutating,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("unexpected {other:?}"),
    }
}

fn mail(from: SessionId, to: SessionId, text: &str) -> AgentMail {
    AgentMail {
        id: MailId::new(),
        from,
        to,
        reply_to: None,
        kind: MailKind::Question,
        body: text.into(),
        attachments: Vec::new(),
    }
}

fn outcome(text: &str) -> ToolOutcome {
    ToolOutcome {
        structured_content: serde_json::Value::Null,
        content: vec![ContentBlock::text(text)],
        is_error: false,
    }
}

#[test]
fn receipts_precede_cas_and_reject_command_id_reuse() {
    let mut store = Store::in_memory().unwrap();
    let request = CommandRequest::new(Command::CreateSession {
        id: SessionId::new(),
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: "/project".into(),
        name: "original".into(),
        environment: None,
        tools: None,
    });
    let initial = store.execute(&request, 1).unwrap();
    let session = match &initial.result {
        CommandResult::Session(session) => session.clone(),
        _ => unreachable!(),
    };
    execute(
        &mut store,
        Command::RenameSession {
            session_id: session.id,
            expected_revision: 0,
            name: "renamed".into(),
        },
    );
    let sequence = store.last_event_sequence().unwrap();
    assert_eq!(store.execute(&request, 9999).unwrap(), initial);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    assert_eq!(store.get_session(session.id).unwrap().name, "renamed");
    assert_eq!(
        store
            .get_branch(session.active_branch)
            .unwrap()
            .context_revision,
        0
    );
    let mut changed = request.clone();
    if let Command::CreateSession { name, .. } = &mut changed.command {
        *name = "different".into();
    }
    assert!(matches!(
        store.execute(&changed, 3),
        Err(StoreError::Conflict(_))
    ));
    let mut stale = CommandRequest::new(Command::RenameSession {
        session_id: session.id,
        expected_revision: 0,
        name: "later".into(),
    });
    assert!(matches!(
        store.execute(&stale, 4),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    // A failed command has no success receipt; correcting it can be retried.
    if let Command::RenameSession {
        expected_revision, ..
    } = &mut stale.command
    {
        *expected_revision = 1;
    }
    store.execute(&stale, 5).unwrap();
    assert_eq!(store.get_session(session.id).unwrap().metadata_revision, 2);
}

#[test]
fn canonical_hash_sorts_nested_objects_but_preserves_array_order() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "hash");
    let run = begin(&mut store, &session);
    let mut request = CommandRequest::new(Command::PrepareTool {
        lease: run.lease(),
        id: ToolInvocationId::new(),
        call_id: "call".into(),
        name: "example".into(),
        arguments: serde_json::from_str(r#"{"z":{"b":2,"a":1},"a":[{"y":2,"x":1},2]}"#).unwrap(),
        effect: EffectKind::ReadOnly,
    });
    let first = store.execute(&request, 1).unwrap();
    if let Command::PrepareTool { arguments, .. } = &mut request.command {
        *arguments = serde_json::from_str(r#"{"a":[{"x":1,"y":2},2],"z":{"a":1,"b":2}}"#).unwrap();
    }
    assert_eq!(store.execute(&request, 2).unwrap(), first);
    if let Command::PrepareTool { arguments, .. } = &mut request.command {
        arguments["a"] = json!([2,{"x":1,"y":2}]);
    }
    assert!(matches!(
        store.execute(&request, 3),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn two_connections_racing_the_same_revision_have_exactly_one_winner() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, None, "initial");
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = ["one", "two"]
        .into_iter()
        .map(|name| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut store = Store::open(path).unwrap();
                barrier.wait();
                store.execute(
                    &CommandRequest::new(Command::RenameSession {
                        session_id: session.id,
                        expected_revision: 0,
                        name: name.into(),
                    }),
                    20,
                )
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(StoreError::Conflict(_))))
            .count(),
        1
    );
    assert_eq!(store.get_session(session.id).unwrap().metadata_revision, 1);
    assert_eq!(store.last_event_sequence().unwrap(), 3);
}

#[test]
fn immutable_branch_paths_survive_selection_edits_and_compaction() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "tree");
    let first = append(&mut store, &session, session.active_branch, "first", None);
    let second = append(&mut store, &session, session.active_branch, "second", None);
    let fork = BranchId::new();
    execute(
        &mut store,
        Command::ForkBranch {
            session_id: session.id,
            id: fork,
            from: Some(first.id),
        },
    );
    execute(
        &mut store,
        Command::SelectBranch {
            session_id: session.id,
            expected_revision: 0,
            branch_id: fork,
        },
    );
    let third = append(&mut store, &session, fork, "forked", None);
    assert_eq!(
        store
            .read_branch(session.active_branch, None, 100)
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect::<Vec<_>>(),
        [second.id, first.id]
    );
    assert_eq!(
        store
            .read_branch(fork, None, 100)
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect::<Vec<_>>(),
        [third.id, first.id]
    );
    assert_eq!(
        store.read_branch(fork, Some(third.id), 1).unwrap()[0].id,
        first.id
    );
    assert!(matches!(
        store.read_branch(fork, Some(second.id), 100),
        Err(StoreError::Invalid(_))
    ));
    let edit = |target| Command::AppendNode {
        session_id: session.id,
        branch_id: fork,
        expected_revision: 1,
        id: NodeId::new(),
        payload: NodePayload::ContextEdit {
            target,
            replacement: None,
        },
        lease: None,
        consume_mail: None,
    };
    assert!(matches!(
        store.execute(&CommandRequest::new(edit(second.id)), 10),
        Err(StoreError::Invalid(_))
    ));
    execute(&mut store, edit(first.id));
    let compact = |source_revision| Command::AppendNode {
        session_id: session.id,
        branch_id: fork,
        expected_revision: 2,
        id: NodeId::new(),
        payload: NodePayload::Compaction {
            summary: "summary".into(),
            first_kept: Some(third.id),
            source_revision,
            system_checkpoint: SystemPatch::default(),
            controller_notes: None,
        },
        lease: None,
        consume_mail: None,
    };
    assert!(matches!(
        store.execute(&CommandRequest::new(compact(1)), 11),
        Err(StoreError::Conflict(_))
    ));
    execute(&mut store, compact(2));
    assert_eq!(store.read_branch(fork, None, 100).unwrap().len(), 4);
    assert_eq!(
        store
            .read_branch(session.active_branch, None, 100)
            .unwrap()
            .len(),
        2
    );
    store.check_consistency().unwrap();
    let foreign = create(&mut store, None, "foreign");
    let foreign_node = append(
        &mut store,
        &foreign,
        foreign.active_branch,
        "elsewhere",
        None,
    );
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::ForkBranch {
                session_id: session.id,
                id: BranchId::new(),
                from: Some(foreign_node.id)
            }),
            12
        ),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn one_live_owner_and_fencing_protect_the_branch() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "owner");
    let run = begin(&mut store, &session);
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: session.id,
                branch_id: session.active_branch
            }),
            1
        ),
        Err(StoreError::Busy(_))
    ));
    let node = |lease| Command::AppendNode {
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: 0,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::Assistant, "result")),
        lease,
        consume_mail: None,
    };
    assert!(matches!(
        store.execute(&CommandRequest::new(node(None)), 1),
        Err(StoreError::Busy(_))
    ));
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SelectBranch {
                session_id: session.id,
                expected_revision: 0,
                branch_id: session.active_branch
            }),
            1
        ),
        Err(StoreError::Busy(_))
    ));
    let paused = state(&mut store, &run, RunState::Paused);
    assert!(paused.epoch > run.epoch);
    for lease in [run.lease(), paused.lease()] {
        assert!(matches!(
            store.execute(&CommandRequest::new(node(Some(lease))), 2),
            Err(StoreError::Conflict(_))
        ));
    }
    let resumed = match execute(
        &mut store,
        Command::ResumeRun {
            run_id: paused.id,
            expected_epoch: paused.epoch,
        },
    ) {
        CommandResult::Run(run) => run,
        _ => unreachable!(),
    };
    assert!(resumed.epoch > paused.epoch);
    store
        .execute(&CommandRequest::new(node(Some(resumed.lease()))), 3)
        .unwrap();
    let completed = state(&mut store, &resumed, RunState::Completed);
    assert_eq!(completed.state, RunState::Completed);
    let new_run = begin(&mut store, &session);
    assert_ne!(new_run.id, completed.id);
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SetRunState {
                lease: resumed.lease(),
                state: RunState::Running,
                reason: None
            }),
            4
        ),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn replay_keeps_the_original_step_duration_after_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timing.db");
    let mut store = Store::open(&path).unwrap();
    let chat = create(&mut store, None, "timers");
    let branch = chat.active_branch;
    let old = append(&mut store, &chat, branch, "legacy", None);
    assert!(serde_json::to_value(&old).unwrap().get("step_ms").is_none());
    for duration in [0, 56_780] {
        let mut request = CommandRequest::new(Command::AppendNode {
            session_id: chat.id,
            branch_id: branch,
            expected_revision: store.get_branch(branch).unwrap().context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::Assistant, "done")),
            lease: None,
            consume_mail: None,
        });
        request.step_ms = Some(duration);
        let first = store.execute(&request, 2000).unwrap();
        drop(store);
        store = Store::open(&path).unwrap();
        request.step_ms = Some(999);
        let replay = store.execute_with_disposition(&request, 3000).unwrap();
        assert_eq!(replay.disposition, CommandDisposition::Replayed);
        assert_eq!(replay.outcome, first);
    }
    let times: Vec<_> = store
        .read_branch(branch, None, 10)
        .unwrap()
        .iter()
        .map(|node| node.step_ms)
        .collect();
    // Branch pages run from the head toward the root.
    assert_eq!(times, [Some(56_780), Some(0), None]);
}

#[test]
fn execution_time_tracks_the_current_attempt_across_wait_and_reattach() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attempt.db");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, None, "timer");
    let run = begin(&mut store, &session);
    assert_eq!(run.attempt_started_at, Some(1000));
    let wait = state(&mut store, &run, RunState::Waiting);
    assert_eq!(wait.attempt_started_at, run.attempt_started_at);
    let paused = state(&mut store, &wait, RunState::Paused);
    let request = CommandRequest::new(Command::ResumeRun {
        run_id: paused.id,
        expected_epoch: paused.epoch,
    });
    store.execute(&request, 90_000).unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    let attached = store.get_run(run.id).unwrap();
    assert_eq!(attached.attempt_started_at, Some(90_000));
    let mut legacy = serde_json::to_value(attached).unwrap();
    legacy.as_object_mut().unwrap().remove("attempt_started_at");
    assert_eq!(
        serde_json::from_value::<Run>(legacy)
            .unwrap()
            .attempt_started_at,
        None
    );
}

#[test]
fn restart_marks_started_unknown_and_leaves_prepared_unexecuted() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, None, "recovery");
    let run = begin(&mut store, &session);
    let prepared = prepare(&mut store, &run, "prepared");
    let started = prepare(&mut store, &run, "started");
    let start_request = CommandRequest::new(Command::StartTool {
        lease: run.lease(),
        id: started.id,
    });
    let execution = store.execute_with_disposition(&start_request, 20).unwrap();
    assert_eq!(execution.disposition, CommandDisposition::Applied);
    let start_receipt = execution.outcome;
    assert_eq!(store.get_tool(started.id).unwrap().process, None);
    assert_eq!(store.check_consistency().unwrap().started_tools, 1);
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let recovered = store.recover_interrupted(30).unwrap();
    assert_eq!(store.check_consistency().unwrap().started_tools, 0);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, RunState::Blocked);
    assert!(recovered[0].epoch > run.epoch);
    assert_eq!(
        store.get_tool(prepared.id).unwrap().state,
        ToolState::Prepared
    );
    assert_eq!(
        store.get_tool(started.id).unwrap().state,
        ToolState::OutcomeUnknown
    );
    let replay = store.execute_with_disposition(&start_request, 31).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, start_receipt);
    assert!(store.recover_interrupted(31).unwrap().is_empty());
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SettleTool {
                lease: run.lease(),
                id: started.id,
                outcome: outcome("late")
            }),
            32
        ),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: run.id,
                expected_epoch: recovered[0].epoch
            }),
            32
        ),
        Err(StoreError::Conflict(_))
    ));
    execute(
        &mut store,
        Command::ReconcileTool {
            id: started.id,
            outcome: outcome("explicitly reconciled"),
        },
    );
    let resumed = match execute(
        &mut store,
        Command::ResumeRun {
            run_id: run.id,
            expected_epoch: recovered[0].epoch,
        },
    ) {
        CommandResult::Run(run) => run,
        _ => unreachable!(),
    };
    execute(
        &mut store,
        Command::StartTool {
            lease: resumed.lease(),
            id: prepared.id,
        },
    );
    execute(
        &mut store,
        Command::SettleTool {
            lease: resumed.lease(),
            id: prepared.id,
            outcome: outcome("completed once"),
        },
    );
    assert_eq!(store.execute(&start_request, 999).unwrap(), start_receipt);
    let replay = store.execute_with_disposition(&start_request, 999).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, start_receipt);
    assert_eq!(
        store.get_tool(started.id).unwrap().state,
        ToolState::Settled
    );
    assert_eq!(
        store.get_tool(started.id).unwrap().outcome,
        Some(outcome("explicitly reconciled"))
    );
}

#[test]
fn pause_preserves_intent_and_unknown_effects_block_a_replacement_run() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "pause");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "effect");
    execute(
        &mut store,
        Command::StartTool {
            lease: run.lease(),
            id: tool.id,
        },
    );
    let paused = state(&mut store, &run, RunState::Paused);
    assert_eq!(
        store.get_tool(tool.id).unwrap().state,
        ToolState::OutcomeUnknown
    );
    assert!(store.recover_interrupted(30).unwrap().is_empty());
    assert_eq!(store.get_run(run.id).unwrap(), paused);
    let cancelled = state(&mut store, &paused, RunState::Cancelled);
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: session.id,
                branch_id: session.active_branch
            }),
            40
        ),
        Err(StoreError::Conflict(_))
    ));
    execute(
        &mut store,
        Command::ReconcileTool {
            id: tool.id,
            outcome: outcome("resolved"),
        },
    );
    begin(&mut store, &session);
}

#[test]
fn tool_guards_preserve_process_identity_and_settled_results() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "tools");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "call");
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SettleTool {
                lease: run.lease(),
                id: tool.id,
                outcome: outcome("premature")
            }),
            1
        ),
        Err(StoreError::Conflict(_))
    ));
    execute(
        &mut store,
        Command::StartTool {
            lease: run.lease(),
            id: tool.id,
        },
    );
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::StartTool {
                lease: run.lease(),
                id: tool.id
            }),
            1
        ),
        Err(StoreError::Conflict(_))
    ));
    let process = ProcessIdentity {
        pid: 42,
        start_identity: "start-1".into(),
        boot_identity: "boot-1".into(),
        process_group: Some(42),
    };
    execute(
        &mut store,
        Command::BindToolProcess {
            lease: run.lease(),
            id: tool.id,
            process: process.clone(),
        },
    );
    let mut other = process;
    other.start_identity = "reused-pid".into();
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::BindToolProcess {
                lease: run.lease(),
                id: tool.id,
                process: other
            }),
            2
        ),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Completed,
                reason: None
            }),
            3
        ),
        Err(StoreError::Conflict(_))
    ));
    let waiting = state(&mut store, &run, RunState::Waiting);
    execute(
        &mut store,
        Command::SettleTool {
            lease: waiting.lease(),
            id: tool.id,
            outcome: outcome("done"),
        },
    );
    execute(
        &mut store,
        Command::SettleTool {
            lease: waiting.lease(),
            id: tool.id,
            outcome: outcome("done"),
        },
    );
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SettleTool {
                lease: waiting.lease(),
                id: tool.id,
                outcome: outcome("overwrite")
            }),
            4
        ),
        Err(StoreError::Conflict(_))
    ));
    state(&mut store, &waiting, RunState::Completed);
}

/// A call refused before it started settles straight from prepared, as an
/// error marked `not_started`, so recovery finds nothing to reconcile. Any
/// other outcome still needs a started call.
#[test]
fn a_prepared_call_settles_only_as_a_refusal_that_never_started() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "refusals");
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "refused");
    let refusal = |structured_content| ToolOutcome {
        content: vec![ContentBlock::text("Shell commands are turned off.")],
        is_error: true,
        structured_content,
    };
    let unstarted = refusal(json!({
        "permission_denied": {"capability": "shell", "source": "settings"},
        "not_started": true
    }));
    for outcome in [
        outcome("ran"),
        refusal(serde_json::Value::Null),
        refusal(json!({"not_started": false})),
        ToolOutcome {
            is_error: false,
            ..unstarted.clone()
        },
    ] {
        assert!(matches!(
            store.execute(
                &CommandRequest::new(Command::SettleTool {
                    lease: run.lease(),
                    id: tool.id,
                    outcome
                }),
                1
            ),
            Err(StoreError::Conflict(_))
        ));
    }
    assert_eq!(store.get_tool(tool.id).unwrap().state, ToolState::Prepared);
    execute(
        &mut store,
        Command::SettleTool {
            lease: run.lease(),
            id: tool.id,
            outcome: unstarted.clone(),
        },
    );
    let settled = store.get_tool(tool.id).unwrap();
    assert_eq!(settled.state, ToolState::Settled);
    assert_eq!(settled.outcome, Some(unstarted.clone()));
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::StartTool {
                lease: run.lease(),
                id: tool.id
            }),
            2
        ),
        Err(StoreError::Conflict(_))
    ));
    let recovered = store.recover_interrupted(3).unwrap();
    assert_eq!(recovered[0].state, RunState::Interrupted);
    assert_eq!(store.get_tool(tool.id).unwrap().outcome, Some(unstarted));
}

#[test]
fn new_mail_arriving_mid_turn_is_not_consumed() {
    let mut store = Store::in_memory().unwrap();
    let parent = create(&mut store, None, "parent");
    let child = create(&mut store, Some(parent.id), "child");
    let run = begin(&mut store, &child);
    let first = mail(parent.id, child.id, "question one");
    let request = CommandRequest::new(Command::SendMail {
        mail: first.clone(),
        lease: None,
    });
    let receipt = store.execute(&request, 1).unwrap();
    let sequence = store.last_event_sequence().unwrap();
    assert_eq!(store.execute(&request, 2).unwrap(), receipt);
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    execute(
        &mut store,
        Command::SendMail {
            mail: first.clone(),
            lease: None,
        },
    );
    assert_eq!(store.mailbox_cursor(child.id).unwrap().accepted, 1);
    let mut changed = first;
    changed.body = "changed".into();
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SendMail {
                mail: changed,
                lease: None
            }),
            3
        ),
        Err(StoreError::Conflict(_))
    ));
    execute(
        &mut store,
        Command::MarkMailDelivered {
            session_id: child.id,
            through: 1,
        },
    );
    let captured = MailConsumption {
        expected_consumed: 0,
        through: 1,
    };
    execute(
        &mut store,
        Command::SendMail {
            mail: mail(parent.id, child.id, "question two"),
            lease: None,
        },
    );
    execute(
        &mut store,
        Command::AppendNode {
            session_id: child.id,
            branch_id: child.active_branch,
            expected_revision: 0,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(
                Role::Assistant,
                "incorporated question one",
            )),
            lease: Some(run.lease()),
            consume_mail: Some(captured),
        },
    );
    assert_eq!(
        store.mailbox_cursor(child.id).unwrap(),
        MailboxCursor {
            accepted: 2,
            delivered: 1,
            consumed: 1,
            read: 1
        }
    );
    assert_eq!(
        store.read_mail(child.id, 1, 100).unwrap()[0].mail.body,
        "question two"
    );
    execute(
        &mut store,
        Command::MarkMailDelivered {
            session_id: child.id,
            through: 2,
        },
    );
    execute(
        &mut store,
        Command::MarkMailDelivered {
            session_id: child.id,
            through: 1,
        },
    );
    assert_eq!(store.mailbox_cursor(child.id).unwrap().delivered, 2);
    let stale = Command::AppendNode {
        session_id: child.id,
        branch_id: child.active_branch,
        expected_revision: 1,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::Assistant, "stale receipt")),
        lease: Some(run.lease()),
        consume_mail: Some(captured),
    };
    assert!(matches!(
        store.execute(&CommandRequest::new(stale), 4),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        store
            .get_branch(child.active_branch)
            .unwrap()
            .context_revision,
        1
    );
}

#[test]
fn rollback_between_projection_and_receipt_also_rolls_back_consumption() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let parent = create(&mut store, None, "parent");
    let child = create(&mut store, Some(parent.id), "child");
    let run = begin(&mut store, &child);
    execute(
        &mut store,
        Command::SendMail {
            mail: mail(parent.id, child.id, "durable question"),
            lease: None,
        },
    );
    execute(
        &mut store,
        Command::MarkMailDelivered {
            session_id: child.id,
            through: 1,
        },
    );
    let request = CommandRequest::new(Command::AppendNode {
        session_id: child.id,
        branch_id: child.active_branch,
        expected_revision: 0,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::Assistant, "answer")),
        lease: Some(run.lease()),
        consume_mail: Some(MailConsumption {
            expected_consumed: 0,
            through: 1,
        }),
    });
    let sequence = store.last_event_sequence().unwrap();
    let fault = TriggerFault::fail_receipt(&path, request.id);
    assert!(store.execute(&request, 10).is_err());
    assert_eq!(store.last_event_sequence().unwrap(), sequence);
    assert_eq!(store.get_branch(child.active_branch).unwrap().head, None);
    assert_eq!(store.mailbox_cursor(child.id).unwrap().consumed, 0);
    drop(fault);
    store.execute(&request, 11).unwrap();
    assert_eq!(store.last_event_sequence().unwrap(), sequence + 2);
    assert_eq!(store.mailbox_cursor(child.id).unwrap().consumed, 1);
}

#[test]
fn mail_validates_tree_participants_and_sender_leases() {
    let mut store = Store::in_memory().unwrap();
    let parent = create(&mut store, None, "parent");
    let child = create(&mut store, Some(parent.id), "child");
    let outsider = create(&mut store, None, "other root");
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SendMail {
                mail: mail(parent.id, outsider.id, "wrong tree"),
                lease: None
            }),
            1
        ),
        Err(StoreError::Invalid(_))
    ));
    let run = begin(&mut store, &parent);
    assert!(matches!(
        store.execute(
            &CommandRequest::new(Command::SendMail {
                mail: mail(parent.id, child.id, "missing lease"),
                lease: None
            }),
            2
        ),
        Err(StoreError::Busy(_))
    ));
    let question = mail(parent.id, child.id, "question");
    execute(
        &mut store,
        Command::SendMail {
            mail: question.clone(),
            lease: Some(run.lease()),
        },
    );
    let mut answer = mail(child.id, parent.id, "answer");
    answer.kind = MailKind::Answer;
    answer.reply_to = Some(question.id);
    execute(
        &mut store,
        Command::SendMail {
            mail: answer,
            lease: None,
        },
    );
    assert_eq!(store.mailbox_cursor(parent.id).unwrap().accepted, 1);
    let paused = state(&mut store, &run, RunState::Paused);
    for lease in [run.lease(), paused.lease()] {
        assert!(matches!(
            store.execute(
                &CommandRequest::new(Command::SendMail {
                    mail: mail(parent.id, child.id, "late agent update"),
                    lease: Some(lease)
                }),
                3
            ),
            Err(StoreError::Conflict(_))
        ));
    }
}

#[test]
fn large_pages_are_byte_bounded_without_skipping_rows() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "large");
    let text = "x".repeat(700_000);
    let mut inserted = Vec::new();
    for _ in 0..6 {
        inserted.push(append(&mut store, &session, session.active_branch, &text, None).id);
    }
    let first = store
        .read_branch(session.active_branch, None, 1000)
        .unwrap();
    assert!(first.len() < inserted.len());
    assert!(serde_json::to_vec(&first).unwrap().len() < MAX_PAGE_BYTES + 100);
    let mut received = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .read_branch(session.active_branch, cursor, 1000)
            .unwrap();
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|node| node.id);
        received.extend(page.into_iter().map(|node| node.id));
    }
    inserted.reverse();
    assert_eq!(received, inserted);
    let mut cursor = 0;
    let mut sequences = Vec::new();
    loop {
        let page = store.read_events(cursor, 1000).unwrap();
        if page.is_empty() {
            break;
        }
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_PAGE_BYTES);
        cursor = page.last().unwrap().sequence;
        sequences.extend(page.into_iter().map(|event| event.sequence));
    }
    assert_eq!(
        sequences,
        (1..=store.last_event_sequence().unwrap()).collect::<Vec<_>>()
    );
    let child = create(&mut store, Some(session.id), "mail pages");
    let body = "m".repeat(60_000);
    for _ in 0..40 {
        execute(
            &mut store,
            Command::SendMail {
                mail: mail(session.id, child.id, &body),
                lease: None,
            },
        );
    }
    let mut cursor = 0;
    let mut count = 0;
    loop {
        let page = store.read_mail(child.id, cursor, 1000).unwrap();
        if page.is_empty() {
            break;
        }
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_PAGE_BYTES + 100);
        cursor = page.last().unwrap().sequence;
        count += page.len();
    }
    assert_eq!(count, 40);
}

#[test]
fn oversized_record_failure_does_not_commit_a_node_or_receipt() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "bounded");
    let before = store.last_event_sequence().unwrap();
    let request = CommandRequest::new(Command::AppendNode {
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: 0,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::User, "x".repeat(MAX_RECORD_BYTES))),
        lease: None,
        consume_mail: None,
    });
    assert!(matches!(
        store.execute(&request, 1),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), before);
    assert_eq!(store.get_branch(session.active_branch).unwrap().head, None);
}

#[test]
fn foreign_and_newer_databases_are_rejected_without_changing_bytes_or_permissions() {
    let directory = tempfile::tempdir().unwrap();
    let foreign = directory.path().join("foreign.sqlite3");
    let db = Connection::open(&foreign).unwrap();
    db.execute_batch("CREATE TABLE valuable(data TEXT); INSERT INTO valuable VALUES ('keep');")
        .unwrap();
    drop(db);
    let bytes = std::fs::read(&foreign).unwrap();
    assert!(matches!(
        Store::open(&foreign),
        Err(StoreError::ForeignDatabase)
    ));
    assert_eq!(std::fs::read(&foreign).unwrap(), bytes);
    let newer = directory.path().join("newer.sqlite3");
    let mut store = Store::open(&newer).unwrap();
    create(&mut store, None, "future");
    drop(store);
    let db = Connection::open(&newer).unwrap();
    db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    drop(db);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&newer, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let bytes = std::fs::read(&newer).unwrap();
    assert!(
        matches!(Store::open(&newer),Err(StoreError::UnsupportedSchema { found, .. }) if found == SCHEMA_VERSION+1)
    );
    assert_eq!(std::fs::read(&newer).unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&newer).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
}

#[test]
fn schema_rejects_audit_rewrites_and_forward_tree_links() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store, None, "immutable");
    let first = append(&mut store, &session, session.active_branch, "keep", None);
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    assert!(db.execute("UPDATE events SET recorded_at = 0", []).is_err());
    assert!(db.execute("DELETE FROM events", []).is_err());
    assert!(db.execute("UPDATE nodes SET parent_id = id", []).is_err());
    let forward = ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        parent: Some(NodeId::new()),
        payload: NodePayload::Message(Message::text(Role::User, "bad")),
        created_at: 10,
    };
    assert!(
        db.execute(
            "INSERT INTO nodes(id,session_id,branch_id,parent_id,record) VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![
                forward.id.to_string(),
                session.id.to_string(),
                session.active_branch.to_string(),
                forward.parent.unwrap().to_string(),
                serde_json::to_string(&forward).unwrap()
            ]
        )
        .is_err()
    );
    assert_eq!(
        store.read_branch(session.active_branch, None, 100).unwrap(),
        [first]
    );
}

#[test]
fn only_a_receipted_pre_write_mismatch_recovers_without_replaying_an_edit() {
    const REASON: &str =
        "invalid tool input: edits[0].oldText does not exactly match the original file";
    let replacement = json!({"oldText":"stale","newText":"updated"});
    for arguments in [
        json!({"path":"sample","edits":replacement}),
        json!({"path":"sample","edits":replacement.to_string()}),
        json!({"path":"sample","edits":json!([replacement]).to_string()}),
        json!({"path":"sample","oldText":"stale","newText":"updated"}),
    ] {
        check_refusal_recovery("edit", REASON, true, true, arguments);
    }
    for (name, reason, exact_receipt, recover) in [
        ("edit", REASON, true, true),
        ("edit", REASON, false, false),
        ("bash", REASON, true, false),
        ("edit", "tool_outcome_unknown", true, false),
        (
            "edit",
            "invalid tool input: edits[1].oldText does not exactly match the original file",
            true,
            false,
        ),
        (
            "edit",
            "invalid tool input: edits[0].oldText does not exactly match the original file (other failure)",
            true,
            false,
        ),
    ] {
        check_refusal_recovery(
            name,
            reason,
            exact_receipt,
            recover,
            json!({"path":"sample","edits":[replacement]}),
        );
    }
}

fn check_refusal_recovery(
    name: &str,
    reason: &str,
    exact_receipt: bool,
    recover: bool,
    arguments: serde_json::Value,
) {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, None, "earlier build");
    let run = begin(&mut store, &session);
    let id = ToolInvocationId::new();
    let lease = run.lease();
    execute(
        &mut store,
        Command::PrepareTool {
            lease,
            id,
            name: name.into(),
            call_id: "old".into(),
            arguments,
            effect: if name == "bash" {
                EffectKind::Unknown
            } else {
                EffectKind::Mutating
            },
        },
    );
    execute(&mut store, Command::StartTool { lease, id });
    let command = if exact_receipt {
        Command::MarkToolUncertain {
            lease,
            id,
            reason: reason.into(),
        }
    } else {
        Command::SetRunState {
            lease,
            state: RunState::Blocked,
            reason: Some(reason.into()),
        }
    };
    let CommandResult::Run(blocked) = execute(&mut store, command) else {
        panic!()
    };
    assert_eq!(store.get_tool(id).unwrap().state, ToolState::OutcomeUnknown);
    store.recover_interrupted(1111).unwrap();
    let events = store.read_events(0, 100).unwrap();
    store.recover_interrupted(2222).unwrap();
    assert_eq!(store.read_events(0, 100).unwrap(), events);
    assert_eq!(store.get_run(run.id).unwrap(), blocked);
    let tool = store.get_tool(id).unwrap();
    assert!(tool.result_node_id.is_none());
    if recover {
        assert_eq!(tool.state, ToolState::Settled);
        let result = tool.outcome.unwrap();
        assert!(result.is_error);
        let guidance = if name == "bash" {
            "did not run"
        } else {
            "Use read"
        };
        assert!(format!("{result:?}").contains(guidance));
    } else {
        assert_eq!(tool.state, ToolState::OutcomeUnknown);
        assert!(tool.outcome.is_none());
    }
    let resume = Command::ResumeRun {
        run_id: run.id,
        expected_epoch: blocked.epoch,
    };
    assert_eq!(
        store.execute(&CommandRequest::new(resume), 3333).is_ok(),
        recover
    );
}

const TIMEOUT_REFUSAL: &str =
    "invalid tool input: timeout must be positive and at most 120 seconds";

#[test]
fn shell_timeout_recovery_requires_the_exact_refusal_and_native_arguments() {
    let args = json!({"command":"echo sample", "timeout":300});
    check_refusal_recovery("bash", TIMEOUT_REFUSAL, true, true, args.clone());
    check_refusal_recovery("bash", TIMEOUT_REFUSAL, false, false, args.clone());
    check_refusal_recovery("edit", TIMEOUT_REFUSAL, true, false, args.clone());
    check_refusal_recovery(
        "bash",
        "invalid tool input: timeout must be positive and at most 60 seconds",
        true,
        false,
        args,
    );
    for args in [
        json!({"timeout":300}),
        json!({"command":"echo sample"}),
        json!({"command":"echo sample","timeout":"300"}),
        json!({"command":"echo sample","timeout":300,"unexpected":true}),
        json!({"command":"echo sample","timeout":0}),
        json!({"command":"echo sample","timeout":120}),
        json!({"command":"echo sample","timeout":120.0000000001}),
        json!({"command":"echo sample","timeout":1e100}),
    ] {
        check_refusal_recovery("bash", TIMEOUT_REFUSAL, true, false, args);
    }
}

#[test]
fn shell_timeout_refusal_cannot_erase_another_effect_or_saved_output() {
    enum Evidence {
        Process,
        Sibling,
        Ephemeral,
        Output,
    }
    for evidence in [
        Evidence::Process,
        Evidence::Sibling,
        Evidence::Ephemeral,
        Evidence::Output,
    ] {
        let mut store = Store::in_memory().unwrap();
        let chat = create(&mut store, None, "timeout");
        let run = begin(&mut store, &chat);
        let lease = run.lease();
        let id = ToolInvocationId::new();
        execute(
            &mut store,
            Command::PrepareTool {
                lease,
                id,
                name: "bash".into(),
                call_id: "shell".into(),
                arguments: json!({"command":"echo sample","timeout":300}),
                effect: EffectKind::Unknown,
            },
        );
        execute(&mut store, Command::StartTool { lease, id });
        match evidence {
            Evidence::Process => {
                execute(
                    &mut store,
                    Command::BindToolProcess {
                        lease,
                        id,
                        process: ProcessIdentity {
                            pid: 123,
                            start_identity: "start".into(),
                            boot_identity: "boot".into(),
                            process_group: None,
                        },
                    },
                );
            }
            Evidence::Sibling => {
                let sibling = prepare(&mut store, &run, "another");
                execute(
                    &mut store,
                    Command::StartTool {
                        lease,
                        id: sibling.id,
                    },
                );
            }
            Evidence::Ephemeral => {
                assert!(store.start_ephemeral_effect(run.id, id).unwrap());
            }
            Evidence::Output => {
                execute(
                    &mut store,
                    Command::AppendNode {
                        session_id: chat.id,
                        branch_id: chat.active_branch,
                        expected_revision: 0,
                        id: NodeId::new(),
                        payload: NodePayload::InterruptedAssistant {
                            run_id: run.id,
                            content: vec![ContentBlock::text("Observed output.")],
                            model: None,
                            usage: None,
                            reason: "tool result unavailable".into(),
                            partial_response: json!({"kind":"tool_uncertainty","tool_id":id}),
                            failure: None,
                        },
                        lease: Some(lease),
                        consume_mail: None,
                    },
                );
            }
        }
        execute(
            &mut store,
            Command::MarkToolUncertain {
                lease,
                id,
                reason: TIMEOUT_REFUSAL.into(),
            },
        );
        let tools = store.list_run_tools(run.id, None, 10).unwrap();
        let sequence = store.last_event_sequence().unwrap();
        store.recover_interrupted(1234).unwrap();
        assert_eq!(store.list_run_tools(run.id, None, 10).unwrap(), tools);
        assert_eq!(store.last_event_sequence().unwrap(), sequence);
        assert!(store.session_has_unknown_tool_effects(chat.id).unwrap());
    }
}
