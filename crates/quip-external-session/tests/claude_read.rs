//! The Claude Code reader against synthetic fixtures in
//! `fixtures/interchange/claude`. Set `QUIP_BLESS_FIXTURES=1` to rewrite the
//! expected files after a deliberate change, then review the diff.

use quip_external_session::{
    claude::read::{
        AssistantBlock, Body, Entry, ImageSource, ReadOptions, ResultBlock, Transcript, UserBlock,
        read, recorded_cwd,
    },
    lines::{LineLimits, ReadError, WindowLimits},
};
use serde_json::{Value, json};
use std::path::PathBuf;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/interchange/claude")
}

fn image(source: &ImageSource) -> Value {
    match source {
        ImageSource::Base64 { media_type, data } => {
            json!({"base64": media_type, "bytes": data.len()})
        }
        ImageSource::Url => json!("url"),
        ImageSource::Unsupported { kind } => json!({"unsupported": kind}),
    }
}

fn digest_entry(entry: &Entry) -> Value {
    let body = match &entry.body {
        Body::User { blocks, prompt } => json!({
            "user": blocks.iter().map(|block| match block {
                UserBlock::Text(text) => json!({"text": text}),
                UserBlock::Image(source) => json!({"image": image(source)}),
                UserBlock::Document(source) => json!({"document": image(source)}),
                UserBlock::ToolResult { tool_use_id, content, is_error } => json!({
                    "result": tool_use_id,
                    "error": is_error,
                    "content": content.iter().map(|part| match part {
                        ResultBlock::Text(text) => json!({"text": text}),
                        ResultBlock::Image(source) => json!({"image": image(source)}),
                        ResultBlock::Unsupported { kind } => json!({"unsupported": kind}),
                    }).collect::<Vec<_>>(),
                }),
                UserBlock::Unsupported { kind } => json!({"unsupported": kind}),
            }).collect::<Vec<_>>(),
            "prompt": prompt,
        }),
        Body::Assistant {
            message_id,
            model,
            blocks,
        } => json!({
            "assistant": blocks.iter().map(|block| match block {
                AssistantBlock::Text(text) => json!({"text": text}),
                AssistantBlock::Thinking(text) => json!({"thinking": text}),
                AssistantBlock::RedactedThinking => json!("redacted_thinking"),
                AssistantBlock::ToolUse { id, name, input } => {
                    json!({"tool_use": id, "name": name, "input": input})
                }
                AssistantBlock::ServerTool { name, input } => {
                    json!({"server_tool": name, "input": input})
                }
                AssistantBlock::Unsupported { kind } => json!({"unsupported": kind}),
            }).collect::<Vec<_>>(),
            "message_id": message_id,
            "model": model,
        }),
    };
    json!({
        "uuid": entry.uuid,
        "parent": entry.parent_uuid,
        "lines": entry.lines.iter().map(|line| line.number).collect::<Vec<_>>(),
        "timestamp_ms": entry.timestamp_ms,
        "body": body,
    })
}

fn digest(transcript: &Transcript) -> Value {
    let stats = transcript.stats;
    json!({
        "session_id": transcript.session_id,
        "cwd": transcript.cwd,
        "git_branch": transcript.git_branch,
        "version": transcript.version,
        "entrypoint": transcript.entrypoint,
        "title": transcript.title,
        "head": transcript.head,
        "sidechain": transcript.sidechain,
        "entries": transcript.entries.iter().map(digest_entry).collect::<Vec<_>>(),
        "prior": transcript.prior.as_ref().map(|prior| json!({
            "text": prior.text,
            "timestamp_ms": prior.timestamp_ms,
            "line": prior.line.number,
        })),
        "compacted": transcript.compacted.iter().map(|prompt| json!([prompt.timestamp_ms, prompt.text, prompt.tool_calls])).collect::<Vec<_>>(),
        "unmaterialized": transcript.unmaterialized.iter().map(|prompt| json!([prompt.timestamp_ms, prompt.text, prompt.tool_calls])).collect::<Vec<_>>(),
        "stats": {
            "lines": stats.lines,
            "blank_lines": stats.blank_lines,
            "invalid_lines": stats.invalid_lines,
            "oversized_lines": stats.oversized_lines,
            "partial_last_line": stats.partial_last_line,
            "unknown_types": stats.unknown_types,
            "metadata_lines": stats.metadata_lines,
            "unlinked_lines": stats.unlinked_lines,
            "duplicate_uuids": stats.duplicate_uuids,
            "broken_links": stats.broken_links,
            "sidechain_entries": stats.sidechain_entries,
            "harness_spliced": stats.harness_spliced,
            "other_branches": stats.other_branches,
            "merged_entries": stats.merged_entries,
            "recovered_results": stats.recovered_results,
            "compacted_entries": stats.compacted_entries,
            "agent_calls": stats.agent_calls,
        },
    })
}

