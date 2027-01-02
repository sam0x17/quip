//! Copies of rendered transcripts: soft wraps join, decoration stays out.

use super::*;
use crate::transcript::{EditDiff, Transcript};
use quip_types::*;
use std::collections::HashMap;

fn node(payload: NodePayload) -> ConversationNode {
    ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        session_id: SessionId::new(),
        branch_id: BranchId::new(),
        parent: None,
        payload,
        created_at: 1,
    }
}

fn text(role: Role, text: &str) -> ConversationNode {
    node(NodePayload::Message(Message::text(role, text)))
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ConversationNode {
    let mut message = Message::text(Role::Assistant, "");
    message.content = vec![ContentBlock::tool_call(id, name, arguments)];
    node(NodePayload::Message(message))
}

fn result(id: &str, output: &str) -> ConversationNode {
    let mut message = Message::text(Role::Tool, output);
    message.tool_call_id = Some(id.into());
    node(NodePayload::Message(message))
}

/// A transcript of `nodes` drawn `width` columns wide, with its sources.
struct Drawn {
    lines: Vec<Line<'static>>,
    sources: Vec<RowSource>,
    width: usize,
}

impl Drawn {
    fn new(nodes: &[ConversationNode], width: u16) -> Self {
        Self::with(nodes, width, |_| {})
    }

    fn with(nodes: &[ConversationNode], width: u16, set: impl FnOnce(&mut Transcript)) -> Self {
        let mut transcript = Transcript::new();
        transcript.replace(nodes);
        set(&mut transcript);
        let lines = transcript.rows(width).to_vec();
        Self {
            lines,
            sources: transcript.row_sources().to_vec(),
            width: usize::from(width),
        }
    }

    fn rows(&self) -> Rows<'_> {
        Rows::sourced(&self.lines, &self.sources, self.width)
    }

    /// The rows as the screen shows them, without their trailing spaces.
    fn screen(&self) -> Vec<String> {
        let rows = self.rows();
        (0..self.lines.len())
            .map(|row| rows.text(row).trim_end().to_owned())
            .collect()
    }

    /// The cell where `needle` starts on screen.
    fn find(&self, needle: &str) -> DocPoint {
        let screen = self.screen();
        let row = screen
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} is not drawn in {screen:#?}"));
        let byte = screen[row].find(needle).unwrap();
        DocPoint::at(row, columns(&screen[row][..byte]))
    }

    /// The cell of the last character of `needle`.
    fn find_end(&self, needle: &str) -> DocPoint {
        let start = self.find(needle);
        DocPoint::at(start.row, start.col + columns(needle) - 1)
    }

    /// What a drag from `from` to `to` copies.
    fn copy(&self, from: DocPoint, to: DocPoint) -> String {
        let rows = self.rows();
        let mut selection = Selection::default();
        selection.press(from, &rows, Instant::now());
        assert!(selection.drag(to, &rows));
        selection.release(to, &rows);
        selection.text(&rows).unwrap_or_default()
    }

    /// Include the alignment rule even for a header with no body.
    fn copy_table(&self) -> String {
        let first = self.sources.iter().position(|s| s.cells.is_some()).unwrap();
        let last = self
            .sources
            .iter()
            .rposition(|s| s.cells.is_some())
            .unwrap();
        let rule = self.find("━").row;
        assert!(rule > first);
        self.copy(
            DocPoint::at(first, 0),
            DocPoint::at(last.max(rule), self.width - 1),
        )
    }

    /// What a drag over every row copies.
    fn copy_all(&self) -> String {
        let last = self.lines.len() - 1;
        self.copy(DocPoint::at(0, 0), DocPoint::at(last, self.width - 1))
    }
}

#[test]
fn a_wrapped_paragraph_copies_as_one_line_with_its_spaces() {
    let paragraph =
        "The quick brown fox jumps over the lazy dog,  twice over, and then  once more.";
    let drawn = Drawn::new(&[text(Role::Assistant, paragraph)], 24);
    // It takes several rows on screen.
    assert!(drawn.screen().iter().filter(|row| !row.is_empty()).count() > 3);
    assert_eq!(drawn.copy_all(), paragraph);
    // A drag from the middle of one row to the middle of a later one joins them too.
    let copied = drawn.copy(drawn.find("brown"), drawn.find_end("lazy"));
    assert_eq!(copied, "brown fox jumps over the lazy");
}

#[test]
fn messages_copy_without_their_padding_and_one_newline_apart() {
    let drawn = Drawn::new(
        &[
            text(Role::User, "First prompt"),
            text(Role::Assistant, "First answer\n\nSecond paragraph"),
            text(Role::User, "Next prompt"),
        ],
        40,
    );
    assert_eq!(
        drawn.copy_all(),
        "First prompt\nFirst answer\n\nSecond paragraph\nNext prompt"
    );
}

#[test]
fn lists_keep_their_markers_and_join_their_wrapped_items() {
    let source = "Steps:\n\n- first item that is long enough to wrap\n- second\n  1. nested one\n\n> a quoted line that also wraps around";
    let drawn = Drawn::new(&[text(Role::Assistant, source)], 26);
    assert_eq!(
        drawn.copy_all(),
        "Steps:\n\n- first item that is long enough to wrap\n- second\n  1. nested one\n\n> a quoted line that also wraps around"
    );
}

