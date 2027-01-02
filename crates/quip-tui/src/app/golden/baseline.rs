//! Today's screens for the transcript fixture, before the transcript-ui
//! batches change them. `goldens/baseline.json` holds the two histories the
//! local PTY baseline scenario recorded (`.local/verification/transcript-ui`):
//! a root chat that edits a file, writes another, runs a build, spawns the
//! `Surveyor` child and waits for it, then runs `!seq 1 45`; and the child,
//! which sends an update, reads a file and answers.
//!
//! The walk replays that scenario's steps as the worker's updates and keys,
//! and checks each of its screens at 120x40 and 80x24, and the screens the
//! scenario captured tall at a tall size too. The PTY captures `02` and `03`
//! are one screen here: on `main` the root's screen does not change while the
//! child works. In regular mode the walk draws after every update and key, as
//! the run loop does, and the named screens only label the draws.

use super::{super::*, Goldens, apply_theme, color_name};
use crate::transcript::{DiffView, EditFile};
use crate::{
    app::render::Clock,
    network::SummaryUpdate,
    palette::{InstalledPalette, TestPalette},
    terminal::{InlinePlan, model::Replay},
};
use crossterm::event::KeyEvent;
use quip_types::Appearance;
use std::{cell::RefCell, sync::Arc};

const PROJECT: &str = "/work/fixture/project";
const OBJECTIVE: &str = "Survey notes.txt and report the fixture value.";
const BUILD: &str = "cat .gates/build >/dev/null; seq 1 60 | sed 's/^/build step /'";
/// The root's edit of `src/app.py`, and the patch the edit tool recorded.
const BUILD_CALL: &str = "call_01a25f00-cda3-71dc-a7a5-94098fcd2ba7";
const EDIT_CALL: &str = "call_01a25f00-ccdf-7167-a7c3-ca38c77776a7";
/// The root's write of `NOTES.md`, and the child's read of `notes.txt`.
const WRITE_CALL: &str = "call_01a25f00-cd40-76c7-bb24-d5d5d7dfeec2";
const READ_CALL: &str = "call_01a25f01-07df-71f5-bca2-985ec00a6d10";
const EDIT_TOOL: &str = "01a25f00-ccdf-7167-a7c3-ca38c77776a8";
/// `src/app.py` after the edit: ten handlers of three lines, plus three.
const EDIT_FILE: EditFile = EditFile {
    lines: 33,
    final_newline: true,
    added: 4,
    removed: 1,
};
const EDIT_PATCH: &str = "--- a/src/app.py\n+++ b/src/app.py\n@@ -4,8 +4,11 @@\n def handler_2(request):\n     return \"value 2\"\n \n def handler_3(request):\n+    \"\"\"Return the third value, now validated.\"\"\"\n+    if request is None:\n+        raise ValueError(\"missing request\")\n     return \"value 3\"\n \n def handler_4(request):\n     return \"value 4\"\n@@ -19,9 +22,9 @@\n def handler_7(request):\n     return \"value 7\"\n \n def handler_8(request):\n-    return \"value 8\"\n+    return \"value eight\"\n \n def handler_9(request):\n     return \"value 9\"\n \n";
const SIZES: [(u16, u16); 2] = [(120, 40), (80, 24)];
/// Background roles that screens must show with the dark palette, so the
/// goldens cannot lose their backgrounds unnoticed.
const BACKGROUNDS: [(&str, (u16, u16), &[&str]); 5] = [
    (
        "01b-bash-running",
        (120, 40),
        &["toolPendingBg", "toolSuccessBg"],
    ),
    (
        "01b-bash-running",
        (80, 24),
        &["toolPendingBg", "toolSuccessBg"],
    ),
    (
        "04-finished",
        (120, 40),
        &["toolSuccessBg", "customMessageBg"],
    ),
    // The spawn and the wait are agent rows, so the bottom of the short
    // screen has no tool box.
    ("04-finished", (80, 24), &["customMessageBg"]),
    (
        "04-finished",
        (120, 160),
        &["userMessageBg", "toolSuccessBg", "customMessageBg"],
    ),
];
/// The screens the scenario captured on a tall terminal, and their sizes.
const TALL: [(&str, (u16, u16)); 4] = [
    ("04-finished", (120, 160)),
    ("06-expanded", (120, 200)),
    ("07-expanded-thinking-hidden", (120, 200)),
    ("12-child-chat-expanded", (120, 80)),
];

