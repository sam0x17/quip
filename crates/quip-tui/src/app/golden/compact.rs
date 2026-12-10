//! The compact transcript of design 3.12 (TX-01, TX-05, TX-15).
//! `goldens/compact.json` holds the chat the local PTY `compact` scenario
//! recorded (`.local/verification/transcript-ui`): the calc fix turn, whose
//! root lists the project and reads two files in parallel, runs a failing test
//! suite, edits `src/calc.py`, creates `tests/test_edge.py`, re-runs the suite
//! and answers; then a second turn of two calls whose messages hold only
//! hidden thinking.
//!
//! The facts the daemon sends with the history are rebuilt from the calls and
//! their results, as the tools recorded them in that run: line counts of the
//! output, the suite's exit status, the re-run's three seconds, the edit's
//! counts and the created file.

use super::{super::*, Goldens};
use crate::{app::render::Clock, palette::TestPalette};
use crossterm::event::KeyEvent;
use quip_types::Appearance;

const PROJECT: &str = "/work/fixture/project";
/// The first turn's nodes, through its answer.
const TURN: usize = 15;
/// The first turn's nodes, through the re-run's result: the rows end the
/// transcript, so even the smallest screen shows them.
const ROWS: usize = 14;
const SIZES: [(u16, u16); 4] = [(120, 40), (80, 24), (40, 20), (20, 12)];

fn nodes() -> Vec<ConversationNode> {
    let value: serde_json::Value =
        serde_json::from_str(include_str!("../goldens/compact.json")).expect("fixture JSON");
    serde_json::from_value(value["root"].clone()).expect("fixture nodes")
}

/// The facts of every call settled in `nodes`.
fn summaries(nodes: &[ConversationNode]) -> Vec<ToolSummary> {
    let results: HashMap<&str, (String, bool)> = nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::Message(message) => {
                let call_id = message.tool_call_id.as_deref()?;
                let mut failed = false;
                let mut output = String::new();
                for block in &message.content {
                    if let ContentBlock::Text { text } = block {
                        if text == "Tool reported an error:\n" {
                            failed = true;
                        } else {
                            output.push_str(text);
                        }
                    }
                }
                Some((call_id, (output, failed)))
            }
            _ => None,
        })
        .collect();
    let mut summaries = Vec::new();
    for node in nodes {
        let NodePayload::Message(message) = &node.payload else {
            continue;
        };
        for block in &message.content {
            let ContentBlock::ToolCall {
                call_id,
                name,
                arguments,
            } = block
            else {
                continue;
            };
            let Some((output, failed)) = results.get(call_id.as_str()) else {
                continue;
            };
            let lines = Some(output.lines().count() as u64);
            let mut summary = ToolSummary {
                call_id: call_id.clone(),
                tool_id: ToolInvocationId::new(),
                run_id: Some(RunId::new()),
                name: name.clone(),
                state: ToolState::Settled,
                is_error: Some(*failed),
                uncertain: false,
                exit_code: None,
                wall_ms: None,
                lines: None,
                diff: None,
                created: None,
                has_patch: false,
            };
            match name.as_str() {
                "bash" => {
                    let command = arguments["command"].as_str().unwrap_or_default();
                    summary.lines = lines;
                    summary.exit_code = Some(i32::from(*failed));
                    summary.wall_ms = Some(if command.starts_with("sleep 3") {
                        3_100
                    } else {
                        40
                    });
                }
                "read" => summary.lines = lines,
                "edit" => {
                    summary.diff = Some(DiffStat {
                        added: 6,
                        removed: 4,
                        hunks: 2,
                    });
                    summary.has_patch = true;
                }
                "write" => {
                    let content = arguments["content"].as_str().unwrap_or_default();
                    summary.lines = Some(content.lines().count() as u64);
                    summary.created = Some(true);
                }
                _ => {}
            }
            summaries.push(summary);
        }
    }
    summaries
}

/// An app attached to the chat's first `count` nodes, drawn with the dark
/// test palette and the default appearance: compact, thinking hidden.
fn attached(count: usize) -> App {
    let nodes = nodes();
    let nodes = &nodes[..count];
    let first = &nodes[0];
    let session = Session {
        id: first.session_id,
        root_id: first.session_id,
        parent_id: None,
        copied_from: None,
        cwd: PROJECT.into(),
        name: String::new(),
        environment: None,
        active_branch: first.branch_id,
        metadata_revision: 1,
        created_at: first.created_at,
        updated_at: nodes.last().expect("nodes").created_at,
        archived: false,
    };
    let mut app = App {
        fullscreen: true,
        launch_cwd: PROJECT.into(),
        profile: Some(DisplayProfile {
            model: "local-qwen4".into(),
            thinking: "high".into(),
            context_tokens: 1_048_576,
            automatic_compaction: true,
        }),
        clock: Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: session.updated_at + 1_000,
        },
        ..App::default()
    };
    app.apply_appearance(Appearance::default());
    app.update(Update::Attached {
        ephemeral: false,
        branch: Branch {
            id: session.active_branch,
            session_id: session.id,
            head: nodes.last().map(|node| node.id),
            context_revision: nodes.len() as u64,
        },
        session: Box::new(session),
        nodes: nodes.to_vec(),
        run: None,
        summaries: summaries(nodes),
    });
    app.git_branch = Some("main".into());
    app
}

/// TX-01 at 120x40 and 80x24, and TX-15 at 40x20 and 20x12: the calc turn
/// as rows, cut in 3.3's order where they do not fit, before its answer. A tall screen holds the
/// whole turn: 30 rows from the prompt to the answer, where Pi 1.8 with
/// thinking hidden takes 112 (design 3.12). TX-05: the second turn absorbs
/// its hidden thinking, and Ctrl+T shows every run.
#[test]
fn compact_turn_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in SIZES {
        goldens.check("compact-calc-01-rows", &mut attached(ROWS), width, height);
    }
    let mut app = attached(TURN);
    goldens.check("compact-calc-02-turn-tall", &mut app, 120, 80);
    let rows: Vec<String> = app
        .transcript
        .rows(120)
        .iter()
        .map(|row| row.to_string().trim_end().to_owned())
        .collect();
    let prompt = rows
        .iter()
        .position(|row| row.contains("Run the tests and fix"))
        .expect("the prompt");
    let answer = rows
        .iter()
        .position(|row| row.starts_with(" Fixed both bugs"))
        .expect("the answer");
    assert_eq!(answer - prompt, 30, "{:#?}", &rows[prompt..=answer]);
    for (width, height) in [(120, 80), (40, 20)] {
        for row in app.transcript.rows(width) {
            assert!(
                row.width() <= usize::from(width),
                "{row:?} wraps at {width}x{height}"
            );
        }
    }

    let mut app = attached(nodes().len());
    goldens.check("compact-calc-03-absorbed", &mut app, 120, 40);
    let (actions, _received) = mpsc::channel(4);
    app.key(
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &actions,
    );
    goldens.check("compact-calc-04-thinking-shown", &mut app, 120, 40);
    goldens.finish("compact-calc-");
}