fn check_fixture(name: &str) -> Transcript {
    let input = std::fs::read(fixture_dir().join(format!("{name}.input.jsonl"))).unwrap();
    let transcript = read(&input, &ReadOptions::default()).unwrap();
    let actual = digest(&transcript);
    let expected_path = fixture_dir().join(format!("{name}.expected.json"));
    if std::env::var_os("QUIP_BLESS_FIXTURES").is_some() {
        let mut text = serde_json::to_string_pretty(&actual).unwrap();
        text.push('\n');
        std::fs::write(&expected_path, text).unwrap();
    }
    let expected: Value =
        serde_json::from_str(&std::fs::read_to_string(&expected_path).unwrap()).unwrap();
    assert_eq!(actual, expected, "{name} differs from its expected digest");
    // Every converted line carries the digest of exactly that line.
    let lines: Vec<&[u8]> = input.split(|byte| *byte == b'\n').collect();
    for entry in &transcript.entries {
        for line in &entry.lines {
            let bytes = lines[line.number as usize - 1];
            assert_eq!(
                line.sha256,
                quip_external_session::lines::sha256_hex(bytes),
                "{name} line {}",
                line.number
            );
        }
    }
    transcript
}

#[test]
fn minimal_session_reads_title_and_ignores_account_lines() {
    let transcript = check_fixture("minimal");
    assert_eq!(transcript.title.as_deref(), Some("Source listing"));
    assert_eq!(transcript.entries.len(), 2);
    let debug = format!("{transcript:?}");
    assert!(!debug.contains("acct-synthetic") && !debug.contains("org-synthetic"));
}

