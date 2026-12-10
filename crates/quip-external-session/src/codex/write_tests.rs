use super::*;
use crate::codex::read::{self, Confirmation, ItemKind, OutputPart, ReadOptions, TurnInfo};
use crate::test_support::{Rng, golden};
use serde_json::Value;

const THREAD: &str = "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a61";
// 2026-12-09T14:00:00Z
const CREATED: i64 = 1_796_824_800_000;

fn header() -> RolloutHeader {
    RolloutHeader {
        thread_id: Uuid::parse_str(THREAD).unwrap(),
        cwd: "/work/demo".into(),
        cli_version: "0.175.0".into(),
        model_provider: "openai".into(),
        originator: "quip".into(),
        created_at_ms: CREATED,
        utc_offset_seconds: -5 * 3600,
    }
}

fn turns() -> Vec<Turn> {
    vec![
        Turn {
            turn_id: "quip-note".into(),
            prompt:
                "Continued from Quip: Retry wrapper\n\n[transcript condensed by Quip] Synthetic."
                    .into(),
            items: vec![],
        },
        Turn {
            turn_id: "quip-1".into(),
            prompt: "Make the retry delay configurable.".into(),
            items: vec![TurnItem::Assistant(
                "I'll read the delay from settings.".into(),
            )],
        },
    ]
}

fn structured() -> Vec<Turn> {
    vec![Turn {
        turn_id: "quip-1".into(),
        prompt: "Run the tests.".into(),
        items: vec![
            TurnItem::Assistant("Running them.".into()),
            TurnItem::FunctionCall {
                call_id: "call_01".into(),
                name: "shell".into(),
                arguments: r#"{"command":["cargo","test"]}"#.into(),
            },
            TurnItem::FunctionCallOutput {
                call_id: "call_01".into(),
                output: "test result: ok".into(),
            },
            TurnItem::Assistant("All pass.".into()),
        ],
    }]
}

#[test]
fn goldens_cover_the_note_turn_and_structured_items() {
    let rendered = render(&header(), &turns()).unwrap();
    golden("codex/note-turn.jsonl", &rendered.bytes);
    assert_eq!(
        rendered.file_name,
        format!("rollout-2026-12-09T09-00-00-{THREAD}.jsonl")
    );
    assert_eq!(rendered.date_dir, PathBuf::from("2026/12/09"));
    assert_eq!(rendered.response_items, 3);
    assert_eq!(rendered.lines, 11);
    golden(
        "codex/structured.jsonl",
        &render(&header(), &structured()).unwrap().bytes,
    );
}

#[test]
fn rendering_is_deterministic() {
    assert_eq!(
        render(&header(), &turns()).unwrap(),
        render(&header(), &turns()).unwrap()
    );
}

#[test]
fn rollout_paths_use_local_time() {
    let thread = Uuid::parse_str(THREAD).unwrap();
    // 2026-12-09T02:30:00Z is still December 8th five hours west.
    let at = CREATED - 11 * 3600 * 1000 - 30 * 60 * 1000;
    assert_eq!(
        rollout_path(Path::new("/h"), at, -5 * 3600, &thread),
        PathBuf::from(format!(
            "/h/sessions/2026/12/08/rollout-2026-12-08T21-30-00-{THREAD}.jsonl"
        ))
    );
    assert_eq!(
        rollout_path(Path::new("/h"), at, 0, &thread),
        PathBuf::from(format!(
            "/h/sessions/2026/12/09/rollout-2026-12-09T02-30-00-{THREAD}.jsonl"
        ))
    );
}

#[test]
fn thread_ids_are_time_ordered_v7_and_seeded() {
    let a = thread_id(CREATED, &[1; 32]);
    let b = thread_id(CREATED, &[2; 32]);
    assert_eq!(a.get_version_num(), 7);
    assert_ne!(a, b);
    assert_eq!(a, thread_id(CREATED, &[1; 32]));
    let (seconds, _) = a.get_timestamp().unwrap().to_unix();
    assert_eq!(seconds as i64, CREATED / 1000);
    assert!(thread_id(CREATED + 1, &[0; 32]) > thread_id(CREATED, &[0xff; 32]));
}

