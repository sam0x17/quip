//! Compact rows (design 3.1 to 3.4) and the grouping pass and row cache
//! (3.14): TX-01's turn, thinking before calls (TX-05), the switches (TX-07,
//! TX-14), missing facts (TX-09, TX-13), the always-visible list (TX-10),
//! narrow widths (TX-15), and rows drawn again only where they changed.

use super::super::*;
use quip_types::{
    Appearance, BranchId, DiffStat, JobId, Message, RunId, SessionId, ToolInvocationId, ToolState,
};
use std::time::Duration;

/// A chat built node by node, with the display facts the daemon would send.
#[derive(Default)]
struct Chat {
    nodes: Vec<ConversationNode>,
    summaries: HashMap<String, ToolSummary>,
}

fn call(call_id: &str, name: &str, arguments: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolCall {
        call_id: call_id.into(),
        name: name.into(),
        arguments,
        item: None,
    }
}

fn bash(call_id: &str, command: &str) -> ContentBlock {
    call(call_id, "bash", serde_json::json!({ "command": command }))
}

fn read(call_id: &str, path: &str) -> ContentBlock {
    call(call_id, "read", serde_json::json!({ "path": path }))
}

fn thinking(text: &str) -> ContentBlock {
    ContentBlock::Thinking {
        text: text.into(),
        seal: None,
    }
}

fn said(text: &str) -> ContentBlock {
    ContentBlock::text(text)
}

fn summary(call_id: &str, name: &str) -> ToolSummary {
    ToolSummary {
        call_id: call_id.into(),
        tool_id: ToolInvocationId::new(),
        run_id: Some(RunId::new()),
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
    }
}

impl Chat {
    fn push(&mut self, payload: NodePayload) -> NodeId {
        let node = ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload,
            created_at: 1,
        };
        let id = node.id;
        self.nodes.push(node);
        id
    }

    fn user(&mut self, text: &str) -> &mut Self {
        self.push(NodePayload::Message(Message::text(Role::User, text)));
        self
    }

    fn assistant(&mut self, content: Vec<ContentBlock>) -> &mut Self {
        let mut message = Message::text(Role::Assistant, "");
        message.content = content;
        self.push(NodePayload::Message(message));
        self
    }

    /// A call's result; a failed one starts as the agent bridge writes it.
    fn result(&mut self, call_id: &str, output: &str, failed: bool) -> &mut Self {
        let mut message = Message::text(Role::Tool, output);
        if failed {
            message
                .content
                .insert(0, ContentBlock::text("Tool reported an error:\n"));
        }
        message.tool_call_id = Some(call_id.into());
        self.push(NodePayload::Message(message));
        self
    }

    fn fact(&mut self, summary: ToolSummary) -> &mut Self {
        self.summaries.insert(summary.call_id.clone(), summary);
        self
    }

    /// A transcript of the whole chat with `appearance`, its facts known.
    fn transcript(&self, appearance: Appearance) -> Transcript {
        let mut transcript = Transcript::new();
        transcript.set_visibility(!appearance.hide_thinking, appearance.expand_tool_output);
        transcript.set_collapse(appearance.collapse);
        transcript.replace(&self.nodes);
        transcript.set_summaries(&self.summaries);
        transcript
    }
}

fn text(transcript: &mut Transcript, width: u16) -> Vec<String> {
    transcript
        .rows(width)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

/// The rows from the first that contains `from`, without blank rows.
fn shown(transcript: &mut Transcript, width: u16, from: &str) -> Vec<String> {
    let rows = text(transcript, width);
    let start = rows
        .iter()
        .position(|row| row.contains(from))
        .unwrap_or_else(|| panic!("no row shows {from:?}:\n{}", rows.join("\n")));
    rows[start..]
        .iter()
        .filter(|row| !row.is_empty())
        .cloned()
        .collect()
}

const RUN_TESTS: &str = "python3 tests/run_tests.py";
const RERUN: &str = "sleep 3; python3 tests/run_tests.py && python3 tests/test_edge.py";

/// The calc fix turn of design 3.12, with the facts its tools recorded.
fn calc() -> Chat {
    let mut chat = Chat::default();
    let failing = (1..=56)
        .map(|check| format!("[{check:03}] check {check}"))
        .chain(["".into(), "56 checks, 4 failed".into()])
        .collect::<Vec<_>>()
        .join("\n");
    chat.user("Run the tests and fix whatever is broken in src/calc.py.")
        .assistant(vec![
            thinking("Look at the layout first."),
            said("I'll look around the project first."),
            bash("c1", "ls -la"),
            read("c2", "src/calc.py"),
            read("c3", "README.md"),
        ])
        .result("c1", "total 8\nsrc\ntests", false)
        .result("c2", "def mean(values):", false)
        .result("c3", "# calc", false)
        .assistant(vec![
            thinking("Run the verbose runner."),
            said("Now let me run the test suite."),
            bash("c4", RUN_TESTS),
        ])
        .result("c4", &failing, true)
        .assistant(vec![
            said("Two bugs: mean uses floor division and round_money truncates. Fixing both."),
            call(
                "c5",
                "edit",
                serde_json::json!({"path": "src/calc.py", "edits": []}),
            ),
        ])
        .result("c5", "Replaced 2 block(s) in src/calc.py.", false)
        .assistant(vec![
            said("Adding edge-case tests."),
            call(
                "c6",
                "write",
                serde_json::json!({"path": "tests/test_edge.py", "content": "import sys\n"}),
            ),
        ])
        .result("c6", "Wrote 774 bytes to tests/test_edge.py.", false)
        .assistant(vec![said("Re-running the suite."), bash("c7", RERUN)])
        .result("c7", "56 checks, 0 failed\nedge cases passed", false)
        .assistant(vec![
            thinking("Summarize."),
            said("Fixed both bugs in src/calc.py."),
        ]);
    chat.fact(ToolSummary {
        lines: Some(7),
        wall_ms: Some(12),
        exit_code: Some(0),
        ..summary("c1", "bash")
    })
    .fact(ToolSummary {
        lines: Some(40),
        ..summary("c2", "read")
    })
    .fact(ToolSummary {
        lines: Some(18),
        ..summary("c3", "read")
    })
    .fact(ToolSummary {
        lines: Some(58),
        wall_ms: Some(80),
        exit_code: Some(1),
        is_error: Some(true),
        ..summary("c4", "bash")
    })
    .fact(ToolSummary {
        diff: Some(DiffStat {
            added: 6,
            removed: 4,
            hunks: 2,
        }),
        has_patch: true,
        ..summary("c5", "edit")
    })
    .fact(ToolSummary {
        lines: Some(32),
        created: Some(true),
        ..summary("c6", "write")
    })
    .fact(ToolSummary {
        lines: Some(62),
        wall_ms: Some(3_100),
        exit_code: Some(0),
        ..summary("c7", "bash")
    });
    chat
}

#[test]
fn a_compact_turn_draws_each_call_as_one_row_with_its_facts() {
    let mut transcript = calc().transcript(Appearance::default());
    assert_eq!(
        text(&mut transcript, 120),
        [
            "",
            " Run the tests and fix whatever is broken in src/calc.py.",
            "",
            "",
            " Look at the layout first.",
            "",
            " I'll look around the project first.",
            "",
            " [+] Ran 1 command, read 2 files",
            "",
            " Run the verbose runner.",
            "",
            " Now let me run the test suite.",
            "",
            " Ran python3 tests/run_tests.py (58 lines) · exit 1",
            "   ⎿  56 checks, 4 failed",
            "",
            " Two bugs: mean uses floor division and round_money truncates. Fixing both.",
            "",
            " [+] Edited src/calc.py (+6 -4)",
            "",
            " Adding edge-case tests.",
            "",
            " [+] Created tests/test_edge.py (32 lines)",
            "",
            " Re-running the suite.",
            "",
            " Ran sleep 3; python3 tests/run_tests.py && python3 tests/test_edge.py (62 lines, 3.1s)",
            "",
            " Summarize.",
            "",
            " Fixed both bugs in src/calc.py.",
        ]
    );
    // Rows are not boxes; a click opens them (below).
    assert!(
        transcript
            .regions()
            .iter()
            .all(|region| !matches!(region.item, Item::Tool(_)))
    );
    // At 80 columns the command is cut first.
    assert!(text(&mut transcript, 80).contains(
        &" Ran sleep 3; python3 tests/run_tests.py && python3 tests/tes… (62 lines, 3.1s)".into()
    ));
}

#[test]
fn rows_use_the_tool_output_role_with_bold_counts_and_colored_diff_counts() {
    let mut transcript = calc().transcript(Appearance::default());
    let theme = TranscriptTheme {
        tool_output: Style::new().fg(Color::Gray),
        diff_added: Style::new().fg(Color::Green),
        diff_removed: Style::new().fg(Color::Red),
        error: Style::new().fg(Color::LightRed),
        ..TranscriptTheme::default()
    };
    transcript.set_theme(theme);
    let rows = transcript.rows(120).to_vec();
    let row = |needle: &str| {
        rows.iter()
            .find(|row| row.to_string().contains(needle))
            .unwrap_or_else(|| panic!("no row shows {needle:?}"))
            .clone()
    };
    let span = |line: &Line<'static>, text: &str| {
        line.spans
            .iter()
            .find(|span| span.content == text)
            .unwrap_or_else(|| panic!("no span {text:?} in {line:?}"))
            .style
    };
    let group = row("Ran 1 command");
    assert_eq!(span(&group, "Ran "), theme.tool_output);
    assert_eq!(
        span(&group, "1"),
        theme.tool_output.add_modifier(Modifier::BOLD)
    );
    assert_eq!(group.style, Style::default(), "rows have no background");
    let edited = row("Edited");
    assert_eq!(
        span(&edited, "+6"),
        theme.diff_added.add_modifier(Modifier::BOLD)
    );
    assert_eq!(
        span(&edited, "-4"),
        theme.diff_removed.add_modifier(Modifier::BOLD)
    );
    let failed = row("run_tests.py (58");
    assert_eq!(
        span(&failed, "58"),
        theme.tool_output.add_modifier(Modifier::BOLD)
    );
    assert_eq!(span(&failed, " · exit 1"), theme.error);
    let elbow = row("⎿");
    assert!(
        elbow.spans[1..]
            .iter()
            .all(|span| span.style == theme.error),
        "{elbow:?}"
    );
}

/// TX-05: a short run before a folded call stays visible under Ctrl+T.
#[test]
fn hidden_thinking_inside_a_folded_run_draws_no_row() {
    let mut chat = Chat::default();
    chat.user("Look around.")
        .assistant(vec![thinking("First the notes."), read("r1", "notes.txt")])
        .result("r1", "one", false)
        .assistant(vec![thinking("Then the list."), bash("b1", "ls")])
        .result("b1", "notes.txt", false)
        .assistant(vec![thinking("Answer now."), said("Done.")]);
    let mut transcript = chat.transcript(Appearance::default());
    let expected = [
        " Look around.",
        " First the notes.",
        " Read notes.txt",
        " Then the list.",
        " Ran ls",
        " Answer now.",
        " Done.",
    ];
    for show in [false, true, false] {
        transcript.set_visibility(show, false);
        assert_eq!(shown(&mut transcript, 80, "Look around."), expected);
        assert!(
            !transcript
                .drawn()
                .any(|drawn| matches!(drawn.region.item, Item::Thinking { .. }))
        );
    }
}

#[test]
fn one_and_two_rendered_lines_stay_open_across_width_and_visibility_changes() {
    // Markdown emphasis occupies no cells. The body occupies 34 cells,
    // with two more columns reserved for margins.
    let body = "abcdefghijklmnopqABCDEFGHIJKLMNOPQ";
    let mut chat = Chat::default();
    chat.assistant(vec![thinking(&format!("**{body}**"))]);
    let item = Item::Thinking {
        node: chat.nodes[0].id,
        run: 0,
    };
    for appearance in [Appearance::default(), Appearance::full()] {
        let mut transcript = chat.transcript(appearance);
        transcript.set_visibility(true, false);
        text(&mut transcript, 18);
        assert!(transcript.toggle(&item));
        assert_eq!(shown(&mut transcript, 18, "Thinking"), [" [+] Thinking..."]);
        for width in [19, 36] {
            let lines = text(&mut transcript, width);
            let body_rows: Vec<_> = lines.iter().filter(|line| !line.is_empty()).collect();
            assert_eq!(body_rows.len(), if width == 19 { 2 } else { 1 });
            assert_eq!(
                body_rows.iter().map(|line| line.trim()).collect::<String>(),
                body
            );
            assert!(transcript.drawn().next().is_none());
            assert!(!transcript.toggle(&item));
            assert!(!transcript.click(lines.len() - 1, 3, width));
        }
        // The override only applies once the thought needs three lines again.
        assert_eq!(shown(&mut transcript, 18, "Thinking"), [" [+] Thinking..."]);
        click(&mut transcript, 18, "Thinking...");
        assert_eq!(shown(&mut transcript, 18, "abc").len(), 3);
        transcript.set_visibility(false, false);
        assert_eq!(shown(&mut transcript, 36, "abc"), [format!(" {body}")]);
    }
}

#[test]
fn a_clipped_later_run_does_not_hide_an_earlier_short_update() {
    let mut chat = Chat::default();
    chat.assistant(vec![
        thinking("Checking the diff."),
        ContentBlock::text("I found one mismatch."),
        thinking(&"x".repeat(8192)),
    ]);
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_visibility(false, false);
    let rows = text(&mut transcript, 80);
    assert!(rows.iter().any(|row| row.trim() == "Checking the diff."));
    assert_eq!(
        rows.iter()
            .filter(|row| row.contains("[+] Thinking"))
            .count(),
        1
    );
    assert!(!transcript.toggle(&Item::Thinking {
        node: chat.nodes[0].id,
        run: 0
    }));
    assert!(transcript.toggle(&Item::Thinking {
        node: chat.nodes[0].id,
        run: 1
    }));
}

