use super::*;
use crate::claude::read::{self, Body, ImageSource, ReadOptions, ResultBlock};
use crate::test_support::{Rng, golden};
use serde_json::json;

const SESSION: &str = "5b0e8c1e-2f4a-4c1e-9a53-0d6f2c7e9b11";
// 2026-12-09T14:00:00Z
const STARTED: i64 = 1_796_824_800_000;

fn header() -> SessionHeader {
    SessionHeader {
        session_id: Uuid::parse_str(SESSION).unwrap(),
        cwd: "/work/demo".into(),
        version: Some("2.1.340".into()),
        git_branch: Some("main".into()),
        entrypoint: Entrypoint::Cli,
        single_text: SingleText::String,
        title: Some("Quip: Retry wrapper for the fetcher".into()),
        started_at_ms: STARTED,
        ids: LineIds::Derived {
            namespace: Uuid::nil(),
            seed: [7; 32],
        },
    }
}

fn user(text: &str) -> Entry {
    Entry::User(vec![UserBlock::Text(text.into())])
}

fn assistant(content: Vec<AssistantBlock>) -> Entry {
    Entry::Assistant {
        message_id: None,
        model: None,
        content,
        stop_reason: StopReason::EndTurn,
        usage: None,
    }
}

fn text(text: &str) -> AssistantBlock {
    AssistantBlock::Text(text.into())
}

fn tool_use(id: &str, name: &str) -> AssistantBlock {
    AssistantBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: json!({"command": "cargo test", "timeout": 60}),
    }
}

fn result(id: &str, output: &str) -> UserBlock {
    UserBlock::ToolResult {
        tool_use_id: id.into(),
        content: vec![ToolResultContent::Text(output.into())],
        is_error: false,
    }
}

fn verbatim() -> Vec<Entry> {
    vec![
        Entry::User(vec![
            UserBlock::Text("[Conversation continued from Quip] Synthetic note.".into()),
            UserBlock::Text("Make the retry delay configurable.".into()),
        ]),
        assistant(vec![text("The delay now comes from settings.")]),
        user("Add a test."),
        assistant(vec![text("Added `retry_delay_is_read`.")]),
    ]
}

fn compacted() -> Vec<Entry> {
    vec![
        Entry::CompactBoundary { pre_tokens: 96_000 },
        Entry::CompactSummary {
            text: "[Conversation continued from Quip] Synthetic summary.".into(),
        },
        user("Make the retry delay configurable."),
        assistant(vec![text("The delay now comes from settings.")]),
    ]
}

fn every_block() -> Vec<Entry> {
    vec![
        Entry::User(vec![
            UserBlock::Text("What is in this picture?".into()),
            UserBlock::Image {
                media_type: ImageMediaType::Png,
                base64: "iVBORw0KGgo=".into(),
            },
        ]),
        Entry::Assistant {
            message_id: None,
            model: None,
            stop_reason: StopReason::ToolUse,
            usage: None,
            content: vec![
                AssistantBlock::Thinking {
                    thinking: "Look first.".into(),
                    signature: "c2lnbmF0dXJl".into(),
                },
                AssistantBlock::RedactedThinking {
                    data: "cmVkYWN0ZWQ=".into(),
                },
                text("Running two tools."),
                tool_use("toolu_01", "Bash"),
                tool_use("toolu_02", "Read"),
            ],
        },
        Entry::User(vec![
            result("toolu_01", "ok"),
            UserBlock::ToolResult {
                tool_use_id: "toolu_02".into(),
                content: vec![
                    ToolResultContent::Text("no such file".into()),
                    ToolResultContent::Image {
                        media_type: ImageMediaType::Jpeg,
                        base64: "/9j/4AAQ".into(),
                    },
                ],
                is_error: true,
            },
            UserBlock::Text("Carry on.".into()),
        ]),
        Entry::Assistant {
            message_id: Some("msg_01ABC".into()),
            model: Some("claude-sonnet-4-5".into()),
            content: vec![text("Done.")],
            stop_reason: StopReason::EndTurn,
            usage: Some(Usage {
                input_tokens: 12,
                output_tokens: 3,
            }),
        },
    ]
}

