//! The Codex reader against synthetic fixtures in
//! `fixtures/interchange/codex`. Set `QUIP_BLESS_FIXTURES=1` to rewrite the
//! expected files after a deliberate change, then review the diff.

use quip_external_session::{
    codex::read::{
        Confirmation, Item, ItemKind, OutputPart, ReadOptions, Rollout, read, recorded_head,
    },
    lines::{LineLimits, ReadError, WindowLimits, sha256_hex},
};
use serde_json::{Value, json};
use std::path::PathBuf;

const THREAD: &str = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b";

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/interchange/codex")
}

fn digest_item(item: &Item) -> Value {
    let kind = match &item.kind {
        ItemKind::Prompt {
            text,
            image_urls,
            confirmation,
        } => json!({
            "prompt": text,
            "images": image_urls.len(),
            "confirmation": format!("{confirmation:?}"),
        }),
        ItemKind::GoalContinue { text } => json!({"goal_continue": text}),
        ItemKind::Assistant { text, phase } => json!({"assistant": text, "phase": phase}),
        ItemKind::AgentMessage { author, text } => json!({"agent": author, "text": text}),
        ItemKind::Reasoning { text } => json!({"reasoning": text}),
        ItemKind::FunctionCall {
            call_id,
            name,
            namespace,
            arguments,
        } => json!({"call": call_id, "name": name, "namespace": namespace, "arguments": arguments}),
        ItemKind::CustomToolCall {
            call_id,
            name,
            input,
        } => json!({"custom_call": call_id, "name": name, "input": input}),
        ItemKind::LocalShellCall { call_id, action } => {
            json!({"local_shell": call_id, "action": action})
        }
        ItemKind::ToolOutput {
            call_id,
            parts,
            custom,
        } => json!({
            "output": call_id,
            "custom": custom,
            "parts": parts.iter().map(|part| match part {
                OutputPart::Text(text) => json!({"text": text}),
                OutputPart::Image { url } => json!({"image_bytes": url.len()}),
                OutputPart::Unsupported { kind } => json!({"unsupported": kind}),
            }).collect::<Vec<_>>(),
        }),
        ItemKind::Note { text } => json!({"note": text}),
        ItemKind::Model { model, effort } => json!({"model": model, "effort": effort}),
        ItemKind::Usage(usage) => json!({
            "usage": [usage.input_tokens, usage.cached_input_tokens, usage.output_tokens,
                      usage.reasoning_output_tokens, usage.total_tokens],
        }),
        ItemKind::Aborted { reason } => json!({"aborted": reason}),
    };
    json!({
        "line": item.line.number,
        "timestamp_ms": item.timestamp_ms,
        "turn": item.turn,
        "kind": kind,
    })
}

fn digest(rollout: &Rollout) -> Value {
    let stats = rollout.stats;
    let meta = &rollout.meta;
    json!({
        "meta": {
            "thread_id": meta.thread_id,
            "cwd": meta.cwd,
            "originator": meta.originator,
            "cli_version": meta.cli_version,
            "model_provider": meta.model_provider,
            "source": meta.source,
            "forked_from_id": meta.forked_from_id,
            "git_branch": meta.git_branch,
            "model": meta.model,
            "subagent": meta.subagent,
        },
        "items": rollout.items.iter().map(digest_item).collect::<Vec<_>>(),
        "turns": rollout.turns.iter().map(|turn| json!([turn.turn_id, turn.complete, turn.aborted])).collect::<Vec<_>>(),
        "prior": rollout.prior.as_ref().map(|prior| json!({
            "text": prior.text,
            "timestamp_ms": prior.timestamp_ms,
            "line": prior.line.number,
        })),
        "compacted": rollout.compacted.iter().map(|prompt| json!([prompt.timestamp_ms, prompt.text, prompt.tool_calls])).collect::<Vec<_>>(),
        "unmaterialized": rollout.unmaterialized.iter().map(|prompt| json!([prompt.timestamp_ms, prompt.text, prompt.tool_calls])).collect::<Vec<_>>(),
        "goals": rollout.goals,
        "stats": {
            "lines": stats.lines,
            "blank_lines": stats.blank_lines,
            "invalid_lines": stats.invalid_lines,
            "oversized_lines": stats.oversized_lines,
            "partial_last_line": stats.partial_last_line,
            "unknown_types": stats.unknown_types,
            "metadata_lines": stats.metadata_lines,
            "harness_items": stats.harness_items,
            "rollbacks": stats.rollbacks,
            "rolled_back_items": stats.rolled_back_items,
            "compacted_items": stats.compacted_items,
            "encrypted_compactions": stats.encrypted_compactions,
            "encrypted_items": stats.encrypted_items,
            "empty_reasoning": stats.empty_reasoning,
            "confirmed_prompts": stats.confirmed_prompts,
            "mismatched_prompts": stats.mismatched_prompts,
            "unmatched_confirmations": stats.unmatched_confirmations,
            "thread_id_mismatch": stats.thread_id_mismatch,
        },
    })
}