#[test]
fn streaming_thinking_counts_terminal_cells_and_keeps_clipped_tails_folded() {
    let transcript = Transcript::new();
    let preview = |width, missing| {
        let (rows, _, _) = transcript.streaming_rows(
            "",
            "界界界界界界界界界界界界界界界界界界",
            false,
            None,
            width,
            missing,
        );
        rows.iter()
            .map(|row| row.to_string().trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        preview(20, false),
        ["界界界界界界界界界", "界界界界界界界界界"]
    );
    assert_eq!(preview(19, false), ["[+] Thinking..."]);
    assert!(preview(12, false)[0].starts_with("[+]"));
    assert!(preview(5, false)[0].starts_with('+'));
    assert_eq!(preview(80, true), ["[+] Thinking..."]);
}

/// TX-07: `changes = false` alone puts edits in the full box with its diff while
/// the other kinds stay rows.
#[test]
fn with_changes_off_edits_and_writes_are_full_boxes_and_other_calls_stay_rows() {
    let appearance = Appearance {
        collapse: Collapse {
            changes: false,
            ..Collapse::default()
        },
        ..Appearance::default()
    };
    let mut transcript = calc().transcript(appearance);
    let rows = text(&mut transcript, 120);
    assert!(rows.contains(&" edit src/calc.py".into()), "{rows:#?}");
    assert!(
        rows.contains(&" write tests/test_edge.py".into()),
        "{rows:#?}"
    );
    assert!(rows.contains(&" [+] Ran 1 command, read 2 files".into()));
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("Edited") || row.contains("Created"))
    );
    // The edit's box is the one whose diff the app fetches.
    assert_eq!(transcript.edits(), ["c5"]);
    transcript.set_diffs(HashMap::from([("c5".into(), EditDiff::Loading)]));
    assert!(text(&mut transcript, 120).contains(&" Loading diff…".into()));
    // Drawn and unchanged, the pieces just drawn answer.
    assert_eq!(transcript.edits(), ["c5"]);
    // Compact edits need only their counts.
    transcript.set_collapse(Collapse::default());
    assert!(transcript.edits().is_empty());
}

/// TX-14 (U5): a failed command folds with its exit and its last output
/// line; two in a group are counted; with `shell` off each is an error box.
#[test]
fn failed_commands_fold_with_their_exit_and_last_line_unless_shell_is_off() {
    let mut chat = Chat::default();
    chat.user("Check.")
        .assistant(vec![bash("t1", "cargo test")])
        .result("t1", "running 3 tests\nerror: test failed\n\n", true)
        .assistant(vec![said("Searching.")]);
    chat.fact(ToolSummary {
        lines: Some(240),
        wall_ms: Some(12_400),
        exit_code: Some(101),
        is_error: Some(true),
        ..summary("t1", "bash")
    });
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(
        shown(&mut transcript, 100, "Check."),
        [
            " Check.",
            " Ran cargo test (240 lines, 12.4s) · exit 101",
            "   ⎿  error: test failed",
            " Searching.",
        ]
    );
    // A copy of the failure line starts after the tree's elbow.
    let rows = text(&mut transcript, 100);
    let failure = rows.iter().position(|row| row.contains('⎿')).unwrap();
    let start = usize::from(transcript.row_sources()[failure].start);
    let copied: String = rows[failure].chars().skip(start).collect();
    assert_eq!(copied, "error: test failed");

    chat.assistant(vec![
        bash("t2", "rg TODO src"),
        read("t3", "src/lib.rs"),
        bash("t4", "cargo build"),
    ])
    .result("t2", "", true)
    .result("t3", "fn main() {}", false)
    .result("t4", "compiling\nerror[E0425]: cannot find value", true)
    .fact(ToolSummary {
        lines: Some(0),
        exit_code: Some(1),
        is_error: Some(true),
        ..summary("t2", "bash")
    })
    .fact(ToolSummary {
        lines: Some(2),
        exit_code: Some(101),
        is_error: Some(true),
        ..summary("t4", "bash")
    });
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(
        shown(&mut transcript, 100, "Searching."),
        [
            " Searching.",
            " [+] Ran 2 commands, read 1 file · 2 failed",
            "   ⎿  rg TODO src · exit 1",
            "   ⎿  cargo build · exit 101 · 2 lines · error[E0425]: cannot find value",
        ]
    );

    let appearance = Appearance {
        collapse: Collapse {
            shell: false,
            ..Collapse::default()
        },
        ..Appearance::default()
    };
    let mut transcript = chat.transcript(appearance);
    let rows = shown(&mut transcript, 100, "Searching.");
    assert!(rows.contains(&" $ rg TODO src".into()), "{rows:#?}");
    assert!(rows.contains(&" $ cargo build".into()), "{rows:#?}");
    assert!(rows.contains(&" Read src/lib.rs".into()), "{rows:#?}");
    assert!(!rows.iter().any(|row| row.contains('⎿')));
}

/// The `⎿` line shows a command's own last line, never a line the
/// transcript adds: not past a resource block, and not past the preview's
/// byte limit, which cuts a node's text from its end. Output the journal
/// moved to a blob keeps only its head in the node, so its last line is
/// unknown and left out.
#[test]
fn the_failure_line_is_the_last_output_line_or_left_out() {
    let log = |lines: u64, verdict: &str| -> String {
        (1..=lines)
            .map(|line| format!("line {line} of the verbose test log\n"))
            .chain([format!("{verdict}\n")])
            .collect()
    };
    let resource = |description: &str| ContentBlock::Resource {
        source: quip_types::BlobRef {
            sha256: "ab".repeat(32),
            byte_length: 190_000,
            media_type: "application/octet-stream".into(),
        },
        description: description.into(),
    };
    let failed = |chat: &mut Chat, call_id: &str, content: Vec<ContentBlock>| {
        let mut message = Message::text(Role::Tool, "Tool reported an error:");
        message.content.extend(content);
        message.tool_call_id = Some(call_id.into());
        chat.push(NodePayload::Message(message));
    };
    let mut chat = Chat::default();
    chat.user("Check.")
        .assistant(vec![bash("l1", "cargo test")]);
    // More than 16 KiB of output: the head in the node, the rest in a blob.
    let output = log(4000, "test result: FAILED. 1 failed");
    let mut head = 16 * 1024;
    while !output.is_char_boundary(head) {
        head -= 1;
    }
    failed(
        &mut chat,
        "l1",
        vec![
            ContentBlock::TextBlob {
                source: quip_types::BlobRef {
                    sha256: "cd".repeat(32),
                    byte_length: output.len() as u64,
                    media_type: "text/plain".into(),
                },
                preview: output[..head].into(),
                kind: TextBlobKind::Text,
                item: None,
                seal: None,
            },
            resource("Full captured raw output"),
        ],
    );
    chat.assistant(vec![said("Next.")]).assistant(vec![
        bash("r1", "make check"),
        bash("r2", "make lint"),
        bash("r3", "make docs"),
        bash("r4", "cargo test"),
    ]);
    // The shell keeps the tail of a long output and names the rest.
    failed(
        &mut chat,
        "r1",
        vec![
            ContentBlock::text("checking\n\x1b[31m2 problems\x1b[0m\n\n"),
            resource("Full captured raw output"),
        ],
    );
    chat.result("r2", "\n  \n", true);
    // Text just under 16 KiB, which the node holds whole and the preview
    // cuts.
    let docs = log(499, "docs: 3 warnings");
    assert!(docs.len() <= 16 * 1024 && docs.len() > MAX_NODE_BYTES - TRUNCATED.len());
    chat.result("r3", &docs, true);
    failed(
        &mut chat,
        "r4",
        vec![ContentBlock::TextBlob {
            source: quip_types::BlobRef {
                sha256: "ef".repeat(32),
                byte_length: output.len() as u64,
                media_type: "text/plain".into(),
            },
            preview: output[..head].into(),
            kind: TextBlobKind::Text,
            item: None,
            seal: None,
        }],
    );
    for (id, lines) in [
        ("l1", 4001),
        ("r1", 2),
        ("r2", 0),
        ("r3", 500),
        ("r4", 4001),
    ] {
        chat.fact(ToolSummary {
            lines: Some(lines),
            exit_code: Some(1),
            is_error: Some(true),
            ..summary(id, "bash")
        });
    }
    let mut transcript = chat.transcript(Appearance::default());
    let docs = transcript
        .entries
        .iter()
        .find(|entry| matches!(&entry.kind, EntryKind::Tool { id: Some(id), .. } if id == "r3"))
        .unwrap();
    assert_eq!(
        docs.sections.last().unwrap().body,
        TRUNCATED.trim_start_matches('\n')
    );
    let rows = shown(&mut transcript, 100, "Check.");
    assert_eq!(
        rows,
        [
            " Check.",
            " Ran cargo test (4001 lines) · exit 1",
            "   ⎿  exit 1",
            " Next.",
            " [+] Ran 4 commands · 4 failed",
            "   ⎿  make check · exit 1 · 2 lines · 2 problems",
            "   ⎿  make lint · exit 1",
            "   ⎿  make docs · exit 1 · 500 lines · docs: 3 warnings",
            "   ⎿  cargo test · exit 1 · 4001 lines",
        ]
    );
    // The previews themselves are still cut, as the full box shows them.
    transcript.set_collapse(Collapse::none());
    let boxed = text(&mut transcript, 100);
    assert!(boxed.iter().any(|row| row.contains("[Preview truncated")));
    assert!(boxed.iter().any(|row| row.contains("[Full saved text:")));
    assert!(
        boxed
            .iter()
            .any(|row| row.contains("[Resource: Full captured"))
    );
}

/// TX-09 and TX-13: without facts, from an older invocation or an older
/// daemon, rows name their targets and leave out what they cannot know. A
/// failed command whose exit is unknown keeps its error box.
#[test]
fn rows_without_facts_leave_out_counts_and_unknown_exits_stay_boxes() {
    let mut chat = calc();
    chat.summaries.clear();
    let mut transcript = chat.transcript(Appearance::default());
    let rows = text(&mut transcript, 120);
    for row in [
        " [+] Ran 1 command, read 2 files",
        " [+] Edited src/calc.py",
        " [+] Wrote tests/test_edge.py",
        " Ran sleep 3; python3 tests/run_tests.py && python3 tests/test_edge.py",
        " $ python3 tests/run_tests.py",
    ] {
        assert!(rows.contains(&row.into()), "{row:?} in {rows:#?}");
    }
}

/// A command that moved into a background job is still running when its
/// call settles: its row says so and names the job, as `/jobs` does, gives
/// no time, joins no other row and is not counted among commands that ran.
#[test]
fn a_command_moved_to_the_background_has_a_row_naming_its_job() {
    let job: JobId = "0199a1b2-c3d4-7e5f-8a9b-0c1d3c4d5e6f".parse().unwrap();
    let detached = serde_json::json!({
        "status": "detached",
        "job": job,
        "pid": 4242,
        "output_so_far": "Compiling quip",
        "note": "Still running in the background.",
    })
    .to_string();
    let mut chat = Chat::default();
    chat.user("Build and test it.")
        .assistant(vec![
            read("r1", "src/lib.rs"),
            bash("b1", "cargo build"),
            bash("b2", "cargo test"),
            read("r2", "Cargo.toml"),
            call("b3", "bash", serde_json::json!({})),
        ])
        .result("r1", "fn main() {}", false)
        .result("b1", &detached, false)
        .result("b2", "ok", false)
        .result("r2", "[package]", false)
        .result("b3", &detached, false)
        .fact(summary("r1", "read"))
        .fact(ToolSummary {
            wall_ms: Some(10_000),
            job: Some(job),
            ..summary("b1", "bash")
        })
        .fact(ToolSummary {
            wall_ms: Some(3_100),
            exit_code: Some(0),
            lines: Some(1),
            ..summary("b2", "bash")
        })
        .fact(summary("r2", "read"))
        .fact(ToolSummary {
            job: Some(job),
            ..summary("b3", "bash")
        });
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(
        shown(&mut transcript, 120, "Read src/lib.rs"),
        [
            " Read src/lib.rs",
            " Moved cargo build to the background (job 3c4d5e6f)",
            " [+] Ran 1 command, read 1 file",
            " Moved a command to the background (job 3c4d5e6f)",
        ]
    );
    // Narrow, the job goes before the words that say it is running.
    assert_eq!(
        shown(&mut transcript, 40, "Moved cargo")[0],
        " Moved cargo build to the background"
    );
    assert_eq!(
        shown(&mut transcript, 20, "Moved cargo")[0],
        " Moved cargo build…"
    );
    // A click opens it into the full box, which shows the provisional result.
    click(&mut transcript, 120, "Moved cargo build");
    let rows = text(&mut transcript, 120);
    assert!(rows.contains(&" $ cargo build".into()), "{rows:#?}");
    // With `shell` off it is the full box, as any command is drawn.
    let shell_off = Appearance {
        collapse: Collapse {
            shell: false,
            ..Collapse::default()
        },
        ..Appearance::default()
    };
    let rows = text(&mut chat.transcript(shell_off), 120);
    assert!(rows.contains(&" $ cargo build".into()), "{rows:#?}");
    assert!(rows.iter().all(|row| !row.contains("Moved")), "{rows:#?}");
}

/// TX-10: failures, refusals, cancellations, unknown outcomes and
/// interrupted output are error boxes and lines with every switch on.
/// Only an ephemeral chat with an outstanding effect names the command
/// to settle it.
#[test]
fn failures_and_unknown_outcomes_stay_visible_with_every_switch_on() {
    let mut chat = Chat::default();
    let unknown = ToolSummary {
        state: ToolState::OutcomeUnknown,
        is_error: None,
        uncertain: true,
        ..summary("u1", "bash")
    };
    let (run, tool) = (unknown.run_id.unwrap(), unknown.tool_id);
    chat.user("Go.")
        .assistant(vec![read("f1", "missing.txt")])
        .result("f1", "ENOENT: no such file", true)
        .assistant(vec![call(
            "p1",
            "write",
            serde_json::json!({"path": "/etc/hosts", "content": "x"}),
        )])
        .result("p1", "Permission denied: writes outside the project", true)
        .assistant(vec![bash("x1", "make deploy")])
        .result("x1", "Cancelled by the user.", true)
        .assistant(vec![bash("t1", "make release")])
        .result("t1", "The release state could not be confirmed.", true)
        .assistant(vec![bash("u1", "make migrate")]);
    chat.push(NodePayload::InterruptedAssistant {
        run_id: run,
        content: vec![bash("i1", "rm -rf build")],
        model: None,
        usage: None,
        reason: "The daemon stopped.".into(),
        partial_response: serde_json::Value::Null,
        failure: None,
    });
    chat.fact(ToolSummary {
        is_error: Some(true),
        ..summary("f1", "read")
    })
    .fact(ToolSummary {
        is_error: Some(true),
        ..summary("p1", "write")
    })
    .fact(ToolSummary {
        is_error: Some(true),
        exit_code: None,
        ..summary("x1", "bash")
    })
    // A call recorded as settled whose result reports an unknown effect.
    .fact(ToolSummary {
        is_error: Some(true),
        uncertain: true,
        exit_code: Some(137),
        ..summary("t1", "bash")
    })
    .fact(unknown);
    let mut transcript = chat.transcript(Appearance::default());
    let rows = text(&mut transcript, 200);
    for row in [
        " read missing.txt",
        " ENOENT: no such file",
        " write /etc/hosts",
        " Permission denied: writes outside the project",
        " $ make deploy",
        " Cancelled by the user.",
        " $ make release",
        " $ make migrate",
        " Interrupted assistant output (not executed)",
        " Unexecuted tool fragment: bash",
    ] {
        assert!(rows.contains(&row.into()), "{row:?} in {rows:#?}");
    }
    // A saved chat can move on without a manual outcome.
    let check = " Outcome unknown. This tool may have taken effect.";
    assert_eq!(
        rows.iter().filter(|row| *row == check).count(),
        2,
        "{rows:#?}"
    );
    assert!(!rows.iter().any(|row| row.contains("reconcile")));
    // An ephemeral chat's call that is still unknown can.
    transcript.set_ephemeral(true);
    let rows = text(&mut transcript, 200);
    let settle = format!(
        " Outcome unknown. Check the effect, then settle it: quip run reconcile-effect {run} {tool} succeeded|failed"
    );
    assert!(rows.contains(&settle), "{rows:#?}");
    assert_eq!(
        rows.iter().filter(|row| *row == check).count(),
        1,
        "{rows:#?}"
    );
    // The unknown call's box has the error background.
    let error = Style::new().bg(Color::Red);
    transcript.set_theme(TranscriptTheme {
        tool_error: error,
        ..TranscriptTheme::default()
    });
    let title = transcript
        .rows(200)
        .iter()
        .find(|row| row.to_string().trim_end() == " $ make migrate")
        .unwrap()
        .clone();
    assert_eq!(title.style, error);
}