#[test]
fn code_blocks_keep_their_original_fences_and_indentation() {
    let source = "Run this:\n\n```rust\nfn main() {\n    let  x = 1;\n}\n```\n\nDone.";
    let drawn = Drawn::new(&[text(Role::Assistant, source)], 40);
    assert!(drawn.screen().iter().any(|row| row.contains("```rust")));
    assert_eq!(drawn.copy_all(), source);
    // A selection inside the code copies only the code.
    let copied = drawn.copy(drawn.find("    let"), drawn.find_end("1;"));
    assert_eq!(copied, "    let  x = 1;");
}

#[test]
fn tool_boxes_copy_their_title_and_output_without_the_box() {
    let output = "line one\n  indented line two\n\nafter a blank";
    let drawn = Drawn::new(
        &[
            call(
                "call-1",
                "bash",
                serde_json::json!({"command": "printf hi"}),
            ),
            result("call-1", output),
            text(Role::Assistant, "Done."),
        ],
        40,
    );
    let copied = drawn.copy_all();
    assert_eq!(copied, format!("$ printf hi\n{output}\nDone."));
}

#[test]
fn a_command_copies_without_its_timer_on_either_side_of_a_resize() {
    let command = "echo Hello from 東京";
    let mut answer = result("b", "done");
    answer.step_ms = Some(152_000);
    let nodes = [
        call("b", "bash", serde_json::json!({"command": command})),
        answer,
    ];
    for (width, label) in [(80, " · 2m 32s"), (18, "Took 2m 32s"), (6, "2m")] {
        let drawn = Drawn::new(&nodes, width);
        assert!(drawn.screen().iter().any(|row| row.contains(label)));
        assert_eq!(drawn.copy_all(), format!("$ {command}\ndone"));
    }
}

#[test]
fn diffs_keep_their_sign_column_and_drop_line_numbers() {
    let patch = "@@ -1,3 +1,3 @@\n context line\n-old  value\n+new  value\n";
    let drawn = Drawn::with(
        &[
            call(
                "edit-1",
                "edit",
                serde_json::json!({"path": "src/a.rs", "old_string": "old", "new_string": "new"}),
            ),
            result("edit-1", "Edited src/a.rs"),
        ],
        60,
        |transcript| {
            transcript.set_diffs(HashMap::from([(
                "edit-1".to_owned(),
                EditDiff::ready(patch),
            )]));
        },
    );
    // The line numbers are drawn.
    assert!(
        drawn
            .screen()
            .iter()
            .any(|row| row.contains("-2 old  value")),
        "{:#?}",
        drawn.screen()
    );
    let copied = drawn.copy(drawn.find(" 1 context"), drawn.find_end("new  value"));
    assert_eq!(copied, " context line\n-old  value\n+new  value");
}

#[test]
fn wide_characters_start_and_end_a_copy_whole() {
    let paragraph = "前の文字と漢字のあとの文字が長く続いて折り返す行です";
    let drawn = Drawn::new(&[text(Role::Assistant, paragraph)], 20);
    assert_eq!(drawn.copy_all(), paragraph);
    // The second cell of 漢 starts at 漢, and the first cell of あ ends after it.
    let start = drawn.find("漢");
    let end = drawn.find("あ");
    let copied = drawn.copy(
        DocPoint::at(start.row, start.col + 1),
        DocPoint::at(end.row, end.col),
    );
    assert_eq!(copied, "漢字のあ");
}

#[test]
fn a_triple_click_selects_the_whole_wrapped_line() {
    let paragraph = "alpha beta gamma delta epsilon zeta eta theta iota kappa";
    let drawn = Drawn::new(
        &[
            text(Role::Assistant, "Intro"),
            text(Role::Assistant, paragraph),
        ],
        20,
    );
    let rows = drawn.rows();
    let at = drawn.find("epsilon");
    let mut selection = Selection::default();
    let now = Instant::now();
    for press in 0..3 {
        selection.press(at, &rows, now + Duration::from_millis(50 * press));
        selection.release(at, &rows);
    }
    assert_eq!(selection.text(&rows).as_deref(), Some(paragraph));
}

#[test]
fn rows_without_sources_copy_as_drawn() {
    let document = vec![Line::raw("  ⏺ a row  "), Line::raw("next")];
    let rows = Rows::new(&document, 20);
    let mut selection = Selection::default();
    selection.press(DocPoint::at(0, 0), &rows, Instant::now());
    selection.drag(DocPoint::at(1, 10), &rows);
    assert_eq!(selection.text(&rows).as_deref(), Some("  ⏺ a row\nnext"));
}

/// A diff of `patch` drawn in an edit's box `width` columns wide.
fn diff(patch: &str, width: u16) -> Drawn {
    Drawn::with(
        &[
            call(
                "edit-1",
                "edit",
                serde_json::json!({"path": "src/a.rs", "old_string": "old", "new_string": "new"}),
            ),
            result("edit-1", "Edited src/a.rs"),
        ],
        width,
        |transcript| {
            transcript.set_diffs(HashMap::from([(
                "edit-1".to_owned(),
                EditDiff::ready(patch),
            )]));
        },
    )
}

