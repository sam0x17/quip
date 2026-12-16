//! The compact transcript of design 3.12 (TX-01, TX-05, TX-15), opened by
//! Ctrl+O (TX-02) and by clicks (TX-03), and a call drawn live while it runs
//! (TX-04).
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
//! counts and the created file. `goldens/compact-calc.patch` is the patch
//! the edit recorded, which the Ctrl+O screens fetch.

use super::{super::*, Goldens};
use crate::app::patches::Change;
use crate::{
    app::render::Clock,
    palette::TestPalette,
    terminal::{InlinePlan, model::Replay},
    transcript::{DiffView, EditFile},
};
use crossterm::event::{KeyEvent, MouseButton, MouseEvent};
use quip_types::{Appearance, PreviewToolCall, Run, RunState, TokenUsage, TurnPhase, TurnPreview};
use ratatui::{Terminal, backend::TestBackend};
use std::sync::Arc;

const PROJECT: &str = "/work/fixture/project";
/// The first turn's nodes, through its answer.
pub(super) const TURN: usize = 15;
/// The first turn's nodes, through the re-run's result: the rows end the
/// transcript, so even the smallest screen shows them.
const ROWS: usize = 14;
const SIZES: [(u16, u16); 4] = [(120, 40), (80, 24), (40, 20), (20, 12)];

pub(super) fn nodes() -> Vec<ConversationNode> {
    let value: serde_json::Value =
        serde_json::from_str(include_str!("../goldens/compact.json")).expect("fixture JSON");
    serde_json::from_value(value["root"].clone()).expect("fixture nodes")
}

/// The facts of every call settled in `nodes`.
pub(super) fn summaries(nodes: &[ConversationNode]) -> Vec<ToolSummary> {
    let results: HashMap<&str, (String, bool)> = nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::Message(message) => {
                let call_id = message.tool_call_id.as_deref()?;
                let mut failed = false;
                let mut output = String::new();
                for block in &message.content {
                    if let ContentBlock::Text { text, .. } = block {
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
                ..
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
                job: None,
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
pub(super) fn attached(count: usize) -> App {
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
        binding: None,
    };
    let mut app = App {
        fullscreen: true,
        launch_cwd: PROJECT.into(),
        profile: Some(DisplayProfile {
            model: "local-qwen4".into(),
            thinking: "high".into(),
            context_tokens: 1_048_576,
            automatic_compaction: true,
            context_policy: None,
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
        names: Default::default(),
    });
    app.git_branch = Some("main".into());
    app
}

/// TX-01 at 120x40 and 80x24, and TX-15 at 40x20 and 20x12: the calc turn
/// as rows, cut in 3.3's order where they do not fit, before its answer. A tall screen holds the
/// whole turn: 30 rows from the prompt to the answer, where upstream 1.8 with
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

    for (width, height) in [(80, 24), (120, 40)] {
        let mut app = attached(nodes().len());
        goldens.check("compact-calc-03-absorbed", &mut app, width, height);
        let (actions, _received) = mpsc::channel(4);
        control(&mut app, &actions, 't');
        goldens.check("compact-calc-04-thinking-shown", &mut app, width, height);
    }
    goldens.finish("compact-calc-");
}

/// `src/calc.py` after the edit.
const CALC_FILE: EditFile = EditFile {
    lines: 39,
    final_newline: true,
    added: 6,
    removed: 4,
};

pub(super) fn control(app: &mut App, actions: &mpsc::Sender<Action>, character: char) {
    app.key(
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
        actions,
    );
}

/// Ask for the patches the screen needs, as the run loop does after a
/// draw, and answer them with the edit's recorded patch.
pub(super) fn serve_patches(
    app: &mut App,
    actions: &mpsc::Sender<Action>,
    asked: &mut mpsc::Receiver<Action>,
) {
    app.sync_patches(actions);
    let mut serial = 0;
    while let Ok(action) = asked.try_recv() {
        if let Action::ToolPatches { tool_ids, .. } = action {
            for tool_id in tool_ids {
                serial += 1;
                app.update(Update::ToolPatch {
                    tool_id,
                    view: Some(Arc::new(DiffView::new(
                        include_str!("../goldens/compact-calc.patch"),
                        false,
                        None,
                        Some(CALC_FILE),
                    ))),
                    serial,
                });
            }
        }
    }
    app.sync_patches(actions);
}

/// Left-click the first screen row of a `width` x `height` terminal that
/// shows `on`, a press and release on one cell, as a mouse does. A row
/// off the screen is scrolled to the top of the view first, as the wheel
/// would.
fn click(app: &mut App, actions: &mpsc::Sender<Action>, width: u16, height: u16, on: &str) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    let shown = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
        terminal.draw(|frame| app.draw(frame)).expect("test draw");
        let buffer = terminal.backend().buffer();
        (0..height).find(|&y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains(on)
        })
    };
    let mut found = shown(&mut terminal, app);
    if found.is_none() {
        let row = transcript_text(app, width)
            .iter()
            .position(|row| row.contains(on))
            .unwrap_or_else(|| panic!("no transcript row shows {on:?}"));
        app.scroll.scroll_to(app.view.transcript.start + row, true);
        found = shown(&mut terminal, app);
    }
    let row = found.unwrap_or_else(|| panic!("no screen row shows {on:?}"));
    // A click a while after the last one: two on the same word within the upstream
    // click interval are a double-click, which selects the word instead.
    app.selection.reset();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.event(
            Event::Mouse(MouseEvent {
                kind,
                column: 3,
                row,
                modifiers: KeyModifiers::NONE,
            }),
            actions,
        );
    }
}