fn options() -> ReadOptions {
    ReadOptions {
        expected_thread_id: Some(THREAD.to_owned()),
        ..ReadOptions::default()
    }
}

fn check_fixture(name: &str) -> Rollout {
    let input = std::fs::read(fixture_dir().join(format!("{name}.input.jsonl"))).unwrap();
    let rollout = read(&input, &options()).unwrap();
    let actual = digest(&rollout);
    let expected_path = fixture_dir().join(format!("{name}.expected.json"));
    if std::env::var_os("QUIP_BLESS_FIXTURES").is_some() {
        let mut text = serde_json::to_string_pretty(&actual).unwrap();
        text.push('\n');
        std::fs::write(&expected_path, text).unwrap();
    }
    let expected: Value =
        serde_json::from_str(&std::fs::read_to_string(&expected_path).unwrap()).unwrap();
    assert_eq!(actual, expected, "{name} differs from its expected digest");
    let lines: Vec<&[u8]> = input.split(|byte| *byte == b'\n').collect();
    for item in &rollout.items {
        assert_eq!(
            item.line.sha256,
            sha256_hex(lines[item.line.number as usize - 1]),
            "{name} line {} hash",
            item.line.number
        );
    }
    rollout
}

fn prompts(rollout: &Rollout) -> Vec<(&str, Confirmation)> {
    rollout
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Prompt {
                text, confirmation, ..
            } => Some((text.as_str(), *confirmation)),
            _ => None,
        })
        .collect()
}

#[test]
fn legacy_rollouts_confirm_prompts_with_user_message_events() {
    let rollout = check_fixture("legacy");
    assert_eq!(
        prompts(&rollout),
        [
            ("List the files in the repo.", Confirmation::UserMessage),
            ("Show the README.", Confirmation::UserMessage),
        ]
    );
    // The older `{content, success}` output object yields its text.
    assert!(rollout.items.iter().any(|item| matches!(
        &item.kind,
        ItemKind::ToolOutput { parts, .. } if parts == &[OutputPart::Text("# Demo\n".into())]
    )));
    assert!(rollout.turns.is_empty());
}

#[test]
fn paginated_rollouts_confirm_prompts_with_item_completed_events() {
    let rollout = check_fixture("paginated");
    assert_eq!(
        prompts(&rollout),
        [
            (
                "Add a test for the parser.\nKeep it small.",
                Confirmation::ItemCompleted
            ),
            ("Run it.", Confirmation::ItemCompleted),
        ]
    );
    // Only the last token count of a turn is kept.
    let usages = rollout
        .items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::Usage(_)))
        .count();
    assert_eq!(usages, 1);
    assert_eq!(rollout.stats.empty_reasoning, 1);
    assert_eq!(rollout.meta.model.as_deref(), Some("gpt-5.5"));
}

#[test]
fn response_item_only_rollouts_fall_back_to_the_prefix_filter() {
    let rollout = check_fixture("response-item-only");
    assert_eq!(
        prompts(&rollout),
        [("Rename foo to bar.", Confirmation::PrefixOnly)]
    );
}

#[test]
fn injected_context_and_transfer_markers_are_spliced_out() {
    let rollout = check_fixture("injected");
    assert_eq!(
        prompts(&rollout),
        [("  Explain the build.", Confirmation::ItemCompleted)]
    );
    // 13 injected prefixes, a transfer marker, a system message and tools.
    assert_eq!(rollout.stats.harness_items, 16);
}

#[test]
fn ide_requests_keep_their_text_and_index_the_request() {
    let rollout = check_fixture("ide-request");
    let (text, _) = prompts(&rollout)[0];
    assert!(text.starts_with("# Context from my IDE setup:"));
    assert!(text.ends_with("Why does parse() fail on empty input?"));
    assert_eq!(rollout.meta.source.as_deref(), Some("vscode"));
}