struct Fixture {
    root: Vec<ConversationNode>,
    child: Vec<ConversationNode>,
}

impl Fixture {
    fn load() -> Self {
        let value: serde_json::Value =
            serde_json::from_str(include_str!("../goldens/baseline.json")).expect("fixture JSON");
        let nodes = |key: &str| -> Vec<ConversationNode> {
            serde_json::from_value(value[key].clone()).expect("fixture nodes")
        };
        Self {
            root: nodes("root"),
            child: nodes("child"),
        }
    }

    fn session(&self, child: bool) -> Session {
        let (nodes, root) = (if child { &self.child } else { &self.root }, &self.root[0]);
        Session {
            id: nodes[0].session_id,
            root_id: root.session_id,
            parent_id: child.then_some(root.session_id),
            copied_from: None,
            cwd: PROJECT.into(),
            name: if child {
                "Surveyor".into()
            } else {
                String::new()
            },
            environment: None,
            active_branch: nodes[0].branch_id,
            metadata_revision: 1,
            created_at: nodes[0].created_at,
            updated_at: nodes.last().expect("fixture nodes").created_at,
            archived: false,
            binding: None,
        }
    }

    fn agent(&self) -> AgentCard {
        AgentCard {
            objective: OBJECTIVE.into(),
            state: AgentState::Complete,
            model: "local-qwen4".into(),
            updated_at: self.child.last().expect("child nodes").created_at,
        }
    }

    /// The facts the worker sends with `nodes`: those of each call settled
    /// in them, as the tools recorded them in the scenario.
    fn summaries(nodes: &[ConversationNode]) -> Vec<ToolSummary> {
        let settled = |call_id: &str| {
            nodes.iter().any(|node| {
                matches!(&node.payload, NodePayload::Message(message)
                    if message.tool_call_id.as_deref() == Some(call_id))
            })
        };
        let fact = |call_id: &str, name: &str, tool_id: &str| ToolSummary {
            call_id: call_id.into(),
            tool_id: tool_id.parse().expect("a tool ID"),
            run_id: None,
            name: name.into(),
            state: ToolState::Settled,
            is_error: Some(false),
            uncertain: false,
            exit_code: None,
            wall_ms: None,
            lines: None,
            diff: None,
            created: None,
            has_patch: false,
            job: None,
        };
        [
            ToolSummary {
                diff: Some(DiffStat {
                    added: 4,
                    removed: 1,
                    hunks: 2,
                }),
                has_patch: true,
                ..fact(EDIT_CALL, "edit", EDIT_TOOL)
            },
            ToolSummary {
                lines: Some(25),
                created: Some(true),
                ..fact(WRITE_CALL, "write", "01a25f00-cd40-76c7-bb24-d5d5d7dfeec3")
            },
            ToolSummary {
                lines: Some(60),
                exit_code: Some(0),
                wall_ms: Some(2_400),
                ..fact(BUILD_CALL, "bash", "01a25f00-cda3-71dc-a7a5-94098fcd2ba8")
            },
            ToolSummary {
                lines: Some(1),
                ..fact(READ_CALL, "read", "01a25f01-07df-71f5-bca2-985ec00a6d11")
            },
        ]
        .into_iter()
        .filter(|summary| settled(&summary.call_id))
        .collect()
    }

    /// The names the worker sends with `nodes`: the child's, from the spawn
    /// in the root's window, and the root's, `main`, in the child's.
    fn names(session: &Session, nodes: &[ConversationNode]) -> crate::transcript::AgentNames {
        let (mut names, ..) = crate::transcript::names_in(nodes);
        if let Some(parent) = session.parent_id {
            names.insert(parent, "main".into());
        }
        names
    }

    /// Shortly after the last node, so every age in the picker reads `now`.
    fn now_ms(&self) -> u64 {
        self.root
            .iter()
            .chain(&self.child)
            .map(|node| node.created_at)
            .max()
            .expect("nodes")
            + 1_000
    }
}

