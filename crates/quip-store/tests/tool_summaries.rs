use quip_store::{Store, StoreError};
use quip_types::*;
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
            name: "summary test".into(),
            environment: None,
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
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

fn prepare(store: &mut Store, run: &Run, call_id: &str, name: &str) -> ToolInvocation {
    prepare_with(store, run, call_id, name, EffectKind::ReadOnly)
}

fn prepare_with(
    store: &mut Store,
    run: &Run,
    call_id: &str,
    name: &str,
    effect: EffectKind,
) -> ToolInvocation {
    match execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id: ToolInvocationId::new(),
            call_id: call_id.into(),
            name: name.into(),
            arguments: json!({"path": "src/lib.rs", "content": "x".repeat(4096)}),
            effect,
        },
    ) {
        CommandResult::Tool(tool) => tool,
        other => panic!("unexpected {other:?}"),
    }
}

fn start(store: &mut Store, run: &Run, tool: &ToolInvocation) {
    execute(
        store,
        Command::StartTool {
            lease: run.lease(),
            id: tool.id,
        },
    );
}

/// Prepare, start and settle a call with this outcome.
fn settled(
    store: &mut Store,
    run: &Run,
    call_id: &str,
    name: &str,
    is_error: bool,
    structured_content: Value,
) -> ToolInvocation {
    let tool = prepare(store, run, call_id, name);
    start(store, run, &tool);
    execute(
        store,
        Command::SettleTool {
            lease: run.lease(),
            id: tool.id,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text("y".repeat(8192))],
                is_error,
                structured_content,
            },
        },
    );
    tool
}

fn ids(call_ids: &[&str]) -> Vec<String> {
    call_ids.iter().map(|id| (*id).to_owned()).collect()
}

#[test]
fn summaries_carry_display_facts_in_the_order_asked_without_unknown_or_repeated_ids() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let other = create(&mut store);
    let run = begin(&mut store, &session);
    let shell = settled(
        &mut store,
        &run,
        "call-shell",
        "bash",
        true,
        json!({
            "exit_code": 2,
            "wall_time_seconds": 1.2345,
            "display": {"lines": 40}
        }),
    );
    let edit = settled(
        &mut store,
        &run,
        "call-edit",
        "edit",
        false,
        json!({
            "details_blob": {"sha256": "ab", "bytes": 40000},
            "display": {"added": 1500, "removed": 3, "hunks": 2}
        }),
    );
    let write = settled(
        &mut store,
        &run,
        "call-write",
        "write",
        false,
        json!({"display": {"lines": 12, "created": true}}),
    );
    let pending = prepare(&mut store, &run, "call-pending", "read");
    let foreign_run = begin(&mut store, &other);
    prepare(&mut store, &foreign_run, "call-foreign", "read");

    let (summaries, more) = store
        .tool_summaries(
            session.id,
            &ids(&[
                "call-write",
                "call-missing",
                "call-shell",
                "call-write",
                "call-foreign",
                "call-pending",
                "call-edit",
            ]),
        )
        .unwrap();
    assert!(more.is_empty());
    assert_eq!(
        summaries,
        [
            ToolSummary {
                call_id: "call-write".into(),
                tool_id: write.id,
                run_id: Some(run.id),
                name: "write".into(),
                state: ToolState::Settled,
                is_error: Some(false),
                uncertain: false,
                exit_code: None,
                wall_ms: None,
                lines: Some(12),
                diff: None,
                created: Some(true),
                has_patch: true,
                job: None,
            },
            ToolSummary {
                call_id: "call-shell".into(),
                tool_id: shell.id,
                run_id: Some(run.id),
                name: "bash".into(),
                state: ToolState::Settled,
                is_error: Some(true),
                uncertain: false,
                exit_code: Some(2),
                wall_ms: Some(1235),
                lines: Some(40),
                diff: None,
                created: None,
                has_patch: false,
                job: None,
            },
            ToolSummary {
                call_id: "call-pending".into(),
                tool_id: pending.id,
                run_id: Some(run.id),
                name: "read".into(),
                state: ToolState::Prepared,
                is_error: None,
                uncertain: false,
                exit_code: None,
                wall_ms: None,
                lines: None,
                diff: None,
                created: None,
                has_patch: false,
                job: None,
            },
            ToolSummary {
                call_id: "call-edit".into(),
                tool_id: edit.id,
                run_id: Some(run.id),
                name: "edit".into(),
                state: ToolState::Settled,
                is_error: Some(false),
                uncertain: false,
                exit_code: None,
                wall_ms: None,
                lines: None,
                diff: Some(DiffStat {
                    added: 1500,
                    removed: 3,
                    hunks: 2,
                }),
                created: None,
                has_patch: true,
                job: None,
            },
        ]
    );
    assert_eq!(
        store
            .tool_summaries(other.id, &ids(&["call-shell"]))
            .unwrap(),
        (Vec::new(), Vec::new())
    );
}