#[test]
fn derived_thread_ids_repeat_for_the_same_key_only() {
    let key = b"0193a000-0000-7000-8000-000000000001";
    let id = derived_thread_id(CREATED, key);
    assert_eq!(id, derived_thread_id(CREATED, key));
    assert_ne!(id, derived_thread_id(CREATED, b"another command"));
    assert_eq!(id.get_version_num(), 7);
    let (seconds, _) = id.get_timestamp().unwrap().to_unix();
    assert_eq!(seconds as i64, CREATED / 1000);
}

#[test]
fn lines_are_stamped_from_the_creation_time() {
    let rendered = render(&header(), &turns()).unwrap();
    let lines: Vec<Value> = rendered
        .bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(
            line["timestamp"],
            format_rfc3339_ms(CREATED + index as i64 + 1)
        );
    }
    let meta = &lines[0]["payload"];
    assert_eq!(meta["id"], THREAD);
    assert_eq!(meta["model_provider"], "openai");
    assert_eq!(meta["history_mode"], "legacy");
    assert_eq!(meta["base_instructions"], Value::Null);
    assert_eq!(lines[4]["payload"]["type"], "task_complete");
    assert_eq!(lines[4]["payload"]["last_agent_message"], Value::Null);
    assert_eq!(lines[4]["payload"]["started_at"], CREATED / 1000);
}

#[test]
fn validation_failures_name_the_turn_without_content() {
    const SECRET: &str = "SENTINEL-CONTENT-7f3a";
    let turn = |id: &str, prompt: &str, items: Vec<TurnItem>| Turn {
        turn_id: id.into(),
        prompt: prompt.into(),
        items,
    };
    let call = |id: &str| TurnItem::FunctionCall {
        call_id: id.into(),
        name: "shell".into(),
        arguments: SECRET.into(),
    };
    let output = |id: &str| TurnItem::FunctionCallOutput {
        call_id: id.into(),
        output: SECRET.into(),
    };
    let cases: Vec<(Vec<Turn>, WriteError)> = vec![
        (vec![], WriteError::NoTurns),
        (
            vec![turn("quip-1", " \n", vec![])],
            WriteError::EmptyPrompt { turn: 0 },
        ),
        (
            vec![turn("quip-1", SECRET, vec![]), turn("quip-2", "", vec![])],
            WriteError::EmptyPrompt { turn: 1 },
        ),
        (
            vec![turn("bad id", SECRET, vec![])],
            WriteError::BadTurnId { turn: 0 },
        ),
        (
            vec![
                turn("quip-1", SECRET, vec![]),
                turn("quip-1", SECRET, vec![]),
            ],
            WriteError::DuplicateTurnId { turn: 1 },
        ),
        (
            vec![turn(
                "quip-1",
                SECRET,
                vec![TurnItem::Assistant(" ".into())],
            )],
            WriteError::EmptyText { turn: 0, item: 0 },
        ),
        (
            vec![turn(
                "quip-1",
                SECRET,
                vec![call("call 1"), output("call 1")],
            )],
            WriteError::BadCallId { turn: 0, item: 0 },
        ),
        (
            vec![turn("quip-1", SECRET, vec![call("c1")])],
            WriteError::UnansweredCall { turn: 0, item: 0 },
        ),
        (
            vec![turn("quip-1", SECRET, vec![output("c1"), call("c1")])],
            WriteError::OutputWithoutCall { turn: 0, item: 0 },
        ),
        (
            vec![
                turn("quip-1", SECRET, vec![call("c1")]),
                turn("quip-2", SECRET, vec![output("c1")]),
            ],
            WriteError::UnansweredCall { turn: 0, item: 0 },
        ),
        (
            vec![
                turn("quip-1", SECRET, vec![call("c1"), output("c1")]),
                turn("quip-2", SECRET, vec![call("c1"), output("c1")]),
            ],
            WriteError::DuplicateCallId { turn: 1, item: 0 },
        ),
        (
            vec![turn(
                "quip-1",
                SECRET,
                vec![
                    TurnItem::FunctionCall {
                        call_id: "c1".into(),
                        name: String::new(),
                        arguments: SECRET.into(),
                    },
                    output("c1"),
                ],
            )],
            WriteError::EmptyToolName { turn: 0, item: 0 },
        ),
    ];
    for (turns, expected) in cases {
        let error = render(&header(), &turns).unwrap_err();
        assert_eq!(error, expected);
        assert!(!error.to_string().contains(SECRET), "{error}");
    }
    let mut bad = header();
    bad.model_provider = String::new();
    assert_eq!(
        render(&bad, &turns()).unwrap_err(),
        WriteError::EmptyHeaderField
    );
    let mut bad = header();
    bad.cwd = "relative".into();
    assert_eq!(
        render(&bad, &turns()).unwrap_err(),
        WriteError::CwdNotAbsolute
    );
}

