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
    match execute(
        store,
        Command::PrepareTool {
            lease: run.lease(),
            id: ToolInvocationId::new(),
            call_id: call_id.into(),
            name: name.into(),
            arguments: json!({"path": "src/lib.rs", "content": "x".repeat(4096)}),
            effect: EffectKind::ReadOnly,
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
                name: "write".into(),
                state: ToolState::Settled,
                is_error: Some(false),
                uncertain: false,
                exit_code: None,
                wall_ms: None,
                lines: Some(12),
                diff: None,
                created: Some(true),
                has_patch: false,
            },
            ToolSummary {
                call_id: "call-shell".into(),
                tool_id: shell.id,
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
            },
            ToolSummary {
                call_id: "call-pending".into(),
                tool_id: pending.id,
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
            },
            ToolSummary {
                call_id: "call-edit".into(),
                tool_id: edit.id,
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
        json!({"display_complete_lines": 7, "wall_time_seconds": 2}),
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
fn a_call_whose_outcome_is_unknown_is_uncertain() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store);
    let run = begin(&mut store, &session);
    let tool = prepare(&mut store, &run, "call-lost", "bash");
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