pub(super) fn transcript_text(app: &mut App, width: u16) -> Vec<String> {
    app.transcript
        .rows(width)
        .iter()
        .map(|row| row.to_string().trim_end().to_owned())
        .collect()
}

/// TX-02 (D9): Ctrl+O on the calc turn opens its rows into the expanded
/// boxes, the group under its row, the reads at their `read <path>` header,
/// and the edit's box with the upstream diff once its patch arrives. A second Ctrl+O
/// returns the rows exactly, with its status line.
#[test]
fn ctrl_o_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in [(120, 40), (80, 24), (120, 260)] {
        let (actions, mut asked) = mpsc::channel(16);
        let mut app = attached(TURN);
        let compact = transcript_text(&mut app, width);
        control(&mut app, &actions, 'o');
        goldens.check("compact-ctrl-o-01-loading", &mut app, width, height);
        serve_patches(&mut app, &actions, &mut asked);
        goldens.check("compact-ctrl-o-02-expanded", &mut app, width, height);
        let rows = transcript_text(&mut app, width);
        assert!(rows.contains(&" [-] Ran 1 command, read 2 files".into()));
        assert!(rows.contains(&" read src/calc.py".into()));
        assert!(!rows.iter().any(|row| row.contains("def add(a, b)")));
        assert!(rows.iter().any(|row| row.starts_with(" -23     # BUG")));
        assert!(rows.contains(&" Tool output: expanded".into()));
        control(&mut app, &actions, 'o');
        let rows = transcript_text(&mut app, width);
        assert_eq!(rows[..compact.len()], compact);
        assert_eq!(
            rows[compact.len()..],
            ["", " Tool output: collapsed"],
            "only the status line follows"
        );
    }
    goldens.finish("compact-ctrl-o-");
}

/// TX-03 (D10): clicks show one more level. The group row opens into the
/// collapsed boxes, with no line of a file; the read's box then shows the
/// file, and the group's row closes the group. The re-run's row goes to its
/// last 5 lines, then all of them, then back to its row; the edit's row
/// opens into its diff box. Ctrl+O then Ctrl+O clears every click.
#[test]
fn click_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in [(120, 40), (80, 24)] {
        let (actions, mut asked) = mpsc::channel(16);
        let mut app = attached(TURN);
        let compact = transcript_text(&mut app, width);
        let group = "Ran 1 command, read 2 files";
        click(&mut app, &actions, width, height, group);
        goldens.check("compact-click-01-group-open", &mut app, width, height);
        let rows = transcript_text(&mut app, width);
        assert!(rows.contains(&" read src/calc.py".into()));
        assert!(!rows.iter().any(|row| row.contains("def add(a, b)")));
        click(&mut app, &actions, width, height, "read src/calc.py");
        goldens.check("compact-click-02-read-open", &mut app, width, height);
        assert!(transcript_text(&mut app, width).contains(&" def add(a, b):".into()));
        click(&mut app, &actions, width, height, group);
        assert_eq!(transcript_text(&mut app, width), compact);
        app.key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL), &actions);

        click(&mut app, &actions, width, height, "Ran sleep 3;");
        goldens.check("compact-click-03-command-tail", &mut app, width, height);
        click(&mut app, &actions, width, height, "$ sleep 3;");
        assert!(transcript_text(&mut app, width).contains(&" 56 checks, 0 failed".into()));
        click(&mut app, &actions, width, height, "$ sleep 3;");
        assert_eq!(transcript_text(&mut app, width), compact);

        click(&mut app, &actions, width, height, "Edited src/calc.py");
        serve_patches(&mut app, &actions, &mut asked);
        goldens.check("compact-click-04-edit-diff", &mut app, width, height);
        control(&mut app, &actions, 'o');
        control(&mut app, &actions, 'o');
        let rows = transcript_text(&mut app, width);
        assert_eq!(rows[..compact.len()], compact);
    }
    goldens.finish("compact-click-");
}