#[test]
fn a_reused_call_id_summarises_the_chats_latest_invocation() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let first = begin(&mut store, &session);
    settled(&mut store, &first, "call_0", "bash", false, json!({}));
    execute(
        &mut store,
        Command::SetRunState {
            lease: first.lease(),
            state: RunState::Completed,
            reason: None,
        },
    );
    let second = begin(&mut store, &session);
    let latest = prepare(&mut store, &second, "call_0", "read");
    let (summaries, _) = store.tool_summaries(session.id, &ids(&["call_0"])).unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].tool_id, latest.id);
    assert_eq!(summaries[0].state, ToolState::Prepared);
}

#[test]
fn older_invocations_derive_the_facts_their_other_fields_hold() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session);
    let patch = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n-old\n+new\n+more\n keep\n";
    settled(
        &mut store,
        &run,
        "call-inline",
        "edit",
        false,
        json!({"patch": patch, "display_complete_lines": 9}),
    );
    settled(
        &mut store,
        &run,
        "call-failed",
        "edit",
        true,
        json!({"patch": patch}),
    );
    settled(
        &mut store,
        &run,
        "call-moved",
        "edit",
        false,
        json!({"details_blob": {"sha256": "cd"}}),
    );
    settled(
        &mut store,
        &run,
        "call-read",
        "read",
        false,
        json!({
            "lines_read": 7,
            "display_truncated": false,
            "display_complete_lines": 7,
            "wall_time_seconds": 2
        }),
    );
    settled(
        &mut store,
        &run,
        "call-odd",
        "bash",
        false,
        json!({
            "exit_code": "1",
            "wall_time_seconds": -1.0,
            "outcome_unknown": "yes",
            "display": {"lines": "many", "added": 2, "pad": "z".repeat(600)}
        }),
    );
    settled(
        &mut store,
        &run,
        "call-flagged",
        "bash",
        false,
        json!({"display": {"lines": -3, "added": 2}, "outcome_unknown": true}),
    );

    let (summaries, more) = store
        .tool_summaries(
            session.id,
            &ids(&[
                "call-inline",
                "call-failed",
                "call-moved",
                "call-read",
                "call-odd",
                "call-flagged",
            ]),
        )
        .unwrap();
    assert!(more.is_empty());
    let facts = summaries
        .iter()
        .map(|summary| {
            (
                summary.call_id.as_str(),
                summary.lines,
                summary.diff,
                summary.has_patch,
                summary.uncertain,
                summary.exit_code,
                summary.wall_ms,
            )
        })
        .collect::<Vec<_>>();
    let inline = Some(DiffStat {
        added: 2,
        removed: 1,
        hunks: 1,
    });
    assert_eq!(
        facts,
        [
            ("call-inline", None, inline, true, false, None, None),
            ("call-failed", None, inline, false, false, None, None),
            ("call-moved", None, None, true, false, None, None),
            ("call-read", Some(7), None, false, false, None, Some(2000)),
            // Facts of the wrong type, and a display over its byte limit,
            // are left out rather than guessed.
            ("call-odd", None, None, false, false, None, None),
            ("call-flagged", None, None, false, true, None, None),
        ]
    );
}

#[test]
fn a_command_quip_stopped_reports_no_exit_of_its_own() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session);
    // Quip's signal ends a command stopped at its timeout or output limit,
    // so the status it exits with is not the command's own.
    for (call_id, stop) in [
        ("call-timeout", "timed_out"),
        ("call-limit", "output_limit"),
    ] {
        let mut content = json!({"exit_code": 137, "timed_out": false, "output_limit": false});
        content[stop] = true.into();
        settled(&mut store, &run, call_id, "bash", true, content);
    }
    settled(
        &mut store,
        &run,
        "call-exit",
        "bash",
        true,
        json!({"exit_code": 137, "timed_out": false, "output_limit": false}),
    );
    let (summaries, _) = store
        .tool_summaries(
            session.id,
            &ids(&["call-timeout", "call-limit", "call-exit"]),
        )
        .unwrap();
    assert_eq!(
        summaries
            .iter()
            .map(|summary| (
                summary.call_id.as_str(),
                summary.exit_code,
                summary.uncertain
            ))
            .collect::<Vec<_>>(),
        [
            ("call-timeout", None, false),
            ("call-limit", None, false),
            ("call-exit", Some(137), false)
        ]
    );
}