/// A failed call's result is drawn with its tool's own renderer, so a
/// collapsed error box takes that tool's cap: the last 5 lines of a
/// command, the first 15 of grep, 20 of find and ls and 10 of read, all of
/// an edit's or a write's error, and the ten-line fallback for a tool
/// without a renderer.
#[test]
fn failed_calls_take_their_tools_cap_when_collapsed() {
    let lines = |name: &str| -> String {
        (1..=30)
            .map(|line| format!("{name} line {line}\n"))
            .collect()
    };
    let calls = [
        ("c1", "bash", serde_json::json!({ "command": "make check" })),
        ("g1", "grep", serde_json::json!({ "pattern": "x" })),
        ("f1", "find", serde_json::json!({ "pattern": "*.py" })),
        ("l1", "ls", serde_json::json!({ "path": "src" })),
        ("r1", "read", serde_json::json!({ "path": "missing.txt" })),
        (
            "e1",
            "edit",
            serde_json::json!({ "path": "a.txt", "edits": [] }),
        ),
        (
            "w1",
            "write",
            serde_json::json!({ "path": "b.txt", "content": "x" }),
        ),
        (
            "m1",
            "web_fetch",
            serde_json::json!({ "url": "https://example.com/a" }),
        ),
    ];
    let mut chat = Chat::default();
    chat.user("Go.");
    for (id, name, arguments) in &calls {
        chat.assistant(vec![call(id, name, arguments.clone())])
            .result(id, &lines(name), true)
            .fact(ToolSummary {
                is_error: Some(true),
                exit_code: (*name == "bash").then_some(2),
                ..summary(id, name)
            });
    }
    chat.assistant(vec![said("Done.")]);
    let mut transcript = chat.transcript(Appearance::full());
    let rows = shown(&mut transcript, 120, "Go.");
    let body = |title: &str| -> Vec<String> {
        let at = rows
            .iter()
            .position(|row| row.starts_with(title))
            .unwrap_or_else(|| panic!("no {title:?} box:\n{}", rows.join("\n")));
        let output = |row: &&String| row.contains(" line ") || row.contains("lines, ctrl+o");
        // A write's box shows its content first.
        rows[at + 1..]
            .iter()
            .skip_while(|row| !output(row))
            .take_while(output)
            .cloned()
            .collect()
    };
    let first = |name: &str, shown: usize| -> Vec<String> {
        let mut expected: Vec<String> = (1..=shown)
            .map(|line| format!(" {name} line {line}"))
            .collect();
        if shown < 30 {
            expected.push(format!(
                " ... ({} more lines, ctrl+o to expand)",
                30 - shown
            ));
        }
        expected
    };
    // A command's box ends with its exit status, two blank lines below
    // output that ends with a line break, so its last five lines hold two
    // of the output's.
    let last: Vec<String> = [" ... (28 earlier lines, ctrl+o to expand)".to_owned()]
        .into_iter()
        .chain((29..=30).map(|line| format!(" bash line {line}")))
        .collect();
    assert_eq!(body(" $ make check"), last);
    let at = rows
        .iter()
        .position(|row| row == " bash line 30")
        .expect("the command's last line");
    assert_eq!(rows[at + 1], " Command exited with code 2");
    assert_eq!(body(" grep /x/"), first("grep", 15));
    assert_eq!(body(" find *.py"), first("find", 20));
    assert_eq!(body(" ls src"), first("ls", 20));
    assert_eq!(body(" read missing.txt"), first("read", 10));
    assert_eq!(body(" edit a.txt"), first("edit", 30));
    assert_eq!(body(" write b.txt"), first("write", 30));
    assert_eq!(
        body(" web_fetch https://example.com/a"),
        first("web_fetch", 10)
    );
}

/// The full box of a settled command (`bash.js`): its output trimmed at both
/// ends, or `(no output)`, then after a non-zero exit a blank line and
/// `Command exited with code N`, which follows output ending with a line
/// break by two blank lines. The exit needs the call's facts; without them
/// the box shows the output alone. Ctrl+O opens a folded failed command
/// into the same box, while its row's `⎿` line keeps the output's last line.
#[test]
fn command_boxes_end_with_the_upstream_exit_status_and_say_when_nothing_was_printed() {
    let mut chat = Chat::default();
    chat.user("Go.")
        .assistant(vec![bash("a1", "make check")])
        .result("a1", "     3 passed\n     1 failed\n", true)
        .assistant(vec![bash("a2", "test -f out.bin")])
        .result("a2", "", true)
        .assistant(vec![bash("a3", "printf done")])
        .result("a3", "done", true)
        .assistant(vec![bash("a4", "true")])
        .result("a4", "", false)
        .assistant(vec![said("Done.")]);
    let facts = |chat: &mut Chat| {
        for (id, exit) in [("a1", 2), ("a2", 1), ("a3", 3), ("a4", 0)] {
            chat.fact(ToolSummary {
                is_error: Some(exit != 0),
                exit_code: Some(exit),
                ..summary(id, "bash")
            });
        }
    };
    // The rows from a box's title to the next box or the answer, without
    // the blank row under the title and the padding rows at the end.
    let body = |rows: &[String], title: &str| -> Vec<String> {
        let at = rows
            .iter()
            .position(|row| row == title)
            .unwrap_or_else(|| panic!("no {title:?} box:\n{}", rows.join("\n")));
        let end = rows[at + 1..]
            .iter()
            .position(|row| row.starts_with(" $ ") || row == " Done.")
            .map_or(rows.len(), |end| at + 1 + end);
        let mut body = rows[at + 2..end].to_vec();
        while body.last().is_some_and(String::is_empty) {
            body.pop();
        }
        body
    };

    let mut without_facts = chat.transcript(Appearance::full());
    let rows = text(&mut without_facts, 100);
    assert_eq!(
        body(&rows, " $ make check"),
        [" 3 passed", "      1 failed"]
    );
    assert_eq!(body(&rows, " $ test -f out.bin"), [" (no output)"]);

    facts(&mut chat);
    let mut transcript = chat.transcript(Appearance::full());
    let rows = text(&mut transcript, 100);
    assert_eq!(
        body(&rows, " $ make check"),
        [
            " 3 passed",
            "      1 failed",
            "",
            "",
            " Command exited with code 2"
        ]
    );
    assert_eq!(
        body(&rows, " $ test -f out.bin"),
        [" (no output)", "", " Command exited with code 1"]
    );
    assert_eq!(
        body(&rows, " $ printf done"),
        [" done", "", " Command exited with code 3"]
    );
    assert_eq!(body(&rows, " $ true"), [" (no output)"]);

    let mut compact = chat.transcript(Appearance::default());
    let rows = shown(&mut compact, 100, "Go.");
    assert!(
        rows.contains(&"   ⎿  make check · exit 2 · 1 failed".into()),
        "{rows:#?}"
    );
    assert!(!rows.iter().any(|row| row.contains("Command exited")));
    compact.set_visibility(false, true);
    let rows = text(&mut compact, 100);
    assert_eq!(
        body(&rows, " $ make check")[2..],
        ["", "", " Command exited with code 2"]
    );
}

/// With every switch off the boxes are the full transcript's, which has no unknown
/// outcome: the facts change nothing, so a call without a result is the
/// pending box and no line follows a box.
#[test]
fn unknown_outcomes_are_full_boxes_with_every_switch_off() {
    let mut chat = Chat::default();
    chat.user("Go.")
        .assistant(vec![bash("t1", "make release")])
        .result("t1", "The release state could not be confirmed.", true)
        .assistant(vec![bash("u1", "make migrate")]);
    chat.fact(ToolSummary {
        is_error: Some(true),
        uncertain: true,
        exit_code: Some(137),
        ..summary("t1", "bash")
    })
    .fact(ToolSummary {
        state: ToolState::OutcomeUnknown,
        is_error: None,
        uncertain: true,
        ..summary("u1", "bash")
    });
    let theme = TranscriptTheme {
        tool_pending: Style::new().bg(Color::Blue),
        tool_error: Style::new().bg(Color::Red),
        ..TranscriptTheme::default()
    };
    let mut full = chat.transcript(Appearance::full());
    let mut without_facts = Chat {
        nodes: chat.nodes.clone(),
        summaries: HashMap::new(),
    }
    .transcript(Appearance::full());
    for ephemeral in [false, true] {
        for transcript in [&mut full, &mut without_facts] {
            transcript.set_ephemeral(ephemeral);
            transcript.set_theme(theme);
        }
        let rows = full.rows(120).to_vec();
        assert_eq!(rows, without_facts.rows(120));
        assert!(!rows.iter().any(|row| row.to_string().contains("Outcome")));
        let title = |command: &str| {
            rows.iter()
                .find(|row| row.to_string().trim_end() == format!(" $ {command}"))
                .unwrap()
                .style
        };
        assert_eq!(title("make migrate"), theme.tool_pending);
        assert_eq!(title("make release"), theme.tool_error);
    }
}

/// Consecutive edits of one path share a row; reads count distinct paths;
/// a notice ends a run.
#[test]
fn edits_of_one_path_merge_reads_count_paths_and_notices_end_runs() {
    let mut chat = Chat::default();
    let edit = |id: &str, path: &str| call(id, "edit", serde_json::json!({ "path": path }));
    chat.user("Edit.")
        .assistant(vec![edit("e1", "src/calc.py")])
        .result("e1", "ok", false)
        .assistant(vec![edit("e2", "src/calc.py")])
        .result("e2", "ok", false)
        .assistant(vec![edit("e3", "src/util.py")])
        .result("e3", "ok", false)
        .assistant(vec![
            read("r1", "a.txt"),
            read("r2", "b.txt"),
            read("r3", "a.txt"),
        ])
        .result("r1", "a", false)
        .result("r2", "b", false)
        .result("r3", "a", false);
    for (id, added, removed) in [("e1", 6, 4), ("e2", 3, 1), ("e3", 1, 0)] {
        chat.fact(ToolSummary {
            diff: Some(DiffStat {
                added,
                removed,
                hunks: 1,
            }),
            ..summary(id, "edit")
        });
    }
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(
        shown(&mut transcript, 80, "Edit."),
        [
            " Edit.",
            " [+] Edited src/calc.py (+9 -5, 2 edits)",
            " [+] Edited src/util.py (+1 -0)",
            " [+] Read 2 files",
        ]
    );
    // Rows have no blank rows between them.
    let rows = text(&mut transcript, 80);
    let first = rows.iter().position(|row| row.contains("Edited")).unwrap();
    assert_eq!(rows[first + 1], " [+] Edited src/util.py (+1 -0)");
    assert_eq!(rows[first + 2], " [+] Read 2 files");

    // A notice anchored after the second read splits the run.
    let mut chat = Chat::default();
    chat.user("Read.")
        .assistant(vec![read("n1", "a.txt")])
        .result("n1", "a", false);
    let mut transcript = chat.transcript(Appearance::default());
    transcript.add_notice("Model switched.".into(), false);
    chat.assistant(vec![read("n2", "b.txt")])
        .result("n2", "b", false);
    for node in &chat.nodes[3..] {
        transcript.append(node);
    }
    assert_eq!(
        shown(&mut transcript, 80, "Read."),
        [" Read.", " Read a.txt", " Model switched.", " Read b.txt"]
    );
}

