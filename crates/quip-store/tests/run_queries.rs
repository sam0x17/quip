use quip_store::{MAX_PAGE_BYTES, Store, StoreError};
use quip_types::*;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1000)
        .unwrap()
        .result
}

fn create(store: &mut Store) -> Session {
    match execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/project".into(),
            name: "query test".into(),
            environment: None,
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn run_id(value: u32) -> RunId {
    format!("{value:08x}-0000-4000-8000-000000000000")
        .parse()
        .unwrap()
}

fn tool_id(value: u32) -> ToolInvocationId {
    format!("{value:08x}-0000-4000-8000-000000000000")
        .parse()
        .unwrap()
}

fn begin(store: &mut Store, session: &Session, value: u32) -> Run {
    match execute(
        store,
        Command::BeginRun {
            id: run_id(value),
            session_id: session.id,
            branch_id: session.active_branch,
        },
    ) {
        CommandResult::Run(run) => run,
        other => panic!("unexpected {other:?}"),
    }
}

fn set_state(store: &mut Store, run: &Run, state: RunState) -> Run {
    match execute(
        store,
        Command::SetRunState {
            lease: run.lease(),
            state,
            reason: None,
        },
    ) {
        CommandResult::Run(run) => run,
        other => panic!("unexpected {other:?}"),
    }
}

fn prepare(store: &mut Store, run: &Run, value: u32, arguments: Value) -> ToolInvocation {
    match execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id: tool_id(value),
            call_id: format!("call-{value}"),
            name: "query-test".into(),
            arguments,
            effect: EffectKind::ReadOnly,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn active_run_finds_each_nonterminal_state_after_higher_uuid_terminal_runs() {
    let mut store = Store::in_memory().unwrap();
    for (index, state) in [
        RunState::Running,
        RunState::Waiting,
        RunState::Paused,
        RunState::Blocked,
        RunState::Interrupted,
    ]
    .into_iter()
    .enumerate()
    {
        let session = create(&mut store);
        let old = begin(&mut store, &session, 100 + index as u32);
        set_state(&mut store, &old, RunState::Completed);
        assert_eq!(store.active_run(session.id).unwrap(), None);

        let current = begin(&mut store, &session, 1 + index as u32);
        let current = set_state(&mut store, &current, state);
        assert!(current.id < old.id);
        assert_eq!(store.active_run(session.id).unwrap(), Some(current));
    }
}

#[test]
fn active_run_distinguishes_missing_sessions_from_sessions_without_live_runs() {
    let mut store = Store::in_memory().unwrap();
    assert!(matches!(
        store.active_run(SessionId::new()),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
    let session = create(&mut store);
    assert_eq!(store.active_run(session.id).unwrap(), None);
    let run = begin(&mut store, &session, 1);
    set_state(&mut store, &run, RunState::Cancelled);
    assert_eq!(store.active_run(session.id).unwrap(), None);
}

#[test]
fn runs_paginate_by_id_across_sessions_and_all_states() {
    let mut store = Store::in_memory().unwrap();
    let first_session = create(&mut store);
    let mut expected = Vec::new();
    for (value, state) in [(80, RunState::Completed), (10, RunState::Cancelled)] {
        let run = begin(&mut store, &first_session, value);
        expected.push(set_state(&mut store, &run, state));
    }
    let paused = begin(&mut store, &first_session, 60);
    expected.push(set_state(&mut store, &paused, RunState::Paused));
    for (value, state) in [
        (40, RunState::Waiting),
        (20, RunState::Running),
        (50, RunState::Blocked),
        (30, RunState::Interrupted),
    ] {
        let session = create(&mut store);
        let run = begin(&mut store, &session, value);
        expected.push(set_state(&mut store, &run, state));
    }
    let empty_session = create(&mut store);
    expected.sort_by_key(|run| run.id);

    let mut actual = Vec::new();
    let mut cursor = None;
    loop {
        let page = store.list_runs(None, cursor, 2).unwrap();
        assert!(page.len() <= 2);
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|run| run.id);
        actual.extend(page);
    }
    assert_eq!(actual, expected);
    assert_eq!(
        store.list_runs(None, Some(run_id(25)), 100).unwrap(),
        expected[2..]
    );

    let mut actual = Vec::new();
    let mut cursor = None;
    loop {
        let page = store.list_runs(Some(first_session.id), cursor, 1).unwrap();
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|run| run.id);
        actual.extend(page);
    }
    assert_eq!(
        actual,
        expected
            .iter()
            .filter(|run| run.session_id == first_session.id)
            .cloned()
            .collect::<Vec<_>>()
    );
    assert!(
        store
            .list_runs(Some(empty_session.id), None, 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn executing_runs_filter_inactive_states_and_page_independently_of_creation_order() {
    let mut store = Store::in_memory().unwrap();
    let mut expected = Vec::new();
    for (value, state) in [
        (70, RunState::Completed),
        (60, RunState::Running),
        (50, RunState::Paused),
        (40, RunState::Blocked),
        (30, RunState::Interrupted),
        (20, RunState::Waiting),
        (10, RunState::Cancelled),
    ] {
        let session = create(&mut store);
        let run = begin(&mut store, &session, value);
        let run = set_state(&mut store, &run, state);
        if matches!(state, RunState::Running | RunState::Waiting) {
            expected.push(run);
        }
    }
    expected.sort_by_key(|run| run.id);
    assert_eq!(store.list_executing_runs(None, 1).unwrap(), expected[..1]);
    assert_eq!(
        store.list_executing_runs(Some(expected[0].id), 1).unwrap(),
        expected[1..]
    );
    assert_eq!(
        store
            .list_executing_runs(Some(run_id(25)), MAX_QUERY_ITEMS)
            .unwrap(),
        expected[1..]
    );
    assert!(
        store
            .list_executing_runs(Some(expected[1].id), 1)
            .unwrap()
            .is_empty()
    );
    assert!(store.list_executing_runs(None, 0).unwrap().is_empty());
    assert!(matches!(
        store.list_executing_runs(None, MAX_QUERY_ITEMS + 1),
        Err(StoreError::Invalid(_))
    ));

    set_state(&mut store, &expected[1], RunState::Paused);
    assert_eq!(
        store.list_executing_runs(None, MAX_QUERY_ITEMS).unwrap(),
        expected[..1]
    );
    set_state(&mut store, &expected[0], RunState::Completed);
    assert!(
        store
            .list_executing_runs(None, MAX_QUERY_ITEMS)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn tools_paginate_within_the_run_without_filtering_states() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session, 1);
    let other_session = create(&mut store);
    let other_run = begin(&mut store, &other_session, 2);
    prepare(&mut store, &other_run, 20, json!({}));
    for value in [50, 10, 30] {
        prepare(&mut store, &run, value, json!({}));
    }
    for value in [30, 50] {
        execute(
            &mut store,
            Command::StartTool {
                lease: run.lease(),
                id: tool_id(value),
            },
        );
    }
    execute(
        &mut store,
        Command::SettleTool {
            lease: run.lease(),
            id: tool_id(30),
            outcome: ToolOutcome {
                content: vec![ContentBlock::text("done")],
                is_error: false,
                structured_content: Value::Null,
            },
        },
    );
    let expected = [10, 30, 50]
        .map(|value| store.get_tool(tool_id(value)).unwrap())
        .to_vec();
    let mut actual = Vec::new();
    let mut cursor = None;
    loop {
        let page = store.list_run_tools(run.id, cursor, 1).unwrap();
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|tool| tool.id);
        actual.extend(page);
    }
    assert_eq!(actual, expected);
    assert_eq!(
        actual.iter().map(|tool| tool.state).collect::<Vec<_>>(),
        [ToolState::Prepared, ToolState::Settled, ToolState::Started]
    );
    assert_eq!(
        store
            .list_run_tools(run.id, Some(tool_id(20)), 100)
            .unwrap(),
        expected[1..]
    );

    // Pausing fences the started read-only call; it has no effect to
    // reconcile, so it settles as interrupted instead of unknown.
    set_state(&mut store, &run, RunState::Paused);
    let paused_tools = store.list_run_tools(run.id, None, 100).unwrap();
    assert_eq!(paused_tools.len(), 3);
    assert_eq!(paused_tools[2].state, ToolState::Settled);
    assert!(paused_tools[2].outcome.as_ref().unwrap().is_error);
}

#[test]
fn query_limits_and_parent_existence_are_validated() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session, 1);
    prepare(&mut store, &run, 1, json!({}));

    for session_id in [None, Some(session.id)] {
        assert!(store.list_runs(session_id, None, 0).unwrap().is_empty());
        assert_eq!(
            store
                .list_runs(session_id, None, MAX_QUERY_ITEMS)
                .unwrap()
                .len(),
            1
        );
        assert!(matches!(
            store.list_runs(session_id, None, MAX_QUERY_ITEMS + 1),
            Err(StoreError::Invalid(_))
        ));
    }
    assert!(store.list_run_tools(run.id, None, 0).unwrap().is_empty());
    assert_eq!(
        store
            .list_run_tools(run.id, None, MAX_QUERY_ITEMS)
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        store.list_run_tools(run.id, None, MAX_QUERY_ITEMS + 1),
        Err(StoreError::Invalid(_))
    ));
    for limit in [0, 1] {
        assert!(matches!(
            store.list_runs(Some(SessionId::new()), None, limit),
            Err(StoreError::NotFound {
                kind: "session",
                ..
            })
        ));
        assert!(matches!(
            store.list_run_tools(RunId::new(), None, limit),
            Err(StoreError::NotFound { kind: "run", .. })
        ));
    }
}

#[test]
fn tools_stop_before_deserializing_past_the_byte_limit_and_resume_without_gaps() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session, 1);
    let mut expected = Vec::new();
    for value in [6, 3, 1, 5, 2, 4] {
        expected.push(prepare(
            &mut store,
            &run,
            value,
            json!({ "large": "x".repeat(700_000) }),
        ));
    }
    expected.sort_by_key(|tool| tool.id);

    // This valid JSON has an invalid record shape, immediately past the first
    // page's byte boundary. That page must not try to deserialize it.
    let db = Connection::open(&path).unwrap();
    db.execute(
        "UPDATE tools SET record = ?1 WHERE id = ?2",
        params![
            serde_json::to_string(&json!({ "invalid": "x".repeat(700_000) })).unwrap(),
            tool_id(3).to_string()
        ],
    )
    .unwrap();
    let first = store.list_run_tools(run.id, None, MAX_QUERY_ITEMS).unwrap();
    assert_eq!(first, expected[..2]);
    assert!(
        store
            .list_run_tools(run.id, first.last().map(|tool| tool.id), MAX_QUERY_ITEMS)
            .is_err()
    );
    db.execute(
        "UPDATE tools SET record = ?1 WHERE id = ?2",
        params![
            serde_json::to_string(&expected[2]).unwrap(),
            tool_id(3).to_string()
        ],
    )
    .unwrap();

    let mut actual = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .list_run_tools(run.id, cursor, MAX_QUERY_ITEMS)
            .unwrap();
        if page.is_empty() {
            break;
        }
        let bytes: usize = page
            .iter()
            .map(|tool| serde_json::to_vec(tool).unwrap().len())
            .sum();
        assert!(bytes <= MAX_PAGE_BYTES);
        cursor = page.last().map(|tool| tool.id);
        actual.extend(page);
    }
    assert_eq!(actual, expected);
}