#[test]
fn goldens_cover_both_shapes_and_every_block_type() {
    golden(
        "claude/verbatim.jsonl",
        &render(&header(), &verbatim()).unwrap().bytes,
    );
    golden(
        "claude/compacted.jsonl",
        &render(&header(), &compacted()).unwrap().bytes,
    );
    let mut sdk = header();
    sdk.entrypoint = Entrypoint::SdkCli;
    sdk.title = None;
    sdk.version = None;
    sdk.git_branch = None;
    golden(
        "claude/blocks.jsonl",
        &render(&sdk, &every_block()).unwrap().bytes,
    );
}

#[test]
fn rendering_is_deterministic_and_reports_ids() {
    let first = render(&header(), &compacted()).unwrap();
    let second = render(&header(), &compacted()).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.file_name, format!("{SESSION}.jsonl"));
    assert_eq!(first.lines, 5);
    assert_eq!(first.entry_uuids.len(), 4);
    assert_eq!(first.leaf_uuid, first.entry_uuids[3]);
    for uuid in &first.entry_uuids {
        assert_eq!(uuid.get_version_num(), 4);
    }

    let mut other = header();
    other.ids = LineIds::Derived {
        namespace: Uuid::nil(),
        seed: [8; 32],
    };
    let reseeded = render(&other, &compacted()).unwrap();
    assert_ne!(reseeded.entry_uuids, first.entry_uuids);

    other.ids = LineIds::Random;
    let a = render(&other, &compacted()).unwrap();
    let b = render(&other, &compacted()).unwrap();
    assert_ne!(a.entry_uuids, b.entry_uuids);
}

#[test]
fn chain_lines_link_in_order_and_stamp_ordinal_milliseconds() {
    let rendered = render(&header(), &compacted()).unwrap();
    let lines: Vec<Value> = rendered
        .bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    assert_eq!(lines[0]["type"], "custom-title");
    assert_eq!(lines[1]["parentUuid"], Value::Null);
    assert_eq!(lines[1]["compactMetadata"]["preTokens"], 96_000);
    for (index, line) in lines.iter().enumerate().skip(1) {
        assert_eq!(
            line["timestamp"],
            format_rfc3339_ms(STARTED + index as i64),
            "line {index}"
        );
        assert_eq!(line["uuid"], rendered.entry_uuids[index - 1].to_string());
        if index > 1 {
            assert_eq!(line["parentUuid"], lines[index - 1]["uuid"]);
        }
    }
    assert_eq!(lines[2]["isCompactSummary"], true);
    assert_eq!(lines[2]["isVisibleInTranscriptOnly"], true);
    let message = &lines[4]["message"];
    assert!(
        message["id"]
            .as_str()
            .unwrap()
            .strip_prefix("msg_quip_")
            .is_some_and(is_valid_id)
    );
    assert!(message.get("model").is_none());
    assert_eq!(
        message["usage"],
        json!({"input_tokens": 0, "output_tokens": 0})
    );
}

fn json_lines(bytes: &[u8]) -> Vec<Value> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

#[test]
fn one_text_is_a_block_list_when_the_header_asks() {
    let entries = vec![
        Entry::CompactBoundary { pre_tokens: 10 },
        Entry::CompactSummary {
            text: "Synthetic summary.".into(),
        },
        user("What is in the log?"),
        assistant(vec![tool_use("toolu_01", "Read")]),
        Entry::User(vec![result("toolu_01", "ok")]),
        assistant(vec![text("Done.")]),
    ];
    let lines = |single_text| {
        let header = SessionHeader {
            single_text,
            ..header()
        };
        json_lines(&render(&header, &entries).unwrap().bytes)
    };
    let strings = lines(SingleText::String);
    assert_eq!(strings[3]["message"]["content"], "What is in the log?");
    assert_eq!(strings[5]["message"]["content"][0]["content"], "ok");
    let blocks = lines(SingleText::Block);
    assert_eq!(
        blocks[3]["message"]["content"],
        json!([{"type": "text", "text": "What is in the log?"}])
    );
    assert_eq!(
        blocks[5]["message"]["content"],
        json!([{
            "type": "tool_result",
            "tool_use_id": "toolu_01",
            "content": [{"type": "text", "text": "ok"}],
            "is_error": false,
        }])
    );
    // Nothing else changes; the compact summary stays Claude Code's string.
    assert_eq!(blocks[2]["message"]["content"], "Synthetic summary.");
    for (index, (string, block)) in strings.iter().zip(&blocks).enumerate() {
        if index != 3 && index != 5 {
            assert_eq!(string, block, "line {index}");
        }
    }
    // Several blocks, or none, are a list either way.
    let several = vec![
        Entry::User(vec![
            UserBlock::Text("one".into()),
            UserBlock::Text("two".into()),
        ]),
        assistant(vec![tool_use("toolu_02", "Bash")]),
        Entry::User(vec![UserBlock::ToolResult {
            tool_use_id: "toolu_02".into(),
            content: Vec::new(),
            is_error: false,
        }]),
    ];
    let mut header = header();
    for single_text in [SingleText::String, SingleText::Block] {
        header.single_text = single_text;
        let lines = json_lines(&render(&header, &several).unwrap().bytes);
        assert_eq!(lines[1]["message"]["content"].as_array().unwrap().len(), 2);
        assert_eq!(lines[3]["message"]["content"][0]["content"], json!([]));
    }
}