/// A change row always has its verb and names its file: by its path when a
/// message near its byte limit kept the path but dropped the target, and by
/// a count when the call has no path at all.
#[test]
fn change_rows_without_a_target_name_the_path_or_count_the_file() {
    let path = format!("crates/{}src/lib.rs", "nested/".repeat(14));
    let body = "x".repeat(9 * 1024);
    let edits: Vec<_> = (0..20)
        .map(|index| {
            call(
                &format!("e{index}"),
                "edit",
                serde_json::json!({
                    "path": path,
                    "edits": [{"oldText": body, "newText": format!("{body}{index}")}],
                }),
            )
        })
        .collect();
    let mut chat = Chat::default();
    chat.user("Many.").assistant(edits);
    for index in 0..20 {
        let id = format!("e{index}");
        chat.result(&id, "ok", false).fact(ToolSummary {
            diff: Some(DiffStat {
                added: 1,
                removed: 1,
                hunks: 1,
            }),
            ..summary(&id, "edit")
        });
    }
    chat.assistant(vec![
        call("n1", "edit", serde_json::json!({"edits": []})),
        call("n2", "write", serde_json::json!({"content": "a\nb\n"})),
    ])
    .result("n1", "ok", false)
    .result("n2", "ok", false)
    .fact(ToolSummary {
        diff: Some(DiffStat {
            added: 2,
            removed: 0,
            hunks: 1,
        }),
        ..summary("n1", "edit")
    })
    .fact(ToolSummary {
        lines: Some(2),
        ..summary("n2", "write")
    });
    let mut transcript = chat.transcript(Appearance::default());
    fn previews(transcript: &mut Transcript) -> Vec<&mut ToolPreview> {
        transcript
            .entries
            .iter_mut()
            .flat_map(|entry| entry.sections.iter_mut())
            .filter_map(|section| match &mut section.kind {
                Kind::Tool(preview) if section.title == "edit" => Some(preview),
                _ => None,
            })
            .collect()
    }
    // The message's byte limit left its last calls without a path; the
    // later edit never had one.
    let bare = previews(&mut transcript)
        .iter()
        .filter(|preview| preview.target.is_none() && preview.detail.is_empty())
        .count()
        - 1;
    assert!(bare > 1 && bare < 20, "{bare} calls without a path");
    let rows = shown(&mut transcript, 200, "Many.");
    assert!(
        rows[1..].iter().all(|row| row.starts_with(" [+] Edited ")
            || row.starts_with(" [+] Wrote ")
            || row.contains("[Preview truncated")),
        "{rows:#?}"
    );
    let counted = rows
        .iter()
        .filter(|row| *row == " [+] Edited 1 file (+1 -1)")
        .count();
    assert_eq!(counted, bare, "{rows:#?}");
    assert!(
        rows.contains(&" [+] Edited 1 file (+2 -0)".into()),
        "{rows:#?}"
    );
    assert!(
        rows.contains(&" [+] Wrote 1 file (2 lines)".into()),
        "{rows:#?}"
    );

    // The limit can also drop a call's target and keep its path, which is
    // checked first, as for the calls before those: the path names them.
    for preview in previews(&mut transcript) {
        preview.target = None;
    }
    transcript.cached_width = None;
    let named = 20 - bare;
    assert!(
        shown(&mut transcript, 200, "Many.").contains(&format!(
            " [+] Edited {path} (+{named} -{named}, {named} edits)"
        )),
        "{:#?}",
        shown(&mut transcript, 200, "Many.")
    );
}

/// Click the item drawn on the first row that contains `on`.
fn click(transcript: &mut Transcript, width: u16, on: &str) {
    let rows = text(transcript, width);
    let row = rows
        .iter()
        .position(|row| row.contains(on))
        .unwrap_or_else(|| panic!("no row shows {on:?}:\n{}", rows.join("\n")));
    assert!(
        transcript.click(row, 3, width),
        "nothing to click on {on:?}:\n{}",
        rows.join("\n")
    );
}

/// TX-02 (D9): Ctrl+O opens every row into full boxes at their expanded
/// level, a group under its row; reads stay at their collapsed header while
/// `reads` is on. A second Ctrl+O returns the rows exactly.
#[test]
fn ctrl_o_opens_rows_into_expanded_boxes_and_keeps_reads_at_their_header() {
    let chat = calc();
    let mut transcript = chat.transcript(Appearance::default());
    let compact = text(&mut transcript, 120);
    transcript.set_visibility(false, true);
    let rows = shown(&mut transcript, 120, "I'll look around");
    let at = |row: &str| rows.iter().position(|shown| shown == row);
    // The group keeps its row as a header over its calls' boxes.
    let header = at(" [-] Ran 1 command, read 2 files").expect("the group's header");
    assert_eq!(rows[header + 1], " $ ls -la");
    assert_eq!(rows[header + 2..header + 5], [" total 8", " src", " tests"]);
    // Reads show their header and not the file.
    assert_eq!(rows[header + 5], " read src/calc.py");
    assert_eq!(rows[header + 6], " read README.md");
    assert!(!rows.iter().any(|row| row.contains("def mean")));
    // A failed command is an expanded error box, every line of it.
    assert!(at(" $ python3 tests/run_tests.py").is_some());
    assert!(at(" [001] check 1").is_some() && at(" 56 checks, 4 failed").is_some());
    // The edit and write are full boxes; the write shows every line.
    assert!(at(" [-] edit src/calc.py").is_some() && at(" [-] write tests/test_edge.py").is_some());
    assert!(at(" [-] Ran 1 command, read 2 files").is_some());
    assert!(
        !rows
            .iter()
            .any(|row| row.starts_with(" [+] Edited") || row.starts_with(" [+] Created"))
    );
    assert_eq!(transcript.edits(), ["c5"]);
    transcript.set_visibility(false, false);
    assert_eq!(text(&mut transcript, 120), compact);

    // With `reads` off, Ctrl+O shows a read's whole file.
    let mut transcript = chat.transcript(Appearance {
        expand_tool_output: true,
        collapse: Collapse {
            reads: false,
            ..Collapse::default()
        },
        ..Appearance::default()
    });
    let rows = text(&mut transcript, 120);
    assert!(rows.contains(&" def mean(values):".into()), "{rows:#?}");

    // The full preset's Ctrl+O expands every box and shows no rows.
    let mut transcript = chat.transcript(Appearance {
        expand_tool_output: true,
        ..Appearance::full()
    });
    let rows = text(&mut transcript, 120);
    assert!(rows.contains(&" def mean(values):".into()));
    assert!(!rows.iter().any(|row| row.starts_with(" Ran ")));
}

/// Tools without a renderer of their own, web_fetch and MCP tools among
/// them, show the fallback at the collapsed level: the first ten lines of
/// their output and the more-lines hint. So does a web_fetch under Ctrl+O,
/// which keeps it at that level while `reads` is on (D9), a group a click
/// opens, and the `full` preset.
#[test]
fn tools_without_a_renderer_show_the_ten_line_fallback_when_collapsed() {
    let lines = |name: &str| -> String {
        (1..=30)
            .map(|line| format!("{name} line {line}\n"))
            .collect()
    };
    let mut chat = Chat::default();
    chat.user("Look it up.")
        .assistant(vec![
            call(
                "f1",
                "web_fetch",
                serde_json::json!({ "url": "https://example.com/a" }),
            ),
            call(
                "m1",
                "mcp__github__get_issue",
                serde_json::json!({ "number": 42 }),
            ),
        ])
        .result("f1", &lines("page"), false)
        .result("m1", &lines("mcp"), false)
        .assistant(vec![said("Found it.")]);
    chat.fact(summary("f1", "web_fetch"))
        .fact(summary("m1", "mcp__github__get_issue"));
    let fallback = |rows: &[String], first: &str, name: &str| {
        let at = rows
            .iter()
            .position(|row| row.starts_with(first))
            .unwrap_or_else(|| panic!("no {first:?} box:\n{}", rows.join("\n")));
        let expected: Vec<String> = (1..=10)
            .map(|line| format!(" {name} line {line}"))
            .chain([" ... (20 more lines, ctrl+o to expand)".to_owned()])
            .collect();
        assert_eq!(rows[at + 1..at + 12], expected[..], "{rows:#?}");
    };

    // Ctrl+O: the fetch stays at the collapsed level, the MCP call expands.
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_visibility(false, true);
    let rows = shown(&mut transcript, 120, "Look it up.");
    fallback(&rows, " web_fetch https://example.com/a", "page");
    assert!(rows.contains(&" mcp line 30".to_owned()), "{rows:#?}");

    // A click opens the group into both boxes at the collapsed level.
    let mut transcript = chat.transcript(Appearance::default());
    click(&mut transcript, 120, "Fetched 1 page, called 1 tool");
    let rows = shown(&mut transcript, 120, "Look it up.");
    fallback(&rows, " web_fetch https://example.com/a", "page");
    fallback(&rows, " mcp__github__get_issue", "mcp");

    // The full preset draws both the same way.
    let mut transcript = chat.transcript(Appearance::full());
    let rows = shown(&mut transcript, 120, "Look it up.");
    fallback(&rows, " web_fetch https://example.com/a", "page");
    fallback(&rows, " mcp__github__get_issue", "mcp");
    assert!(!rows.contains(&" mcp line 11".to_owned()), "{rows:#?}");
}

/// TX-03 (D10): a click shows one more level. A group row opens into
/// collapsed boxes under it, and a click on its row closes it again; a box
/// in it toggles as any box does. A single call's row goes to its collapsed
/// box, then its expanded box, then back to the row; an edit's row toggles
/// with its diff box. Ctrl+O clears every click.
#[test]
fn a_click_shows_one_more_level_of_a_row() {
    let mut chat = calc();
    let long: String = (1..=2000)
        .map(|line| format!("source line {line}\n"))
        .collect();
    chat.nodes.retain(|node| {
        !matches!(&node.payload, NodePayload::Message(message)
            if message.tool_call_id.as_deref() == Some("c2"))
    });
    // The read of src/calc.py returns 2000 lines; the history keeps 16 KiB.
    let index = chat
        .nodes
        .iter()
        .position(|node| {
            matches!(&node.payload, NodePayload::Message(message)
            if message.tool_call_id.as_deref() == Some("c1"))
        })
        .expect("the listing's result");
    let mut result = Message::text(Role::Tool, &long);
    result.tool_call_id = Some("c2".into());
    chat.nodes.insert(
        index + 1,
        ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload: NodePayload::Message(result),
            created_at: 1,
        },
    );
    let mut transcript = chat.transcript(Appearance::default());
    let compact = text(&mut transcript, 120);

    // The group opens into collapsed boxes: the command's last lines
    // and the reads' headers, no file line.
    click(&mut transcript, 120, "Ran 1 command, read 2 files");
    let rows = shown(&mut transcript, 120, "Ran 1 command, read 2 files");
    assert_eq!(
        rows[..6],
        [
            " [-] Ran 1 command, read 2 files",
            " $ ls -la",
            " total 8",
            " src",
            " tests",
            " read src/calc.py",
        ]
    );
    assert_eq!(rows[6], " read README.md");
    assert!(!rows.iter().any(|row| row.contains("source line")));
    // A click on the read's box shows the file; another hides it.
    click(&mut transcript, 120, "read src/calc.py");
    assert!(text(&mut transcript, 120).contains(&" source line 1".into()));
    click(&mut transcript, 120, "read src/calc.py");
    assert!(!text(&mut transcript, 120).contains(&" source line 1".into()));
    // The row closes the group.
    click(&mut transcript, 120, "Ran 1 command, read 2 files");
    assert_eq!(text(&mut transcript, 120), compact);

    // A single command: its last 5 lines, then all of them, then its row.
    let rerun = "Ran sleep 3; python3";
    click(&mut transcript, 120, rerun);
    let rows = shown(&mut transcript, 120, "Re-running the suite.");
    assert_eq!(rows[1], format!(" $ {RERUN} · 3.1s"));
    assert!(!rows.iter().any(|row| row.contains(rerun)));
    click(&mut transcript, 120, "$ sleep 3");
    assert!(shown(&mut transcript, 120, "Re-running").contains(&" edge cases passed".into()));
    click(&mut transcript, 120, "$ sleep 3");
    assert_eq!(text(&mut transcript, 120), compact);

    // A failed command's row opens into a collapsed error box: its last
    // 10 lines.
    click(&mut transcript, 120, "Ran python3 tests/run_tests.py");
    let rows = shown(&mut transcript, 120, "$ python3 tests/run_tests.py");
    assert!(rows.contains(&" 56 checks, 4 failed".into()));
    assert!(!rows.contains(&" [001] check 1".into()));
    click(&mut transcript, 120, "$ python3 tests/run_tests.py");
    assert!(text(&mut transcript, 120).contains(&" [001] check 1".into()));
    click(&mut transcript, 120, "$ python3 tests/run_tests.py");
    assert_eq!(text(&mut transcript, 120), compact);

    // An edit's row and its diff box toggle.
    click(&mut transcript, 120, "Edited src/calc.py");
    assert!(text(&mut transcript, 120).contains(&" [-] edit src/calc.py".into()));
    assert_eq!(transcript.edits(), ["c5"]);
    click(&mut transcript, 120, "edit src/calc.py");
    assert_eq!(text(&mut transcript, 120), compact);
    assert!(transcript.edits().is_empty());

    // Ctrl+O clears clicks: after it, the rows are the default again.
    click(&mut transcript, 120, "Ran 1 command, read 2 files");
    click(&mut transcript, 120, "Edited src/calc.py");
    assert_ne!(text(&mut transcript, 120), compact);
    transcript.set_visibility(false, true);
    transcript.set_visibility(false, false);
    assert_eq!(text(&mut transcript, 120), compact);
    assert!(transcript.overrides.is_empty());

    // Under Ctrl+O a click closes an open group, and opening it again by a
    // click starts its boxes at the collapsed level.
    transcript.set_visibility(false, true);
    click(&mut transcript, 120, "Ran 1 command, read 2 files");
    let rows = shown(&mut transcript, 120, "Ran 1 command, read 2 files");
    assert_eq!(rows[1], " Run the verbose runner.");
    click(&mut transcript, 120, "Ran 1 command, read 2 files");
    let rows = shown(&mut transcript, 120, "Ran 1 command, read 2 files");
    assert_eq!(rows[1], " $ ls -la");
    // A single row's expanded box returns to its row under Ctrl+O too.
    click(&mut transcript, 120, "$ sleep 3");
    assert!(
        text(&mut transcript, 120)
            .iter()
            .any(|row| row.contains(rerun))
    );
}

#[test]
fn file_writes_open_fully_and_return_to_their_compact_row() {
    let content = (1..=20)
        .map(|n| format!("source {n}\n"))
        .collect::<String>();
    for (created, has_patch, verb) in [(true, true, "Created"), (false, false, "Wrote")] {
        let mut chat = Chat::default();
        chat.user("Save.")
            .assistant(vec![call(
                "w",
                "write",
                serde_json::json!({
                    "path": "file.txt", "content": content
                }),
            )])
            .result("w", "ok", false)
            .fact(ToolSummary {
                created: Some(created),
                has_patch,
                ..summary("w", "write")
            });
        let mut transcript = chat.transcript(Appearance::default());
        let folded = text(&mut transcript, 80);
        let label = format!("[+] {verb} file.txt");
        click(&mut transcript, 80, &label);
        if has_patch {
            assert_eq!(transcript.edits(), ["w"]);
            let diff = DiffView::new("@@ -1 +1 @@\n-old\n+saved\n", false, None, None);
            transcript.set_diffs(HashMap::from([(
                "w".into(),
                EditDiff::Ready(Arc::new(diff)),
            )]));
        }
        let body = text(&mut transcript, 80);
        let expected = if has_patch { "saved" } else { "source 20" };
        assert!(body.iter().any(|row| row.contains(expected)), "{body:#?}");
        click(&mut transcript, 80, "[-] write file.txt");
        assert_eq!(text(&mut transcript, 80), folded);
        assert!(transcript.edits().is_empty());
        let mut full = chat.transcript(Appearance::full());
        assert!(
            !text(&mut full, 80)
                .iter()
                .any(|row| row.contains("[+]") || row.contains("[-]"))
        );
    }
}