#[test]
fn goal_auto_continues_are_notes_and_goals_are_collected() {
    let rollout = check_fixture("goal");
    assert_eq!(prompts(&rollout).len(), 1);
    assert!(
        rollout
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::GoalContinue { .. }))
    );
    assert_eq!(rollout.goals, ["Make all tests pass"]);
}

#[test]
fn compacted_records_with_a_message_cut_history() {
    let rollout = check_fixture("compacted-message");
    let prior = rollout.prior.as_ref().unwrap();
    assert_eq!(prior.text, "The user set up CI and asked for a lint job.");
    let compacted: Vec<(&str, u32)> = rollout
        .compacted
        .iter()
        .map(|prompt| (prompt.text.as_str(), prompt.tool_calls))
        .collect();
    assert_eq!(compacted, [("Set up CI.", 1)]);
    assert_eq!(
        prompts(&rollout),
        [
            ("Add a lint job.", Confirmation::ItemCompleted),
            ("Thanks.", Confirmation::ItemCompleted)
        ]
    );
}

#[test]
fn compacted_records_without_a_message_use_the_replacement_summary() {
    let rollout = check_fixture("compacted-history");
    assert_eq!(
        rollout.prior.as_ref().unwrap().text,
        "Profiling found JSON encoding hot."
    );
    assert_eq!(rollout.compacted.len(), 1);
}

#[test]
fn threads_started_from_a_checkpoint_index_its_retained_prompts() {
    let rollout = check_fixture("checkpoint-start");
    assert_eq!(
        rollout.prior.as_ref().unwrap().text,
        "The parser was rewritten; two tests remain."
    );
    let compacted: Vec<&str> = rollout
        .compacted
        .iter()
        .map(|prompt| prompt.text.as_str())
        .collect();
    assert_eq!(compacted, ["Rewrite the parser.", "Now fix the tests."]);
    assert!(
        rollout
            .compacted
            .iter()
            .all(|prompt| prompt.timestamp_ms.is_none())
    );
}

#[test]
fn encrypted_only_compactions_are_ignored() {
    let rollout = check_fixture("encrypted-compaction");
    assert!(rollout.prior.is_none());
    assert!(rollout.compacted.is_empty());
    assert_eq!(rollout.stats.encrypted_compactions, 1);
    assert_eq!(rollout.stats.encrypted_items, 1);
    assert_eq!(prompts(&rollout).len(), 2);
}

#[test]
fn aborted_turns_are_marked() {
    let rollout = check_fixture("aborted");
    assert_eq!(rollout.turns[0].aborted.as_deref(), Some("interrupted"));
    assert!(!rollout.turns[0].complete);
    assert!(rollout.turns[1].complete);
    assert!(rollout.items.iter().any(|item| matches!(
        &item.kind,
        ItemKind::Aborted { reason } if reason.as_deref() == Some("interrupted")
    )));
}

#[test]
fn namespaced_calls_keep_name_and_namespace_apart() {
    let rollout = check_fixture("namespaced");
    assert!(rollout.items.iter().any(|item| matches!(
        &item.kind,
        ItemKind::FunctionCall { name, namespace, .. }
            if name == "search_issues" && namespace.as_deref() == Some("mcp__tracker")
    )));
    assert!(rollout.items.iter().any(|item| matches!(
        &item.kind,
        ItemKind::Note { text } if text == "[web search: rust flaky test retry]"
    )));
}

#[test]
fn rollbacks_drop_the_newest_user_turns() {
    let rollout = check_fixture("rollback");
    let texts: Vec<&str> = prompts(&rollout).iter().map(|(text, _)| *text).collect();
    assert_eq!(texts, ["Write a haiku.", "Make it about tea."]);
    assert_eq!(rollout.stats.rollbacks, 1);
    assert_eq!(rollout.stats.rolled_back_items, 2);
    assert_eq!(rollout.stats.unmatched_confirmations, 0);
}

#[test]
fn mismatches_are_reported_without_dropping_prompts() {
    let rollout = check_fixture("mismatch");
    assert_eq!(
        prompts(&rollout),
        [("Check the version.", Confirmation::Mismatch)]
    );
    assert!(rollout.stats.thread_id_mismatch);
    assert_eq!(rollout.stats.unmatched_confirmations, 1);
}