/// A `bash` call whose command moved into a background job settles with a
/// provisional result that names the job; the command is still running, so
/// it has no exit, and only the shell's own result is read as one.
#[test]
fn a_command_that_detached_names_its_background_job() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session);
    let job = JobId::new();
    let detached = |job: Value| {
        json!({
            "status": "detached",
            "job": job,
            "pid": 4242,
            "output_so_far": "Compiling quip\n",
            "note": JOB_DETACHED_NOTE,
            "outcome_unknown": false,
            "wall_time_seconds": 10.0,
        })
    };
    settled(
        &mut store,
        &run,
        "call-detached",
        "bash",
        false,
        detached(json!(job)),
    );
    settled(
        &mut store,
        &run,
        "call-bad-job",
        "bash",
        false,
        detached(json!("job-1")),
    );
    settled(
        &mut store,
        &run,
        "call-other-tool",
        "mcp__jobs__start",
        false,
        detached(json!(job)),
    );
    let mut finished = detached(json!(job));
    finished["status"] = "exited".into();
    finished["exit_code"] = 0.into();
    settled(&mut store, &run, "call-finished", "bash", false, finished);
    let (summaries, _) = store
        .tool_summaries(
            session.id,
            &ids(&[
                "call-detached",
                "call-bad-job",
                "call-other-tool",
                "call-finished",
            ]),
        )
        .unwrap();
    assert_eq!(
        summaries
            .iter()
            .map(|summary| (
                summary.call_id.as_str(),
                summary.job,
                summary.exit_code,
                summary.uncertain
            ))
            .collect::<Vec<_>>(),
        [
            ("call-detached", Some(job), None, false),
            ("call-bad-job", None, None, false),
            ("call-other-tool", None, None, false),
            ("call-finished", None, Some(0), false),
        ]
    );
    assert_eq!(summaries[0].wall_ms, Some(10_000));
    assert_eq!(summaries[0].is_error, Some(false));
}

#[test]
fn older_invocations_count_lines_only_from_fields_that_counted_the_same_lines() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session);
    // Structured content as the tools recorded it before display facts.
    // `display_complete_lines` counts the text the model was shown: notices
    // and context lines included, and only the kept part of cut output.
    let cases = [
        (
            "grep-none",
            "grep",
            json!({"matches": 0, "match_limit_reached": false, "display_truncated": false, "display_lines": 1, "display_complete_lines": 1}),
            Some(0),
        ),
        (
            "grep-context",
            "grep",
            json!({"matches": 2, "match_limit_reached": true, "display_truncated": false, "display_lines": 9, "display_complete_lines": 9}),
            Some(2),
        ),
        (
            "find-incomplete",
            "find",
            json!({"matches": 3, "incomplete": true, "display_truncated": false, "display_complete_lines": 5}),
            Some(3),
        ),
        (
            "ls-empty",
            "ls",
            json!({"entries": 0, "display_truncated": false, "display_complete_lines": 1}),
            Some(0),
        ),
        (
            "ls-entries",
            "ls",
            json!({"entries": 4, "entry_limit_reached": true, "display_truncated": false, "display_complete_lines": 6}),
            Some(4),
        ),
        (
            "bash-whole",
            "bash",
            json!({"exit_code": 0, "display_truncated": false, "display_complete_lines": 12}),
            Some(12),
        ),
        (
            "bash-cut",
            "bash",
            json!({"exit_code": 0, "display_truncated": true, "display_lines": 2000, "display_complete_lines": 1999}),
            None,
        ),
        (
            "bash-unsure",
            "bash",
            json!({"exit_code": 0, "display_complete_lines": 4}),
            None,
        ),
        (
            "read-cut",
            "read",
            json!({"lines_read": 3000, "display_truncated": true, "display_complete_lines": 1999}),
            Some(1999),
        ),
        (
            "read-bytes",
            "read",
            json!({"byte_offset": 0, "next_byte_offset": 10, "display_truncated": false, "display_complete_lines": 3}),
            None,
        ),
        (
            "read-image",
            "read",
            json!({"media_type": "image/png", "source_bytes": 10}),
            None,
        ),
        (
            "fetch",
            "web_fetch",
            json!({"display_truncated": false, "display_complete_lines": 5}),
            None,
        ),
        (
            "mcp",
            "mcp__docs__search",
            json!({"display_truncated": false, "display_complete_lines": 5}),
            None,
        ),
        // A result with display facts is not counted from other fields.
        (
            "grep-new",
            "grep",
            json!({"matches": 3, "display": {}}),
            None,
        ),
    ];
    for (call_id, name, structured, _) in &cases {
        settled(&mut store, &run, call_id, name, false, structured.clone());
    }
    let call_ids = cases.iter().map(|case| case.0).collect::<Vec<_>>();
    let (summaries, more) = store.tool_summaries(session.id, &ids(&call_ids)).unwrap();
    assert!(more.is_empty());
    assert_eq!(
        summaries
            .iter()
            .map(|summary| (summary.call_id.as_str(), summary.lines))
            .collect::<Vec<_>>(),
        cases
            .iter()
            .map(|(call_id, _, _, lines)| (*call_id, *lines))
            .collect::<Vec<_>>()
    );
}