/// The second turn's count of the sample rows, which follows its read of
/// the notes and shares a message with hidden thinking.
pub(super) const COUNT: usize = 18;

/// TX-04 (design 3.6): the second turn's count of the sample rows held
/// while it runs, 12 seconds after the TUI first saw it. The call is a live
/// row after the cached rows, and the message's hidden thinking shows once:
/// the executor's preview keeps the committed message's thinking and the
/// call under its durable ID, and draws neither (P4). On release the call
/// joins the read's row above it, which absorbs the thinking.
#[test]
fn live_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let all = nodes();
    for (width, height) in [(120, 40), (80, 24)] {
        let mut app = attached(COUNT + 1);
        let session = app.session.clone().expect("a session");
        run_count(&mut app);
        // The TUI first sees the call at the frame drawn now.
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal.draw(|frame| app.draw(frame)).expect("test draw");
        let Clock::Fixed { now_ms, .. } = app.clock else {
            panic!("a fixed clock");
        };
        app.clock = Clock::Fixed {
            since_start: Duration::from_millis(12_300),
            now_ms,
        };
        let styles = goldens.check("compact-live-01-running", &mut app, width, height);
        let screen = screen_text(&mut app, width, height);
        let turn = screen
            .iter()
            .position(|row| row.contains("Check the notes"))
            .expect("the second prompt");
        let count = |text: &str| {
            screen[turn..]
                .iter()
                .filter(|row| row.contains(text))
                .count()
        };
        assert_eq!(count("Thinking..."), 1, "{screen:#?}");
        assert_eq!(
            count("⠸ Running wc -l data/sample.csv · 12s"),
            1,
            "{screen:#?}"
        );
        assert!(styles.contains("fg=#e45be2"), "the spinner's accent role");

        let released = &all[..COUNT + 2];
        app.update(Update::History {
            branch: Branch {
                id: session.active_branch,
                session_id: session.id,
                head: released.last().map(|node| node.id),
                context_revision: released.len() as u64,
            },
            nodes: released.to_vec(),
            older: false,
            summaries: summaries(released),
            names: Default::default(),
        });
        goldens.check("compact-live-02-released", &mut app, width, height);
        let rows = transcript_text(&mut app, width);
        let turn = rows
            .iter()
            .position(|row| row.contains("Check the notes"))
            .expect("the second prompt");
        assert_eq!(
            rows[turn..]
                .iter()
                .filter(|row| !row.is_empty())
                .collect::<Vec<_>>(),
            [
                " Check the notes against the sample data.",
                " [+] Read 1 file, ran 1 command"
            ]
        );
    }
    goldens.finish("compact-live-");
}