fn line(kind: &str, payload: Value) -> String {
    json!({"timestamp": "2026-12-02T09:00:00Z", "type": kind, "payload": payload}).to_string()
}

fn prompt_turn(text: &str, filler: usize) -> String {
    [
        line(
            "response_item",
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}),
        ),
        line(
            "response_item",
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "x".repeat(filler)}]}),
        ),
    ]
    .join("\n")
}

#[test]
fn a_split_request_is_materialized_or_indexed_once_with_its_whole_tail() {
    let request = "first\n".repeat(120);
    let prompt = line(
        "response_item",
        json!({"type": "message", "role": "user", "content": request}),
    );
    let call = |id: &str| {
        line(
            "response_item",
            json!({"type": "function_call", "call_id": id, "name": "read"}),
        )
    };
    let input = [
        line("event_msg", json!({"type": "task_started"})),
        prompt.clone(),
        line(
            "event_msg",
            json!({"type": "user_message", "message": request}),
        ),
        call("before"),
        line("compacted", json!({"message": "First checkpoint."})),
        line("compacted", json!({"message": "Latest checkpoint."})),
        call("after"),
        line("event_msg", json!({"type": "task_complete"})),
        prompt_turn("second", 10),
    ]
    .join("\n");
    let full = read(input.as_bytes(), &ReadOptions::default()).unwrap();
    assert_eq!(full.prior.as_ref().unwrap().text, "Latest checkpoint.");
    assert!(full.compacted.is_empty());
    assert_eq!(
        prompts(&full)[0],
        (request.as_str(), Confirmation::UserMessage)
    );
    assert_eq!(full.items[0].turn, Some(0));
    assert_eq!(full.items[0].line.number, 2);
    assert_eq!(full.items[0].line.sha256, sha256_hex(prompt.as_bytes()));
    assert_eq!(full.items[1].line.number, 7);

    // The request itself pushes the older turn past either limit.
    for window in [
        WindowLimits {
            max_entries: 3,
            max_bytes: u64::MAX,
        },
        WindowLimits {
            max_entries: 100,
            max_bytes: 800,
        },
    ] {
        let options = ReadOptions {
            window,
            ..ReadOptions::default()
        };
        let short = read(input.as_bytes(), &options).unwrap();
        assert!(short.compacted.is_empty());
        assert_eq!(short.unmaterialized.len(), 1);
        assert_eq!(short.unmaterialized[0].tool_calls, 2);
        assert_eq!(prompts(&short), [("second", Confirmation::Mismatch)]);
        assert_eq!(short.items.len(), 2);
    }
}

#[test]
fn a_compaction_requires_visible_work_in_the_same_task_to_carry_a_prompt() {
    let start = line(
        "event_msg",
        json!({"type": "task_started", "turn_id": "same"}),
    );
    let cut = line("compacted", json!({"message": "Checkpoint."}));
    let old = prompt_turn("old", 1);
    let response = prompt_turn("new", 1);
    let reply = response.lines().last().unwrap();
    let encrypted = line("response_item", json!({"type": "reasoning", "summary": []}));
    let context = line("turn_context", json!({"model": "test"}));
    let aborted = line("event_msg", json!({"type": "turn_aborted"}));
    let rollback = line(
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": 1}),
    );
    let mail = line("inter_agent_communication", json!({"content": "new task"}));
    for input in [
        format!("{old}\n{cut}\n{reply}"),
        format!("{start}\n{old}\n{cut}\n{start}\n{reply}"),
        format!("{start}\n{old}\n{cut}\n{context}\n{encrypted}\n{aborted}"),
        format!("{start}\n{old}\n{cut}\n{mail}\n{reply}"),
        format!("{start}\n{old}\n{mail}\n{cut}\n{reply}"),
        format!("{start}\n{old}\n{cut}\n{response}"),
        format!("{start}\n{old}\n{cut}\n{response}\n{rollback}"),
    ] {
        let rollout = read(input.as_bytes(), &ReadOptions::default()).unwrap();
        assert_eq!(rollout.compacted.len(), 1);
        assert_eq!(rollout.compacted[0].text, "old");
        assert!(prompts(&rollout).iter().all(|(text, _)| *text != "old"));
    }
}