#[test]
fn validation_failures_name_the_entry_without_content() {
    const SECRET: &str = "SENTINEL-CONTENT-7f3a";
    let secret_user = || user(SECRET);
    let secret_text = || assistant(vec![text(SECRET)]);
    let cases: Vec<(Vec<Entry>, WriteError)> = vec![
        (vec![], WriteError::NoMessages),
        (
            vec![secret_user(), secret_user()],
            WriteError::NotAlternating { entry: 1 },
        ),
        (
            vec![secret_text()],
            WriteError::FirstMessageNotUser { entry: 0 },
        ),
        (
            vec![
                secret_user(),
                assistant(vec![tool_use("toolu_01", "Bash")]),
                secret_user(),
            ],
            WriteError::UnansweredToolUse { entry: 1, block: 0 },
        ),
        (
            vec![secret_user(), assistant(vec![tool_use("toolu_01", "Bash")])],
            WriteError::UnansweredToolUse { entry: 1, block: 0 },
        ),
        (
            vec![
                secret_user(),
                assistant(vec![
                    tool_use("toolu_01", "Bash"),
                    tool_use("toolu_02", "Bash"),
                ]),
                Entry::User(vec![result("toolu_02", SECRET), result("toolu_01", SECRET)]),
            ],
            WriteError::ResultWithoutCall { entry: 2, block: 0 },
        ),
        (
            vec![
                secret_user(),
                secret_text(),
                Entry::User(vec![result("toolu_09", SECRET)]),
            ],
            WriteError::ResultWithoutCall { entry: 2, block: 0 },
        ),
        (
            vec![
                secret_user(),
                assistant(vec![tool_use("toolu_01", "Bash")]),
                Entry::User(vec![
                    UserBlock::Text(SECRET.into()),
                    result("toolu_01", SECRET),
                ]),
            ],
            WriteError::ResultNotLeading { entry: 2, block: 1 },
        ),
        (
            vec![secret_user(), assistant(vec![tool_use("bad id!", "Bash")])],
            WriteError::BadId { entry: 1, block: 0 },
        ),
        (
            vec![
                secret_user(),
                assistant(vec![tool_use(&"x".repeat(129), "Bash")]),
            ],
            WriteError::BadId { entry: 1, block: 0 },
        ),
        (
            vec![
                secret_user(),
                Entry::Assistant {
                    message_id: Some("msg with space".into()),
                    model: None,
                    content: vec![text(SECRET)],
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                },
            ],
            WriteError::BadId { entry: 1, block: 0 },
        ),
        (
            vec![
                secret_user(),
                assistant(vec![tool_use("toolu_01", "Bash")]),
                Entry::User(vec![result("toolu_01", SECRET)]),
                assistant(vec![tool_use("toolu_01", "Bash")]),
            ],
            WriteError::DuplicateToolUseId { entry: 3, block: 0 },
        ),
        (
            vec![secret_user(), assistant(vec![tool_use("toolu_01", "")])],
            WriteError::EmptyToolName { entry: 1, block: 0 },
        ),
        (
            vec![
                secret_user(),
                assistant(vec![AssistantBlock::ToolUse {
                    id: "toolu_01".into(),
                    name: "Bash".into(),
                    input: json!([SECRET]),
                }]),
            ],
            WriteError::ToolInputNotObject { entry: 1, block: 0 },
        ),
        (
            vec![
                Entry::CompactSummary {
                    text: SECRET.into(),
                },
                secret_user(),
            ],
            WriteError::SummaryWithoutBoundary { entry: 0 },
        ),
        (
            vec![Entry::CompactBoundary { pre_tokens: 1 }, secret_user()],
            WriteError::BoundaryWithoutSummary { entry: 0 },
        ),
        (
            vec![
                secret_user(),
                Entry::CompactBoundary { pre_tokens: 1 },
                Entry::CompactSummary {
                    text: SECRET.into(),
                },
            ],
            WriteError::MisplacedBoundary { entry: 1 },
        ),
        (
            vec![
                Entry::CompactBoundary { pre_tokens: 1 },
                Entry::CompactSummary { text: " \n".into() },
                secret_user(),
            ],
            WriteError::EmptyText { entry: 1, block: 0 },
        ),
        (
            vec![Entry::User(vec![])],
            WriteError::EmptyEntry { entry: 0 },
        ),
        (
            vec![secret_user(), assistant(vec![text("  ")])],
            WriteError::EmptyText { entry: 1, block: 0 },
        ),
        (
            vec![Entry::User(vec![UserBlock::Image {
                media_type: ImageMediaType::Png,
                base64: String::new(),
            }])],
            WriteError::EmptyImage { entry: 0, block: 0 },
        ),
        (
            vec![
                secret_user(),
                assistant(vec![
                    tool_use("toolu_01", "Bash"),
                    tool_use("toolu_02", "Read"),
                ]),
                Entry::User(vec![
                    result("toolu_01", SECRET),
                    UserBlock::ToolResult {
                        tool_use_id: "toolu_02".into(),
                        content: vec![
                            ToolResultContent::Text(SECRET.into()),
                            ToolResultContent::Text(" \n".into()),
                        ],
                        is_error: false,
                    },
                ]),
            ],
            WriteError::EmptyText { entry: 2, block: 1 },
        ),
        (
            vec![
                Entry::CompactBoundary { pre_tokens: 1 },
                Entry::CompactSummary {
                    text: SECRET.into(),
                },
            ],
            WriteError::NoMessages,
        ),
    ];
    for (entries, expected) in cases {
        let error = render(&header(), &entries).unwrap_err();
        assert_eq!(error, expected);
        let message = error.to_string();
        assert!(!message.contains(SECRET), "{message}");
        assert!(!message.contains("toolu"), "{message}");
    }
    // After the compact pair the summary is the user turn, so an assistant
    // entry may come first.
    assert!(
        render(
            &header(),
            &[
                Entry::CompactBoundary { pre_tokens: 1 },
                Entry::CompactSummary {
                    text: "summary".into()
                },
                assistant(vec![text("continuing")]),
            ]
        )
        .is_ok()
    );
    let mut relative = header();
    relative.cwd = "work/demo".into();
    assert_eq!(
        render(&relative, &verbatim()).unwrap_err(),
        WriteError::CwdNotAbsolute
    );
}

