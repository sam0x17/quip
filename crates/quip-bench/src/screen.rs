//! What Quip's terminal screen shows, as predicates for the PTY scenarios
//! (performance design 4.6.2).
//!
//! The screen model, the terminal replies and the generic predicates are
//! `quip_test_support::pty`'s; this module knows Quip's layout:
//!
//! - The last two rules bound the editor. The upper rule can carry status.
//!   They span the screen or end at rounded corners beside the rotating Q.
//! - Quip hides the hardware cursor and draws its own as one cell in inverse
//!   video, in the editor, in the transcript search box and in the picker's
//!   query. An input is read from where its text starts to that cell.
//! - Typed text is ASCII, so a string's width is its length.

use quip_test_support::pty::{Predicate, inverse_cells, row_text, rows, vt100::Screen};

/// The text Quip shows on attach while it connects; never a predicate's
/// success.
pub const CONNECTING: &str = "Connecting to daemon...";
/// The progress row of an active turn.
pub const WORKING: &str = "Working";
/// The session picker's title.
pub const PICKER_TITLE: &str = "Resume Session";
/// The session tree's title.
pub const TREE_TITLE: &str = "Session Tree";

/// Both the standalone progress line and the upper rule use the spinner
/// followed by a space and the current activity.
fn progress_text(row: &str) -> Option<&str> {
    let row = row.strip_prefix("── ").unwrap_or(row).trim_start();
    let (frame, message) = row.split_once(' ')?;
    (frame.chars().count() == 1 && "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(frame)).then_some(message)
}

/// The closing border, a space and the nine-cell mark. The editor keeps
/// at least 40 columns when the mark is shown.
const DOCK: u16 = 11;

fn rounded(screen: &Screen, row: u16) -> bool {
    let cols = screen.size().1.get();
    cols >= 40 + DOCK
        && screen
            .cell(row, cols - DOCK)
            .is_some_and(|cell| matches!(cell.contents(), "╮" | "╯"))
}

fn rule(text: &str) -> bool {
    text.chars().all(|c| c == '─')
        || (text.starts_with("── ")
            && text.ends_with("──")
            && text.trim_end_matches('─').ends_with(' ')
            && progress_text(text).is_some())
}

/// Strokes across the editor, optionally interrupted by a progress message.
pub fn rule_rows(screen: &Screen) -> Vec<u16> {
    let (_, cols) = screen.size();
    let cols = cols.get();
    rows(screen)
        .iter()
        .enumerate()
        .filter(|&(index, row)| {
            if let Some((text, _)) = row.rsplit_once(['╮', '╯'])
                && rounded(screen, index as u16)
            {
                return rule(text);
            }
            row.chars().count() == usize::from(cols) && rule(row)
        })
        .map(|(index, _)| index as u16)
        .collect()
}

/// Require a continuous edge with the Q beside the last three rows.
/// The terminal model trims trailing blanks, including those in a turned Q.
fn editor(screen: &Screen) -> Option<(u16, u16, u16)> {
    let rules = rule_rows(screen);
    let [.., top, bottom] = rules.as_slice() else {
        return None;
    };
    if bottom - top < 2 {
        return None;
    }
    let cols = screen.size().1.get();
    if !rounded(screen, *top) && !rounded(screen, *bottom) {
        return Some((top + 1, bottom - 1, cols));
    }
    let width = cols.checked_sub(DOCK)?;
    let mut ends = screen.rows(width, DOCK).skip(usize::from(*top));
    for y in *top..=*bottom {
        let border = if y == *top {
            '╮'
        } else if y == *bottom {
            '╯'
        } else {
            '│'
        };
        let suffix = ends.next()?;
        let mark = suffix.trim_end().strip_prefix(border)?;
        if bottom - y < 3 {
            let dots = mark.strip_prefix(' ')?;
            if dots.is_empty() || !dots.chars().all(|c| c == ' ' || ('⠁'..='⣿').contains(&c)) {
                return None;
            }
        } else if !mark.is_empty() {
            return None;
        }
    }
    Some((top + 1, bottom - 1, width))
}

/// The editor's rows, first and last, between the last two rules.
pub fn editor_rows(screen: &Screen) -> Option<(u16, u16)> {
    editor(screen).map(|(first, last, _)| (first, last))
}

fn cursor(screen: &Screen) -> Option<(u16, u16, u16)> {
    let (first, last, width) = editor(screen)?;
    inverse_cells(screen)
        .into_iter()
        .find(|(row, col)| (first..=last).contains(row) && *col < width)
        .map(|(row, col)| (row, col, width))
}

/// The editor's cursor: the first inverse cell between its rules.
pub fn editor_cursor(screen: &Screen) -> Option<(u16, u16)> {
    cursor(screen).map(|(row, col, _)| (row, col))
}

/// The cursor row's text in the editor and the cursor's column.
pub fn editor_line(screen: &Screen) -> Option<(String, u16)> {
    let (row, col, width) = cursor(screen)?;
    Some((row_text(screen, row, 0, width), col))
}

fn width(text: &str) -> u16 {
    debug_assert!(text.is_ascii(), "typed text is ASCII");
    u16::try_from(text.len()).unwrap_or(u16::MAX)
}

/// `marker` is on the screen.
pub fn tail_visible(marker: &str) -> Predicate {
    Predicate::contains(marker)
}

/// The editor is drawn between its rules.
pub fn editor_border() -> Predicate {
    Predicate::new("the editor between its rules", |screen| {
        editor_rows(screen).is_some()
    })
}

/// Attached to the chat whose last answer carries `marker`: the marker and
/// the editor are on the screen.
pub fn attached(marker: &str) -> Predicate {
    Predicate::all([tail_visible(marker), editor_border()])
}

/// The cursor's row in the editor reads `text`, and the cursor follows it.
/// A line shorter than the editor holds the whole draft, or the last line
/// of a longer one.
pub fn editor_text(text: &str) -> Predicate {
    let text = text.to_owned();
    let expected = text.trim_end().to_owned();
    let column = width(&text);
    Predicate::new(format!("the editor line reads {text:?}"), move |screen| {
        editor_line(screen).is_some_and(|(line, col)| col == column && line == expected)
    })
}

/// The editor line starts with `prefix` and the cursor is at or after its
/// end: a burst's key has been drawn, perhaps with later ones.
pub fn editor_prefix(prefix: &str) -> Predicate {
    let prefix = prefix.to_owned();
    let column = width(&prefix);
    Predicate::new(
        format!("the editor line starts {prefix:?}"),
        move |screen| {
            editor_line(screen).is_some_and(|(line, col)| {
                let head = line.get(..prefix.len()).unwrap_or(&line);
                col >= column && head.trim_end() == prefix.trim_end()
            })
        },
    )
}

/// An input whose text starts at `anchor` (row, column) reads `text`, with
/// the cursor right after it.
pub fn input_text(anchor: (u16, u16), text: &str) -> Predicate {
    let (row, start) = anchor;
    let expected = text.trim_end().to_owned();
    let length = width(text);
    let cursor = (row, start + length);
    Predicate::new(
        format!("the input at {row}:{start} reads {text:?}"),
        move |screen| {
            screen
                .cell(cursor.0, cursor.1)
                .is_some_and(|cell| cell.inverse())
                && row_text(screen, row, start, length) == expected
        },
    )
}

/// The first inverse cell in `rows` (a range of screen rows), where an
/// input's cursor is.
pub fn cursor_in(screen: &Screen, rows: std::ops::RangeInclusive<u16>) -> Option<(u16, u16)> {
    inverse_cells(screen)
        .into_iter()
        .find(|(row, _)| rows.contains(row))
}

/// Some row starts with `text`, ignoring leading blanks.
pub fn row_starting(text: &str) -> Predicate {
    let text = text.to_owned();
    Predicate::new(format!("a row starts {text:?}"), move |screen| {
        rows(screen)
            .iter()
            .any(|row| row.trim_start().starts_with(&text))
    })
}

/// The prefix of the picker's selected row.
pub const PICKER_SELECTED: &str = "› ";
/// What every fixture chat's name starts with.
pub const FIXTURE_NAME: &str = "Synthetic ";

/// The session picker lists `name`.
pub fn picker_lists(name: &str) -> Predicate {
    Predicate::all([Predicate::contains(PICKER_TITLE), Predicate::contains(name)])
}

/// The session picker has loaded: its first row, selected, is a fixture
/// chat, the newest in the picker's order.
pub fn picker_open() -> Predicate {
    Predicate::all([
        Predicate::contains(PICKER_TITLE),
        row_starting(&format!("{PICKER_SELECTED}{FIXTURE_NAME}")),
    ])
}

/// The session tree has its first page: its title and a selected row.
pub fn tree_open() -> Predicate {
    Predicate::all([
        Predicate::contains(TREE_TITLE),
        row_starting(PICKER_SELECTED),
    ])
}

/// The model breakdown can scroll the title off the top of the terminal.
/// The cache section always ends the statistics, before optional cost and
/// context rows. Wait for all three rows and for the command to clear.
pub fn session_report() -> Predicate {
    Predicate::all([
        editor_empty(),
        Predicate::new("the session report shows its cache status", |screen| {
            rows(screen).windows(3).any(|group| {
                group[0].trim() == "Cache Warming"
                    && group[1].trim() == "Mode: off"
                    && group[2].trim() == "Status: Inactive (cache warming unavailable)"
            })
        }),
    ])
}

/// A turn is running: the progress row shows.
pub fn working() -> Predicate {
    Predicate::new("a turn is working", |screen| {
        let Some((first, _)) = editor_rows(screen) else {
            return false;
        };
        rows(screen)
            .iter()
            .take(usize::from(first))
            .rev()
            .take(4)
            .filter_map(|row| progress_text(row))
            .any(|message| message.split_ascii_whitespace().next() == Some(WORKING))
    })
}

/// The editor is empty, its cursor in the first column.
pub fn editor_empty() -> Predicate {
    editor_text("")
}

/// The screen shows anything but blanks and the connecting notice.
pub fn drawn() -> Predicate {
    Predicate::new("something is drawn", |screen| {
        rows(screen)
            .iter()
            .any(|row| !row.trim().is_empty() && !row.contains(CONNECTING))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_test_support::pty::vt100;
    use std::num::NonZeroU16;

    fn parse(cols: u16, rows: u16, bytes: &[u8]) -> vt100::Parser {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            0,
        );
        parser.process(bytes);
        parser
    }

    /// A 20x10 screen like Quip's fullscreen chat: a transcript ending with
    /// `marker`, a blank row, a rule, `editor` rows with the cursor after
    /// `typed` on `cursor_row`, a rule and a footer.
    fn chat(marker: &str, progress: bool, editor: &[&str], cursor: (usize, usize)) -> Vec<u8> {
        let rule = "─".repeat(20);
        let mut out = String::from("\x1b[?1049h\x1b[2J\x1b[H");
        out.push_str(&format!("answer {marker}\r\n"));
        if progress {
            out.push_str("\x1b[4;1H⠋ Working\r\n");
        }
        out.push_str(&format!("\x1b[6;1H{rule}"));
        for (index, line) in editor.iter().enumerate() {
            out.push_str(&format!("\x1b[{};1H{line}", 7 + index));
            if index == cursor.0 {
                let column = cursor.1 + 1;
                let under = line.chars().nth(cursor.1).unwrap_or(' ');
                out.push_str(&format!(
                    "\x1b[{};{column}H\x1b[7m{under}\x1b[27m",
                    7 + index
                ));
            }
        }
        out.push_str(&format!("\x1b[{};1H{rule}", 7 + editor.len()));
        out.push_str(&format!("\x1b[{};1H~/project  ctx 12%", 8 + editor.len()));
        out.into_bytes()
    }

    #[test]
    fn session_completion_survives_a_scrolled_title_and_optional_context() {
        let shown = |report: &str, input: &str| {
            let rule = "─".repeat(84);
            let text = format!("{report}\r\n{rule}\r\n{input}\x1b[7m \x1b[27m\r\n{rule}\r\n");
            session_report().holds(parse(84, 14, text.as_bytes()).screen())
        };
        let tail = " Cache Warming\r\n Mode: off\r\n Status: Inactive (cache warming unavailable)";
        assert!(shown(tail, ""));
        assert!(shown(
            &format!("{tail}\r\n Context\r\n Chat ceiling: 262,144 tokens"),
            ""
        ));
        assert!(!shown(tail, "/session"));
        assert!(!shown(" Session Info\r\n Cache Warming\r\n Mode: off", ""));
        assert!(!shown(
            " Cache Warming\r\n Mode: off\r\n Status: Loading",
            ""
        ));
    }

    #[test]
    fn the_editor_is_found_between_the_last_two_rules() {
        let parser = parse(20, 10, &chat("⟦m⟧", false, &["hello"], (0, 5)));
        let screen = parser.screen();
        assert_eq!(rule_rows(screen), [5, 7]);
        assert_eq!(editor_rows(screen), Some((6, 6)));
        assert_eq!(editor_cursor(screen), Some((6, 5)));
        assert_eq!(editor_line(screen), Some(("hello".into(), 5)));
        assert!(attached("⟦m⟧").holds(screen));
        assert!(!attached("⟦other⟧").holds(screen));
        assert!(editor_text("hello").holds(screen));
        assert!(!editor_text("hell").holds(screen));
        assert!(
            !editor_text("hello ").holds(screen),
            "the cursor is not after a space"
        );
        assert!(editor_prefix("hel").holds(screen));
        assert!(editor_prefix("hello").holds(screen));
        assert!(!editor_prefix("help").holds(screen));
        assert!(!working().holds(screen));
        assert!(drawn().holds(screen));

        // A transcript rule above the editor does not count.
        let mut bytes = b"\x1b[2;1H".to_vec();
        bytes.extend("─".repeat(20).as_bytes());
        let mut parser = parser;
        parser.process(&bytes);
        assert_eq!(editor_rows(parser.screen()), Some((6, 6)));
        // A short rule is not a rule.
        let parser = parse(20, 4, "──────────".as_bytes());
        assert!(rule_rows(parser.screen()).is_empty());
    }

    #[test]
    fn progress_in_the_upper_rule_keeps_the_editor_and_working_state_visible() {
        for (status, active) in [
            ("⠋ Working (2s • esc to interrupt)", true),
            ("⠼ Retrying (2s)", false),
        ] {
            let title = format!("── {status} ");
            let line = format!("{title}{}", "─".repeat(80 - title.chars().count()));
            let data = format!(
                "answer: Working\r\n{line}\r\nabc\x1b[7m \x1b[27m\r\n{}",
                "─".repeat(80)
            );
            let parser = parse(80, 6, data.as_bytes());
            let screen = parser.screen();
            assert_eq!(rule_rows(screen), [1, 3]);
            assert_eq!(editor_rows(screen), Some((2, 2)));
            assert!(editor_text("abc").holds(screen));
            assert_eq!(working().holds(screen), active);
        }
    }

    #[test]
    fn the_dotted_logo_is_outside_the_draft_and_its_progress_rule() {
        for cols in [51, 80, 120] {
            let width = usize::from(cols - DOCK);
            let title = "── ⠋ Working (2s • esc to interrupt) ";
            let strokes = "─".repeat(width - title.chars().count());
            let rule = "─".repeat(width);
            let data = format!(
                "answer marker\r\n{title}{strokes}╮  ⣠⣴⠶⠶⣦⣄\r\nabc  \x1b[7m \x1b[27m\x1b[{}G│  ⣿⣇ ⢤⣬⡻\r\n{rule}╯  ⠉⠻⠿⠿⠿⠿⠄",
                width + 1
            );
            let parser = parse(cols, 8, data.as_bytes());
            let screen = parser.screen();
            assert!(attached("marker").holds(screen));
            assert!(working().holds(screen));
            assert_eq!(editor_rows(screen), Some((2, 2)));
            assert_eq!(editor_line(screen), Some(("abc".into(), 5)));
            assert!(editor_text("abc  ").holds(screen));
            assert!(!editor_text("abc").holds(screen));
        }
    }

    #[test]
    fn only_the_last_three_rows_of_a_tall_editor_carry_the_logo() {
        let rule = "─".repeat(40);
        let data = format!(
            "{rule}╮\r\n{}\x1b[7m \x1b[27m│\r\nnext\x1b[41G│     ⣿\r\n\x1b[41G│     ⣿\r\n{rule}╯     ⣿",
            "x".repeat(39)
        );
        let mut parser = parse(51, 10, data.as_bytes());
        assert_eq!(editor_rows(parser.screen()), Some((1, 3)));
        assert!(editor_text(&"x".repeat(39)).holds(parser.screen()));
        // Move the cursor to the final blank line, leaving the Q in place.
        parser.process(b"\x1b[2;40H \x1b[4;1H\x1b[7m \x1b[27m");
        assert_eq!(editor_cursor(parser.screen()), Some((3, 0)));
        assert!(editor_empty().holds(parser.screen()));
        // A reversed mark is never an editor cursor.
        parser.process("\x1b[4;1H \x1b[4;47H\x1b[7m⣿\x1b[27m".as_bytes());
        assert_eq!(editor_cursor(parser.screen()), None);
        assert!(!editor_empty().holds(parser.screen()));
    }

    #[test]
    fn malformed_or_misaligned_edges_cannot_start_a_sample() {
        let rule = "─".repeat(40);
        let data = format!("{rule}╮  ⣿\r\n\x1b[7m \x1b[27m\x1b[41G│  ⣿\r\n{rule}╯  ⣿");
        for change in [
            "\x1b[1;41H╯",  // reversed corner
            "\x1b[2;41H ",  // missing edge
            "\x1b[2;42H⣿",  // missing gap
            "\x1b[3;44Hx",  // unrelated text
            "\x1b[3;43H  ", // incomplete mark
        ] {
            let mut parser = parse(51, 8, data.as_bytes());
            assert!(editor_empty().holds(parser.screen()));
            parser.process(change.as_bytes());
            assert!(editor_rows(parser.screen()).is_none(), "{change:?}");
        }
        for cols in [50, 52] {
            let parser = parse(cols, 8, data.as_bytes());
            assert!(!editor_border().holds(parser.screen()));
        }
        let narrow = "─".repeat(50);
        let plain = format!("{narrow}\r\n\x1b[7m \x1b[27m\r\n{narrow}");
        assert!(editor_empty().holds(parse(50, 8, plain.as_bytes()).screen()));
    }

    #[test]
    fn partial_progress_and_transcript_text_cannot_start_a_sample() {
        for text in [
            "── ⠴ Working ──",
            "── Working ─────────",
            "── ⠋ Working       ─",
        ] {
            let data = format!("{text}\r\n\x1b[7m \x1b[27m\r\n{}", "─".repeat(20));
            let parser = parse(20, 5, data.as_bytes());
            assert!(!working().holds(parser.screen()));
            assert!(editor_rows(parser.screen()).is_none());
        }
        let mut parser = parse(20, 10, &chat("Working", false, &[""], (0, 0)));
        parser.process(b"\x1b[4;1HWorking on it");
        assert!(!working().holds(parser.screen()));
    }

    #[test]
    fn trailing_spaces_and_empty_drafts_are_read_through_the_cursor() {
        let parser = parse(20, 10, &chat("⟦m⟧", false, &["ab  "], (0, 4)));
        let screen = parser.screen();
        assert!(editor_text("ab  ").holds(screen));
        assert!(!editor_text("ab").holds(screen));
        assert!(!editor_text("ab ").holds(screen));
        // A prefix that ends in a space matches a longer draft.
        let parser = parse(20, 10, &chat("⟦m⟧", false, &["ab cd"], (0, 5)));
        assert!(editor_prefix("ab ").holds(parser.screen()));
        assert!(!editor_prefix("ab  ").holds(parser.screen()));
        let parser = parse(20, 10, &chat("⟦m⟧", false, &[""], (0, 0)));
        assert!(editor_empty().holds(parser.screen()));
        assert!(!editor_text("a").holds(parser.screen()));
    }

    #[test]
    fn a_long_draft_is_read_on_the_cursor_line() {
        let parser = parse(
            20,
            12,
            &chat("⟦m⟧", true, &["xxxxxxxxxx", "xxxxxxxxxx", "tail"], (2, 4)),
        );
        let screen = parser.screen();
        assert!(working().holds(screen));
        assert_eq!(editor_rows(screen), Some((6, 8)));
        assert!(editor_text("tail").holds(screen));
        assert!(!editor_text("xxxxxxxxxx").holds(screen));
    }

    #[test]
    fn an_input_is_read_from_its_anchor_to_its_cursor() {
        // A search box at row 1: `│`, a prompt space, the query, the cursor.
        let parser = parse(30, 4, "\x1b[2;10H│ quer\x1b[7m \x1b[27m 3/9 │".as_bytes());
        let screen = parser.screen();
        assert_eq!(cursor_in(screen, 0..=3), Some((1, 15)));
        assert!(input_text((1, 11), "quer").holds(screen));
        assert!(!input_text((1, 11), "que").holds(screen));
        assert!(!input_text((1, 11), "query").holds(screen));
        assert!(!input_text((2, 11), "quer").holds(screen));
    }

    #[test]
    fn picker_and_row_predicates_read_titles_and_rows() {
        let parser = parse(
            40,
            5,
            "Resume Session\r\n› Synthetic host@20 chat\r\n  Synthetic chat 9".as_bytes(),
        );
        let screen = parser.screen();
        assert!(picker_lists("Synthetic host@20 chat").holds(screen));
        assert!(picker_open().holds(screen));
        let parser = parse(40, 5, "Resume Session\r\n  Loading".as_bytes());
        assert!(!picker_open().holds(parser.screen()));
        assert!(!picker_lists("Synthetic chat 10").holds(screen));
        assert!(row_starting("› Synthetic").holds(screen));
        assert!(row_starting("Synthetic chat 9").holds(screen));
        assert!(!row_starting("chat 9").holds(screen));
        assert!(!drawn().holds(parse(40, 5, b"\x1b[2;3HConnecting to daemon...").screen()));
    }
}