#[test]
fn query_indexes_are_added_to_existing_databases_and_avoid_payload_sorts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session, 1);
    let tool = prepare(&mut store, &run, 1, json!({}));
    drop(store);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "DROP INDEX runs_session_id; DROP INDEX runs_executing_id; DROP INDEX tools_run_id;
         DROP INDEX mail_reply_to; DROP INDEX mail_sender;
         DROP INDEX tools_session_call; DROP INDEX tools_session_id;",
    )
    .unwrap();
    drop(db);

    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.list_runs(Some(session.id), None, 1).unwrap(),
        std::slice::from_ref(&run)
    );
    assert_eq!(
        store.list_run_tools(run.id, None, 1).unwrap(),
        std::slice::from_ref(&tool)
    );
    assert_eq!(store.list_executing_runs(None, 1).unwrap(), [run]);
    let (summaries, _) = store
        .tool_summaries(session.id, std::slice::from_ref(&tool.call_id))
        .unwrap();
    assert_eq!(summaries[0].tool_id, tool.id);
    let db = Connection::open(&path).unwrap();
    for index in ["mail_reply_to", "mail_sender"] {
        assert!(
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
                [index],
                |row| row.get::<_, bool>(0),
            )
            .unwrap(),
            "{index} was not restored"
        );
    }
    for sql in [
        "EXPLAIN QUERY PLAN SELECT record FROM runs WHERE id > '' ORDER BY id LIMIT 1000",
        "EXPLAIN QUERY PLAN SELECT record FROM runs INDEXED BY runs_session_id WHERE session_id = '' AND id > '' ORDER BY id LIMIT 1000",
        "EXPLAIN QUERY PLAN SELECT record FROM runs INDEXED BY runs_executing_id WHERE state IN ('running','waiting') AND id > '' ORDER BY id LIMIT 1000",
        "EXPLAIN QUERY PLAN SELECT record FROM tools INDEXED BY tools_run_id WHERE run_id = '' AND id > '' ORDER BY id LIMIT 1000",
        "EXPLAIN QUERY PLAN SELECT record FROM tools INDEXED BY tools_session_call WHERE session_id = '' AND call_id = '' ORDER BY rowid DESC LIMIT 1",
        "EXPLAIN QUERY PLAN SELECT record FROM tools INDEXED BY tools_session_id WHERE session_id = '' AND id > '' ORDER BY id LIMIT 1000",
    ] {
        let plan = db
            .prepare(sql)
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().all(|step| !step.contains("TEMP B-TREE")),
            "query sorts payloads: {plan:?}"
        );
        assert!(plan.iter().any(|step| step.contains("USING INDEX")));
    }
}