#[test]
fn consecutive_edits_toggle_together_and_release_both_diffs() {
    let mut chat = Chat::default();
    chat.user("Fix.");
    for id in ["first", "second"] {
        chat.assistant(vec![call(id, "edit", serde_json::json!({"path": "a.rs"}))])
            .result(id, "ok", false);
    }
    let mut transcript = chat.transcript(Appearance::default());
    let folded = text(&mut transcript, 80);
    click(&mut transcript, 80, "[+] Edited a.rs (2 edits)");
    assert_eq!(transcript.edits(), ["second", "first"]);
    click(&mut transcript, 80, "[-] Edited a.rs (2 edits)");
    assert_eq!(text(&mut transcript, 80), folded);
    assert!(transcript.edits().is_empty());
    // A click inside the group or activating its focused box also
    // collapses the whole group.
    click(&mut transcript, 80, "[+] Edited a.rs (2 edits)");
    click(&mut transcript, 80, "[-] edit a.rs");
    assert_eq!(text(&mut transcript, 80), folded);
    click(&mut transcript, 80, "[+] Edited a.rs (2 edits)");
    text(&mut transcript, 80);
    assert!(transcript.toggle(&Item::Tool("second".into())));
    assert_eq!(text(&mut transcript, 80), folded);
    assert!(transcript.edits().is_empty());
}

/// Thinking and the group it precedes open independently.
#[test]
fn an_open_group_shows_the_thinking_it_absorbed() {
    let mut chat = Chat::default();
    chat.user("Look around.")
        .assistant(vec![
            thinking("First the notes."),
            thinking("Then the list."),
            read("r1", "notes.txt"),
            bash("b1", "ls"),
        ])
        .result("r1", "one", false)
        .result("b1", "notes.txt", false)
        .assistant(vec![said("Done.")]);
    let mut transcript = chat.transcript(Appearance::default());
    let closed = shown(&mut transcript, 80, "Look around.");
    assert_eq!(
        closed,
        [
            " Look around.",
            " [+] Thinking...",
            " [+] Read 1 file, ran 1 command",
            " Done."
        ]
    );
    click(&mut transcript, 80, "Read 1 file, ran 1 command");
    assert_eq!(
        shown(&mut transcript, 80, "Look around."),
        [
            " Look around.",
            " [+] Thinking...",
            " [-] Read 1 file, ran 1 command",
            " read notes.txt",
            " $ ls",
            " notes.txt",
            " Done.",
        ]
    );
    // A click on the thought leaves its group alone, and vice versa.
    click(&mut transcript, 80, "Thinking...");
    assert!(shown(&mut transcript, 80, "Look around.").contains(&" First the notes.".into()));
    click(&mut transcript, 80, "Read 1 file, ran 1 command");
    assert!(shown(&mut transcript, 80, "Look around.").contains(&" Then the list.".into()));
    click(&mut transcript, 80, "First the notes.");
    assert_eq!(shown(&mut transcript, 80, "Look around."), closed);
}

/// TX-15: a row never wraps. Parts go in 3.3's order: the target is cut,
/// then the time, then the line count, then the verb phrase is cut; the
/// failure mark and the diff counts go last.
#[test]
fn narrow_rows_drop_parts_in_order_and_never_wrap() {
    let mut chat = Chat::default();
    chat.user("Narrow.")
        .assistant(vec![bash("w1", "python3 tests/run_tests.py --verbose")])
        .result("w1", "56 checks, 4 failed", true)
        .assistant(vec![call(
            "w2",
            "edit",
            serde_json::json!({"path": "src/calculator/rounding.py"}),
        )])
        .result("w2", "ok", false);
    chat.fact(ToolSummary {
        lines: Some(58),
        wall_ms: Some(3_100),
        exit_code: Some(1),
        is_error: Some(true),
        ..summary("w1", "bash")
    })
    .fact(ToolSummary {
        diff: Some(DiffStat {
            added: 6,
            removed: 4,
            hunks: 1,
        }),
        ..summary("w2", "edit")
    });
    let mut transcript = chat.transcript(Appearance::default());
    let row = |transcript: &mut Transcript, width: u16, verb: &str| {
        text(transcript, width)
            .into_iter()
            .find(|row| row.trim_start().starts_with(verb) || row.contains(verb))
            .unwrap_or_else(|| panic!("no {verb:?} row at {width}"))
    };
    for (width, ran) in [
        (
            80,
            " Ran python3 tests/run_tests.py --verbose (58 lines, 3.1s) · exit 1",
        ),
        // The command is cut, down to 8 columns.
        (40, " Ran python3… (58 lines, 3.1s) · exit 1"),
        // Then the time goes, then the line count.
        (34, " Ran python3… (58 lines) · exit 1"),
        (26, " Ran python3 te… · exit 1"),
        // Then the verb phrase is cut, and the failure mark goes last.
        (20, " Ran pyth… · exit 1"),
        (12, " Ran pytho…"),
        (6, " Ran"),
    ] {
        assert_eq!(row(&mut transcript, width, "Ran"), ran, "at {width}");
    }
    for (width, edited) in [
        (60, " [+] Edited src/calculator/rounding.py (+6 -4)"),
        (30, " [+] Edited src/calc… (+6 -4)"),
        (20, " [+] Edited src/ca…"),
        (14, " [+] Edited…"),
    ] {
        assert_eq!(row(&mut transcript, width, "Edited"), edited, "at {width}");
    }
    for width in [20, 40, 80, 120, 200] {
        for line in transcript.rows(width) {
            assert!(line.width() <= usize::from(width), "{line:?} at {width}");
        }
    }
}

/// U5: a failed command that printed nothing still gets its `⎿` line, so a
/// cell in the error role marks the failure after the row's mark is gone.
#[test]
fn a_silent_failure_keeps_its_failure_line_at_every_width() {
    let mut chat = Chat::default();
    chat.user("Built?")
        .assistant(vec![bash("s1", "test -f build/out.bin")])
        .result("s1", "", true);
    chat.fact(ToolSummary {
        lines: Some(0),
        exit_code: Some(1),
        is_error: Some(true),
        ..summary("s1", "bash")
    });
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(
        shown(&mut transcript, 80, "Built?"),
        [
            " Built?",
            " Ran test -f build/out.bin · exit 1",
            "   ⎿  exit 1"
        ]
    );
    let error = Style::new().fg(Color::LightRed);
    transcript.set_theme(TranscriptTheme {
        error,
        ..TranscriptTheme::default()
    });
    for (width, ran, elbow) in [
        (20, " Ran test… · exit 1", "   ⎿  exit 1"),
        (12, " Ran test…", "   ⎿  exit…"),
        (8, " Ran te", "   ⎿  …"),
        (4, " Ra", "   ⎿"),
    ] {
        let rows = transcript.rows(width).to_vec();
        let at = rows
            .iter()
            .position(|row| row.to_string().trim_end() == ran)
            .unwrap_or_else(|| panic!("no {ran:?} at {width}: {rows:#?}"));
        let line = &rows[at + 1];
        assert_eq!(line.to_string().trim_end(), elbow, "at {width}");
        assert!(
            line.spans.iter().any(|span| span.style == error),
            "{line:?} at {width}"
        );
    }
}

/// R-P2 and 3.14: rows drawn piece by piece as nodes, facts, switches and
/// clicks arrive equal rows drawn at once from the final state, at every
/// width, with the same prompt marks and click regions.
#[test]
fn incremental_rows_equal_rows_drawn_from_scratch() {
    let chat = calc();
    for appearance in [Appearance::default(), Appearance::full()] {
        for width in [20, 80, 120, 200] {
            let mut incremental = Transcript::new();
            incremental.set_visibility(!appearance.hide_thinking, false);
            for node in &chat.nodes {
                incremental.append(node);
                incremental.rows(width);
            }
            incremental.set_collapse(Collapse::none());
            incremental.rows(width);
            incremental.set_collapse(appearance.collapse);
            incremental.rows(width);
            let mut facts = HashMap::new();
            for (call_id, summary) in &chat.summaries {
                facts.insert(call_id.clone(), summary.clone());
                incremental.set_summaries(&facts);
                incremental.rows(width.saturating_sub(3).max(1));
            }
            incremental.set_visibility(appearance.hide_thinking, true);
            incremental.rows(width);
            incremental.set_visibility(!appearance.hide_thinking, false);
            let check = |incremental: &mut Transcript, step: &str| {
                let mut fresh = chat.transcript(appearance.clone());
                fresh.overrides.clone_from(&incremental.overrides);
                let rows = incremental.rows(width).to_vec();
                assert_eq!(rows, fresh.rows(width), "{appearance:?} at {width} {step}");
                assert_eq!(incremental.prompt_rows(), fresh.prompt_rows(), "{step}");
                assert_eq!(incremental.regions(), fresh.regions(), "{step}");
            };
            check(&mut incremental, "before clicks");
            // Click every item in turn, then the first again to close it.
            let clicks = incremental.regions().len();
            assert!(clicks > 0, "{appearance:?} at {width}");
            for index in (0..clicks).chain([0]) {
                let start = incremental.regions()[index].rows.start;
                assert!(incremental.click(start, 1, width));
                check(&mut incremental, &format!("after click {index}"));
            }
        }
    }
}

#[test]
fn a_cached_first_prompt_only_has_a_spacer_after_other_content() {
    let mut chat = Chat::default();
    chat.user("One").user("Two");
    let mut transcript = chat.transcript(Appearance::default());
    let original = text(&mut transcript, 80);
    assert_eq!(original, ["", " One", "", " Two", ""]);
    assert_eq!(transcript.prompt_rows(), [0, 2]);
    let sources = transcript.row_sources().to_vec();
    assert!(sources[0].synthetic && !sources[1].synthetic);
    let drawn = transcript.cache.drawn;

    transcript.add_error_before_history("Disconnected".into());
    let rows = text(&mut transcript, 80);
    assert_eq!(rows[..3], ["", " Disconnected", ""]);
    assert_eq!(rows[3..], original);
    assert_eq!(transcript.prompt_rows(), [3, 5]);
    assert_eq!(transcript.row_sources()[2], RowSource::SYNTHETIC);
    assert_eq!(transcript.row_sources()[3..], sources);
    transcript.clear_notices();
    assert_eq!(text(&mut transcript, 80), original);
    assert_eq!(transcript.prompt_rows(), [0, 2]);
    assert_eq!(transcript.row_sources(), sources);
    assert_eq!(transcript.cache.drawn, drawn);

    chat.nodes[0].parent = Some(NodeId::new());
    transcript.replace(&chat.nodes);
    let rows = text(&mut transcript, 80);
    assert_eq!(rows[..2], [HISTORY_NOTICE, ""]);
    assert_eq!(rows[2..], original);
    assert_eq!(transcript.prompt_rows(), [2, 4]);
    assert_eq!(transcript.row_sources()[2..], sources);
}

#[test]
fn consecutive_prompts_share_one_blank_row_live_and_on_replay() {
    let mut chat = Chat::default();
    chat.user("One").user("Two").user("Three");
    let mut live = Transcript::new();
    live.append(&chat.nodes[0]);
    assert_eq!(text(&mut live, 80), ["", " One", ""]);
    live.follow(&chat.nodes[..1], &chat.nodes);
    assert_eq!(
        text(&mut live, 80),
        ["", " One", "", " Two", "", " Three", ""]
    );
    assert_eq!(live.prompt_rows(), [0, 2, 4]);
    for &row in live.prompt_rows() {
        assert_eq!(live.row_sources()[row], RowSource::SYNTHETIC);
        assert!(!live.row_sources()[row + 1].synthetic);
    }

    chat.user("A longer first paragraph.\n\nSecond paragraph.");
    live.append(&chat.nodes[3]);
    let mut replay = chat.transcript(Appearance::default());
    for width in [80, 12] {
        assert_eq!(live.rows(width), replay.rows(width));
        assert_eq!(live.prompt_rows(), [0, 2, 4, 6]);
        assert_eq!(live.row_sources(), replay.row_sources());
        let mut alone = Transcript::new();
        alone.append(&chat.nodes[3]);
        assert_eq!(&live.rows(width)[7..], &alone.rows(width)[1..]);
    }
}

#[test]
fn a_notice_between_prompts_keeps_its_spacing() {
    let mut chat = Chat::default();
    chat.user("One").user("Two");
    let mut transcript = Transcript::new();
    transcript.append(&chat.nodes[0]);
    transcript.add_notice("Notice".into(), false);
    transcript.append(&chat.nodes[1]);
    assert_eq!(
        text(&mut transcript, 80),
        ["", " One", "", "", " Notice", "", "", " Two", ""]
    );
    assert_eq!(transcript.prompt_rows(), [0, 6]);
}

#[test]
fn shared_prompt_padding_counts_only_once_at_the_row_limit() {
    let mut chat = Chat::default();
    for index in 0..140 {
        chat.user(&format!("{}Message {index}", "Line  \n".repeat(30)));
    }
    let mut limited = chat.transcript(Appearance::default());
    let mut all = chat.transcript(Appearance::default());
    all.cache.draw_all = true;
    assert_eq!(limited.rows(80), all.rows(80));
    assert_eq!(limited.rows(80).len(), MAX_ROWS);
    assert_eq!(limited.prompt_rows(), all.prompt_rows());
    assert_eq!(limited.row_sources(), all.row_sources());
}