fn branch(session: &Session, nodes: &[ConversationNode]) -> Branch {
    Branch {
        id: session.active_branch,
        session_id: session.id,
        head: nodes.last().map(|node| node.id),
        context_revision: nodes.len() as u64,
    }
}

fn run(session: &Session, state: RunState) -> Run {
    Run {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        epoch: 1,
        state,
        reason: None,
        pause_requested: false,
        pause_reason: None,
        final_response: None,
        attempt_started_at: None,
        model_retry: None,
    }
}

/// What a walk shows its visitor.
#[derive(Clone, Copy, Debug)]
enum Visit<'a> {
    /// The app after an update or key, which the run loop draws.
    Step,
    /// One of the scenario's named screens, reached by the steps before it.
    Screen(&'a str),
}

struct Walk<F> {
    app: App,
    actions: mpsc::Sender<Action>,
    received: mpsc::Receiver<Action>,
    visit: F,
    /// Patches the walk's patch task answered.
    served: u64,
    _palette: InstalledPalette,
}

impl<F: FnMut(Visit<'_>, &mut App)> Walk<F> {
    fn check(&mut self, name: &str) {
        (self.visit)(Visit::Screen(name), &mut self.app);
    }

    /// The run loop makes a change whose patches are in, draws, then asks
    /// for the patches the frame needs.
    fn step(&mut self) {
        self.app.poll_prefetch();
        (self.visit)(Visit::Step, &mut self.app);
        self.app.sync_patches(&self.actions);
    }

    fn update(&mut self, update: Update) {
        self.app.update(update);
        self.app.poll_prefetch();
        self.app.sync_patches(&self.actions);
        self.step();
    }

    /// The worker's patch task answers the patches asked for, which must be
    /// none unless `asked`.
    fn serve_patches(&mut self, asked: bool) {
        let mut answered = false;
        while let Ok(action) = self.received.try_recv() {
            if let Action::ToolPatches { tool_ids, .. } = action {
                for tool_id in tool_ids {
                    assert_eq!(tool_id.to_string(), EDIT_TOOL);
                    self.served += 1;
                    self.app.update(Update::ToolPatch {
                        tool_id,
                        view: Some(Arc::new(DiffView::new(
                            EDIT_PATCH,
                            false,
                            None,
                            Some(EDIT_FILE),
                        ))),
                        serial: self.served,
                    });
                    answered = true;
                }
            }
        }
        assert_eq!(answered, asked, "the edit's patch was asked for");
        self.app.sync_patches(&self.actions);
        self.step();
    }

    fn attach(&mut self, session: &Session, nodes: &[ConversationNode]) {
        self.app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(session.clone()),
            branch: branch(session, nodes),
            nodes: nodes.to_vec(),
            run: None,
            summaries: Fixture::summaries(nodes),
            names: Fixture::names(session, nodes),
        });
        // The worker reads the branch from the chat's directory.
        self.app.git_branch = Some("main".into());
        self.app.sync_patches(&self.actions);
        self.step();
    }

    fn history(&mut self, session: &Session, nodes: &[ConversationNode]) {
        self.update(Update::History {
            branch: branch(session, nodes),
            nodes: nodes.to_vec(),
            older: false,
            summaries: Fixture::summaries(nodes),
            names: Fixture::names(session, nodes),
        });
    }

    fn key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        self.app.key(KeyEvent::new(code, modifiers), &self.actions);
        self.step();
    }

    fn control(&mut self, character: char) {
        self.key(KeyCode::Char(character), KeyModifiers::CONTROL);
    }

    fn type_text(&mut self, text: &str) {
        for character in text.chars() {
            self.key(KeyCode::Char(character), KeyModifiers::NONE);
        }
    }
}

/// The fixture's sessions and a walk over a fullscreen or regular-mode `App`
/// drawn with `palette`, which stays installed until the walk ends, and the
/// saved `appearance`.
fn start<F: FnMut(Visit<'_>, &mut App)>(
    palette: TestPalette,
    fullscreen: bool,
    appearance: Appearance,
    visit: F,
) -> (Fixture, Session, Session, Walk<F>) {
    let installed = palette.install();
    let fixture = Fixture::load();
    let (root, child) = (fixture.session(false), fixture.session(true));
    let (actions, received) = mpsc::channel(64);
    let mut walk = Walk {
        app: App {
            fullscreen,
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
                now_ms: fixture.now_ms(),
            },
            ..App::default()
        },
        actions,
        received,
        visit,
        served: 0,
        _palette: installed,
    };
    apply_theme(&mut walk.app, palette);
    walk.app.apply_appearance(appearance);
    (fixture, root, child, walk)
}