#[test]
fn manual_compaction_checks_the_same_stopped_attempt_again_at_commit() {
    for state in [RunState::Interrupted, RunState::Blocked, RunState::Paused] {
        let mut store = Store::in_memory().unwrap();
        let session = create(&mut store);
        let run = begin(&mut store, &session, 1);
        let request = CompactionRequest {
            id: CommandId::new(),
            session_id: session.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: 1,
            summary_node_id: NodeId::new(),
            instructions: None,
        };
        let append = |lease: Option<RunLease>, payload| Command::AppendNode {
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: if lease.is_some() { 0 } else { 1 },
            id: NodeId::new(),
            payload,
            lease,
            consume_mail: None,
        };
        execute(
            &mut store,
            append(
                Some(run.lease()),
                NodePayload::Message(Message::text(Role::User, "retained task")),
            ),
        );
        let payload = quip_store::checkpoint_payload(
            "Resume the task.".into(),
            None,
            1,
            SystemPatch::default(),
        )
        .unwrap();
        assert!(store.prepare_manual_compaction(&request).is_err());
        let stopped = set_state(&mut store, &run, state);
        let (_, _, old) = store.prepare_manual_compaction(&request).unwrap();
        assert!(old.stopped());
        assert!(store.prepare_compaction(&request).is_err());
        assert!(
            store
                .execute(&CommandRequest::new(append(None, payload.clone())), 1001)
                .is_err()
        );
        let CommandResult::Run(resumed) = execute(
            &mut store,
            Command::ResumeRun {
                run_id: stopped.id,
                expected_epoch: stopped.epoch,
            },
        ) else {
            panic!()
        };
        assert!(
            store
                .commit_manual_compaction(&request, Some(payload.clone()), 1002, 10, old)
                .is_err()
        );
        let paused = set_state(&mut store, &resumed, state);
        assert!(
            store
                .commit_manual_compaction(&request, Some(payload.clone()), 1003, 10, old)
                .is_err()
        );
        assert_eq!(store.replay_compaction(&request).unwrap(), None);
        let (_, _, fresh) = store.prepare_manual_compaction(&request).unwrap();
        let status = store
            .commit_manual_compaction(&request, Some(payload), 1004, 10, fresh)
            .unwrap();
        assert!(matches!(status, CompactionStatus::Completed(_)));
        assert_eq!(store.active_run(session.id).unwrap(), Some(paused));
        assert_eq!(store.replay_compaction(&request).unwrap(), Some(status));
        assert_eq!(
            store
                .read_branch(session.active_branch, None, 10)
                .unwrap()
                .len(),
            2
        );
    }
}

#[test]
fn manual_compaction_refuses_unsettled_work_on_a_stopped_run() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session, 1);
    prepare(&mut store, &run, 1, json!({}));
    let stopped = set_state(&mut store, &run, RunState::Paused);
    let request = CompactionRequest {
        id: CommandId::new(),
        session_id: session.id,
        expected_revision: session.metadata_revision,
        expected_context_revision: 0,
        summary_node_id: NodeId::new(),
        instructions: None,
    };
    let err = store.prepare_manual_compaction(&request).unwrap_err();
    assert!(err.to_string().contains("unfinished tool"), "{err}");
    assert_eq!(store.replay_compaction(&request).unwrap(), None);
    assert_eq!(store.active_run(session.id).unwrap(), Some(stopped));
}