/// Pieces whose rows the row limit would drop are neither drawn nor kept,
/// and leaving them out changes no row, prompt mark or click region.
#[test]
fn pieces_past_the_row_limit_are_not_drawn() {
    let output: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    let mut chat = Chat::default();
    for turn in 0..60 {
        let id = format!("b{turn}");
        chat.user(&format!("Turn {turn}."))
            .assistant(vec![thinking("Look."), bash(&id, "make")])
            .result(&id, &output, false);
    }
    for appearance in [Appearance::default(), Appearance::full()] {
        let appearance = Appearance {
            expand_tool_output: true,
            ..appearance
        };
        for width in [40, 120] {
            let build = |all: bool| {
                let mut transcript = Transcript::new();
                transcript.cache.draw_all = all;
                transcript.set_visibility(!appearance.hide_thinking, true);
                transcript.set_collapse(appearance.collapse);
                for (index, node) in chat.nodes.iter().enumerate() {
                    transcript.append(node);
                    if index % 45 == 0 {
                        transcript.add_notice(format!("Notice {index}."), false);
                    }
                }
                transcript.add_notice("Last notice.".into(), false);
                transcript.set_summaries(&chat.summaries);
                transcript
            };
            let (mut limited, mut all) = (build(false), build(true));
            for click in [false, true] {
                if click {
                    let last = limited.regions().last().unwrap().rows.start;
                    assert!(limited.click(last, 1, width));
                    assert!(all.click(last, 1, width));
                }
                let rows = limited.rows(width).to_vec();
                assert_eq!(rows, all.rows(width), "{appearance:?} at {width}");
                assert_eq!(limited.prompt_rows(), all.prompt_rows());
                assert_eq!(limited.regions(), all.regions());
                assert!(rows[0].to_string().starts_with("[Earlier display rows"));
                assert!(rows.last().unwrap().to_string().contains("Last notice."));
                assert!(!limited.prompt_rows().is_empty() && !limited.regions().is_empty());
                assert!(limited.cache.pieces.len() * 2 < all.cache.pieces.len());
            }
            assert!(limited.cache.drawn * 2 < all.cache.drawn);
        }
    }
}

/// Appending a node draws only the pieces it adds or changes; a fact
/// arriving draws only the row that shows it.
#[test]
fn a_change_draws_only_the_pieces_it_changes() {
    let mut chat = calc();
    let mut transcript = chat.transcript(Appearance::default());
    transcript.rows(120);
    let drawn = |transcript: &mut Transcript| {
        let before = transcript.cache.drawn;
        transcript.rows(120);
        transcript.cache.drawn - before
    };
    assert_eq!(drawn(&mut transcript), 0);

    // A new question: the user's message only.
    chat.user("And percent?");
    transcript.append(chat.nodes.last().unwrap());
    assert_eq!(drawn(&mut transcript), 1);

    // The re-run's facts change its row alone.
    let mut facts = chat.summaries.clone();
    facts.get_mut("c7").unwrap().lines = Some(63);
    transcript.set_summaries(&facts);
    assert_eq!(drawn(&mut transcript), 1);
    assert!(
        text(&mut transcript, 120)
            .iter()
            .any(|row| row.contains("(63 lines, 3.1s)"))
    );

    // A fact for a call drawn as a box draws nothing again.
    let mut chat = Chat::default();
    chat.user("Pending.").assistant(vec![bash("q1", "make")]);
    let mut transcript = chat.transcript(Appearance::default());
    transcript.rows(120);
    transcript.set_summaries(&HashMap::from([(
        "q1".into(),
        ToolSummary {
            state: ToolState::Started,
            is_error: None,
            ..summary("q1", "bash")
        },
    )]));
    assert_eq!(drawn(&mut transcript), 0);

    // A width change draws every piece again.
    let before = transcript.cache.drawn;
    transcript.rows(100);
    assert_eq!(transcript.cache.drawn - before, transcript.group().len());
}

/// The rows of the last `rows` call with the live calls in place, drawn
/// when each call has run `elapsed`.
fn with_live(transcript: &mut Transcript, width: u16, elapsed: Duration) -> Vec<String> {
    let rows = text(transcript, width);
    let since = |_: &str| Some(elapsed);
    let live = Live { elapsed: &since };
    let overlay: Vec<String> = transcript
        .live_rows(width, &live)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect();
    let at = transcript.live_row().unwrap_or(rows.len());
    rows[..at]
        .iter()
        .chain(&overlay)
        .chain(&rows[at..])
        .cloned()
        .collect()
}

/// The rows from the first that contains `from`, with the live calls.
fn shown_live(
    transcript: &mut Transcript,
    width: u16,
    from: &str,
    elapsed: Duration,
) -> Vec<String> {
    let rows = with_live(transcript, width, elapsed);
    let start = rows
        .iter()
        .position(|row| row.contains(from))
        .unwrap_or_else(|| panic!("no row shows {from:?}:\n{}", rows.join("\n")));
    rows[start..].to_vec()
}

/// A turn whose read settled and whose next message's command still runs,
/// with short thinking in that message.
fn running() -> Chat {
    let mut chat = Chat::default();
    chat.user("Run the tests.")
        .assistant(vec![read("r1", "src/lib.rs")])
        .result("r1", "fn main() {}", false)
        .assistant(vec![thinking("Run them."), bash("b1", "cargo test")]);
    chat.fact(summary("r1", "read")).fact(ToolSummary {
        lines: Some(3),
        exit_code: Some(0),
        wall_ms: Some(12_400),
        ..summary("b1", "bash")
    });
    chat
}

/// TX-04 (design 3.6): while a run is live, a call that has not settled is
/// a live row after the cached rows, with the verb in the
/// present tense and its elapsed time. The thinking stays between calls
/// after the command settles.
#[test]
fn a_running_call_is_a_live_row_that_joins_the_row_above_when_it_settles() {
    let mut chat = running();
    // Facts arrive once the call settles.
    let fact = chat.summaries.remove("b1").expect("the command's fact");
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_live(true);
    let rows = with_live(&mut transcript, 80, Duration::from_millis(12_300));
    let start = rows
        .iter()
        .position(|row| row.contains("Read src/lib.rs"))
        .expect("the read's row");
    assert_eq!(
        rows[start..],
        [
            " Read src/lib.rs",
            "",
            " Run them.",
            "",
            " Running cargo test · 12s",
        ]
    );
    // The cached rows stop before the call, which is drawn on every frame.
    let cached = text(&mut transcript, 80);
    assert_eq!(transcript.live_row(), Some(cached.len()));
    assert!(!cached.iter().any(|row| row.contains("cargo test")));
    assert_eq!(transcript.live_calls(), ["b1"]);
    // Under a second there is no time; longer runs count minutes.
    assert_eq!(
        shown_live(
            &mut transcript,
            80,
            "cargo test",
            Duration::from_millis(999)
        ),
        [" Running cargo test"]
    );
    assert_eq!(
        shown_live(&mut transcript, 80, "cargo test", Duration::from_secs(65)),
        [" Running cargo test · 1m 5s"]
    );

    // Settling the call leaves the thinking above it in place.
    chat.result("b1", "ok", false).fact(fact);
    transcript.replace(&chat.nodes);
    transcript.set_summaries(&chat.summaries);
    let rows = shown_live(&mut transcript, 80, "Read", Duration::from_secs(13));
    assert_eq!(
        rows,
        [
            " Read src/lib.rs",
            "",
            " Run them.",
            "",
            " Ran cargo test (3 lines, 12.4s)"
        ]
    );
    assert_eq!(transcript.live_row(), None);
    assert!(transcript.live_calls().is_empty());
}

/// With the kind's switch off, under Ctrl+O, and once no run is live, a
/// call that has not settled is a pending box.
#[test]
fn a_running_call_is_a_pending_box_when_its_switch_is_off_or_ctrl_o_is_on() {
    let chat = running();
    // The title, then the box's bottom padding.
    let pending = [" $ cargo test · 3s", ""];

    let mut appearance = Appearance::default();
    appearance.collapse.shell = false;
    let mut transcript = chat.transcript(appearance);
    transcript.set_live(true);
    let rows = shown_live(&mut transcript, 80, "Run them.", Duration::from_secs(3));
    assert_eq!(rows[rows.len() - 2..], pending, "{rows:#?}");
    // The box is drawn on every frame too, so it stays after the rows.
    assert!(
        !text(&mut transcript, 80)
            .iter()
            .any(|row| row.contains("cargo test"))
    );

    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_live(true);
    transcript.set_visibility(false, true);
    let rows = shown_live(&mut transcript, 80, "Run them.", Duration::from_secs(3));
    assert_eq!(rows[rows.len() - 2..], pending, "{rows:#?}");

    // Without a live run, the call is the pending box drawn for a call
    // the history left unanswered.
    let mut transcript = chat.transcript(Appearance::default());
    let rows = shown(&mut transcript, 80, "Run them.");
    assert_eq!(rows[rows.len() - 1..], [" $ cargo test"], "{rows:#?}");
    assert_eq!(transcript.live_row(), None);
}

/// Each kind's verb in the present tense with its target; edits and
/// writes end with `…` for the text they do not show. Consecutive live
/// rows have no blank row between them, and a live row after a row joins
/// it without one. Notices after the calls stay after them.
#[test]
fn live_rows_name_each_kind_in_the_present_tense() {
    let mut chat = Chat::default();
    chat.user("Go.")
        .assistant(vec![read("r1", "README.md")])
        .result("r1", "# readme", false)
        .assistant(vec![
            read("r2", "src/lib.rs"),
            call(
                "g1",
                "grep",
                serde_json::json!({ "pattern": "TODO", "path": "src" }),
            ),
            call("l1", "ls", serde_json::json!({ "path": "crates" })),
            call(
                "w1",
                "write",
                serde_json::json!({ "path": "NOTES.md", "content": "line\n".repeat(40) }),
            ),
            call(
                "e1",
                "edit",
                serde_json::json!({ "path": "src/calc.py", "edits": [] }),
            ),
            call(
                "m1",
                "mcp__github__get_issue",
                serde_json::json!({ "number": 42 }),
            ),
            call("x1", "agent_list", serde_json::json!({})),
        ]);
    chat.fact(summary("r1", "read"));
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_live(true);
    transcript.add_notice("Tool output: collapsed".into(), true);
    let rows = shown_live(&mut transcript, 80, "Read README.md", Duration::ZERO);
    assert_eq!(
        rows,
        [
            " Read README.md",
            " Reading src/lib.rs",
            " Searching /TODO/ in src",
            " Listing crates",
            " Writing NOTES.md…",
            " Editing src/calc.py…",
            " Calling mcp__github__get_issue number=42",
            " Checking agents",
            "",
            " Tool output: collapsed",
        ]
    );
}

#[test]
fn writing_keeps_the_path_and_timer_without_a_second_spinner() {
    let mut chat = Chat::default();
    chat.user("Go.").assistant(vec![
        thinking("Checking the file."),
        call(
            "w1",
            "write",
            serde_json::json!({ "path": "NOTES.md", "content": "private draft" }),
        ),
    ]);
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_live(true);
    for seconds in [2, 3] {
        let rows = shown_live(&mut transcript, 80, "Writing", Duration::from_secs(seconds));
        assert_eq!(rows, [format!(" Writing NOTES.md… · {seconds}s")]);
    }
}

/// A live row never wraps, and drops parts in the order of 3.3: the target
/// is cut, then the time goes, then the verb is cut. The `…` of an edit is
/// not doubled by a cut.
#[test]
fn narrow_live_rows_cut_the_target_then_drop_the_time() {
    let mut chat = Chat::default();
    chat.user("Go.").assistant(vec![
        bash("b1", "cargo test --workspace --all-features"),
        call(
            "e1",
            "edit",
            serde_json::json!({ "path": "crates/quip-tui/src/transcript/compact.rs", "edits": [] }),
        ),
    ]);
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_live(true);
    let rows = |transcript: &mut Transcript, width| {
        shown_live(transcript, width, "Running", Duration::from_secs(42))
    };
    assert_eq!(
        rows(&mut transcript, 60),
        [
            " Running cargo test --workspace --all-features · 42s",
            " Editing crates/quip-tui/src/transcript/compact.rs… · 42s",
        ]
    );
    assert_eq!(
        rows(&mut transcript, 40),
        [
            " Running cargo test --workspace… · 42s",
            " Editing crates/quip-tui/src/tr… · 42s",
        ]
    );
    assert_eq!(
        rows(&mut transcript, 24),
        [" Running cargo t… · 42s", " Editing crates/… · 42s"]
    );
    assert!(
        rows(&mut transcript, 20)
            .iter()
            .all(|line| !line.contains("42s"))
    );
    for width in [40, 30, 20, 12] {
        for row in rows(&mut transcript, width) {
            assert!(row.width() <= usize::from(width), "{row:?} at {width}");
        }
    }
}

/// A live row opens like a row (D10): a click shows the call's pending
/// box, which has no output to expand, so the next click returns to the
/// row.
#[test]
fn a_click_opens_a_live_row_into_its_pending_box() {
    let chat = running();
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_live(true);
    let click_live = |transcript: &mut Transcript, on: &str| {
        let rows = with_live(transcript, 80, Duration::from_secs(3));
        let row = rows
            .iter()
            .position(|row| row.contains(on))
            .unwrap_or_else(|| panic!("no row shows {on:?}:\n{}", rows.join("\n")));
        assert!(transcript.click(row, 3, 80), "nothing to click on {on:?}");
    };
    click_live(&mut transcript, "Running cargo test");
    let rows = shown_live(&mut transcript, 80, "Run them.", Duration::from_secs(3));
    assert_eq!(
        rows[rows.len() - 2..],
        [" $ cargo test · 3s", ""],
        "{rows:#?}"
    );
    click_live(&mut transcript, "$ cargo test");
    let rows = shown_live(&mut transcript, 80, "Run them.", Duration::from_secs(3));
    assert_eq!(rows[rows.len() - 1..], [" Running cargo test · 3s"]);
    // A row before the live calls still opens.
    click_live(&mut transcript, "Read src/lib.rs");
    let rows = with_live(&mut transcript, 80, Duration::from_secs(3));
    assert!(rows.contains(&" read src/lib.rs".to_owned()), "{rows:#?}");
}

/// With the `changes` switch off, as in the `full` preset, a running
/// write is a pending box with a preview of its content: the first
/// 10 lines without the empty ones at the end, then how many more of how
/// many in all; expanded, every line (TX-06).
#[test]
fn a_pending_write_previews_its_content() {
    let content: String = (1..=25).map(|line| format!("line {line}\n")).collect();
    let mut chat = Chat::default();
    chat.user("Write the notes.").assistant(vec![call(
        "w1",
        "write",
        serde_json::json!({ "path": "NOTES.md", "content": format!("{content}\n\n") }),
    )]);
    let mut transcript = chat.transcript(Appearance::full());
    transcript.set_live(true);
    let rows: Vec<String> = shown_live(&mut transcript, 80, "write NOTES.md", Duration::ZERO)
        .into_iter()
        .filter(|row| !row.is_empty())
        .collect();
    let mut expected = vec![" write NOTES.md".to_owned()];
    expected.extend((1..=10).map(|line| format!(" line {line}")));
    expected.push(" ... (15 more lines, 25 total, ctrl+o to expand)".into());
    assert_eq!(rows, expected);
    transcript.set_visibility(true, true);
    let rows: Vec<String> = shown_live(&mut transcript, 80, "write NOTES.md", Duration::ZERO)
        .into_iter()
        .filter(|row| !row.is_empty())
        .collect();
    assert_eq!(rows.len(), 26, "{rows:#?}");
    assert_eq!(rows.last().map(String::as_str), Some(" line 25"));
}