#[test]
fn code_lines_wider_than_their_row_copy_every_character_at_any_width() {
    let lines = [
        r#"{"key":"value","another_key":"another_value","list":[1,2,3]}"#,
        "    averyverylongidentifier_that_exceeds_the_width = 1;",
        "\tindented_by_tab();",
        "        let deeply_indented = some_function(argument);",
        "  short",
    ];
    for width in [20, 30, 50, 80] {
        for line in lines {
            let source = format!("```\n{line}\n```");
            let drawn = Drawn::new(&[text(Role::Assistant, &source)], width);
            // Tab expansion is only for the display.
            assert_eq!(
                drawn.copy_all(),
                source,
                "{width} columns: {:#?}",
                drawn.screen()
            );
        }
    }
}

#[test]
fn tables_copy_their_markdown_without_terminal_borders_or_padding() {
    let source = "| name | value |\n| --- | --- |\n| alpha | one two three four |\n| beta | 2 |";
    for width in [60, 24] {
        let drawn = Drawn::new(&[text(Role::Assistant, source)], width);
        assert!(drawn.screen().iter().any(|row| row.contains('━')));
        assert!(drawn.screen().iter().all(|row| !row.contains(['│', '|'])));
        assert_eq!(
            drawn.copy_all(),
            source,
            "{width} columns: {:#?}",
            drawn.screen()
        );
    }
    // A drag inside one cell copies its text alone.
    let drawn = Drawn::new(&[text(Role::Assistant, source)], 60);
    assert_eq!(
        drawn.copy(drawn.find("one"), drawn.find_end("three")),
        "one two three"
    );
}

#[test]
fn quotes_and_nested_lists_copy_as_their_source_spells_them() {
    let source = "Intro\n\n> a\n>\n> b\n>\n> > nested\n\n- top\n  - inner\n    - deepest";
    let drawn = Drawn::new(&[text(Role::Assistant, source)], 40);
    assert_eq!(drawn.copy_all(), source);
    // Selecting whole quoted lines retains their original markers.
    assert_eq!(
        drawn.copy(drawn.find("a"), drawn.find_end("nested")),
        "> a\n>\n> b\n>\n> > nested"
    );
    assert_eq!(
        drawn.copy(drawn.find("nested"), drawn.find_end("nested")),
        "> > nested"
    );
    // Selecting whole nested items retains their indentation.
    assert_eq!(
        drawn.copy(drawn.find("- inner"), drawn.find_end("deepest")),
        "  - inner\n    - deepest"
    );
}

#[test]
fn hints_and_labels_of_collapsed_items_are_not_copied() {
    let output: Vec<String> = (1..=30).map(|n| format!("output line {n}")).collect();
    let drawn = Drawn::new(
        &[
            call("call-1", "bash", serde_json::json!({"command": "seq"})),
            result("call-1", &output.join("\n")),
            text(Role::Assistant, "Done."),
        ],
        60,
    );
    assert!(
        drawn
            .screen()
            .iter()
            .any(|row| row.contains("ctrl+o to expand")),
        "{:#?}",
        drawn.screen()
    );
    let copied = drawn.copy_all();
    assert!(!copied.contains("ctrl+o"), "{copied}");
    assert!(copied.starts_with("$ seq\n"), "{copied}");
    assert!(copied.ends_with("output line 30\nDone."), "{copied}");

    // A closed thinking block's label.
    let mut message = Message::text(Role::Assistant, "final text");
    message.content.insert(
        0,
        ContentBlock::thinking("An expanded note.\n\nOne more check.\n\nThen finish."),
    );
    let drawn = Drawn::with(&[node(NodePayload::Message(message))], 60, |transcript| {
        transcript.set_visibility(false, false)
    });
    assert!(
        drawn
            .screen()
            .iter()
            .any(|row| row.contains("[+] Thinking..."))
    );
    assert_eq!(drawn.copy_all(), "final text");
}

#[test]
fn diffs_leave_out_skipped_lines_and_never_add_a_space_after_the_sign() {
    let patch = "@@ -1,2 +1,2 @@\n a\n-b\n+c\n@@ -20,2 +20,2 @@\n x\n-y\n+z\n";
    let drawn = diff(patch, 60);
    assert!(
        drawn.screen().iter().any(|row| row.trim() == "..."),
        "{:#?}",
        drawn.screen()
    );
    let first = DocPoint::at(drawn.find("1 a").row, 0);
    let copied = drawn.copy(first, drawn.find_end("z"));
    assert_eq!(copied, " a\n-b\n+c\n x\n-y\n+z");
    // A line whose first word does not fit beside its number wraps at the number's space.
    let line = "averyverylongtoken_that_does_not_fit rest";
    let patch = format!("@@ -1,1 +1,1 @@\n-{line}\n+short\n");
    for width in [20, 30, 60] {
        let drawn = diff(&patch, width);
        let copied = drawn.copy(drawn.find("-1"), drawn.find_end("short"));
        assert_eq!(
            copied,
            format!("-{line}\n+short"),
            "{width} columns: {:#?}",
            drawn.screen()
        );
    }
}