fn random_turns(rng: &mut Rng, case: u64) -> Vec<Turn> {
    let mut turns = Vec::new();
    let mut call = 0;
    for index in 0..1 + rng.below(6) {
        let mut items = Vec::new();
        for _ in 0..rng.below(5) {
            if rng.chance(50) {
                items.push(TurnItem::Assistant(rng.text()));
            } else {
                call += 1;
                let call_id = format!("call_{case}_{call}");
                items.push(TurnItem::FunctionCall {
                    call_id: call_id.clone(),
                    name: ["shell", "apply_patch"][rng.below(2) as usize].into(),
                    arguments: serde_json::json!({"arg": rng.text()}).to_string(),
                });
                items.push(TurnItem::FunctionCallOutput {
                    call_id,
                    output: rng.text(),
                });
            }
        }
        turns.push(Turn {
            turn_id: if index == 0 && rng.chance(30) {
                "quip-note".into()
            } else {
                format!("quip-{}", index + 1)
            },
            prompt: rng.text(),
            items,
        });
    }
    turns
}

#[test]
fn written_rollouts_read_back_to_the_same_items() {
    let mut rng = Rng::new(0xc0de);
    for case in 0..300 {
        let turns = random_turns(&mut rng, case);
        let rendered = render(&header(), &turns).unwrap_or_else(|error| panic!("{case}: {error}"));
        let rollout = read::read(&rendered.bytes, &ReadOptions::default()).unwrap();
        assert_eq!(rollout.meta.thread_id.as_deref(), Some(THREAD));
        assert_eq!(rollout.meta.cwd.as_deref(), Some("/work/demo"));
        assert_eq!(rollout.meta.originator.as_deref(), Some("quip"));
        assert_eq!(rollout.meta.cli_version.as_deref(), Some("0.175.0"));
        assert_eq!(rollout.meta.model_provider.as_deref(), Some("openai"));
        assert_eq!(rollout.meta.source.as_deref(), Some("cli"));
        assert!(!rollout.meta.subagent);
        assert!(rollout.prior.is_none());
        assert_eq!(rollout.stats.invalid_lines, 0);
        assert_eq!(rollout.stats.unknown_types, 0);
        assert_eq!(rollout.stats.harness_items, 0);
        assert_eq!(
            rollout.turns,
            turns
                .iter()
                .map(|turn| TurnInfo {
                    turn_id: Some(turn.turn_id.clone()),
                    complete: true,
                    aborted: None,
                })
                .collect::<Vec<_>>()
        );
        let mut expected = Vec::new();
        for (index, turn) in turns.iter().enumerate() {
            expected.push((
                Some(index),
                ItemKind::Prompt {
                    text: turn.prompt.clone(),
                    image_urls: Vec::new(),
                    confirmation: Confirmation::UserMessage,
                },
            ));
            for item in &turn.items {
                expected.push((
                    Some(index),
                    match item {
                        TurnItem::Assistant(text) => ItemKind::Assistant {
                            text: text.clone(),
                            phase: None,
                        },
                        TurnItem::FunctionCall {
                            call_id,
                            name,
                            arguments,
                        } => ItemKind::FunctionCall {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            namespace: None,
                            arguments: arguments.clone(),
                        },
                        TurnItem::FunctionCallOutput { call_id, output } => ItemKind::ToolOutput {
                            call_id: call_id.clone(),
                            parts: vec![OutputPart::Text(output.clone())],
                            custom: false,
                        },
                    },
                ));
            }
        }
        let actual: Vec<_> = rollout
            .items
            .iter()
            .map(|item| (item.turn, item.kind.clone()))
            .collect();
        assert_eq!(actual, expected, "case {case}");
    }
}