#[test]
fn turns_older_than_the_window_become_index_lines() {
    let input = [
        prompt_turn("first", 2000),
        prompt_turn("second", 2000),
        prompt_turn("third", 10),
    ]
    .join("\n");
    let rollout = read(
        input.as_bytes(),
        &ReadOptions {
            window: WindowLimits {
                max_entries: 100,
                max_bytes: 3000,
            },
            ..ReadOptions::default()
        },
    )
    .unwrap();
    let older: Vec<&str> = rollout
        .unmaterialized
        .iter()
        .map(|prompt| prompt.text.as_str())
        .collect();
    assert_eq!(older, ["first"]);
    assert_eq!(prompts(&rollout).len(), 2);
}

#[test]
fn line_limits_are_enforced() {
    let input = [prompt_turn("a", 1000), prompt_turn("b", 1)].join("\n");
    let rollout = read(
        input.as_bytes(),
        &ReadOptions {
            lines: LineLimits {
                max_line_bytes: 500,
                max_lines: 10,
            },
            ..ReadOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rollout.stats.oversized_lines, 1);
    let error = read(
        input.as_bytes(),
        &ReadOptions {
            lines: LineLimits {
                max_line_bytes: 10_000,
                max_lines: 3,
            },
            ..ReadOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(error, ReadError::TooManyLines { limit: 3 });
}

#[test]
fn session_meta_account_fields_are_not_read() {
    // Fields the reader has no struct slot for are skipped unread; an odd
    // shape in one of them does not hide the rest of the line.
    let input = line(
        "session_meta",
        json!({"id": THREAD, "cwd": "/w", "account_id": {"deep": [1, 2]},
               "base_instructions": {"text": "long"}, "source": {"subagent": {"parent": "x"}}}),
    );
    let rollout = read(input.as_bytes(), &ReadOptions::default()).unwrap();
    assert_eq!(rollout.meta.thread_id.as_deref(), Some(THREAD));
    assert_eq!(rollout.meta.source.as_deref(), Some("subagent"));
    assert!(rollout.meta.subagent);
}

#[test]
fn hostile_lines_do_not_panic() {
    let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    let deep_payload = format!(
        "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":{}}}}}",
        "[".repeat(5_000) + &"]".repeat(5_000)
    );
    let mut soup = Vec::new();
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let alphabet = b"{}[]\":,\\ntrue0123456789.-eE \n";
    for _ in 0..20_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        soup.push(alphabet[(state % alphabet.len() as u64) as usize]);
    }
    let cases: Vec<Vec<u8>> = vec![
        deep.into_bytes(),
        deep_payload.into_bytes(),
        b"{\"type\":\"event_msg\",\"payload\":{\"type\":\"thread_rolled_back\",\"num_turns\":18446744073709551615}}".to_vec(),
        b"{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"turn_aborted\"}}".to_vec(),
        b"{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"output\":{\"content\":{\"content\":[1]}}}}".to_vec(),
        b"{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"text\":7},{\"image_url\":null}]}}".to_vec(),
        b"{\"type\":\"compacted\",\"payload\":{\"message\":7,\"replacement_history\":\"x\"}}".to_vec(),
        b"{\"type\":7,\"payload\":[]}\n\xff\xfe\n{\"timestamp\":\"9999-99-99\",\"type\":\"turn_context\",\"payload\":{\"model\":[1]}}".to_vec(),
        format!("{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"{}\"}}}}", "y".repeat(9 * 1024 * 1024)).into_bytes(),
        soup,
    ];
    for case in cases {
        let _ = read(&case, &ReadOptions::default());
    }
}

#[test]
fn a_partial_last_line_is_counted() {
    let input = format!(
        "{}\n{{\"type\":\"response_item\",\"payload\":{{\"type\":\"mess",
        prompt_turn("a", 1)
    );
    let rollout = read(input.as_bytes(), &ReadOptions::default()).unwrap();
    assert!(rollout.stats.partial_last_line);
    assert_eq!(rollout.stats.invalid_lines, 0);
}