#[test]
fn a_drag_that_starts_right_of_a_wrapped_row_adds_no_space() {
    let paragraph = "one two three four five six";
    let drawn = Drawn::new(&[text(Role::Assistant, paragraph)], 16);
    let three = drawn.find_end("three");
    let copied = drawn.copy(
        DocPoint::at(three.row, three.col + 2),
        drawn.find_end("six"),
    );
    assert_eq!(copied, "four five six", "{:#?}", drawn.screen());
}

#[test]
fn a_double_click_selects_a_word_that_a_wrap_split_whole() {
    let path = "/Users/someone/workspace/project/src/deeply/nested/file.rs";
    let drawn = Drawn::new(
        &[
            call("call-1", "bash", serde_json::json!({"command": "pwd"})),
            result("call-1", path),
        ],
        30,
    );
    // The path takes several rows.
    assert!(
        drawn
            .screen()
            .iter()
            .filter(|row| row.contains('/'))
            .count()
            > 1
    );
    let rows = drawn.rows();
    // On its first, middle and last rows.
    let nested = drawn.find("nested");
    for at in [
        drawn.find("/Users"),
        nested,
        DocPoint::at(nested.row + 1, 1),
    ] {
        let mut selection = Selection::default();
        let now = Instant::now();
        for press in 0..2 {
            selection.press(at, &rows, now + Duration::from_millis(50 * press));
            selection.release(at, &rows);
        }
        assert_eq!(selection.text(&rows).as_deref(), Some(path));
    }
}

#[test]
fn a_running_shell_card_copies_its_command_and_output_alone() {
    let record = UserShellRecord {
        request: UserShellRequest {
            id: CommandId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            command: "make check".into(),
            exclude_from_context: false,
        },
        status: UserShellStatus::Running,
        output: "first output\n  second output".into(),
        truncated: false,
        artifact: None,
        output_offset: 0,
        printed_bytes: None,
        output_raw_end: None,
    };
    let (lines, sources) = Transcript::new().shell_preview_sourced(&record, '⠙', 40);
    let drawn = Drawn {
        lines,
        sources,
        width: 40,
    };
    assert!(drawn.screen().iter().any(|row| row.contains("Running...")));
    assert_eq!(
        drawn.copy_all(),
        "$ make check\nfirst output\n  second output"
    );
}

#[test]
fn raw_markdown_matches_sent_text_across_wrapping_tables_and_code() {
    let source = "# Result\n\n\nA **bold** _word_ and [site](https://example.org).  \nNext line.\n\n| Key | Value |\n| :-- | --: |\n| a\\|b | `a+b` and **long enough to wrap** |\n\n~~~~rust\n\tfn f() {  }  \n~~~~";
    for role in [Role::User, Role::Assistant] {
        for width in [20, 40, 90] {
            for links in [true, false] {
                let drawn = Drawn::with(&[text(role, source)], width, |t| {
                    t.set_links(links, None, None)
                });
                assert_eq!(
                    drawn.copy_all(),
                    source,
                    "{role:?} at {width}, links={links}"
                );
            }
        }
    }
}

#[test]
fn raw_markdown_partial_selections_keep_complete_spans_and_graphemes() {
    let source = "Before **bold** and [東京 site](https://example.org) after.";
    let drawn = Drawn::with(&[text(Role::User, source)], 50, |t| {
        t.set_links(true, None, None)
    });
    assert_eq!(
        drawn.copy(drawn.find("bold"), drawn.find_end("site")),
        "**bold** and [東京 site](https://example.org)"
    );
    assert_eq!(drawn.copy(drawn.find("old"), drawn.find_end("old")), "old");
    let city = drawn.find("東京");
    assert_eq!(
        drawn.copy(DocPoint::at(city.row, city.col + 1), drawn.find("京")),
        "東京"
    );
}

#[test]
fn raw_markdown_omits_hidden_comments_controls_and_unrendered_tail() {
    let source = "First **visible**\n\n<!-- not for the clipboard -->\n\n\x1b]0;hidden\x07Last text\n\n[unused]: https://hidden.example";
    let drawn = Drawn::new(&[text(Role::Assistant, source)], 80);
    let copied = drawn.copy_all();
    assert!(
        copied.contains("First **visible**") && copied.contains("Last text"),
        "{copied:?}"
    );
    assert!(
        !copied.contains("hidden") && !copied.contains("clipboard"),
        "{copied:?}"
    );
    assert!(!copied.contains('\x1b'));
}

#[test]
fn raw_markdown_selection_is_dropped_when_the_link_destination_changes() {
    let make = |url| {
        Drawn::with(
            &[text(Role::Assistant, &format!("[label]({url})"))],
            40,
            |t| t.set_links(true, None, None),
        )
    };
    let before = make("https://one.example");
    let after = make("https://two.example");
    let mut selection = Selection::default();
    let from = before.find("label");
    let to = before.find_end("label");
    selection.press(from, &before.rows(), Instant::now());
    selection.drag(to, &before.rows());
    selection.release(to, &before.rows());
    selection.hold(&before.rows());
    selection.follow(&after.rows());
    assert!(selection.bounds().is_none());
}

