//! Copies of rendered transcripts: soft wraps join, decoration stays out.

use super::*;
use crate::transcript::{EditDiff, Transcript};
use quip_types::*;
use std::collections::HashMap;

fn node(payload: NodePayload) -> ConversationNode {
    ConversationNode {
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
        "Steps:\n\n- first item that is long enough to wrap\n- second\n    1. nested one\n\na quoted line that also wraps around"
    );
}

#[test]
fn code_blocks_keep_their_indentation_without_fences() {
    let source = "Run this:\n\n```rust\nfn main() {\n    let  x = 1;\n}\n```\n\nDone.";
    let drawn = Drawn::new(&[text(Role::Assistant, source)], 40);
    assert!(drawn.screen().iter().any(|row| row.contains("```rust")));
    assert_eq!(
        drawn.copy_all(),
        "Run this:\n\nfn main() {\n    let  x = 1;\n}\n\nDone."
    );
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