#[test]
fn branches_and_rewinds_import_only_the_head() {
    let transcript = check_fixture("branches");
    let texts: Vec<&str> = transcript
        .entries
        .iter()
        .filter_map(|entry| match &entry.body {
            Body::User { blocks, .. } => match blocks.first() {
                Some(UserBlock::Text(text)) => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["Write a haiku about rain.", "Make it longer."]);
    assert_eq!(transcript.stats.other_branches, 2);
}

#[test]
fn assistant_entries_sharing_a_message_id_merge() {
    let transcript = check_fixture("merged");
    assert_eq!(transcript.entries.len(), 5);
    assert_eq!(transcript.stats.merged_entries, 3);
}

#[test]
fn parallel_tool_results_follow_their_call_in_order() {
    let transcript = check_fixture("parallel-tools");
    assert_eq!(transcript.stats.recovered_results, 1);
    assert_eq!(transcript.stats.other_branches, 0);
}

#[test]
fn compaction_cuts_history_and_indexes_what_came_before() {
    let transcript = check_fixture("compaction");
    assert!(transcript.prior.is_some());
    assert_eq!(transcript.compacted.len(), 2);
    assert_eq!(transcript.entries.len(), 2);
}

#[test]
fn attachments_meta_and_system_entries_are_spliced_out() {
    let transcript = check_fixture("harness");
    assert_eq!(transcript.stats.harness_spliced, 4);
    // The reply's parent is the prompt, past the spliced entries.
    assert_eq!(
        transcript.entries[1].parent_uuid.as_deref(),
        Some(transcript.entries[0].uuid.as_str())
    );
}

#[test]
fn unknown_and_malformed_lines_are_counted_not_fatal() {
    let transcript = check_fixture("unknown");
    assert_eq!(transcript.stats.invalid_lines, 2);
    assert_eq!(transcript.stats.unknown_types, 2);
}

#[test]
fn a_cut_last_line_is_a_partial_line_not_an_error() {
    let transcript = check_fixture("partial");
    assert!(transcript.stats.partial_last_line);
    assert_eq!(transcript.stats.invalid_lines, 0);
    assert_eq!(transcript.entries.len(), 2);
}

fn line(value: Value) -> String {
    let mut text = value.to_string();
    text.push('\n');
    text
}

fn chain(n: usize) -> String {
    let mut text = String::new();
    for index in 0..n {
        let parent = index.checked_sub(1).map(|p| format!("e{p}"));
        let (kind, content) = if index % 2 == 0 {
            ("user", json!(format!("prompt {index}")))
        } else {
            (
                "assistant",
                json!([{"type": "text", "text": format!("reply {index}")}]),
            )
        };
        text.push_str(&line(json!({
            "type": kind, "uuid": format!("e{index}"), "parentUuid": parent,
            "timestamp": "2026-12-01T10:00:00Z",
            "message": {"role": kind, "content": content},
        })));
    }
    text
}

#[test]
fn the_window_keeps_the_newest_whole_turns() {
    let input = chain(10);
    let options = ReadOptions {
        window: WindowLimits {
            max_entries: 4,
            max_bytes: u64::MAX,
        },
        ..ReadOptions::default()
    };
    let transcript = read(input.as_bytes(), &options).unwrap();
    assert_eq!(transcript.entries.len(), 4);
    assert_eq!(transcript.entries[0].uuid, "e6");
    let indexed: Vec<&str> = transcript
        .unmaterialized
        .iter()
        .map(|prompt| prompt.text.as_str())
        .collect();
    assert_eq!(indexed, ["prompt 0", "prompt 2", "prompt 4"]);
    assert!(transcript.unmaterialized.iter().all(|p| p.tool_calls == 0));
}

#[test]
fn line_limits_skip_long_lines_and_refuse_huge_files() {
    let mut input = chain(2);
    input.insert_str(0, &format!("{}\n", "x".repeat(1_000)));
    let options = ReadOptions {
        lines: LineLimits {
            max_line_bytes: 500,
            max_lines: 10,
        },
        ..ReadOptions::default()
    };
    let transcript = read(input.as_bytes(), &options).unwrap();
    assert_eq!(transcript.stats.oversized_lines, 1);
    assert_eq!(transcript.entries.len(), 2);
    let many = "\n".repeat(11);
    assert_eq!(
        read(many.as_bytes(), &options),
        Err(ReadError::TooManyLines { limit: 10 })
    );
}

#[test]
fn cycles_and_dangling_parents_stop_the_branch() {
    let input = [
        line(
            json!({"type":"user","uuid":"a","parentUuid":"b","message":{"role":"user","content":"one"}}),
        ),
        line(
            json!({"type":"assistant","uuid":"b","parentUuid":"a","message":{"role":"assistant","content":"two"}}),
        ),
        line(
            json!({"type":"user","uuid":"c","parentUuid":"missing","message":{"role":"user","content":"three"}}),
        ),
    ]
    .concat();
    let transcript = read(input.as_bytes(), &ReadOptions::default()).unwrap();
    assert_eq!(transcript.head.as_deref(), Some("c"));
    assert_eq!(transcript.entries.len(), 1);
    assert_eq!(transcript.stats.broken_links, 1);
}

#[test]
fn a_subagent_file_is_recognized() {
    let input = line(
        json!({"type":"user","uuid":"s1","parentUuid":null,"isSidechain":true,
        "message":{"role":"user","content":"delegated task"}}),
    );
    let transcript = read(input.as_bytes(), &ReadOptions::default()).unwrap();
    assert!(transcript.sidechain);
    assert_eq!(transcript.stats.sidechain_entries, 1);
}

#[test]
fn agent_calls_are_counted_and_imports_keep_their_results() {
    let input = [
        line(json!({"type":"user","uuid":"u","message":{"role":"user","content":"delegate"}})),
        line(json!({"type":"assistant","uuid":"a","parentUuid":"u","message":{"id":"m","role":"assistant",
            "content":[{"type":"tool_use","id":"toolu_1","name":"Agent","input":{"prompt":"look"}}]}})),
        line(json!({"type":"user","uuid":"r","parentUuid":"a","message":{"role":"user",
            "content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"report"}]}})),
    ]
    .concat();
    let transcript = read(input.as_bytes(), &ReadOptions::default()).unwrap();
    assert_eq!(transcript.stats.agent_calls, 1);
    assert_eq!(transcript.entries.len(), 3);
}

#[test]
fn same_millisecond_leaves_follow_the_last_prompt_hint() {
    let at = "2026-12-01T10:00:00.000Z";
    let input = [
        line(json!({"type":"user","uuid":"u","timestamp":at,"message":{"role":"user","content":"go"}})),
        line(json!({"type":"assistant","uuid":"x","parentUuid":"u","timestamp":at,
            "message":{"role":"assistant","content":"first"}})),
        line(json!({"type":"assistant","uuid":"y","parentUuid":"u","timestamp":at,
            "message":{"role":"assistant","content":"second"}})),
        line(json!({"type":"last-prompt","lastPrompt":"go","leafUuid":"x"})),
    ]
    .concat();
    let transcript = read(input.as_bytes(), &ReadOptions::default()).unwrap();
    assert_eq!(transcript.head.as_deref(), Some("x"));
    // A hint naming an older leaf written at another time does not win.
    let later = input.replace(
        r#""uuid":"y","parentUuid":"u","timestamp":"2026-12-01T10:00:00.000Z""#,
        r#""uuid":"y","parentUuid":"u","timestamp":"2026-12-01T10:00:01.000Z""#,
    );
    let transcript = read(later.as_bytes(), &ReadOptions::default()).unwrap();
    assert_eq!(transcript.head.as_deref(), Some("y"));
}

#[test]
fn hostile_lines_never_panic() {
    let deep = format!("{}{}\n", "[".repeat(100_000), "]".repeat(100_000));
    let deep_object = format!(
        "{{\"type\":\"user\",\"uuid\":\"d\",\"message\":{{\"role\":\"user\",\"content\":{}{}}}}}\n",
        "[".repeat(5_000),
        "]".repeat(5_000)
    );
    let deep_block = format!(
        "{{\"type\":\"assistant\",\"uuid\":\"q\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"x\",\"input\":{}1{}}}]}}}}\n",
        "[".repeat(1_000),
        "]".repeat(1_000)
    );
    let odd_shapes = [
        r#"{"type":"user","uuid":7,"parentUuid":[1],"message":"text"}"#,
        r#"{"type":"user","uuid":"o","message":{"role":5,"content":{"type":"text"}}}"#,
        r#"{"type":"user","uuid":"p","message":{"content":[1,"two",null,{"type":7}]}}"#,
        r#"{"type":"assistant","uuid":"r","message":{"content":[{"type":"tool_use","id":{},"name":[],"input":"s"}]}}"#,
        r#"{"type":"system","subtype":"compact_boundary","uuid":"s","logicalParentUuid":"s"}"#,
        r#"{"type":"user","uuid":"t","parentUuid":"s","isCompactSummary":true,"message":{"content":[]}}"#,
        "\u{0}\u{1}\u{2}",
        r#"{"type":"user","uuid":"\ud800","message":{"content":"\ud800"}}"#,
    ];
    let mut input = String::new();
    input.push_str(&deep);
    input.push_str(&deep_object);
    input.push_str(&deep_block);
    for shape in odd_shapes {
        input.push_str(shape);
        input.push('\n');
    }
    let mut bytes = input.into_bytes();
    bytes.extend_from_slice(&[0xff, 0xfe, b'\n', b'{', 0xc3]);
    let transcript = read(&bytes, &ReadOptions::default()).unwrap();
    assert!(transcript.stats.invalid_lines >= 3);
    // A pseudo-random byte soup.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut soup = Vec::with_capacity(1 << 16);
    for _ in 0..(1 << 16) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let alphabet = b"{}[]\":,\n abuidtypeparentUu0123";
        soup.push(alphabet[(state % alphabet.len() as u64) as usize]);
    }
    let _ = read(&soup, &ReadOptions::default()).unwrap();
    // An oversized line is skipped unparsed.
    let mut huge = vec![b'['; 9 * 1024 * 1024];
    huge.push(b'\n');
    let transcript = read(&huge, &ReadOptions::default()).unwrap();
    assert_eq!(transcript.stats.oversized_lines, 1);
}

#[test]
fn the_head_scan_reports_the_folder_the_reader_parses() {
    let mut checked = 0;
    for entry in std::fs::read_dir(fixture_dir()).unwrap() {
        let path = entry.unwrap().path();
        if !path.to_string_lossy().ends_with(".input.jsonl") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let options = ReadOptions {
            lines: LineLimits::default(),
            window: WindowLimits::default(),
        };
        let transcript = read(&bytes, &options).unwrap();
        assert_eq!(
            recorded_cwd(&bytes, LineLimits::default()),
            transcript.cwd,
            "{}",
            path.display()
        );
        checked += 1;
    }
    assert!(checked >= 5);
    // Metadata and lines without a uuid come before the first chain line.
    let bytes = concat!(
        "{\"type\":\"summary\",\"cwd\":\"/not/this\"}\n",
        "{\"type\":\"user\",\"cwd\":\"/nor/this\",\"message\":{\"role\":\"user\",\"content\":\"x\"}}\n",
        "{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work/a\",\"message\":{\"role\":\"user\",\"content\":\"x\"}}\n",
        "{\"type\":\"user\",\"uuid\":\"u2\",\"parentUuid\":\"u1\",\"cwd\":\"/work/b\",\"message\":{\"role\":\"user\",\"content\":\"y\"}}\n",
    )
    .as_bytes();
    assert_eq!(
        recorded_cwd(bytes, LineLimits::default()).as_deref(),
        Some("/work/a")
    );
}