#[test]
fn raw_markdown_partial_cells_and_normalized_links_stay_inside_the_selection() {
    let table = "| name | value |\n| -- | -- |\n| **alpha** | one two three four |";
    let drawn = Drawn::new(&[text(Role::Assistant, table)], 60);
    assert_eq!(
        drawn.copy(drawn.find("alpha"), drawn.find_end("alpha")),
        "**alpha**"
    );
    assert_eq!(
        drawn.copy(drawn.find("lpha"), drawn.find_end("lpha")),
        "lpha"
    );
    let link = "Read [docs](https://example.org) next.";
    let drawn = Drawn::with(&[text(Role::User, link)], 50, |t| {
        t.set_links(false, None, None)
    });
    assert_eq!(drawn.copy_all(), link);
    assert_eq!(
        drawn.copy(drawn.find("example"), drawn.find_end("next")),
        "example.org) next"
    );
    assert_eq!(
        drawn.copy(drawn.find("docs"), drawn.find_end("docs")),
        "docs"
    );
    let link = "one www.example.org afterwords";
    let drawn = Drawn::with(&[text(Role::User, link)], 25, |t| {
        t.set_links(false, None, None)
    });
    assert_eq!(drawn.copy_all(), link);
    assert_eq!(
        drawn.copy(drawn.find("one"), drawn.find_end("example")),
        "one www.example"
    );
}

#[test]
fn raw_markdown_preserves_real_fences_and_omits_unfinished_synthetic_closers() {
    for (source, expected) in [
        ("~~~sh\n~~~", "~~~sh\n~~~"),
        ("```rust\n  let x = 42;", "```rust\n  let x = 42;"),
        ("```\nhello\n``", "```\nhello"),
        ("\n\n**title**  \n\n", "\n\n**title**  \n\n"),
    ] {
        let drawn = Drawn::new(&[text(Role::Assistant, source)], 64);
        assert_eq!(drawn.copy_all(), expected);
    }
}

#[test]
fn markdown_preserves_image_targets_tasks_and_nested_emphasis() {
    let source = "## **Heading**\n\n- [x] Done\n- [ ] **Read _more_**\n\n![report](charts/today.png \"Chart\")";
    for role in [Role::Assistant, Role::User] {
        let drawn = Drawn::new(&[text(role, source)], 50);
        assert_eq!(drawn.copy_all(), source);
    }
}

#[test]
fn raw_markdown_keeps_wrapped_fences_and_html_around_hidden_comments() {
    for width in [10, 12, 24, 75] {
        for role in [Role::User, Role::Assistant] {
            let fence = "~~~~typescript\nx\n~~~~";
            assert_eq!(Drawn::new(&[text(role, fence)], width).copy_all(), fence);
            let html = "<div>before<!-- hidden -->after</div>\n\n**done**";
            assert_eq!(
                Drawn::new(&[text(role, html)], width).copy_all(),
                "<div>beforeafter</div>\n\n**done**"
            );
        }
    }
}

#[test]
fn raw_markdown_normalized_destinations_require_a_selected_suffix() {
    for destination in [
        "<https://example.org>",
        "  https://example.org  ",
        r"https://example.org/\(test\)",
        "https://example.org/a&amp;b",
    ] {
        let source = format!("Read [docs]({destination}) next.");
        let drawn = Drawn::with(&[text(Role::User, &source)], 72, |t| {
            t.set_links(false, None, None)
        });
        assert_eq!(drawn.copy_all(), source);
        assert_eq!(
            drawn.copy(drawn.find("docs"), drawn.find_end("docs")),
            "docs"
        );
    }
}

#[test]
fn raw_markdown_partial_link_targets_keep_entities_across_wraps() {
    let source = "Read [docs](https://example.org/a&amp;b) next.";
    for width in [20, 72] {
        let drawn = Drawn::with(&[text(Role::User, source)], width, |t| {
            t.set_links(false, None, None)
        });
        assert_eq!(drawn.copy_all(), source);
        assert_eq!(
            drawn.copy(drawn.find("example"), drawn.find_end("next")),
            "example.org/a&amp;b) next"
        );
        assert_eq!(
            drawn.copy(drawn.find("a&b"), drawn.find_end("a&b")),
            "a&amp;b"
        );
    }
}

#[test]
fn raw_markdown_partial_inline_code_keeps_spaces_at_a_wrap() {
    let source = "`alpha beta  gamma delta`";
    for role in [Role::User, Role::Assistant] {
        let drawn = Drawn::new(&[text(role, source)], 16);
        let start = drawn.find("beta");
        let end = drawn.find_end("gamma");
        assert!(start.row < end.row);
        assert_eq!(drawn.copy(start, end), "beta  gamma");
        assert_eq!(drawn.copy_all(), source);
    }
}

#[test]
fn raw_markdown_header_only_table_keeps_its_separator_before_prose() {
    let header = "| Key | Count |";
    let table = format!("{header}\n| :--- | ---: |");
    let source = format!("{table}\n\nDone.");
    for role in [Role::User, Role::Assistant] {
        let drawn = Drawn::new(&[text(role, &source)], 48);
        assert_eq!(drawn.copy_table(), table);
        assert_eq!(
            drawn.copy(drawn.find("Key"), drawn.find_end("Count")),
            header
        );
        assert_eq!(drawn.copy_all(), source);
    }
}