/// Each row's text, and the text and target of each link on it, for the rows with links.
fn linked_rows(transcript: &mut Transcript, width: u16) -> Vec<(String, Vec<(String, String)>)> {
    let rows: Vec<String> = transcript
        .rows(width)
        .iter()
        .map(ToString::to_string)
        .collect();
    let sources = transcript.row_sources().to_vec();
    rows.iter()
        .zip(&sources)
        .filter_map(|(row, source)| {
            let links = source.links.as_ref()?;
            let mut cells = Vec::new();
            for grapheme in row.graphemes(true) {
                cells.push(grapheme.to_owned());
                cells.extend((1..grapheme.width()).map(|_| String::new()));
            }
            let links = links
                .iter()
                .map(|link| {
                    let end = usize::from(link.end).min(cells.len());
                    (
                        cells[usize::from(link.start)..end].concat(),
                        link.target.to_string(),
                    )
                })
                .collect();
            Some((row.trim_end().to_owned(), links))
        })
        .collect()
}

fn file_tools() -> Chat {
    let mut chat = Chat::default();
    chat.user("Look around.")
        .assistant(vec![call(
            "r1",
            "read",
            serde_json::json!({"path": "src/main.rs", "offset": 3, "limit": 10}),
        )])
        .result("r1", "fn main() {}", false)
        .assistant(vec![
            said("Listing."),
            call("l1", "ls", serde_json::json!({})),
        ])
        .result("l1", "src", false)
        .assistant(vec![
            said("Editing."),
            call(
                "e1",
                "edit",
                serde_json::json!({"path": "~/notes.md", "edits": []}),
            ),
        ])
        .result("e1", "Replaced 1 block(s) in ~/notes.md.", false)
        .assistant(vec![said("Running."), bash("b1", "ls src/main.rs")])
        .result("b1", "src/main.rs", false);
    chat
}

fn link(text: &str, target: &str) -> (String, String) {
    (text.to_owned(), target.to_owned())
}

#[test]
fn file_tool_paths_link_to_their_files_where_the_terminal_shows_links() {
    let rows = |expand: bool, width: u16, hyperlinks: bool| {
        let mut transcript = file_tools().transcript(Appearance {
            expand_tool_output: expand,
            ..Appearance::default()
        });
        transcript.set_links(hyperlinks, Some("/work"), Some("/home/me"));
        linked_rows(&mut transcript, width)
    };
    let read = link("src/main.rs", "file:///work/src/main.rs");
    let listed = link(".", "file:///work");
    let edited = link("~/notes.md", "file:///home/me/notes.md");
    // The row of a call links the path it names, but not a read's range; a command names no
    // file.
    assert_eq!(
        rows(false, 80, true),
        [
            (" Read src/main.rs:3-12".to_owned(), vec![read.clone()]),
            (" Listed .".to_owned(), vec![listed.clone()]),
            (" [+] Edited ~/notes.md".to_owned(), vec![edited.clone()]),
        ]
    );
    // So does the title of its box.
    assert_eq!(
        rows(true, 80, true),
        [
            (" read src/main.rs:3-12".to_owned(), vec![read]),
            (" ls .".to_owned(), vec![listed.clone()]),
            (" [-] edit ~/notes.md".to_owned(), vec![edited]),
        ]
    );
    // A cut path links what is left of it, without the `…`, also when it is cut together with
    // its verb.
    assert_eq!(
        rows(false, 16, true),
        [
            (
                " Read src/main…".to_owned(),
                vec![link("src/main", "file:///work/src/main.rs")]
            ),
            (" Listed .".to_owned(), vec![listed]),
            (
                " [+] Edited ~/…".to_owned(),
                vec![link("~/", "file:///home/me/notes.md")]
            ),
        ]
    );
    assert!(
        rows(false, 9, true)
            .iter()
            .all(|(row, _)| !row.contains("Edit"))
    );
    // Where the terminal shows no links, nothing links.
    assert_eq!(rows(false, 80, false), []);
    assert_eq!(rows(true, 80, false), []);
}

#[test]
fn a_path_longer_than_its_detail_links_whole() {
    let path = format!("src/{}.rs", "long".repeat(60));
    let mut chat = Chat::default();
    chat.user("Read it.")
        .assistant(vec![read("r1", &path)])
        .result("r1", "fn main() {}", false);
    let mut transcript = chat.transcript(Appearance {
        expand_tool_output: true,
        ..Appearance::default()
    });
    transcript.set_links(true, Some("/work"), None);
    let rows = linked_rows(&mut transcript, 400);
    let target = format!("file:///work/{path}");
    // The title shows the path cut, and links to all of it.
    let (row, links) = &rows[0];
    assert!(row.starts_with(" read src/longlong"), "{row}");
    assert!(row.len() < path.len(), "{row}");
    assert_eq!(links.len(), 1);
    assert!(path.starts_with(&links[0].0));
    assert_eq!(links[0].1, target);
}

#[test]
fn a_running_call_links_its_path() {
    let mut chat = Chat::default();
    chat.user("Read it.").assistant(vec![call(
        "r1",
        "read",
        serde_json::json!({"file_path": "/etc/hosts"}),
    )]);
    chat.fact(ToolSummary {
        state: ToolState::Started,
        is_error: None,
        ..summary("r1", "read")
    });
    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_links(true, Some("/work"), None);
    transcript.set_live(true);
    transcript.rows(80);
    let since = |_: &str| None;
    let live = Live { elapsed: &since };
    let rows: Vec<String> = transcript
        .live_rows(80, &live)
        .iter()
        .map(ToString::to_string)
        .collect();
    let sources = transcript.live_row_sources();
    let row = rows
        .iter()
        .position(|row| row.contains("Reading /etc/hosts"))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    let links = sources[row].links.as_deref().unwrap();
    let start = rows[row].find("/etc/hosts").unwrap();
    assert_eq!(
        (usize::from(links[0].start), usize::from(links[0].end)),
        (start, start + "/etc/hosts".len())
    );
    assert_eq!(&*links[0].target, "file:///etc/hosts");
}

#[test]
fn saved_step_times_survive_reopening_and_clicks_without_extending_file_links() {
    let mut chat = Chat::default();
    chat.user("Fix it.").assistant(vec![
        thinking("Inspect the source.\n\nCheck the response."),
        call(
            "e",
            "edit",
            serde_json::json!({"path":"main.rs", "edits":[]}),
        ),
    ]);
    chat.nodes.last_mut().unwrap().step_ms = Some(152_600);
    chat.result("e", "Done", false);
    chat.nodes.last_mut().unwrap().step_ms = Some(4_500);

    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_links(true, Some("/work"), None);
    let closed = text(&mut transcript, 100);
    let at = closed
        .iter()
        .position(|line| line.contains("[+] Thinking (2m 32s)..."))
        .unwrap();
    assert_eq!(transcript.row_sources()[at], RowSource::SYNTHETIC);
    let file = link("main.rs", "file:///work/main.rs");
    assert_eq!(
        linked_rows(&mut transcript, 100),
        [(" [+] Edited main.rs (4s)".to_owned(), vec![file.clone()])]
    );
    click(&mut transcript, 100, "Edited main.rs");
    assert_eq!(
        linked_rows(&mut transcript, 100),
        [(" [-] edit main.rs · 4s".to_owned(), vec![file])]
    );
    click(&mut transcript, 100, "edit main.rs");
    click(&mut transcript, 100, "Thinking (");
    let opened = text(&mut transcript, 100);
    assert!(opened.iter().any(|row| row.contains("Inspect the source.")));
    assert_eq!(
        opened.iter().filter(|row| row.contains("2m 32s")).count(),
        1
    );
    click(&mut transcript, 100, "Thinking (");
    assert_eq!(text(&mut transcript, 100), closed);
}

#[test]
fn a_long_command_keeps_one_time_through_clicks_and_resizing() {
    let command =
        "cargo test --workspace --all-targets --all-features --no-fail-fast --message-format short";
    let mut chat = Chat::default();
    chat.user("Test.")
        .assistant(vec![bash("b", command)])
        .result("b", "first\n2\n3\n4\n5\nlast", false)
        .fact(ToolSummary {
            wall_ms: Some(3100),
            ..summary("b", "bash")
        });
    chat.nodes.last_mut().unwrap().step_ms = Some(4_000);
    let mut transcript = chat.transcript(Appearance::default());
    let closed = text(&mut transcript, 80);
    assert!(
        closed
            .iter()
            .any(|s| s.starts_with(" Ran cargo") && s.ends_with("(3.1s)"))
    );
    click(&mut transcript, 80, "Ran cargo");
    for expanded in [false, true] {
        let rows = text(&mut transcript, 80);
        let at = rows.iter().position(|s| s == " Took 3.1s").unwrap();
        assert_eq!(transcript.row_sources()[at], RowSource::SYNTHETIC);
        assert_eq!(rows.concat().matches("3.1s").count(), 1);
        assert!(!rows.concat().contains("4s"));
        assert_eq!(rows.iter().any(|s| s == " first"), expanded);
        let wide = text(&mut transcript, 120);
        assert!(wide.contains(&format!(" $ {command} · 3.1s")));
        assert_eq!(wide.concat().matches("3.1s").count(), 1);
        click(&mut transcript, 80, "Took 3.1s");
    }
    assert_eq!(text(&mut transcript, 80), closed);
    transcript.set_visibility(false, true);
    assert_eq!(
        text(&mut transcript, 80)
            .concat()
            .matches("Took 3.1s")
            .count(),
        1
    );
    transcript.set_visibility(false, false);
    assert_eq!(text(&mut transcript, 80), closed);
}

#[test]
fn a_box_time_keeps_file_links_intact_and_wraps_only_when_needed() {
    let path = "src/components/menu.rs";
    let mut chat = Chat::default();
    chat.assistant(vec![read("r", path)])
        .result("r", "hello", false);
    chat.nodes.last_mut().unwrap().step_ms = Some(152_000);
    let mut transcript = chat.transcript(Appearance::full());
    transcript.set_links(true, Some("/work"), None);
    let file = link(path, "file:///work/src/components/menu.rs");
    let title = format!(" read {path}");
    let timed = format!("{title} · 2m 32s");
    let fits = timed.width() as u16 + 1;
    assert_eq!(
        linked_rows(&mut transcript, fits),
        [(timed, vec![file.clone()])]
    );
    assert_eq!(
        linked_rows(&mut transcript, fits - 1),
        [(title, vec![file])]
    );
    assert!(
        text(&mut transcript, fits - 1)
            .iter()
            .any(|s| s == " Took 2m 32s")
    );
    assert!(text(&mut transcript, 8).iter().any(|s| s == " 2m 32s"));
    for width in 1..=8 {
        let rows = text(&mut transcript, width);
        assert!(rows.iter().all(|s| s.width() <= usize::from(width)));
        let timer: String = rows
            .iter()
            .zip(transcript.row_sources())
            .filter(|(_, source)| source.synthetic)
            .flat_map(|(s, _)| s.split_whitespace())
            .collect();
        assert_eq!(timer, "2m32s");
    }
}

#[test]
fn a_running_or_unmeasured_box_does_not_grow_a_timer_row() {
    let mut chat = Chat::default();
    chat.assistant(vec![bash("b", "cargo check --workspace")]);
    let mut live = chat.transcript(Appearance::full());
    live.set_live(true);
    let initial = with_live(&mut live, 24, Duration::ZERO);
    assert!(initial.iter().any(|s| s.contains("$ cargo")));
    assert_eq!(with_live(&mut live, 24, Duration::from_secs(152)), initial);
    chat.result("b", "failed", true);
    let mut failed = chat.transcript(Appearance::full());
    assert!(!text(&mut failed, 24).concat().contains("Took"));
    chat.nodes.last_mut().unwrap().step_ms = Some(35);
    let mut failed = chat.transcript(Appearance::full());
    assert!(text(&mut failed, 24).iter().any(|s| s == " Took <1s"));
    chat.fact(ToolSummary {
        uncertain: true,
        is_error: Some(true),
        ..summary("b", "bash")
    });
    let mut uncertain = chat.transcript(Appearance::default());
    assert!(!text(&mut uncertain, 24).concat().contains("Took"));
}

#[test]
fn a_group_exposes_each_time_separately_and_does_not_guess_a_total() {
    let mut chat = Chat::default();
    chat.user("Read two files.")
        .assistant(vec![read("a", "a.rs"), read("b", "b.rs")]);
    chat.result("a", "one", false);
    chat.nodes.last_mut().unwrap().step_ms = Some(3_000);
    chat.result("b", "two", false);
    chat.nodes.last_mut().unwrap().step_ms = Some(125_000);
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(shown(&mut transcript, 100, "Read 2"), [" [+] Read 2 files"]);
    click(&mut transcript, 100, "Read 2 files");
    let rows = shown(&mut transcript, 100, "Read 2");
    assert_eq!(
        rows,
        [" [-] Read 2 files", " read a.rs · 3s", " read b.rs · 2m 5s"]
    );
}

#[test]
fn a_folded_group_wakes_only_after_its_individual_times_are_shown() {
    let mut chat = Chat::default();
    chat.assistant(vec![read("a", "a.rs"), read("b", "b.rs")])
        .result("a", "one", false)
        .result("b", "two", false);
    chat.nodes[1].step_ms = Some(3000);
    chat.nodes[2].step_ms = Some(4000);
    chat.nodes[2].created_at = 10_001;
    let mut transcript = chat.transcript(Appearance::default());
    transcript.refresh_finish_labels(10_001, 0, 100);
    let folded = text(&mut transcript, 100);
    transcript.finish_viewport(0..folded.len());
    assert!(!folded.iter().any(|line| line.contains("finished")));
    assert!(!transcript.finish_labels_due(70_001));
    // A later draw can reuse both the rows and the same empty set of visible times.
    transcript.refresh_finish_labels(20_001, 0, 100);
    transcript.finish_viewport(0..folded.len());
    assert!(!transcript.finish_labels_due(70_001));

    click(&mut transcript, 100, "Read 2 files");
    transcript.refresh_finish_labels(60_001, 0, 100);
    let opened = text(&mut transcript, 100);
    let first = opened
        .iter()
        .position(|line| line.contains("3s, finished 1 minute ago"))
        .unwrap();
    transcript.finish_viewport(first..first + 1);
    assert!(!transcript.finish_labels_due(70_001));
    assert!(transcript.finish_labels_due(120_001));
    let second = opened
        .iter()
        .position(|line| line.contains("4s, finished just now"))
        .unwrap();
    transcript.finish_viewport(second..second + 1);
    assert!(!transcript.finish_labels_due(70_000));
    assert!(transcript.finish_labels_due(70_001));
}