/// The text of a `width` x `height` screen, row by row.
pub(super) fn screen_text(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal.draw(|frame| app.draw(frame)).expect("test draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

/// Start a run on an app attached through the count's message, with the
/// executor's preview of the count as it runs.
pub(super) fn run_count(app: &mut App) {
    let all = nodes();
    let NodePayload::Message(message) = &all[COUNT].payload else {
        panic!("the count's message");
    };
    let Some(ContentBlock::ToolCall {
        call_id,
        name,
        arguments,
        ..
    }) = message.content.last()
    else {
        panic!("the count's call");
    };
    let session = app.session.clone().expect("a session");
    let run = Run {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        epoch: 1,
        state: RunState::Running,
        reason: None,
        pause_requested: false,
        pause_reason: None,
        final_response: None,
        attempt_started_at: None,
        model_retry: None,
    };
    app.update(Update::Run(Some(run.clone())));
    app.update(Update::Preview(TurnPreview {
        steerable: true,
        settled_tools: None,
        cache_apart: None,
        lease: run.lease(),
        stream_id: "fixture".into(),
        revision: 4,
        phase: TurnPhase::ExecutingTool,
        text: String::new(),
        thinking: "Then count the sample rows.".into(),
        tools: vec![PreviewToolCall {
            index: 0,
            call_id: call_id.clone(),
            name: name.clone(),
            arguments: arguments.to_string(),
            arguments_offset: 0,
        }],
        usage: TokenUsage::default(),
        truncated: false,
        notices: Vec::new(),
        text_offset: 0,
        thinking_offset: 0,
        settings_keys: None,
        prefill: None,
        wait: None,
    }));
}

/// In regular mode, a live row's spinner and time change on every frame
/// only while the row is on the screen. Once rows after it push it into
/// scrollback, where a change would take a full reprint on every frame, it
/// keeps the frame and time it was last drawn with.
#[test]
fn regular_mode_keeps_a_live_row_in_scrollback_still() {
    let _palette = TestPalette::Dark.install();
    let mut app = attached(COUNT + 1);
    app.fullscreen = false;
    run_count(&mut app);
    let (width, height) = (80, 24);
    let mut replay = Replay::new(width, height);
    let mut draw = |app: &mut App, millis: u64| {
        let Clock::Fixed { now_ms, .. } = app.clock else {
            panic!("a fixed clock");
        };
        app.clock = Clock::Fixed {
            since_start: Duration::from_millis(millis),
            now_ms,
        };
        let lines = app.inline_document(width, height);
        let plan = replay.draw(lines.clone());
        app.inline_drawn(width, lines.len() - replay.rows_on_screen());
        replay
            .check(&lines)
            .expect("the terminal shows the document");
        let live = lines
            .iter()
            .map(|line| line.to_string())
            .find(|row| row.contains("Running wc"))
            .expect("the live row");
        (plan, live)
    };
    let (_, first) = draw(&mut app, 0);
    let (plan, moving) = draw(&mut app, 2_500);
    assert_ne!(plan, InlinePlan::Full);
    assert_ne!(first, moving, "the row moves while it is on the screen");
    assert!(moving.contains(" · 2s"), "{moving:?}");

    // `/hotkeys` pushes the row into scrollback.
    app.transcript.show_hotkeys(app.keymap.hotkeys(false));
    let (_, pushed) = draw(&mut app, 2_600);
    for millis in [2_700, 3_500, 9_000] {
        let (plan, still) = draw(&mut app, millis);
        assert_ne!(plan, InlinePlan::Full, "at {millis} ms");
        assert_eq!(still, pushed, "at {millis} ms");
    }
}

/// An app whose last message runs `cargo test` and then reads each of
/// `reads` files, none of them settled, while the run executes the command:
/// Quip runs a message's calls in order, so the reads wait behind it.
fn queued(reads: usize) -> App {
    let mut app = attached(TURN);
    let session = app.session.clone().expect("a session");
    let mut all = nodes()[..TURN].to_vec();
    let last = all.last().expect("the answer").clone();
    let call = |call_id: String, name: &str, arguments: serde_json::Value| ContentBlock::ToolCall {
        call_id,
        name: name.into(),
        arguments,
        item: None,
    };
    let mut content = vec![call(
        "call_test".into(),
        "bash",
        serde_json::json!({ "command": "cargo test" }),
    )];
    content.extend((0..reads).map(|index| {
        call(
            format!("call_read_{index}"),
            "read",
            serde_json::json!({ "path": format!("src/file_{index}.rs") }),
        )
    }));
    all.push(ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        parent: Some(last.id),
        session_id: last.session_id,
        branch_id: last.branch_id,
        created_at: last.created_at + 1,
        payload: NodePayload::Message(Message {
            content,
            ..Message::text(Role::Assistant, "")
        }),
    });
    app.update(Update::History {
        branch: Branch {
            id: session.active_branch,
            session_id: session.id,
            head: all.last().map(|node| node.id),
            context_revision: all.len() as u64,
        },
        summaries: summaries(&all),
        names: Default::default(),
        nodes: all,
        older: false,
    });
    let run = Run {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        epoch: 1,
        state: RunState::Running,
        reason: None,
        pause_requested: false,
        pause_reason: None,
        final_response: None,
        attempt_started_at: None,
        model_retry: None,
    };
    app.update(Update::Run(Some(run.clone())));
    app.update(Update::Preview(TurnPreview {
        steerable: true,
        settled_tools: None,
        cache_apart: None,
        lease: run.lease(),
        stream_id: "fixture".into(),
        revision: 2,
        phase: TurnPhase::ExecutingTool,
        text: String::new(),
        thinking: String::new(),
        tools: vec![PreviewToolCall {
            index: 0,
            call_id: "call_test".into(),
            name: "bash".into(),
            arguments: r#"{"command":"cargo test"}"#.into(),
            arguments_offset: 0,
        }],
        usage: TokenUsage::default(),
        truncated: false,
        notices: Vec::new(),
        text_offset: 0,
        thinking_offset: 0,
        settings_keys: None,
        prefill: None,
        wait: None,
    }));
    app
}

fn at(app: &mut App, millis: u64) {
    let Clock::Fixed { now_ms, .. } = app.clock else {
        panic!("a fixed clock");
    };
    app.clock = Clock::Fixed {
        since_start: Duration::from_millis(millis),
        now_ms,
    };
}

/// Only the call that is executing has an elapsed time. The calls waiting
/// behind it keep their spinner and present-tense verb, without a time,
/// until they start.
#[test]
fn only_the_executing_call_counts_its_time() {
    let _palette = TestPalette::Dark.install();
    let mut app = queued(2);
    // The TUI first sees the call executing at the frame drawn now.
    screen_text(&mut app, 80, 24);
    at(&mut app, 5_200);
    let screen = screen_text(&mut app, 80, 24);
    let rows: Vec<&str> = screen
        .iter()
        .map(|row| row.trim_end())
        .filter(|row| row.contains("Running") || row.contains("Reading"))
        .collect();
    assert_eq!(
        rows,
        [
            " ⠴ Running cargo test · 5s",
            " ⠴ Reading src/file_0.rs",
            " ⠴ Reading src/file_1.rs",
        ],
        "{screen:#?}"
    );

    // When the executor starts the first read, the read's time counts from
    // then, and the command's row has none.
    let mut preview = app.preview.clone().expect("the preview");
    preview.revision += 1;
    preview.tools = vec![PreviewToolCall {
        index: 0,
        call_id: "call_read_0".into(),
        name: "read".into(),
        arguments: r#"{"path":"src/file_0.rs"}"#.into(),
        arguments_offset: 0,
    }];
    app.update(Update::Preview(preview));
    screen_text(&mut app, 80, 24);
    at(&mut app, 7_300);
    let screen = screen_text(&mut app, 80, 24);
    assert!(
        screen
            .iter()
            .any(|row| row.trim_end().ends_with("Reading src/file_0.rs · 2s")),
        "{screen:#?}"
    );
    assert!(
        screen
            .iter()
            .any(|row| row.trim_end().ends_with("Running cargo test")),
        "{screen:#?}"
    );
}

/// In regular mode, each live row in scrollback keeps the spinner frame
/// and time it was last drawn with, and only those: the rows still on the
/// screen move, without a full reprint, while the command that is running
/// stays where scrollback holds it.
#[test]
fn regular_mode_keeps_only_the_live_rows_in_scrollback_still() {
    let _palette = TestPalette::Dark.install();
    let mut app = queued(12);
    app.fullscreen = false;
    let (width, height) = (100, 16);
    let mut replay = Replay::new(width, height);
    let mut draw = |app: &mut App, millis: u64| {
        at(app, millis);
        let lines = app.inline_document(width, height);
        let plan = replay.draw(lines.clone());
        app.inline_drawn(width, lines.len() - replay.rows_on_screen());
        replay
            .check(&lines)
            .expect("the terminal shows the document");
        let rows: Vec<String> = lines.iter().map(ToString::to_string).collect();
        let find = |text: &str| {
            rows.iter()
                .position(|row| row.contains(text))
                .unwrap_or_else(|| panic!("no row shows {text:?}"))
        };
        let (command, last) = (find("Running cargo test"), find("src/file_11.rs"));
        assert!(
            command < lines.len() - replay.rows_on_screen(),
            "the command's row is in scrollback"
        );
        assert!(
            last >= lines.len() - replay.rows_on_screen(),
            "the last read is on screen"
        );
        (plan, rows[command].clone(), rows[last].clone())
    };
    let (_, command, mut last) = draw(&mut app, 0);
    let mut moved = 0;
    for millis in (1..=60).map(|step| step * 90) {
        let (plan, still, now) = draw(&mut app, millis);
        assert_ne!(plan, InlinePlan::Full, "at {millis} ms");
        assert_eq!(still, command, "at {millis} ms");
        moved += usize::from(now != last);
        last = now;
    }
    assert!(moved > 40, "the rows on screen move: {moved} of 60 frames");
}

/// TX-12 (design 3.13): in regular mode, Ctrl+O first fetches the patch of
/// the edit whose box it shows, then changes the transcript once. The edit
/// is above the screen, so the change takes one full reprint, which already
/// shows the diff; without the wait, the patch arriving would take a
/// second. A second Ctrl+O while the first waits leaves everything as it
/// is, and one that folds the boxes again waits for nothing.
#[test]
fn regular_mode_ctrl_o_waits_for_the_diff_and_reprints_once() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (120, 40);
    let mut app = attached(TURN);
    app.fullscreen = false;
    let (actions, mut asked) = mpsc::channel(16);
    let mut replay = Replay::new(width, height);
    // As the run loop does: make a change that is ready, draw, then ask
    // for the patches the frame needs.
    let mut draw = |app: &mut App| {
        app.poll_prefetch();
        let lines = app.inline_document(width, height);
        let plan = replay.draw(lines.clone());
        app.inline_drawn(width, lines.len() - replay.rows_on_screen());
        replay
            .check(&lines)
            .expect("the terminal shows the document");
        app.sync_patches(&actions);
        let text: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        (plan, text)
    };
    let shows = |text: &[String], what: &str| text.iter().any(|row| row.contains(what));
    let (_, compact) = draw(&mut app);

    control(&mut app, &actions, 'o');
    let (plan, text) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(text, compact, "nothing changes while the patch is fetched");
    control(&mut app, &actions, 'o');
    assert!(
        app.prefetch.is_none(),
        "the second Ctrl+O cancels the first"
    );
    let (plan, text) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(text, compact);

    control(&mut app, &actions, 'o');
    draw(&mut app);
    serve_patches(&mut app, &actions, &mut asked);
    let (plan, text) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Full);
    assert!(shows(&text, " -23     # BUG"), "{text:#?}");
    assert!(!shows(&text, "Loading diff"), "{text:#?}");
    assert!(shows(&text, " Tool output: expanded"));
    let (plan, _) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Unchanged);

    // Folding needs no patch, so it is made at once.
    control(&mut app, &actions, 'o');
    assert!(app.prefetch.is_none());
    let (plan, text) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Full);
    assert!(shows(&text, " Tool output: collapsed"));
    assert!(!shows(&text, "# BUG"));
    let (plan, _) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Unchanged);

    // The `full` preset, saved in the settings, shows the edit's box with
    // its diff, whose patch is in the cache: one reprint, at once.
    app.change_display(Change::Appearance(Appearance::full()));
    assert!(app.prefetch.is_none());
    let (plan, text) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Full);
    assert!(shows(&text, " -23     # BUG"), "{text:#?}");
    assert!(!shows(&text, "Loading diff"));
}