fn picker_row(session: &Session, first_prompt: Option<&str>, message_count: u64) -> PickerRow {
    PickerRow {
        ephemeral: false,
        session: session.clone(),
        run: None,
        shell: None,
        goal: None,
        first_prompt: first_prompt.map(Into::into),
        message_count,
        coordination: Default::default(),
    }
}

/// Replay the scenario on a fullscreen or regular-mode `App` drawn with
/// `palette` and `appearance`, visiting the app after every update and key
/// and at each named screen.
fn walk(
    palette: TestPalette,
    fullscreen: bool,
    appearance: Appearance,
    visit: impl FnMut(Visit<'_>, &mut App),
) {
    let (fixture, root, child, mut walk) = start(palette, fullscreen, appearance.clone(), visit);
    // An edit on a change row needs no patch until Ctrl+O shows its box.
    let boxed = !appearance.collapse.changes;

    walk.attach(&root, &[]);
    walk.check("01-startup");

    // The build call is held. The executor's preview keeps the committed
    // message's thinking and the running call under its durable ID; the
    // committed message already draws both, so they show once (P4).
    let running = run(&root, RunState::Running);
    walk.update(Update::Run(Some(running.clone())));
    walk.history(&root, &fixture.root[..7]);
    walk.serve_patches(boxed);
    walk.update(Update::Preview(TurnPreview {
        steerable: true,
        settled_tools: None,
        cache_apart: None,
        lease: running.lease(),
        stream_id: "fixture".into(),
        revision: 3,
        phase: TurnPhase::ExecutingTool,
        text: String::new(),
        thinking: "I will edit, write, run the build, then delegate.".into(),
        tools: vec![PreviewToolCall {
            index: 0,
            call_id: BUILD_CALL.into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": BUILD }).to_string(),
            arguments_offset: 0,
        }],
        usage: TokenUsage::default(),
        truncated: false,
        notices: Vec::new(),
        text_offset: 0,
        thinking_offset: 0,
        settings_keys: None,
        summarized_bytes: None,
        prefill: None,
        wait: None,
    }));
    walk.check("01b-bash-running");

    // The root's turn ends on `agent_wait` while the child works.
    walk.update(Update::Run(Some(run(&root, RunState::Completed))));
    walk.history(&root, &fixture.root[..11]);
    walk.check("02-child-running");

    // The child's completion wakes the root, which answers.
    walk.history(&root, &fixture.root[..15]);
    walk.check("04-finished");
    // Ctrl+O shows the edit's box, whose patch a change row did not need.
    walk.control('o');
    walk.serve_patches(!boxed);
    walk.check("06-expanded");
    walk.control('t');
    walk.check("07-expanded-thinking-hidden");
    walk.control('t');
    walk.control('o');

    // `!seq 1 45`, once its node is in the history.
    walk.history(&root, &fixture.root);
    walk.check("08-user-shell");

    // `/agents`.
    let child_id = child.id;
    walk.update(Update::AgentNotice(format!(
        "Agent history\n{child_id} · complete · {OBJECTIVE}"
    )));
    walk.check("09-agents-list");

    // `/resume`, threaded, with the finished child folded under its parent.
    let mut rows = vec![
        picker_row(&root, Some("Run the transcript fixture scenario."), 12),
        picker_row(&child, None, 5),
    ];
    rows[0].coordination.child_count = 1;
    rows[0].coordination.closed_descendants = 1;
    rows[1].coordination.agent = Some(fixture.agent());
    rows[1].coordination.depth = 1;
    walk.update(Update::Picker(rows));
    walk.check("10-resume-threaded");
    walk.key(KeyCode::Esc, KeyModifiers::NONE);

    // `/agents open <child>`.
    walk.attach(&child, &fixture.child);
    walk.update(Update::AgentCard {
        session_id: child.id,
        agent: Some(fixture.agent()),
    });
    walk.check("11-child-chat");
    walk.control('o');
    walk.check("12-child-chat-expanded");
    walk.control('o');

    // `/agents parent`.
    walk.attach(&root, &fixture.root);
    walk.check("13-back-to-parent");

    // `/compact`, which the daemon refuses.
    assert!(walk.app.start_compaction("", &walk.actions));
    walk.step();
    let mut compaction = None;
    while let Ok(action) = walk.received.try_recv() {
        if let Action::Compact(request) = action {
            compaction = Some(request.id);
        }
    }
    walk.update(Update::Compaction {
        id: compaction.expect("a compaction request"),
        state: SummaryUpdate::Finished("Nothing to compact (session too small)"),
    });
    walk.check("14-compacted");
}

/// Assert that `styles`, the dark golden of screen `name` at `size`, has a
/// run in each background `BACKGROUNDS` lists for it. Returns how many
/// entries applied.
fn assert_backgrounds(name: &str, size: (u16, u16), styles: &str) -> usize {
    let entries = BACKGROUNDS
        .iter()
        .filter(|(screen, at, _)| *screen == name && *at == size);
    let mut applied = 0;
    for (_, _, roles) in entries {
        for background in *roles {
            let color = crate::palette::role(background)
                .bg
                .expect("a background role");
            let run = format!(" bg={}", color_name(color));
            assert!(
                styles.contains(&run),
                "{name} at {size:?} has no {background} run ({run}):\n{styles}"
            );
        }
        applied += 1;
    }
    applied
}

/// Every screen with the dark palette at each size, and with the fallback
/// palette at the first.
#[test]
fn baseline_screens_match_their_goldens() {
    let mut goldens = Goldens::new();
    let mut painted = 0;
    for (width, height) in SIZES {
        walk(TestPalette::Dark, true, Appearance::full(), |visit, app| {
            if let Visit::Screen(name) = visit {
                let styles = goldens.check(&format!("baseline-{name}"), app, width, height);
                painted += assert_backgrounds(name, (width, height), &styles);
            }
        });
    }
    walk(TestPalette::Dark, true, Appearance::full(), |visit, app| {
        if let Visit::Screen(name) = visit
            && let Some((_, (width, height))) = TALL.iter().find(|(tall, _)| *tall == name)
        {
            let styles = goldens.check(&format!("baseline-{name}"), app, *width, *height);
            painted += assert_backgrounds(name, (*width, *height), &styles);
        }
    });
    assert_eq!(painted, BACKGROUNDS.len());
    let (width, height) = SIZES[0];
    walk(
        TestPalette::Fallback,
        true,
        Appearance::full(),
        |visit, app| {
            if let Visit::Screen(name) = visit {
                goldens.check(&format!("baseline-{name}"), app, width, height);
            }
        },
    );
    goldens.finish("baseline-");
}

/// The screens of the walk that the compact transcript changes (design 3.2),
/// the transcript a chat without settings shows.
const COMPACT: [&str; 6] = [
    "01b-bash-running",
    "04-finished",
    "06-expanded",
    "08-user-shell",
    "11-child-chat",
    "13-back-to-parent",
];

/// The same walk with the default appearance: calls are rows, an edit has
/// its counts and no diff until Ctrl+O shows its box, and short notes stay
/// visible between calls. The running build is a live row;
/// the agent tools keep their full boxes until a later batch.
#[test]
fn compact_screens_match_their_goldens() {
    let mut goldens = Goldens::new();
    for (width, height) in SIZES {
        walk(
            TestPalette::Dark,
            true,
            Appearance::default(),
            |visit, app| {
                if let Visit::Screen(name) = visit
                    && COMPACT.contains(&name)
                {
                    goldens.check(&format!("compact-baseline-{name}"), app, width, height);
                }
            },
        );
    }
    goldens.finish("compact-baseline-");
}

/// Regular mode prints the same walk inline, drawing after every update and
/// key as the run loop does: attaching, history pages with their display
/// facts, a held call, patches arriving after the edit was drawn, Ctrl+O and
/// Ctrl+T, the child's chat and a terminal resize (TX-16). After every draw
/// the terminal, scrollback included, shows exactly the document. Changes
/// above the rewind window, such as Ctrl+O or a diff that grows an edit
/// drawn earlier, and the resize take the upstream full render.
#[test]
fn regular_mode_shows_the_document_after_every_draw() {
    for ((size, resized), appearance) in [
        ((120, 40), (100, 30)),
        ((80, 24), (120, 40)),
        ((120, 240), (120, 200)),
    ]
    .into_iter()
    .flat_map(|sizes| [(sizes, Appearance::full()), (sizes, Appearance::default())])
    {
        let mut replay = Replay::new(size.0, size.1);
        let (mut current, mut draws, mut full) = (size, 0, 0);
        walk(
            TestPalette::Dark,
            false,
            appearance.clone(),
            |visit, app| match visit {
                Visit::Step => {
                    let (width, height) = current;
                    let lines = app.inline_document(width, height);
                    let plan = replay.draw(lines.clone());
                    app.inline_drawn(width, lines.len() - replay.rows_on_screen());
                    draws += 1;
                    full += usize::from(plan == InlinePlan::Full);
                    if let Err(problem) = replay.check(&lines) {
                        panic!("draw {draws} at {width}x{height}, {plan:?}: {problem}");
                    }
                    if let Err(problem) = replay.check_screen(&lines) {
                        panic!("draw {draws} at {width}x{height}, {plan:?}: {problem}");
                    }
                }
                Visit::Screen("08-user-shell") => {
                    current = resized;
                    replay.resize(resized.0, resized.1);
                }
                Visit::Screen(_) => {}
            },
        );
        assert!(draws > 20, "{draws} draws");
        assert!(
            full >= 1,
            "{full} full renders at {size:?} with {appearance:?}"
        );
    }
}

/// Closing a long picker shrinks the document, so fewer than `height - 1`
/// of its rows stay on screen. Typing then changes rows inside that smaller
/// window and is drawn exactly. Ctrl+T then changes rows in scrollback,
/// which takes the upstream full render, and typing after it is drawn in place.
#[test]
fn regular_mode_redraws_the_rows_left_on_screen_after_the_picker_closes() {
    let (width, height) = (80, 24);
    let replay = RefCell::new(Replay::new(width, height));
    let last = RefCell::new(None);
    let (fixture, root, child, mut walk) = start(
        TestPalette::Dark,
        false,
        Appearance::full(),
        |visit, app| {
            let Visit::Step = visit else {
                return;
            };
            let lines = app.inline_document(width, height);
            let mut replay = replay.borrow_mut();
            let plan = replay.draw(lines.clone());
            app.inline_drawn(width, lines.len() - replay.rows_on_screen());
            if let Err(problem) = replay.check(&lines) {
                panic!("{plan:?}: {problem}");
            }
            last.replace(Some(plan));
        },
    );
    // Ctrl+T must change a block above the viewport. The original
    // one-line note always stays open, so use a longer note here.
    let mut history = fixture.child.clone();
    for node in &mut history {
        if let NodePayload::Message(message) = &mut node.payload {
            for item in &mut message.content {
                if let quip_types::ContentBlock::Thinking { text, .. } = item {
                    text.push_str("\n\nCheck the saved value.\n\nReport the result.");
                }
            }
        }
    }
    walk.attach(&child, &history);
    let mut rows = vec![picker_row(
        &root,
        Some("Run the transcript fixture scenario."),
        12,
    )];
    for index in 1..18 {
        let mut session = child.clone();
        session.id = SessionId::new();
        session.name = format!("Surveyor {index}");
        rows.push(picker_row(&session, None, 5));
    }
    walk.update(Update::Picker(rows));
    walk.key(KeyCode::Esc, KeyModifiers::NONE);
    walk.type_text("/");
    walk.key(KeyCode::Backspace, KeyModifiers::NONE);
    walk.type_text("hello");
    assert_eq!(walk.app.editor.text(), "hello");
    assert!(matches!(*last.borrow(), Some(InlinePlan::InPlace(_))));
    let window = replay.borrow().rows_on_screen();
    assert!(window < usize::from(height) - 1, "{window} rows on screen");
    // The screen shows the document from below the logo, so it stays still.
    assert!(!walk.app.logo_visible);
    walk.control('t');
    assert_eq!(*last.borrow(), Some(InlinePlan::Full));
    let length = walk.app.inline_document(width, height).len();
    assert_eq!(replay.borrow().shown_rows(), length);
    assert_eq!(replay.borrow().rows_on_screen(), usize::from(height) - 1);
    // Typing is drawn where it stands again.
    walk.type_text("!");
    assert!(matches!(*last.borrow(), Some(InlinePlan::InPlace(_))));
}

/// Regular mode turns the logo only while the whole document is on screen.
/// When the chat outgrows the screen mid-turn, the same draw takes the logo
/// back to its front face, while its rows can still be rewritten, so no
/// turned frame freezes into scrollback. Quitting then rewrites no row in
/// scrollback and takes no full render, which would clear the terminal's
/// scrollback; upstream does not draw on exit at all.
#[test]
fn regular_mode_rests_the_logo_before_it_leaves_the_screen_and_quits_without_a_full_render() {
    let (width, height) = (100, 30);
    let replay = RefCell::new(Replay::new(width, height));
    let last = RefCell::new(None);
    let (fixture, root, _child, mut walk) = start(
        TestPalette::Dark,
        false,
        Appearance::full(),
        |visit, app| {
            let Visit::Step = visit else {
                return;
            };
            let lines = app.inline_document(width, height);
            let mut replay = replay.borrow_mut();
            let plan = replay.draw(lines.clone());
            app.inline_drawn(width, lines.len() - replay.rows_on_screen());
            if let Err(problem) = replay.check(&lines) {
                panic!("{plan:?}: {problem}");
            }
            last.replace(Some(plan));
        },
    );
    walk.attach(&root, &[]);
    let front = walk.app.inline_document(width, height)[..5].to_vec();
    assert!(walk.app.logo_visible);
    // The run loop turns the logo while it is on screen.
    let turned = render::LOGO_FRAMES / 2;
    walk.app.logo_frame = turned;
    walk.step();
    assert_ne!(walk.app.inline_document(width, height)[..5], front[..]);

    // The chat outgrows the screen.
    walk.history(&root, &fixture.root);
    assert!(!walk.app.logo_visible);
    assert_eq!(walk.app.logo_frame, 0);
    assert_ne!(*last.borrow(), Some(InlinePlan::Full));
    let lines = walk.app.inline_document(width, height);
    assert!(replay.borrow().rows_on_screen() < lines.len());
    assert_eq!(lines[..5], front[..]);

    // Ctrl+C twice.
    let lines = walk.app.exit_document(width, height);
    let plan = replay.borrow_mut().draw(lines.clone());
    assert_ne!(plan, InlinePlan::Full);
    replay.borrow().assert_shows(&lines);

    // Exit leaves a frame it cannot rewrite in place where it is.
    walk.app.logo_frame = turned;
    walk.app.exit_document(width, height);
    assert_eq!(walk.app.logo_frame, turned);
}

/// While the whole document is on screen, exit turns the logo back to its
/// front face in place.
#[test]
fn regular_mode_rests_a_turning_logo_on_exit_in_place() {
    let (width, height) = (100, 30);
    let replay = RefCell::new(Replay::new(width, height));
    let (_fixture, root, _child, mut walk) = start(
        TestPalette::Dark,
        false,
        Appearance::full(),
        |visit, app| {
            let Visit::Step = visit else {
                return;
            };
            let lines = app.inline_document(width, height);
            let mut replay = replay.borrow_mut();
            replay.draw(lines.clone());
            app.inline_drawn(width, lines.len() - replay.rows_on_screen());
        },
    );
    walk.attach(&root, &[]);
    walk.app.logo_frame = render::LOGO_FRAMES / 2;
    walk.step();
    assert!(walk.app.logo_visible);
    let lines = walk.app.exit_document(width, height);
    assert_eq!(walk.app.logo_frame, 0);
    let plan = replay.borrow_mut().draw(lines.clone());
    assert!(
        !matches!(plan, InlinePlan::Full | InlinePlan::Unchanged),
        "{plan:?}"
    );
    replay.borrow().assert_shows(&lines);
}