#[test]
fn empty_text_blocks_are_refused_in_tool_results_too() {
    let session = |content: Vec<ToolResultContent>| {
        vec![
            user("Run it."),
            assistant(vec![tool_use("toolu_01", "Bash")]),
            Entry::User(vec![UserBlock::ToolResult {
                tool_use_id: "toolu_01".into(),
                content,
                is_error: false,
            }]),
        ]
    };
    let image = || ToolResultContent::Image {
        media_type: ImageMediaType::Png,
        base64: "iVBORw0KGgo=".into(),
    };
    let refused = WriteError::EmptyText { entry: 2, block: 0 };
    for single_text in [SingleText::String, SingleText::Block] {
        let header = SessionHeader {
            single_text,
            ..header()
        };
        for blank in ["", " ", "\n\t"] {
            // Beside another part the text is a block.
            for content in [
                vec![ToolResultContent::Text(blank.into()), image()],
                vec![
                    ToolResultContent::Text("output".into()),
                    ToolResultContent::Text(blank.into()),
                ],
            ] {
                assert_eq!(render(&header, &session(content)), Err(refused));
            }
            // Alone it is a string, which Claude Code sends unchanged, or a
            // block when every text is one.
            let alone = render(
                &header,
                &session(vec![ToolResultContent::Text(blank.into())]),
            );
            match single_text {
                SingleText::String => {
                    let lines = json_lines(&alone.unwrap().bytes);
                    assert_eq!(lines[3]["message"]["content"][0]["content"], blank);
                }
                SingleText::Block => assert_eq!(alone, Err(refused)),
            }
        }
        // No content at all is an empty list, not an empty block.
        assert!(render(&header, &session(Vec::new())).is_ok());
    }
    // User and assistant text blocks were already held to the same rule.
    let blank_user = vec![Entry::User(vec![
        UserBlock::Text("question".into()),
        UserBlock::Text(String::new()),
    ])];
    let blank_assistant = vec![user("question"), assistant(vec![text(""), text("x")])];
    let header = SessionHeader {
        single_text: SingleText::Block,
        ..header()
    };
    assert_eq!(
        render(&header, &blank_user),
        Err(WriteError::EmptyText { entry: 0, block: 1 })
    );
    assert_eq!(
        render(&header, &blank_assistant),
        Err(WriteError::EmptyText { entry: 1, block: 0 })
    );
}