#[test]
fn raw_markdown_distinguishes_literal_and_display_replacement_characters() {
    let table = "| Name | N |\n| --- | ---: |\n| x | 2 |";
    let source = format!("**before** �<!-- hidden -->\n\n{table}");
    let drawn = Drawn::new(&[text(Role::User, &source)], 48);
    assert_eq!(drawn.copy_all(), format!("**before** �\n\n{table}"));
    assert_eq!(drawn.copy_table(), table);

    // Only the screen substitutes the grapheme. Hidden comments stay
    // out of both copies, even next to the placeholder.
    let narrow = Drawn::new(&[text(Role::User, "**界**<!-- hidden -->x")], 1);
    assert!(narrow.screen().join("").contains('�'));
    assert_eq!(narrow.copy_all(), "**界**x");
}

#[test]
fn raw_markdown_four_backticks_keep_the_nested_closing_fence() {
    let transcript = Transcript::new();
    for ending in ["", "\n"] {
        let source = format!("````markdown\n```rust\nfn main() {{}}\n```\n````{ending}");
        for role in [Role::User, Role::Assistant] {
            let drawn = Drawn::new(&[text(role, &source)], 64);
            assert_eq!(drawn.copy_all(), source);
        }
        let (lines, sources, clipped) =
            transcript.assistant_preview_rows(&source, "", false, None, 64);
        assert!(!clipped);
        let preview = Drawn {
            lines,
            sources,
            width: 64,
        };
        assert_eq!(preview.copy_all(), source);
    }
}

#[test]
fn raw_markdown_keeps_empty_rows_at_the_end_of_a_table() {
    for suffix in ["| | |", "| x | y |\n|  |    |"] {
        let table = format!("| A | B |\n|---|---|\n{suffix}");
        let source = format!("Before.\n\n{table}\n\nAfter.");
        let drawn = Drawn::new(&[text(Role::Assistant, &source)], 48);
        assert_eq!(drawn.copy_table(), table);
        assert_eq!(drawn.copy_all(), source);
    }
}

#[test]
fn raw_markdown_wide_table_cells_keep_their_graphemes_and_surrounding_formatting() {
    let source = "**Overview**\n\n| A | B | C | D |\n|---|---|---|---|\n| 123456789012345678901234567890 | abcdefghijklmnopqrstuvwxyz1234 | x | 界 |";
    for role in [Role::User, Role::Assistant] {
        for width in [40, 18, 19, 20, 60] {
            let drawn = Drawn::new(&[text(role, source)], width);
            let screen = drawn.screen().join("\n");
            assert!(screen.contains('界'), "{screen}");
            assert_eq!(drawn.copy_all(), source, "{screen}");
        }
    }
}

#[test]
fn raw_markdown_narrow_table_omits_comments_and_keeps_code_literals() {
    let source = "| A | B |\n|---|---|\n| *界<!--hidden-->* | `<!--literal-->` |";
    for width in [1, 8, 9, 10, 11, 60] {
        let drawn = Drawn::new(&[text(Role::Assistant, source)], width);
        let screen = drawn.screen().join("");
        assert!(!screen.contains("hidden"), "{screen}");
        assert_eq!(
            drawn.copy_all(),
            source.replace("<!--hidden-->", ""),
            "{screen}"
        );
    }
}

#[test]
fn raw_markdown_table_edges_survive_hidden_comments() {
    for role in [Role::Assistant, Role::User] {
        for width in [8, 60] {
            for table in [
                "| A | B |\n|---|---|\n| x | y<!--a-hint--> |",
                "| <!--a-hint-->A | B |\n|---|---|\n| x | y |",
                "| A | B |\n|---|---|\n| x | **y**<!--a-hint--> |",
            ] {
                let drawn = Drawn::new(&[text(role, table)], width);
                let expected = table.replace("<!--a-hint-->", "");
                assert_eq!(drawn.copy_all(), expected, "{width} {role:?}");
                if width == 60 {
                    assert_eq!(drawn.copy_table(), expected);
                }
            }
        }
    }
}

#[test]
fn raw_markdown_preserves_complete_blocks_before_the_row_limit() {
    let table = "| A | B |\n|---|---|\n| x | y |";
    let source = format!(
        "{}\n**Start**\n\n{table}\n\n{}\n\n[omitted](https://hidden.example)",
        "earlier\n".repeat(20),
        "Z\n".repeat(4200)
    );
    for role in [Role::Assistant, Role::User] {
        let drawn = Drawn::new(&[text(role, &source)], 42);
        assert_eq!(
            drawn.copy(drawn.find("Start"), drawn.find_end("Start")),
            "**Start**"
        );
        assert_eq!(drawn.copy_table(), table);
        let copy = drawn.copy_all();
        assert!(copy.contains(table));
        assert!(!copy.contains("omitted") && !copy.contains("hidden.example"));
    }
}

