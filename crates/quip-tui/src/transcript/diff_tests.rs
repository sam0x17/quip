use super::super::word_diff::{Change, MAX_TOKENS, diff_words};
use super::*;
use serde_json::Value;

fn role_name(role: DiffRole) -> &'static str {
    match role {
        DiffRole::Added => "toolDiffAdded",
        DiffRole::Removed => "toolDiffRemoved",
        DiffRole::Context => "toolDiffContext",
    }
}

/// Cases from jsdiff 8.0.4 itself; see `diff_fixtures/generate.mjs`.
#[test]
fn word_diffs_match_jsdiff() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("diff_fixtures/word_diff.json")).unwrap();
    assert!(cases.len() >= 400);
    for case in cases {
        let old = case["old"].as_str().unwrap();
        let new = case["new"].as_str().unwrap();
        let expected = case["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|change| Change {
                value: change["value"].as_str().unwrap().to_owned(),
                added: change["added"].as_bool().unwrap(),
                removed: change["removed"].as_bool().unwrap(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            diff_words(old, new).unwrap(),
            expected,
            "diffWords({old:?}, {new:?})"
        );
    }
}

/// The upstream `renderDiff` of its own diff of two files, against the lines drawn
/// from the unified patch of the same edit and the file facts the edit
/// records. Every generated case is checked, including files of 9, 99 and
/// 999 lines, files without a final line break, and changes four lines or
/// fewer before the end.
#[test]
fn patches_draw_as_upstream_draws_the_same_edit() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("diff_fixtures/render.json")).unwrap();
    assert!(cases.len() >= 160);
    let mut highlighted = 0;
    for case in cases {
        let patch = case["patch"].as_str().unwrap();
        let facts = &case["file"];
        let file = EditFile {
            lines: facts["lines"].as_u64().unwrap(),
            final_newline: facts["final_newline"].as_bool().unwrap(),
            added: facts["added"].as_u64().unwrap(),
            removed: facts["removed"].as_u64().unwrap(),
        };
        let expected = case["rendered"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| {
                (
                    line["role"].as_str().unwrap().to_owned(),
                    line["text"].as_str().unwrap().to_owned(),
                    line["inverse"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|range| {
                            range[0].as_u64().unwrap() as usize..range[1].as_u64().unwrap() as usize
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        let lines = display_lines(patch, Some(file))
            .into_iter()
            .map(|line| (role_name(line.role).to_owned(), line.text, line.inverse))
            .collect::<Vec<_>>();
        highlighted += lines.iter().filter(|line| !line.2.is_empty()).count();
        assert_eq!(lines, expected, "{patch}");
    }
    assert!(highlighted > 20, "{highlighted}");
}

fn texts(patch: &str) -> Vec<String> {
    texts_of(patch, None)
}

fn texts_of(patch: &str, file: Option<EditFile>) -> Vec<String> {
    display_lines(patch, file)
        .into_iter()
        .map(|line| line.text)
        .collect()
}

/// The file facts of an edit that replaced one line with one line.
fn file(lines: u64, final_newline: bool) -> Option<EditFile> {
    Some(EditFile {
        lines,
        final_newline,
        added: 1,
        removed: 1,
    })
}

#[test]
fn line_numbers_are_padded_to_the_longer_files_line_breaks_plus_one() {
    let patch = "--- a/f\n+++ b/f\n@@ -1,5 +1,5 @@\n l1\n l2\n-l3\n+L3\n l4\n l5\n";
    // Nine lines and a final break count as ten for upstream.
    assert_eq!(
        texts_of(patch, file(9, true))[..3],
        ["  1 l1", "  2 l2", "- 3 l3"]
    );
    assert_eq!(texts_of(patch, file(9, false))[2], "-3 l3");
    // A removed final break counts for the old file.
    let broken = "@@ -8,2 +8,2 @@\n l8\n-l9\n+l9\n\\ No newline at end of file\n";
    assert_eq!(texts_of(broken, file(9, false))[0], "    ...");
    assert_eq!(texts_of(broken, file(9, false))[1], "  8 l8");
    // Without the facts, as from an older daemon, numbers are padded to the
    // last line a hunk covers.
    let patch = "--- a/f\n+++ b/f\n@@ -6,7 +6,7 @@\n l6\n l7\n l8\n l9\n-l10\n+L10\n l11\n l12\n";
    assert_eq!(
        texts(patch),
        [
            "    ...", "  6 l6", "  7 l7", "  8 l8", "  9 l9", "-10 l10", "+10 L10", " 11 l11",
            " 12 l12",
        ]
    );
}

#[test]
fn a_final_skip_row_follows_the_last_hunk_only_when_lines_follow() {
    // Line 6 of l1..l10 changed: four lines of context end the file.
    let patch = "@@ -2,9 +2,9 @@\n l2\n l3\n l4\n l5\n-l6\n+L6\n l7\n l8\n l9\n l10\n";
    assert_eq!(texts_of(patch, file(10, true)).last().unwrap(), " 10 l10");
    assert_eq!(texts_of(patch, file(11, true)).last().unwrap(), "    ...");
    // One more line without a final break follows.
    assert_eq!(texts_of(patch, file(11, false)).last().unwrap(), "    ...");
    let unterminated = "@@ -1,5 +1,5 @@\n-a\n+b\n c\n d\n e\n f\n\\ No newline at end of file\n";
    assert_eq!(
        texts_of(unterminated, file(5, false)).last().unwrap(),
        " 5 f"
    );
}

#[test]
fn without_file_facts_the_end_of_a_file_is_inferred_from_the_patch() {
    // Four lines of context may or may not end the file; `...` is shown, as
    // upstream does when more lines follow.
    let full = "@@ -1,5 +1,5 @@\n-a\n+b\n c\n d\n e\n f\n";
    assert_eq!(texts(full).last().unwrap(), "   ...");
    let short = "@@ -1,4 +1,4 @@\n-a\n+b\n c\n d\n e\n";
    assert_eq!(texts(short).last().unwrap(), " 4 e");
    let unterminated = "@@ -1,5 +1,5 @@\n-a\n+b\n c\n d\n e\n f\n\\ No newline at end of file\n";
    assert_eq!(texts(unterminated).last().unwrap(), " 5 f");
}

#[test]
fn hunks_are_separated_and_odd_lines_dropped() {
    let patch = "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n-x\n+y\n z\n@@ -20 +20 @@\n-p\n+q\ngarbage\n@@ broken\n-never\n";
    assert_eq!(
        texts(patch),
        ["- 1 x", "+ 1 y", "  2 z", "    ...", "-20 p", "+20 q"]
    );
}

#[test]
fn a_patch_cut_inside_a_line_shows_the_part_it_has() {
    let patch = "@@ -1,3 +1,3 @@\n-old\n+new\n con";
    assert_eq!(texts(patch), ["-1 old", "+1 new", " 2 con"]);
}

#[test]
fn file_text_cannot_reach_the_terminal_as_controls() {
    let patch = "@@ -1 +1 @@\n-\u{1b}[31mred\tx\u{7}\n+plain\u{2028}\n";
    assert_eq!(texts(patch), ["-1 red   x", "+1 plain"]);
}

#[test]
fn only_one_removed_line_beside_one_added_line_is_highlighted() {
    let lines = display_lines(
        "@@ -1,3 +1,2 @@\n-    let x = 1;\n+    let y = 1;\n ctx\n-a\n-b\n+c\n",
        None,
    );
    assert_eq!(lines[0].text, "-1     let x = 1;");
    assert_eq!(&lines[0].text[lines[0].inverse[0].clone()], "x");
    assert_eq!(&lines[1].text[lines[1].inverse[0].clone()], "y");
    assert!(lines[3..].iter().all(|line| line.inverse.is_empty()));
}

#[test]
fn lines_with_too_many_tokens_are_shown_without_highlights() {
    let long = "w ".repeat(MAX_TOKENS + 1);
    assert!(diff_words(&long, "w").is_none());
    let patch = format!("@@ -1 +1 @@\n-{long}\n+w\n");
    let lines = display_lines(&patch, None);
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|line| line.inverse.is_empty()));
}

#[test]
fn a_truncated_view_names_the_saved_patch() {
    let view = DiffView::new("@@ -1 +1 @@\n-a\n+b\n", true, Some(&"ab".repeat(32)), None);
    assert_eq!(
        view.truncated.as_deref(),
        Some("... (diff truncated; the full patch is saved as blob abababababab)")
    );
    assert!(view.bytes() > 0);
    assert_eq!(DiffView::new("", false, None, None).truncated, None);
}

#[test]
fn proposed_replacements_use_safe_fragments_without_guessed_line_numbers() {
    let args = serde_json::json!({"path": "src/table.py", "edits": [
        {"oldText": "keep\r\n\told value\r\nend", "newText": "keep\n\tnew value\nend"},
        {"oldText": "\u{1b}[31mremove 界\u{1b}[0m\n", "newText": ""},
        {"oldText": "unchanged", "newText": "unchanged"},
    ]});
    let view = DiffView::proposal(&args.to_string()).unwrap();
    let lines = &view.lines;
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0].text, "-    old value");
    assert_eq!(lines[1].text, "+    new value");
    assert_eq!(lines[0].role, DiffRole::Removed);
    assert_eq!(lines[1].role, DiffRole::Added);
    assert_eq!(&lines[0].text[lines[0].inverse[0].clone()], "old");
    assert_eq!(&lines[1].text[lines[1].inverse[0].clone()], "new");
    assert!(lines[2].skip);
    assert_eq!(lines[3].text, "- remove 界");
    assert_eq!(lines[3].gutter, 1);
    assert_eq!(view.truncated, None);

    let spaces = serde_json::json!({"path":"f", "edits":[{"oldText":"a  b","newText":"a b"}]});
    let view = DiffView::proposal(&spaces.to_string()).unwrap();
    assert_eq!(view.lines[0].text, "- a  b");
    assert_eq!(view.lines[1].text, "+ a b");
}

#[test]
fn edit_proposal_checks_the_whole_call_and_bounds_both_sides() {
    let mut args = serde_json::json!({"path": "f", "edits": [
        {"oldText": "before\n".repeat(60), "newText": "after\n".repeat(60)}
    ]});
    let view = DiffView::proposal(&args.to_string()).unwrap();
    assert_eq!(view.lines.len(), 20);
    assert_eq!(view.lines[0].text, "- before");
    assert_eq!(view.lines[19].text, "+ after");
    assert!(view.truncated.is_some());
    let full = args.to_string();
    assert!(DiffView::proposal(&full[..full.len() - 1]).is_none());
    args["edits"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"oldText": "missing"}));
    assert!(DiffView::proposal(&args.to_string()).is_none());
    for old in ["", "identical", "\u{1b}[31m"] {
        let args =
            serde_json::json!({"path":"f", "edits": [{"oldText":old, "newText":"identical"}]});
        assert!(DiffView::proposal(&args.to_string()).is_none());
    }
}