fn append(store: &mut Store, session: &Session, run: Option<&Run>, message: Message) -> NodeId {
    let branch = store.get_branch(session.active_branch).unwrap();
    let id = NodeId::new();
    execute(
        store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id,
            payload: NodePayload::Message(message),
            lease: run.map(Run::lease),
            consume_mail: None,
        },
    );
    id
}

fn copy(store: &mut Store, source: &Session, target: SessionForkTarget) -> Session {
    let source = store.get_session(source.id).unwrap();
    let branch = store.get_branch(source.active_branch).unwrap();
    match execute(
        store,
        Command::ForkSession {
            source_session_id: source.id,
            expected_revision: source.metadata_revision,
            expected_context_revision: branch.context_revision,
            target,
            id: SessionId::new(),
            branch_id: BranchId::new(),
            cwd: None,
            environment: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

/// A turn that makes one call with this outcome and finishes.
fn turn(store: &mut Store, session: &Session, call_id: &str, name: &str, structured: Value) {
    append(store, session, None, Message::text(Role::User, "go on"));
    let run = begin(store, session);
    append(
        store,
        session,
        Some(&run),
        Message {
            content: vec![ContentBlock::tool_call(
                call_id,
                name,
                json!({"path": "src/lib.rs"}),
            )],
            ..Message::text(Role::Assistant, "")
        },
    );
    let tool = prepare(store, &run, call_id, name);
    start(store, &run, &tool);
    let branch = store.get_branch(session.active_branch).unwrap();
    execute(
        store,
        Command::SettleToolAndAppend {
            lease: run.lease(),
            id: tool.id,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text("done")],
                is_error: false,
                structured_content: structured,
            },
            expected_revision: branch.context_revision,
            node_id: NodeId::new(),
        },
    );
    execute(
        store,
        Command::SetRunState {
            lease: run.lease(),
            state: RunState::Completed,
            reason: None,
        },
    );
}

#[test]
fn forks_and_clones_find_the_calls_they_copied_in_the_chat_they_came_from() {
    let mut store = Store::in_memory().unwrap();
    let source = create(&mut store);
    let patch = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";
    turn(
        &mut store,
        &source,
        "call_x",
        "edit",
        json!({"patch": patch, "display": {"added": 1, "removed": 1, "hunks": 1}}),
    );
    let next = append(&mut store, &source, None, Message::text(Role::User, "next"));
    let (original, _) = store.tool_summaries(source.id, &ids(&["call_x"])).unwrap();
    assert_eq!(original.len(), 1);
    assert!(original[0].has_patch);
    assert_eq!(
        store
            .checkpoint_tools(source.id, &ids(&["call_x"]))
            .unwrap(),
        original
    );

    // Copies take the call's node, with its ID, but not its invocation.
    let clone = copy(&mut store, &source, SessionForkTarget::ActiveLeaf);
    let fork = copy(&mut store, &source, SessionForkTarget::BeforeUser(next));
    let clone_of_fork = copy(&mut store, &fork, SessionForkTarget::ActiveLeaf);
    for chat in [&clone, &fork, &clone_of_fork] {
        assert!(
            store
                .checkpoint_tools(chat.id, &ids(&["call_x"]))
                .unwrap()
                .is_empty()
        );
        let nodes = store.read_branch(chat.active_branch, None, 10).unwrap();
        assert!(nodes.iter().any(|node| matches!(
            &node.payload,
            NodePayload::Message(message) if message.content.iter().any(|block| matches!(
                block,
                ContentBlock::ToolCall { call_id, .. } if call_id == "call_x"
            ))
        )));
        assert_eq!(
            store.tool_summaries(chat.id, &ids(&["call_x"])).unwrap(),
            (original.clone(), Vec::new())
        );
    }

    // A copy's own calls are found in the copy, and never in its source.
    turn(
        &mut store,
        &fork,
        "call_y",
        "write",
        json!({"display": {"lines": 3, "created": true}}),
    );
    let (summaries, _) = store
        .tool_summaries(fork.id, &ids(&["call_y", "call_x", "call_missing"]))
        .unwrap();
    assert_eq!(
        summaries
            .iter()
            .map(|summary| (summary.call_id.as_str(), summary.lines))
            .collect::<Vec<_>>(),
        [("call_y", Some(3)), ("call_x", None)]
    );
    assert_eq!(
        store.tool_summaries(source.id, &ids(&["call_y"])).unwrap(),
        (Vec::new(), Vec::new())
    );

    // Copies are followed at most 16 back.
    let mut copies = 2;
    let mut chat = clone_of_fork;
    while copies < 16 {
        chat = copy(&mut store, &chat, SessionForkTarget::ActiveLeaf);
        copies += 1;
    }
    assert_eq!(
        store.tool_summaries(chat.id, &ids(&["call_x"])).unwrap().0,
        original
    );
    let chat = copy(&mut store, &chat, SessionForkTarget::ActiveLeaf);
    assert_eq!(
        store.tool_summaries(chat.id, &ids(&["call_x"])).unwrap(),
        (Vec::new(), Vec::new())
    );
}

#[test]
fn a_call_whose_outcome_is_unknown_is_uncertain() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session);
    // A read-only call that a stop interrupts settles as interrupted, since
    // it has no effect to reconcile; a mutating one's outcome is unknown.
    let tool = prepare_with(&mut store, &run, "call-lost", "bash", EffectKind::Mutating);
    start(&mut store, &run, &tool);
    let (summaries, _) = store
        .tool_summaries(session.id, &ids(&["call-lost"]))
        .unwrap();
    assert_eq!(summaries[0].state, ToolState::Started);
    assert!(!summaries[0].uncertain);

    execute(
        &mut store,
        Command::MarkToolUncertain {
            lease: run.lease(),
            id: tool.id,
            reason: "the daemon stopped".into(),
        },
    );
    let (summaries, _) = store
        .tool_summaries(session.id, &ids(&["call-lost"]))
        .unwrap();
    assert_eq!(summaries[0].state, ToolState::OutcomeUnknown);
    assert!(summaries[0].uncertain);
    assert_eq!(summaries[0].is_error, None);
}