#[test]
fn raw_markdown_keeps_wide_characters_inside_a_clipped_literal_paragraph() {
    let source = format!(
        "{}A🌳B{}\n\n[missing](https://hidden.example)",
        "x".repeat(200),
        "y".repeat(crate::markdown::MAX_ROWS)
    );
    for role in [Role::Assistant, Role::User] {
        let drawn = Drawn::new(&[text(role, &source)], 1);
        let left = drawn.find("A");
        let right = drawn.find("B");
        assert_eq!(drawn.copy(left, right), "A🌳B");
        assert_eq!(drawn.copy(right, left), "A🌳B");
        let copied = drawn.copy_all();
        assert!(!copied.contains("missing") && !copied.contains("hidden.example"));
        // The transcript can drop the first rows to leave space for its
        // controls. Only the visible suffix of the rendered prefix belongs.
        let prefix: String = source.chars().take(crate::markdown::MAX_ROWS).collect();
        assert!(copied.contains("A🌳B") && prefix.ends_with(&copied));
        let visible = drawn.screen();
        for letter in ["x", "y"] {
            assert_eq!(
                copied.matches(letter).count(),
                visible.iter().filter(|line| *line == letter).count()
            );
        }
    }
}

#[test]
fn raw_markdown_clipped_soft_break_stops_before_unseen_layout() {
    let source = format!(
        "{}W\tV\nA🌳B{}\n\n> :---:",
        "x".repeat(200),
        "y".repeat(crate::markdown::MAX_ROWS)
    );
    for role in [Role::Assistant, Role::User] {
        let drawn = Drawn::new(&[text(role, &source)], 1);
        let first = drawn.find("W");
        let last = drawn.find("B");
        assert_eq!(drawn.copy(first, last), "W\tV\nA🌳B");
        assert_eq!(drawn.copy(last, first), "W\tV\nA🌳B");
        assert!(!drawn.copy_all().contains(":---:"));
    }
}

#[test]
fn raw_markdown_selection_stops_before_clipped_quote_punctuation() {
    // The rules and their spacing fill the remaining rows. The last
    // quote is entirely off screen. Both contain only layout bytes.
    let source = format!(
        "{}\n**Start**\n\n{}\n> :---:",
        "earlier\n".repeat(20),
        "> ---\n".repeat(2200)
    );
    for role in [Role::Assistant, Role::User] {
        let drawn = Drawn::new(&[text(role, &source)], 42);
        assert!(!drawn.screen().iter().any(|row| row.contains(":---:")));
        let copied = drawn.copy(drawn.find("Start"), drawn.find_end("Start"));
        assert_eq!(copied.len(), "**Start**".len());
        assert_eq!(copied, "**Start**");
        assert!(!drawn.copy_all().contains(":---:"));
    }
}

#[test]
fn raw_markdown_one_substitution_preserves_independent_blocks() {
    let source = "**X**\n\n| A | B |\n|---|---|\n| x | 界 |\n\n*Y*";
    for role in [Role::Assistant, Role::User] {
        let drawn = Drawn::new(&[text(role, source)], 1);
        let copy = drawn.copy_all();
        assert!(drawn.screen().join("").contains('�'));
        assert_eq!(copy, source);
        assert!(copy.ends_with("*Y*"), "{copy}");
    }
}

#[test]
fn raw_markdown_selected_placeholders_keep_only_their_own_source() {
    let source = "**A👩‍💻B**<!--omit-->\x1b]0;private\x07�C";
    for role in [Role::User, Role::Assistant] {
        let drawn = Drawn::new(&[text(role, source)], 1);
        assert!(drawn.screen().join("").contains("A�B�C"));
        assert_eq!(drawn.copy_all(), "**A👩‍💻B**�C");
        for (from, to, expected) in [
            ("A", "B", "**A👩‍💻B**"),
            ("A", "�", "A👩‍💻"),
            ("�", "B", "👩‍💻B"),
            ("B", "C", "B�C"),
        ] {
            let left = drawn.find(from);
            let right = drawn.find(to);
            assert_eq!(drawn.copy(left, right), expected);
            assert_eq!(drawn.copy(right, left), expected);
        }

        // Deeper than the parser cap, the same selection comes from
        // the literal fallback. Do not include the unselected prefix.
        let deep = format!("{}A🌳B", "> ".repeat(40));
        let fallback = Drawn::new(&[text(role, &deep)], 1);
        assert_eq!(
            fallback.copy(fallback.find("A"), fallback.find("B")),
            "A🌳B"
        );
    }
}

#[test]
fn raw_markdown_placeholder_sharing_a_row_does_not_shift_later_cells() {
    // The Khmer symbol plus its combining mark occupies three columns.
    // Its replacement shares a row with A but has a different byte length.
    let source = "**A\u{17d8}\u{301}B**\n\n```txt\nD\u{17d8}\u{301}E\n```";
    let (lines, sources, clipped) =
        Transcript::new().assistant_preview_rows(source, "", false, None, 2);
    assert!(!clipped);
    for drawn in [
        Drawn::new(&[text(Role::Assistant, source)], 2),
        Drawn {
            lines,
            sources,
            width: 2,
        },
    ] {
        assert_eq!(drawn.copy_all(), source);
        let left = drawn.find_end("A�");
        let right = drawn.find("B");
        assert_eq!(drawn.copy(left, right), "\u{17d8}\u{301}B");
        assert_eq!(drawn.copy(right, left), "\u{17d8}\u{301}B");
    }
}