#[test]
fn a_tool_time_on_its_own_row_wakes_when_the_title_is_above_the_viewport() {
    let mut chat = Chat::default();
    chat.assistant(vec![bash("a", "echo another line")])
        .result("a", "one", false);
    chat.nodes[1].step_ms = Some(1000);
    let mut transcript = chat.transcript(Appearance::full());
    transcript.refresh_finish_labels(1, 0, 32);
    let rows = text(&mut transcript, 32);
    let label = rows
        .iter()
        .position(|line| line.contains("Took 1s, finished just now"))
        .unwrap();
    transcript.finish_viewport(label..label + 1);
    assert!(transcript.finish_labels_due(60_001));
}

#[test]
fn an_unchanged_viewport_picks_up_a_new_deadline_after_assembly() {
    let mut chat = Chat::default();
    chat.assistant(vec![bash("a", "echo sample")])
        .result("a", "sample", false);
    chat.nodes[1].step_ms = Some(1000);
    chat.nodes[1].created_at = 20_001;
    let mut transcript = chat.transcript(Appearance::default());
    transcript.refresh_finish_labels(1, 0, 120);
    let rows = text(&mut transcript, 120);
    assert!(!rows.concat().contains("finished"));
    let shown = 0..rows.len();
    transcript.finish_viewport(shown.clone());
    assert!(!transcript.finish_labels_due(20_000));
    assert!(transcript.finish_labels_due(20_001));

    transcript.refresh_finish_labels(20_001, 0, 120);
    let fresh = text(&mut transcript, 120);
    assert!(fresh.concat().contains("finished just now"));
    transcript.finish_viewport(shown.clone());
    assert!(!transcript.finish_labels_due(80_000));
    assert!(transcript.finish_labels_due(80_001));

    // The deadline is no longer needed once the label shows a fixed date.
    transcript.refresh_finish_labels(8 * 86_400_000, 0, 120);
    transcript.rows(120);
    transcript.finish_viewport(shown);
    assert!(transcript.cache.timed.is_none());
    assert!(!transcript.finish_labels_due(9 * 86_400_000));
    assert!(transcript.finish_labels_due(20_001));
}

#[test]
fn a_label_kept_after_front_clipping_still_wakes_on_its_own_row() {
    let mut chat = Chat::default();
    chat.assistant(vec![bash("a", "echo sample")])
        .result("a", "sample", false);
    chat.nodes[1].step_ms = Some(1000);
    let mut transcript = chat.transcript(Appearance::default());
    transcript.add_error_before_history("x\n".repeat(MAX_ROWS));
    transcript.refresh_finish_labels(1, 0, 100);
    let rows = text(&mut transcript, 100);
    assert_eq!(rows.len(), MAX_ROWS);
    assert!(rows[0].contains(ROW_NOTICE));
    transcript.finish_viewport(0..2);
    assert!(!transcript.finish_labels_due(60_001));
    let label = rows
        .iter()
        .position(|s| s.contains("finished just now"))
        .unwrap();
    transcript.finish_viewport(label..label + 1);
    assert!(transcript.finish_labels_due(60_001));
    transcript.refresh_finish_labels(60_001, 0, 100);
    assert!(text(&mut transcript, 100)[label].contains("finished 1 minute ago"));
}

#[test]
fn inspecting_saved_text_keeps_a_shifted_time_current() {
    let mut chat = Chat::default();
    chat.assistant(vec![said(&"x".repeat(2 * MAX_ROWS))]);
    let mut transcript = chat.transcript(Appearance::default());
    transcript.rows(1);
    assert!(transcript.begin_saved(chat.nodes[0].id));
    transcript.finish_saved(Some("short\n".repeat(40)));
    chat.assistant(vec![bash("a", "echo sample")])
        .result("a", "sample", false);
    chat.nodes[2].step_ms = Some(1000);
    for node in &chat.nodes[1..] {
        transcript.append(node);
    }
    transcript.refresh_finish_labels(1, 0, 100);
    let rows = text(&mut transcript, 100);
    assert!(rows.concat().contains("Collapse saved text"));
    let label = rows
        .iter()
        .position(|s| s.contains("finished just now"))
        .unwrap();
    transcript.finish_viewport(label..label + 1);
    assert!(transcript.finish_labels_due(60_001));
    transcript.refresh_finish_labels(60_001, 0, 100);
    assert!(text(&mut transcript, 100)[label].contains("finished 1 minute ago"));
}

#[test]
fn a_single_recorded_time_is_never_repeated_on_subsequent_blocks() {
    let mut chat = Chat::default();
    chat.assistant(vec![thinking("A"), said("B"), thinking("C"), said("D")]);
    chat.nodes.last_mut().unwrap().step_ms = Some(3_725_000);
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(
        shown(&mut transcript, 60, "Thinking"),
        [" Thinking (1h 02m 05s)...", " A", " B", " C", " D",]
    );
}

#[test]
fn quick_completed_steps_show_a_duration_too() {
    let mut chat = Chat::default();
    chat.assistant(vec![thinking("A"), said("B")]);
    chat.nodes.last_mut().unwrap().step_ms = Some(35);
    let mut transcript = chat.transcript(Appearance::default());
    assert_eq!(
        shown(&mut transcript, 60, "Thinking"),
        [" Thinking (<1s)...", " A", " B"]
    );
    assert!(transcript.drawn().next().is_none());
    assert!(!transcript.click(1, 1, 60));
}

fn proposed_edit() -> serde_json::Value {
    serde_json::json!({"path": "src/table.py", "edits": [
        {"oldText": "row = old", "newText": "row = new"}
    ]})
}

#[test]
fn an_edit_waiting_behind_a_command_shows_a_proposal_only_in_its_live_box() {
    let mut chat = Chat::default();
    chat.user("Update the table.")
        .assistant(vec![bash("b", "make"), call("e", "edit", proposed_edit())]);
    let mut transcript = chat.transcript(Appearance::full());
    assert!(
        !text(&mut transcript, 80)
            .iter()
            .any(|s| s.contains("Proposed"))
    );
    transcript.set_live(true);
    for expanded in [false, true] {
        transcript.set_visibility(true, expanded);
        let rows = shown_live(&mut transcript, 80, "edit src/table.py", Duration::ZERO);
        let rows: Vec<_> = rows
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(
            rows,
            [
                " edit src/table.py",
                " Proposed edit",
                " - row = old",
                " + row = new"
            ]
        );
        assert!(transcript.edits().is_empty());
    }

    let mut transcript = chat.transcript(Appearance::default());
    transcript.set_live(true);
    let folded = with_live(&mut transcript, 80, Duration::ZERO);
    assert!(!folded.iter().any(|s| s.contains("row =")));
    let at = folded
        .iter()
        .position(|s| s.contains("Editing src/table.py"))
        .unwrap();
    assert!(transcript.click(at, 3, 80));
    let open = with_live(&mut transcript, 80, Duration::ZERO);
    let at = open.iter().position(|s| s.contains("+ row = new")).unwrap();
    assert!(transcript.click(at, 3, 80));
    assert_eq!(with_live(&mut transcript, 80, Duration::ZERO), folded);
}

#[test]
fn a_proposal_never_comes_from_streaming_or_replaces_an_error_or_saved_patch() {
    let mut chat = Chat::default();
    chat.user("Update.")
        .assistant(vec![call("e", "edit", proposed_edit())]);
    let mut transcript = chat.transcript(Appearance::full());
    let live = Live { elapsed: &|_| None };
    // Even a complete JSON object can still be part of a streaming reply.
    let (stream, _, _) =
        transcript.tool_preview_rows("edit", &proposed_edit().to_string(), 80, false, &live, "e");
    assert!(!stream.iter().any(|s| s.to_string().contains("row =")));
    transcript.set_live(true);
    assert!(
        with_live(&mut transcript, 80, Duration::ZERO)
            .iter()
            .any(|s| s.contains("Proposed"))
    );
    transcript.set_summaries(&HashMap::from([("e".into(), summary("e", "edit"))]));
    assert!(
        !with_live(&mut transcript, 80, Duration::ZERO)
            .iter()
            .any(|s| s.contains("Proposed"))
    );
    for failed in [true, false] {
        let mut finished = Chat::default();
        finished
            .user("Update.")
            .assistant(vec![call("e", "edit", proposed_edit())])
            .result("e", if failed { "oldText mismatch" } else { "ok" }, failed);
        transcript.replace(&finished.nodes);
        transcript.set_diffs(HashMap::from([(
            "e".into(),
            EditDiff::ready("@@ -1 +1 @@\n-before\n+saved\n"),
        )]));
        let rows = with_live(&mut transcript, 80, Duration::ZERO).join("\n");
        assert!(
            !rows.contains("Proposed") && !rows.contains("row ="),
            "{rows}"
        );
        assert_eq!(rows.contains("oldText mismatch"), failed);
        assert_eq!(rows.contains("+1 saved"), !failed);
    }
}

#[test]
fn source_colors_apply_only_to_successful_read_text_and_leave_the_title_link_alone() {
    let mut chat = Chat::default();
    chat.assistant(vec![
        read("a", "src/sample.toml"),
        read("b", "failure.toml"),
    ])
    .result("a", "[limits]\ncount = \x1b[31m42\x1b[0m\n", false)
    .result("b", "count = 12", true);
    let mut transcript = chat.transcript(Appearance {
        expand_tool_output: true,
        ..Appearance::full()
    });
    transcript.set_links(true, Some("/work"), None);
    for width in [80, 120] {
        assert_eq!(
            linked_rows(&mut transcript, width),
            [
                (
                    " read src/sample.toml".into(),
                    vec![link("src/sample.toml", "file:///work/src/sample.toml")]
                ),
                (
                    " read failure.toml".into(),
                    vec![link("failure.toml", "file:///work/failure.toml")]
                ),
            ]
        );
        let rows = transcript.rows(width);
        assert!(rows.iter().any(|line| line.to_string() == " count = 42"));
        let spans = || rows.iter().flat_map(|line| &line.spans);
        for (token, style) in [
            ("count", "syntaxVariable"),
            ("42", "syntaxNumber"),
            ("count = 12", "toolOutput"),
        ] {
            assert!(
                spans()
                    .any(|span| span.content == token && span.style == crate::palette::role(style)),
                "{token}: {rows:?}"
            );
        }
    }
}

#[test]
fn a_lone_resource_reference_keeps_the_tool_output_color() {
    let mut chat = Chat::default();
    chat.assistant(vec![read("a", "file.rs")]);
    let mut response = Message::text(Role::Tool, "");
    response.tool_call_id = Some("a".into());
    response.content = vec![ContentBlock::Resource {
        description: "fn example()".into(),
        source: quip_types::BlobRef {
            sha256: "ab".repeat(32),
            byte_length: 42,
            media_type: "text/plain".into(),
        },
    }];
    chat.push(NodePayload::Message(response));
    let mut transcript = chat.transcript(Appearance {
        expand_tool_output: true,
        ..Appearance::full()
    });
    assert!(
        transcript
            .rows(160)
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span
                .content
                .starts_with("[Resource: fn example(); text/plain, 42 bytes; blob ")
                && span.style == crate::palette::role("toolOutput"))
    );
}

#[test]
fn code_colors_run_on_sanitized_file_text_only() {
    let _palette = crate::palette::TestPalette::Dark.install();
    let mut chat = Chat::default();
    chat.assistant(vec![
        read("a", "main.rs"),
        read("b", "bad.rs"),
        call(
            "c",
            "mcp__other__read",
            serde_json::json!({"path":"other.rs"}),
        ),
    ])
    .result(
        "a",
        "\tle\x1b[31mt x = \x1b]8;;https://example.invalid\x078\x1b]8;;\x07;",
        false,
    )
    .result("b", "let y = 2;", true)
    .result("c", "let z = 3;", false)
    .assistant(vec![call(
        "w",
        "write",
        serde_json::json!({
            "path":"work.py", "content":"return \"界\""
        }),
    )]);
    let mut transcript = chat.transcript(Appearance {
        expand_tool_output: true,
        ..Appearance::full()
    });
    transcript.set_links(true, Some("/work"), None);
    transcript.set_live(true);
    assert_eq!(linked_rows(&mut transcript, 80).len(), 2);
    let rows = transcript.rows(80);
    assert!(rows.iter().any(|row| row.to_string() == "     let x = 8;"));
    let spans = || rows.iter().flat_map(|row| &row.spans);
    for (text, style) in [
        ("let", "syntaxKeyword"),
        ("8", "syntaxNumber"),
        ("let y = 2;", "toolOutput"),
        ("let z = 3;", "toolOutput"),
    ] {
        assert!(
            spans().any(|span| span.content == text && span.style == crate::palette::role(style)),
            "{text}: {rows:?}"
        );
    }
    let live = Live { elapsed: &|_| None };
    let pending = transcript.live_rows(80, &live);
    assert!(
        pending
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.content == "\"界\""
                && span.style == crate::palette::role("syntaxString"))
    );
}

#[test]
fn source_colors_keep_the_live_write_hint_and_expand_the_original_text() {
    let content = (1..=13)
        .map(|n| format!("# Title {n}\n"))
        .collect::<String>();
    let mut chat = Chat::default();
    chat.assistant(vec![call(
        "w",
        "write",
        serde_json::json!({
            "file_path": "notes.md", "content": format!("{content}\n\n")
        }),
    )]);
    let mut transcript = chat.transcript(Appearance::full());
    transcript.set_live(true);
    let live = Live { elapsed: &|_| None };
    for expanded in [false, true] {
        transcript.set_visibility(true, expanded);
        transcript.rows(80);
        let rows = transcript.live_rows(80, &live);
        let headings = rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| {
                span.style == crate::palette::role("syntaxType")
                    && span.content.starts_with("# Title ")
            })
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>();
        let shown = if expanded { 13 } else { 10 };
        assert_eq!(headings, content.lines().take(shown).collect::<Vec<_>>());
        assert_eq!(
            rows.iter()
                .any(|row| row.to_string() == " ... (3 more lines, 13 total, ctrl+o to expand)"),
            !expanded
        );
    }
}