/// The `full` preset saved in regular mode waits for the edit's patch
/// as Ctrl+O does, then reprints once with the diff (TX-12).
#[test]
fn regular_mode_preset_waits_for_the_diff_and_reprints_once() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (120, 40);
    let mut app = attached(TURN);
    app.fullscreen = false;
    let (actions, mut asked) = mpsc::channel(16);
    let mut replay = Replay::new(width, height);
    let mut fulls = 0;
    let mut draw = |app: &mut App| {
        app.poll_prefetch();
        let lines = app.inline_document(width, height);
        let plan = replay.draw(lines.clone());
        app.inline_drawn(width, lines.len() - replay.rows_on_screen());
        replay
            .check(&lines)
            .expect("the terminal shows the document");
        app.sync_patches(&actions);
        fulls += usize::from(plan == InlinePlan::Full);
        lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
    };
    let compact = draw(&mut app);
    app.change_display(Change::Appearance(Appearance::full()));
    assert!(app.prefetch.is_some());
    assert_eq!(draw(&mut app), compact);
    serve_patches(&mut app, &actions, &mut asked);
    let text = draw(&mut app);
    draw(&mut app);
    assert_eq!(fulls, 1);
    assert!(
        text.iter().any(|row| row.contains(" -23     # BUG")),
        "{text:#?}"
    );
    assert!(!text.iter().any(|row| row.contains("Loading diff")));
    // Upstream shows thinking.
    assert!(!text.iter().any(|row| row.contains("Thinking...")));
}