#[test]
fn raw_markdown_clipped_placeholders_keep_the_selected_tab_boundaries() {
    let body = format!(
        "gone👩‍💻{}A👩‍💻\tB🌳C\tD",
        "\t\n".repeat(crate::markdown::MAX_ROWS)
    );
    let (lines, sources, clipped) =
        Transcript::new().assistant_preview_rows(&body, "", false, None, 1);
    assert!(clipped);
    let drawn = Drawn {
        lines,
        sources,
        width: 1,
    };
    let start = DocPoint::at(drawn.find("B").row - 2, 0);
    let end = drawn.find("D");
    assert_eq!(drawn.copy(start, end), "  B🌳C\tD");
    assert_eq!(drawn.copy(end, start), "  B🌳C\tD");
    assert_eq!(drawn.copy(drawn.find("A"), end), "A👩‍💻\tB🌳C\tD");

    // With no tabs or trailing spaces a plain preview still needs
    // the source of a placeholder sharing one of its rows.
    let body = format!(
        "{}A\u{17d8}\u{301}BC",
        "x\n".repeat(crate::markdown::MAX_ROWS)
    );
    let (lines, sources, clipped) =
        Transcript::new().assistant_preview_rows(&body, "", false, None, 2);
    assert!(clipped);
    let drawn = Drawn {
        lines,
        sources,
        width: 2,
    };
    let start = drawn.find_end("A�");
    let end = drawn.find("B");
    assert_eq!(drawn.copy(start, end), "\u{17d8}\u{301}B");
    assert_eq!(drawn.copy(end, start), "\u{17d8}\u{301}B");
}

#[test]
fn raw_markdown_partial_live_drag_keeps_only_whole_tabs() {
    let body = format!(
        "{}left\tX\tend  \nmore",
        "\n".repeat(crate::markdown::MAX_ROWS)
    );
    let (lines, sources, _) = Transcript::new().assistant_preview_rows(&body, "", false, None, 12);
    let drawn = Drawn {
        lines,
        sources,
        width: 12,
    };
    let left = drawn.find_end("left");
    let start = DocPoint::at(left.row, left.col + 3);
    let end = drawn.find_end("mo");
    assert_eq!(drawn.copy(start, end), "  X\tend  \nmo");
    assert_eq!(drawn.copy(end, start), "  X\tend  \nmo");
}

#[test]
fn raw_markdown_live_drag_distinguishes_empty_rows_spaces_and_tabs() {
    for width in [1, 2, 3, 4, 5, 80] {
        // A blank row needs a display cell. A real one-space row must
        // survive copying. Some widths also substitute a wide grapheme.
        let tail = "A\tB  \n\n \n界\u{17d8}\tC  \nD";
        let body = format!("{}{}", "\t\n".repeat(crate::markdown::MAX_ROWS), tail);
        let (lines, sources, clipped) =
            Transcript::new().assistant_preview_rows(&body, "", false, None, width);
        assert!(clipped);
        let drawn = Drawn {
            lines,
            sources,
            width: width.into(),
        };
        let start = drawn.find("A");
        let end = drawn.find_end("D");
        assert_eq!(drawn.copy(start, end), tail, "width {width}");
        assert_eq!(drawn.copy(end, start), tail, "width {width}");
    }
}

#[test]
fn raw_markdown_live_drag_preserves_nonbreaking_spaces_in_clipped_replies() {
    // Without tabs or trailing ASCII spaces, the nonbreaking space alone
    // must still distinguish its line from the empty line above it.
    let tail = "A\n\n\u{a0}\nB";
    let body = format!("{}{tail}", "x\n".repeat(crate::markdown::MAX_ROWS));
    for width in [1, 12] {
        let (lines, sources, clipped) =
            Transcript::new().assistant_preview_rows(&body, "", false, None, width);
        assert!(clipped);
        let drawn = Drawn {
            lines,
            sources,
            width: width.into(),
        };
        let start = drawn.find("A");
        let end = drawn.find("B");
        assert_eq!(drawn.copy(start, end), tail, "width {width}");
        assert_eq!(drawn.copy(end, start), tail, "width {width}");
    }
}

#[test]
fn aligned_tables_keep_raw_markdown_in_previews_and_saved_messages() {
    let table = "| City | Stage | Total |\n|:---|:---:|---:|\n| New York | **done** | 123 |\n| Québec | a\\|b | 78 |";
    let source = format!("**Report**\n\n{table}\n\nFinished.");
    for width in [24, 72] {
        let (lines, sources, clipped) =
            Transcript::new().assistant_preview_rows(&source, "", false, None, width);
        assert!(!clipped);
        let preview = Drawn {
            lines,
            sources,
            width: width.into(),
        };
        for drawn in [
            preview,
            Drawn::new(&[text(Role::Assistant, &source)], width),
            Drawn::new(&[text(Role::User, &source)], width),
        ] {
            assert_eq!(drawn.copy_all(), source, "{:?}", drawn.screen());
            assert_eq!(drawn.copy_table(), table);
            if width == 72 {
                assert_eq!(drawn.copy(drawn.find("78"), drawn.find_end("78")), "78");
                assert_eq!(
                    drawn.copy(drawn.find("done"), drawn.find_end("done")),
                    "**done**"
                );
            }
        }
    }
}