fn random_session(rng: &mut Rng, case: u64) -> Vec<Entry> {
    let mut entries = Vec::new();
    if rng.chance(30) {
        entries.push(Entry::CompactBoundary {
            pre_tokens: rng.below(500_000),
        });
        entries.push(Entry::CompactSummary { text: rng.text() });
    }
    let mut open: Vec<String> = Vec::new();
    let mut call = 0;
    for exchange in 0..1 + rng.below(6) {
        let mut blocks: Vec<UserBlock> = open
            .drain(..)
            .map(|id| UserBlock::ToolResult {
                tool_use_id: id,
                content: match rng.below(3) {
                    0 => Vec::new(),
                    1 => vec![ToolResultContent::Text(rng.text())],
                    _ => vec![
                        ToolResultContent::Text(rng.text()),
                        ToolResultContent::Image {
                            media_type: ImageMediaType::Gif,
                            base64: "R0lGOD".into(),
                        },
                    ],
                },
                is_error: rng.chance(30),
            })
            .collect();
        if blocks.is_empty() || rng.chance(40) {
            blocks.push(UserBlock::Text(rng.text()));
        }
        if rng.chance(20) {
            blocks.push(UserBlock::Image {
                media_type: ImageMediaType::Webp,
                base64: "UklGR".into(),
            });
        }
        entries.push(Entry::User(blocks));
        let last = exchange > 0 && rng.chance(25);
        if last && rng.chance(50) {
            break;
        }
        let mut content = Vec::new();
        if rng.chance(30) {
            content.push(AssistantBlock::Thinking {
                thinking: if rng.chance(50) {
                    String::new()
                } else {
                    rng.text()
                },
                signature: "c2ln".into(),
            });
        }
        if rng.chance(15) {
            content.push(AssistantBlock::RedactedThinking {
                data: "ZGF0".into(),
            });
        }
        content.push(AssistantBlock::Text(rng.text()));
        if !last {
            for _ in 0..rng.below(3) {
                call += 1;
                let id = format!("toolu_{case}_{call}");
                content.push(AssistantBlock::ToolUse {
                    id: id.clone(),
                    name: ["Bash", "Read", "Edit"][rng.below(3) as usize].into(),
                    input: json!({"arg": rng.text(), "n": rng.below(100)}),
                });
                open.push(id);
            }
        }
        entries.push(Entry::Assistant {
            message_id: None,
            model: rng.chance(30).then(|| "claude-test".to_owned()),
            content,
            stop_reason: if open.is_empty() {
                StopReason::EndTurn
            } else {
                StopReason::ToolUse
            },
            usage: None,
        });
        if last {
            break;
        }
    }
    if !open.is_empty() {
        entries.push(Entry::User(
            open.drain(..).map(|id| result(&id, "late")).collect(),
        ));
    }
    entries
}

fn source(media_type: ImageMediaType, base64: &str) -> ImageSource {
    ImageSource::Base64 {
        media_type: media_type.as_str().into(),
        data: base64.into(),
    }
}