/// Reads the files listed (one path per line) in `QUIP_INTERCHANGE_SMOKE`
/// with both readers and prints only counts. Run by hand against local
/// transcripts; nothing of their content is printed or kept.
#[test]
#[ignore = "reads local transcripts named in QUIP_INTERCHANGE_SMOKE"]
fn local_transcripts_read_without_panicking() {
    let Some(list) = std::env::var_os("QUIP_INTERCHANGE_SMOKE") else {
        return;
    };
    for path in std::env::split_paths(&list) {
        let bytes = std::fs::read(&path).unwrap();
        if path.to_string_lossy().contains("rollout-") {
            let rollout = read(&bytes, &ReadOptions::default()).unwrap();
            let stats = rollout.stats;
            println!(
                "codex items={} prior={} compacted={} unmaterialized={} invalid={} unknown={} harness={} confirmed={} mismatched={} unmatched={} rollbacks={} encrypted={}",
                rollout.items.len(),
                rollout.prior.is_some(),
                rollout.compacted.len(),
                rollout.unmaterialized.len(),
                stats.invalid_lines,
                stats.unknown_types,
                stats.harness_items,
                stats.confirmed_prompts,
                stats.mismatched_prompts,
                stats.unmatched_confirmations,
                stats.rollbacks,
                stats.encrypted_compactions,
            );
        } else {
            let transcript = quip_external_session::claude::read::read(
                &bytes,
                &quip_external_session::claude::read::ReadOptions::default(),
            )
            .unwrap();
            let stats = transcript.stats;
            println!(
                "claude entries={} prior={} compacted={} unmaterialized={} invalid={} unknown={} spliced={} branches={} merged={} recovered={} broken={}",
                transcript.entries.len(),
                transcript.prior.is_some(),
                transcript.compacted.len(),
                transcript.unmaterialized.len(),
                stats.invalid_lines,
                stats.unknown_types,
                stats.harness_spliced,
                stats.other_branches,
                stats.merged_entries,
                stats.recovered_results,
                stats.broken_links,
            );
        }
    }
}

#[test]
fn contextual_fragments_are_harness_context_not_prompts() {
    let rollout = check_fixture("contextual");
    assert_eq!(
        prompts(&rollout),
        [
            ("Fix the flaky test.", Confirmation::ItemCompleted),
            (
                "<skill> tags confuse me; what are they?",
                Confirmation::ItemCompleted
            ),
        ]
    );
    // Shell commands, notifications, internal context, skills, external
    // context, hook prompts, the three legacy warnings, a message with one
    // contextual item and a summary recorded as a user message.
    assert_eq!(rollout.stats.harness_items, 13);
}

#[test]
fn agent_messages_and_inter_agent_mail_start_turns_a_rollback_drops() {
    let rollout = check_fixture("agent-rollback");
    let texts: Vec<String> = rollout
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Prompt { text, .. } => Some(format!("user: {text}")),
            ItemKind::Assistant { text, .. } => Some(format!("assistant: {text}")),
            ItemKind::AgentMessage { author, text } => Some(format!("{author}: {text}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        [
            "user: Plan the migration.",
            "assistant: Here is the plan.",
            "/root/worker: Worker finished the schema step.",
            "assistant: Noted the schema step.",
            "user: Write the changelog.",
            "assistant: Changelog written.",
        ]
    );
    assert_eq!(rollout.stats.rollbacks, 1);
}

#[test]
fn inter_agent_mail_reads_as_an_agent_message() {
    let input = std::fs::read(fixture_dir().join("agent-rollback.input.jsonl")).unwrap();
    // Without the rollback, both kinds of mail are kept as agent messages.
    let input: Vec<u8> = String::from_utf8(input)
        .unwrap()
        .lines()
        .filter(|line| !line.contains("thread_rolled_back"))
        .flat_map(|line| format!("{line}\n").into_bytes())
        .collect();
    let rollout = read(&input, &options()).unwrap();
    let mail: Vec<(&str, &str)> = rollout
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::AgentMessage { author, text } => Some((author.as_str(), text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        mail,
        [
            ("/root/worker", "Worker finished the schema step."),
            ("/root/reviewer", "Reviewer approved the plan."),
            ("/root/tester", "Tests pass on the branch."),
        ]
    );
}

#[test]
fn the_head_scan_reports_the_thread_and_folder_the_reader_parses() {
    let mut checked = 0;
    for entry in std::fs::read_dir(fixture_dir()).unwrap() {
        let path = entry.unwrap().path();
        if !path.to_string_lossy().ends_with(".input.jsonl") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let rollout = read(&bytes, &options()).unwrap();
        assert_eq!(
            recorded_head(&bytes, LineLimits::default()),
            (rollout.meta.thread_id.clone(), rollout.meta.cwd.clone()),
            "{}",
            path.display()
        );
        checked += 1;
    }
    assert!(checked >= 5);
}