#[test]
fn requests_are_limited_to_256_ids_and_answers_to_64_kib() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session);
    let call_ids = (0..MAX_TOOL_SUMMARY_IDS)
        .map(|index| format!("{index:03}{}", "c".repeat(1000)))
        .collect::<Vec<_>>();
    let name = "n".repeat(1024);
    for call_id in &call_ids {
        prepare(&mut store, &run, call_id, &name);
    }

    let mut too_many = call_ids.clone();
    too_many.push("one more".into());
    assert!(matches!(
        store.tool_summaries(session.id, &too_many),
        Err(StoreError::Invalid(_))
    ));

    let (summaries, more) = store.tool_summaries(session.id, &call_ids).unwrap();
    let bytes = summaries
        .iter()
        .map(|summary| serde_json::to_vec(summary).unwrap().len() + 1)
        .sum::<usize>();
    assert!(bytes <= MAX_TOOL_SUMMARY_BYTES, "{bytes}");
    assert!(summaries.len() > 1 && !more.is_empty());
    assert_eq!(summaries.len() + more.len(), call_ids.len());
    let answered = summaries
        .iter()
        .map(|summary| summary.call_id.clone())
        .chain(more.iter().cloned())
        .collect::<Vec<_>>();
    assert_eq!(answered, call_ids);

    // The IDs left over are answered when asked again.
    let (rest, more) = store.tool_summaries(session.id, &more).unwrap();
    assert_eq!(rest.len() + more.len(), call_ids.len() - summaries.len());
    assert_eq!(rest[0].call_id, call_ids[summaries.len()]);
}