/// What `claude::read` should make of an entry the writer wrote.
fn expected_body(entry: &Entry, message_id: Option<String>) -> Option<Body> {
    match entry {
        Entry::CompactBoundary { .. } | Entry::CompactSummary { .. } => None,
        Entry::User(blocks) => Some(Body::User {
            prompt: blocks
                .iter()
                .any(|block| matches!(block, UserBlock::Text(_) | UserBlock::Image { .. })),
            blocks: blocks
                .iter()
                .map(|block| match block {
                    UserBlock::Text(text) => read::UserBlock::Text(text.clone()),
                    UserBlock::Image { media_type, base64 } => {
                        read::UserBlock::Image(source(*media_type, base64))
                    }
                    UserBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => read::UserBlock::ToolResult {
                        tool_use_id: tool_use_id.clone(),
                        content: content
                            .iter()
                            .map(|part| match part {
                                ToolResultContent::Text(text) => ResultBlock::Text(text.clone()),
                                ToolResultContent::Image { media_type, base64 } => {
                                    ResultBlock::Image(source(*media_type, base64))
                                }
                            })
                            .collect(),
                        is_error: *is_error,
                    },
                })
                .collect(),
        }),
        Entry::Assistant { model, content, .. } => Some(Body::Assistant {
            message_id,
            model: model.clone(),
            blocks: content
                .iter()
                .map(|block| match block {
                    AssistantBlock::Text(text) => read::AssistantBlock::Text(text.clone()),
                    AssistantBlock::Thinking { thinking, .. } => {
                        read::AssistantBlock::Thinking(thinking.clone())
                    }
                    AssistantBlock::RedactedThinking { .. } => {
                        read::AssistantBlock::RedactedThinking
                    }
                    AssistantBlock::ToolUse { id, name, input } => read::AssistantBlock::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    },
                })
                .collect(),
        }),
    }
}

#[test]
fn written_sessions_read_back_to_the_same_entries() {
    let mut rng = Rng::new(0x5eed);
    for case in 0..300 {
        let entries = random_session(&mut rng, case);
        let mut header = header();
        if rng.chance(30) {
            header.title = None;
        }
        if rng.chance(50) {
            header.single_text = SingleText::Block;
        }
        let rendered = render(&header, &entries).unwrap_or_else(|error| panic!("{case}: {error}"));
        let transcript = read::read(&rendered.bytes, &ReadOptions::default()).unwrap();
        assert_eq!(transcript.session_id.as_deref(), Some(SESSION));
        assert_eq!(transcript.cwd.as_deref(), Some("/work/demo"));
        assert_eq!(transcript.git_branch.as_deref(), Some("main"));
        assert_eq!(transcript.version.as_deref(), Some("2.1.340"));
        assert_eq!(transcript.entrypoint.as_deref(), Some("cli"));
        assert_eq!(transcript.title, header.title);
        assert_eq!(transcript.head, Some(rendered.leaf_uuid.to_string()));
        assert_eq!(transcript.stats.invalid_lines, 0);
        assert_eq!(transcript.stats.merged_entries, 0);
        assert_eq!(transcript.stats.other_branches, 0);
        match &entries[0] {
            Entry::CompactBoundary { .. } => {
                let Entry::CompactSummary { text } = &entries[1] else {
                    unreachable!()
                };
                assert_eq!(transcript.prior.as_ref().map(|p| &p.text), Some(text));
            }
            _ => assert!(transcript.prior.is_none()),
        }
        let lines: Vec<Value> = rendered
            .bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        let offset = usize::from(header.title.is_some());
        let expected: Vec<(String, Body)> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let message_id = lines[offset + index]["message"]["id"]
                    .as_str()
                    .map(str::to_owned);
                expected_body(entry, message_id)
                    .map(|body| (rendered.entry_uuids[index].to_string(), body))
            })
            .collect();
        let actual: Vec<(String, Body)> = transcript
            .entries
            .iter()
            .map(|entry| (entry.uuid.clone(), entry.body.clone()))
            .collect();
        assert_eq!(actual, expected, "case {case}");
    }
}

#[test]
fn derived_identities_repeat_for_the_same_key_only() {
    let key = b"0193a000-0000-7000-8000-000000000001";
    let (session, ids) = derived_identity(key);
    assert_eq!(session.get_version_num(), 4);
    assert_eq!((session, ids), derived_identity(key));
    let (other, other_ids) = derived_identity(b"another command");
    assert_ne!(session, other);
    assert_ne!(ids, other_ids);
    let LineIds::Derived { namespace, .. } = ids else {
        panic!("derived ids");
    };
    assert_eq!(namespace, session);
    // The same key renders the same bytes.
    let render_with = |key: &[u8]| {
        let (session_id, ids) = derived_identity(key);
        let header = SessionHeader {
            session_id,
            ids,
            ..header()
        };
        render(&header, &verbatim()).unwrap().bytes
    };
    assert_eq!(render_with(key), render_with(key));
    assert_ne!(render_with(key), render_with(b"another command"));
}
