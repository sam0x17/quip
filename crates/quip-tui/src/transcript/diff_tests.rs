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

/// Pi's `renderDiff` of its own diff of two files, against the lines drawn
/// from the unified patch of the same edit.
#[test]
fn patches_draw_as_pi_draws_the_same_edit() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("diff_fixtures/render.json")).unwrap();
    assert!(cases.len() >= 40);
    let mut highlighted = 0;
    for case in cases {
        let patch = case["patch"].as_str().unwrap();
        let expected = case["pi"]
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
        let lines = display_lines(patch)
            .into_iter()
            .map(|line| (role_name(line.role).to_owned(), line.text, line.inverse))
            .collect::<Vec<_>>();
        highlighted += lines.iter().filter(|line| !line.2.is_empty()).count();
        assert_eq!(lines, expected, "{patch}");
    }
    assert!(highlighted > 20, "{highlighted}");
}

fn texts(patch: &str) -> Vec<String> {
    display_lines(patch)
        .into_iter()
        .map(|line| line.text)
        .collect()
}

#[test]
fn line_numbers_are_padded_to_the_last_line_a_hunk_covers() {
    // Pi pads to the longer file's line count, which the patch does not
    // carry: a recorded exception.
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
fn the_end_of_a_file_is_known_only_from_short_context_or_a_missing_newline() {
    // Four lines of context may or may not end the file; Quip shows `...`,
    // as Pi does when more lines follow.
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
    let lines =
        display_lines("@@ -1,3 +1,2 @@\n-    let x = 1;\n+    let y = 1;\n ctx\n-a\n-b\n+c\n");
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
    let lines = display_lines(&patch);
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|line| line.inverse.is_empty()));
}

#[test]
fn a_truncated_view_names_the_saved_patch() {
    let view = DiffView::new("@@ -1 +1 @@\n-a\n+b\n", true, Some(&"ab".repeat(32)));
    assert_eq!(
        view.truncated.as_deref(),
        Some("... (diff truncated; the full patch is saved as blob abababababab)")
    );
    assert!(view.bytes() > 0);
    assert_eq!(DiffView::new("", false, None).truncated, None);
}
