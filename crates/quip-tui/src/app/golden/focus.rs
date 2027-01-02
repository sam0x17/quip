//! Alt+O item focus (TX-11, design 3.5 and D11) on the calc fix turn of
//! `goldens/compact.json`, drawn with the default appearance: the newest
//! item takes `selectedBg`, Up and Down move between items, Enter and Space
//! show one more level as a click does, and Esc or Alt+O leaves without
//! aborting a turn. Any other key, or a paste, leaves and is handled as
//! usual. In regular mode focus stays among the items inside the rewind
//! window, a toggle of an item that output pushed above it reprints once,
//! with the diff it shows already in, and leaving that item reprints nothing
//! (TX-16).

use super::{super::*, Goldens, compact::*};
use crate::{
    app::focus::NOTHING_TO_INSPECT,
    palette::{InstalledPalette, TestPalette, role},
    terminal::{InlinePlan, model::Replay},
};
use crossterm::event::KeyEvent;
use ratatui::{
    Terminal,
    backend::TestBackend,
    style::{Color, Modifier, Style},
    text::Line,
};

const SIZES: [(u16, u16); 2] = [(120, 40), (80, 24)];

/// The recorded turn has short notes. Give each a third rendered line
/// for tests that exercise keyboard navigation through collapsible notes.
fn focus_turn() -> App {
    let mut app = attached(TURN);
    for node in &mut app.nodes {
        if let NodePayload::Message(message) = &mut node.payload {
            for block in &mut message.content {
                if let ContentBlock::Thinking { text, .. } = block {
                    text.push_str("\n\nI will check the result.");
                }
            }
        }
    }
    app.transcript.replace(&app.nodes);
    app
}

fn press(app: &mut App, actions: &mpsc::Sender<Action>, code: KeyCode) {
    app.key(KeyEvent::new(code, KeyModifiers::NONE), actions);
}

fn alt_o(app: &mut App, actions: &mpsc::Sender<Action>) {
    app.key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT),
        actions,
    );
}

/// The dark palette with a `selectedBg` of its own. Its system theme gives
/// `selectedBg` the user message's background, which no item focus lands
/// on, and these tests find the focus by its background, so a prompt on
/// screen would otherwise count as focused.
fn distinct_selection() -> InstalledPalette {
    TestPalette::Dark.install_with("selectedBg", Style::new().bg(Color::Rgb(0x50, 0x2a, 0x2a)))
}

/// The text of the screen rows the focus highlights, trimmed, without the
/// scrollbar's column.
fn highlighted(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal.draw(|frame| app.draw(frame)).expect("test draw");
    let selected = role("selectedBg")
        .bg
        .expect("the dark palette's selectedBg");
    let buffer = terminal.backend().buffer();
    let columns = width - u16::from(app.view.scrollbar);
    (0..height)
        .filter(|&y| buffer[(0, y)].bg == selected)
        .map(|y| {
            (0..columns)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// Whether the screen shows the editor's cursor.
fn cursor_shown(app: &mut App, width: u16, height: u16) -> bool {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal.draw(|frame| app.draw(frame)).expect("test draw");
    let buffer = terminal.backend().buffer();
    (0..height).any(|y| (0..width).any(|x| buffer[(x, y)].modifier.contains(Modifier::REVERSED)))
}

/// TX-11: Alt+O focuses the newest item, Up moves to older items, Enter
/// opens the edit's row into its diff box and closes it again, Space opens
/// the failed command's row into the collapsed box, then its expanded box,
/// then its row, and Esc leaves the screen exactly as it was.
#[test]
fn item_focus_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in SIZES {
        let (actions, mut asked) = mpsc::channel(16);
        let mut app = focus_turn();
        let compact = transcript_text(&mut app, width);
        screen_text(&mut app, width, height);
        assert!(cursor_shown(&mut app, width, height));

        alt_o(&mut app, &actions);
        goldens.check("focus-01-newest", &mut app, width, height);
        assert_eq!(highlighted(&mut app, width, height), [" [+] Thinking..."]);
        assert!(
            !cursor_shown(&mut app, width, height),
            "keys go to the focused item, not the editor"
        );

        press(&mut app, &actions, KeyCode::Up);
        let rerun = highlighted(&mut app, width, height);
        assert_eq!(rerun.len(), 1);
        assert!(rerun[0].starts_with(" Ran sleep 3;"), "{rerun:?}");
        press(&mut app, &actions, KeyCode::Up);
        assert_eq!(
            highlighted(&mut app, width, height),
            [" [+] Created tests/test_edge.py (32 lines)"]
        );
        press(&mut app, &actions, KeyCode::Up);
        goldens.check("focus-02-edit", &mut app, width, height);
        assert_eq!(
            highlighted(&mut app, width, height),
            [" [+] Edited src/calc.py (+6 -4)"]
        );

        // Enter opens the edit's row into the full box with its diff, which
        // keeps focus.
        press(&mut app, &actions, KeyCode::Enter);
        serve_patches(&mut app, &actions, &mut asked);
        goldens.check("focus-03-edit-open", &mut app, width, height);
        let shown = highlighted(&mut app, width, height);
        assert!(
            shown.contains(&" [-] edit src/calc.py".into()),
            "{shown:#?}"
        );
        assert!(
            shown.iter().any(|row| row.starts_with(" -23     # BUG")),
            "{shown:#?}"
        );
        press(&mut app, &actions, KeyCode::Enter);
        assert_eq!(
            highlighted(&mut app, width, height),
            [" [+] Edited src/calc.py (+6 -4)"]
        );

        // Space shows one more level as Enter does: the failed command's
        // row becomes the collapsed error box, then its expanded box, then
        // its row again.
        press(&mut app, &actions, KeyCode::Up);
        assert_eq!(
            highlighted(&mut app, width, height),
            [
                " Ran python3 tests/run_tests.py (58 lines) · exit 1",
                "   ⎿  56 checks, 4 failed"
            ]
        );
        press(&mut app, &actions, KeyCode::Char(' '));
        goldens.check("focus-04-command-box", &mut app, width, height);
        let collapsed = highlighted(&mut app, width, height);
        assert!(
            collapsed
                .iter()
                .any(|row| row.starts_with(" $ python3 tests/run_tests.py")),
            "{collapsed:#?}"
        );
        press(&mut app, &actions, KeyCode::Char(' '));
        let expanded = highlighted(&mut app, width, height);
        assert!(expanded.len() > collapsed.len(), "{expanded:#?}");
        press(&mut app, &actions, KeyCode::Enter);
        assert_eq!(highlighted(&mut app, width, height).len(), 2);

        // Esc leaves, and every item is as it was. The view stays where
        // focus scrolled it.
        press(&mut app, &actions, KeyCode::Esc);
        assert!(app.focus.is_none());
        assert!(highlighted(&mut app, width, height).is_empty());
        assert_eq!(transcript_text(&mut app, width), compact);
        assert!(cursor_shown(&mut app, width, height));
    }
    goldens.finish("focus-");
}

#[test]
fn a_focused_write_toggles_between_its_row_and_all_its_lines() {
    let _palette = TestPalette::Dark.install();
    let (actions, _asked) = mpsc::channel(16);
    let mut app = focus_turn();
    screen_text(&mut app, 80, 24);
    alt_o(&mut app, &actions);
    press(&mut app, &actions, KeyCode::Up);
    press(&mut app, &actions, KeyCode::Up);
    let folded = highlighted(&mut app, 80, 24);
    assert_eq!(folded, [" [+] Created tests/test_edge.py (32 lines)"]);

    press(&mut app, &actions, KeyCode::Enter);
    let body = highlighted(&mut app, 80, 24);
    assert!(
        body.contains(&" [-] write tests/test_edge.py".into()),
        "{body:?}"
    );
    // The write predates saved patches. Even lines beyond the preview
    // and the edge of the screen are present on the first activation.
    assert!(
        transcript_text(&mut app, 80)
            .iter()
            .any(|row| row.contains("if name.startswith("))
    );
    press(&mut app, &actions, KeyCode::Char(' '));
    assert_eq!(highlighted(&mut app, 80, 24), folded);
}

/// Up and Down stop at the oldest and newest items, and the view scrolls
/// to keep the focused item on screen.
#[test]
fn item_focus_moves_between_items_and_keeps_the_focused_one_on_screen() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (80, 24);
    let (actions, _asked) = mpsc::channel(16);
    let mut app = focus_turn();
    screen_text(&mut app, width, height);
    alt_o(&mut app, &actions);
    let mut seen = Vec::new();
    for _ in 0..10 {
        let shown = highlighted(&mut app, width, height);
        assert!(!shown.is_empty(), "the focused item is on screen");
        if seen.last() != Some(&shown) {
            seen.push(shown);
        }
        press(&mut app, &actions, KeyCode::Up);
    }
    assert_eq!(seen.len(), 8, "{seen:#?}");
    assert_eq!(seen[7], [" [+] Thinking..."]);
    assert_eq!(seen[6], [" [+] Ran 1 command, read 2 files"]);
    assert!(
        !app.scroll.following(),
        "the view scrolled up to the first item"
    );
    let screen = screen_text(&mut app, width, height);
    assert!(screen[0].starts_with(" [+] Thinking..."), "{screen:#?}");

    for _ in 0..10 {
        press(&mut app, &actions, KeyCode::Down);
        assert!(!highlighted(&mut app, width, height).is_empty());
    }
    // The jump button on the last row leaves the item uncovered.
    assert_eq!(highlighted(&mut app, width, height), [" [+] Thinking..."]);
    assert!(!app.scroll.following());
}

/// Alt+O on a view that follows output leaves it where it is when the
/// newest item is on screen, even when only its tail is, so output that
/// arrives after Esc still scrolls into view. Up then scrolls to show the
/// previous item's first row, as a move does.
#[test]
fn alt_o_keeps_a_following_view_on_an_item_it_shows_in_part() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (80, 24);
    let (actions, _sent) = mpsc::channel(16);
    // The chat ends with the rerun's expanded box, taller than the screen.
    let mut app = attached(TURN - 1);
    screen_text(&mut app, width, height);
    control(&mut app, &actions, 'o');
    let before = screen_text(&mut app, width, height);
    let top = app.scroll.top();
    assert!(app.scroll.following());

    alt_o(&mut app, &actions);
    let shown = highlighted(&mut app, width, height);
    let focus = app.view.focus.clone().expect("the box is focused");
    assert!(focus.start < top && focus.end > top, "{focus:?} from {top}");
    assert!(!shown.is_empty());
    assert_eq!(app.scroll.top(), top);
    assert!(app.scroll.following());
    press(&mut app, &actions, KeyCode::Esc);
    assert_eq!(screen_text(&mut app, width, height), before);
    assert!(app.scroll.following());

    alt_o(&mut app, &actions);
    press(&mut app, &actions, KeyCode::Up);
    assert!(!highlighted(&mut app, width, height).is_empty());
    let previous = app.view.focus.clone().expect("an item is focused");
    assert!(previous.end <= focus.start, "{previous:?} {focus:?}");
    assert_eq!(app.scroll.top(), previous.start);
    assert!(!app.scroll.following());
}

/// A group's row opens into collapsed boxes and keeps focus; Down
/// moves into its boxes, Enter shows a read's file, and Up and Enter on the
/// row close the group again.
#[test]
fn item_focus_opens_a_group_and_moves_into_its_boxes() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (120, 40);
    let (actions, _asked) = mpsc::channel(16);
    let mut app = focus_turn();
    let compact = transcript_text(&mut app, width);
    screen_text(&mut app, width, height);
    alt_o(&mut app, &actions);
    for _ in 0..6 {
        press(&mut app, &actions, KeyCode::Up);
    }
    assert_eq!(
        highlighted(&mut app, width, height),
        [" [+] Ran 1 command, read 2 files"]
    );
    press(&mut app, &actions, KeyCode::Enter);
    assert_eq!(
        highlighted(&mut app, width, height),
        [" [-] Ran 1 command, read 2 files"]
    );
    let rows = transcript_text(&mut app, width);
    assert!(rows.contains(&" read src/calc.py".into()), "{rows:#?}");
    assert!(!rows.iter().any(|row| row.contains("def add(a, b)")));

    // The boxes follow the row, each with its padding rows.
    let mut boxes = Vec::new();
    for _ in 0..3 {
        press(&mut app, &actions, KeyCode::Down);
        let shown = highlighted(&mut app, width, height);
        assert!(shown.len() >= 3, "{shown:#?}");
        assert!(shown[0].is_empty() && shown.last().unwrap().is_empty());
        boxes.push(shown[1].clone());
    }
    assert!(boxes.contains(&" read src/calc.py".into()), "{boxes:#?}");
    while highlighted(&mut app, width, height)[1] != " read src/calc.py" {
        press(&mut app, &actions, KeyCode::Up);
    }
    press(&mut app, &actions, KeyCode::Enter);
    let file = highlighted(&mut app, width, height);
    assert!(
        transcript_text(&mut app, width).contains(&" def add(a, b):".into()),
        "{file:#?}"
    );
    while highlighted(&mut app, width, height) != [" [-] Ran 1 command, read 2 files"] {
        press(&mut app, &actions, KeyCode::Up);
    }
    press(&mut app, &actions, KeyCode::Enter);
    assert_eq!(transcript_text(&mut app, width), compact);
}

/// Esc leaves focus without pausing a running turn, and the next Esc is
/// the abort. A live row opens into the pending box and returns.
#[test]
fn esc_leaves_item_focus_without_aborting_a_running_turn() {
    let _palette = distinct_selection();
    let (width, height) = (120, 40);
    let (actions, mut sent) = mpsc::channel(16);
    let mut app = attached(COUNT + 1);
    run_count(&mut app);
    screen_text(&mut app, width, height);
    alt_o(&mut app, &actions);
    let live = highlighted(&mut app, width, height);
    assert_eq!(live.len(), 1);
    assert!(
        live[0].contains("Running wc -l data/sample.csv"),
        "{live:?}"
    );
    press(&mut app, &actions, KeyCode::Enter);
    let pending = highlighted(&mut app, width, height);
    assert!(
        pending.contains(&" $ wc -l data/sample.csv".into()),
        "{pending:#?}"
    );
    press(&mut app, &actions, KeyCode::Enter);
    assert_eq!(highlighted(&mut app, width, height).len(), 1);

    press(&mut app, &actions, KeyCode::Esc);
    assert!(app.focus.is_none());
    assert!(sent.try_recv().is_err(), "Esc in focus sends nothing");
    press(&mut app, &actions, KeyCode::Esc);
    assert!(
        matches!(sent.try_recv(), Ok(Action::Pause(_))),
        "the next Esc is the abort"
    );
}

/// Alt+O leaves as Esc does; a typed character leaves and reaches the
/// editor; Ctrl+O leaves and expands every row; search takes the keys.
#[test]
fn any_other_key_leaves_item_focus_and_is_handled_as_usual() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (120, 40);
    let (actions, _sent) = mpsc::channel(16);
    let mut app = attached(TURN);
    screen_text(&mut app, width, height);

    alt_o(&mut app, &actions);
    assert!(app.focus.is_some());
    alt_o(&mut app, &actions);
    assert!(app.focus.is_none());

    alt_o(&mut app, &actions);
    for character in "ok".chars() {
        press(&mut app, &actions, KeyCode::Char(character));
    }
    assert!(app.focus.is_none());
    assert_eq!(app.editor.text(), "ok");
    assert!(highlighted(&mut app, width, height).is_empty());

    alt_o(&mut app, &actions);
    control(&mut app, &actions, 'o');
    assert!(app.focus.is_none());
    assert!(app.tools, "Ctrl+O was handled");

    alt_o(&mut app, &actions);
    app.key(
        KeyEvent::new(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        &actions,
    );
    assert!(app.focus.is_none());
    assert!(app.search.is_some(), "Ctrl+Shift+F opened search");
}

/// A paste leaves focus as a typed character does: its text reaches the
/// editor, the editor's cursor returns, and the next Enter sends the
/// message instead of opening the item. A pasted path to a file leaves
/// focus too, while the terminal reads the file.
#[test]
fn a_paste_leaves_item_focus_and_the_next_enter_sends_it() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (120, 40);
    let (actions, mut sent) = mpsc::channel(16);
    let mut app = attached(TURN);
    let compact = transcript_text(&mut app, width);
    screen_text(&mut app, width, height);

    alt_o(&mut app, &actions);
    assert!(app.focus.is_some());
    app.event(Event::Paste("please continue".into()), &actions);
    assert!(app.focus.is_none());
    assert_eq!(app.editor.text(), "please continue");
    assert!(highlighted(&mut app, width, height).is_empty());
    assert!(cursor_shown(&mut app, width, height));
    press(&mut app, &actions, KeyCode::Enter);
    assert!(
        matches!(sent.try_recv(), Ok(Action::Submit { text, .. }) if text == "please continue"),
        "Enter sent the pasted text"
    );
    assert_eq!(transcript_text(&mut app, width), compact);

    alt_o(&mut app, &actions);
    assert!(app.focus.is_some());
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    app.event(Event::Paste(file.into()), &actions);
    assert!(app.focus.is_none());
    assert!(
        matches!(
            app.attachments.paste,
            Some(super::super::attachments::Paste::Drop { .. })
        ),
        "the path is read as a dropped file"
    );
}

/// Alt+O says so when no item is on screen, and a chat opened in its place
/// ends focus.
#[test]
fn item_focus_needs_an_item_and_ends_with_its_chat() {
    let _palette = TestPalette::Dark.install();
    let (width, height) = (120, 40);
    let (actions, _sent) = mpsc::channel(16);
    let mut app = attached(1);
    screen_text(&mut app, width, height);
    alt_o(&mut app, &actions);
    assert!(app.focus.is_none());
    assert_eq!(app.status, NOTHING_TO_INSPECT);

    // The last Thinking entry fits on one line. Focus skips it and
    // selects the rerun, the newest item with a control.
    let mut app = attached(TURN);
    let screen = screen_text(&mut app, width, height);
    assert!(
        screen
            .iter()
            .any(|row| row.contains("All 56 checks pass and the edge cases pass."))
    );
    alt_o(&mut app, &actions);
    let selected = highlighted(&mut app, width, height);
    assert_eq!(selected.len(), 1);
    assert!(selected[0].starts_with(" Ran sleep 3;"), "{selected:?}");
    let other = attached(TURN);
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(other.session.clone().expect("a session")),
        branch: other.branch.clone().expect("a branch"),
        nodes: nodes()[..TURN].to_vec(),
        run: None,
        summaries: summaries(&nodes()[..TURN]),
        names: Default::default(),
    });
    assert!(app.focus.is_none());
    assert!(highlighted(&mut app, width, height).is_empty());
}

/// A terminal that reports no colors has no `selectedBg`, so the focused
/// item shows in reverse video.
#[test]
fn item_focus_shows_in_reverse_video_without_a_palette() {
    let _palette = TestPalette::Fallback.install();
    let (width, height) = (120, 40);
    let (actions, _sent) = mpsc::channel(16);
    let mut app = focus_turn();
    super::apply_theme(&mut app, TestPalette::Fallback);
    app.inline_document(width, height);
    alt_o(&mut app, &actions);
    let lines = app.inline_document(width, height);
    let focused: Vec<String> = lines
        .iter()
        .filter(|line| line.style.add_modifier.contains(Modifier::REVERSED))
        .map(|line| line.to_string().trim_end().to_owned())
        .collect();
    assert_eq!(focused, [" [+] Thinking..."]);
}

/// The document rows the focus highlights in regular mode.
fn selected_rows(lines: &[Line<'static>]) -> Vec<String> {
    let selected = role("selectedBg").bg;
    lines
        .iter()
        .filter(|line| line.style.bg.is_some() && line.style.bg == selected)
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

/// TX-11 and TX-16 in regular mode, which has no mouse: focus starts on and
/// moves among only the items inside the rewind window, and none of those
/// moves or toggles takes a full reprint. A toggle of an item that rows
/// after it pushed into scrollback first fetches the diff it shows, then
/// reprints once with it; leaving focus there takes no reprint. After every
/// draw the terminal shows exactly the document.
#[test]
fn regular_mode_focus_stays_inside_the_window_and_reprints_once_above_it() {
    let _palette = distinct_selection();
    let (width, height) = (120, 40);
    let mut app = focus_turn();
    app.fullscreen = false;
    let (actions, mut asked) = mpsc::channel(16);
    let mut replay = Replay::new(width, height);
    let fulls = std::cell::Cell::new(0);
    let mut draw = |app: &mut App| {
        app.poll_prefetch();
        let lines = app.inline_document(width, height);
        let plan = replay.draw(lines.clone());
        app.inline_drawn(width, lines.len() - replay.rows_on_screen());
        replay
            .check(&lines)
            .expect("the terminal shows the document");
        app.sync_patches(&actions);
        fulls.set(fulls.get() + usize::from(plan == InlinePlan::Full));
        (plan, selected_rows(&lines), lines)
    };
    draw(&mut app);
    let window = app.view.shown.start;

    alt_o(&mut app, &actions);
    let (plan, selected, _) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(selected, [" [+] Thinking..."]);
    let mut seen = vec![selected];
    for _ in 0..10 {
        press(&mut app, &actions, KeyCode::Up);
        let (plan, selected, _) = draw(&mut app);
        assert_ne!(plan, InlinePlan::Full);
        let focus = app.view.focus.clone().expect("a focused item");
        assert!(focus.start >= app.view.shown.start, "{focus:?}");
        if seen.last() != Some(&selected) {
            seen.push(selected);
        }
    }
    // The window starts below the first two items.
    assert!(window > 0);
    assert_eq!(seen.len(), 6, "{seen:#?}");
    assert_eq!(seen[5], [" [+] Thinking..."]);
    assert_eq!(fulls.get(), 0);

    // Toggles inside the window rewrite rows in place, even when the
    // expanded box grows past the window's top.
    for _ in 0..4 {
        press(&mut app, &actions, KeyCode::Down);
    }
    let (_, selected, _) = draw(&mut app);
    assert_eq!(selected.len(), 1);
    assert!(selected[0].starts_with(" Ran sleep 3;"), "{selected:?}");
    press(&mut app, &actions, KeyCode::Enter);
    let (plan, selected, _) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    assert!(selected.len() > 5, "{selected:#?}");
    press(&mut app, &actions, KeyCode::Enter);
    let (plan, _, _) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(fulls.get(), 0);
    let expanded = app.view.focus.clone().expect("the box keeps focus");
    assert!(expanded.start < app.view.shown.start, "{expanded:?}");

    // The box's top is in scrollback now: returning it to its row
    // reprints once.
    press(&mut app, &actions, KeyCode::Enter);
    let (plan, selected, _) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Full);
    assert_eq!(selected.len(), 1);
    assert!(selected[0].starts_with(" Ran sleep 3;"), "{selected:?}");
    assert_eq!(fulls.get(), 1);

    // The edit's row, pushed into scrollback, keeps focus; its toggle
    // waits for the diff, then reprints once with it.
    press(&mut app, &actions, KeyCode::Up);
    press(&mut app, &actions, KeyCode::Up);
    let (plan, selected, _) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(selected, [" [+] Edited src/calc.py (+6 -4)"]);
    app.transcript.show_hotkeys(app.keymap.hotkeys(false));
    let (plan, _, _) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    let edit = app.view.focus.clone().expect("the edit keeps focus");
    assert!(
        edit.start < app.view.shown.start,
        "the edit is in scrollback"
    );
    press(&mut app, &actions, KeyCode::Enter);
    assert!(app.prefetch.is_some(), "the toggle waits for the diff");
    let (plan, _, _) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    serve_patches(&mut app, &actions, &mut asked);
    let (plan, selected, lines) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Full);
    assert!(
        selected.iter().any(|row| row.starts_with(" -23     # BUG")),
        "{selected:#?}"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.to_string().contains("Loading diff"))
    );
    let (plan, _, _) = draw(&mut app);
    assert_eq!(plan, InlinePlan::Unchanged);
    assert_eq!(fulls.get(), 2);

    // Leaving takes no reprint: the rows in scrollback keep the highlight
    // and those inside the window lose it.
    let edit = app.view.focus.clone().expect("the edit keeps focus");
    let above = app.view.shown.start;
    assert!(edit.start < above, "{edit:?} {above}");
    press(&mut app, &actions, KeyCode::Esc);
    let (plan, selected, _) = draw(&mut app);
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(
        selected.len(),
        above.min(edit.end) - edit.start,
        "{selected:#?}"
    );
    assert!(
        selected.contains(&" [-] edit src/calc.py".into()),
        "{selected:#?}"
    );
    assert_eq!(fulls.get(), 2);
}

/// A regular-mode app on the calc fix turn, the terminal model it draws to,
/// and how many full reprints its draws took.
struct Regular {
    app: App,
    replay: Replay,
    fulls: usize,
    size: (u16, u16),
}

impl Regular {
    fn new() -> Self {
        let (width, height) = (120, 40);
        let mut app = focus_turn();
        app.fullscreen = false;
        let mut regular = Self {
            app,
            replay: Replay::new(width, height),
            fulls: 0,
            size: (width, height),
        };
        regular.draw();
        regular
    }

    /// Draw as the run loop does, check that the terminal shows the
    /// document, and return the plan and the highlighted rows.
    fn draw(&mut self) -> (InlinePlan, Vec<String>) {
        let (width, height) = self.size;
        self.app.poll_prefetch();
        let lines = self.app.inline_document(width, height);
        self.finish(lines)
    }

    fn finish(&mut self, lines: Vec<Line<'static>>) -> (InlinePlan, Vec<String>) {
        let plan = self.replay.draw(lines.clone());
        self.app
            .inline_drawn(self.size.0, lines.len() - self.replay.rows_on_screen());
        self.replay
            .check(&lines)
            .expect("the terminal shows the document");
        self.fulls += usize::from(plan == InlinePlan::Full);
        (plan, selected_rows(&lines))
    }

    /// Add status lines until the focused item's first row is in
    /// scrollback, and return whether its last row is too.
    fn push_focus_above(&mut self) -> bool {
        for line in 0..100 {
            let focus = self.app.view.focus.clone().expect("an item is focused");
            if focus.start < self.app.view.shown.start {
                return focus.end <= self.app.view.shown.start;
            }
            self.app
                .transcript
                .add_notice(format!("Output {line}"), false);
            let (plan, _) = self.draw();
            assert_ne!(plan, InlinePlan::Full);
        }
        panic!("the focused item stayed inside the window");
    }
}

/// Leaving focus on an item that output pushed into scrollback, with Esc or
/// a typed character, takes no full reprint, which would also clear the
/// terminal's scrollback: its rows there keep the highlight. So does moving
/// off it into the window. The next full reprint for another reason, here
/// Ctrl+O, draws them without it, and quitting rewrites none of them.
#[test]
fn regular_mode_leaving_an_item_in_scrollback_takes_no_reprint() {
    let _palette = distinct_selection();
    let (actions, mut asked) = mpsc::channel(16);

    for leave in [KeyCode::Esc, KeyCode::Char('x')] {
        let mut regular = Regular::new();
        alt_o(&mut regular.app, &actions);
        let (plan, selected) = regular.draw();
        assert_ne!(plan, InlinePlan::Full);
        assert_eq!(selected, [" [+] Thinking..."]);
        assert!(regular.push_focus_above());

        press(&mut regular.app, &actions, leave);
        assert!(regular.app.focus.is_none());
        let (plan, selected) = regular.draw();
        assert_ne!(plan, InlinePlan::Full, "{leave:?}");
        assert_eq!(selected, [" [+] Thinking..."], "{leave:?}");
        regular
            .app
            .transcript
            .add_notice("More output".into(), false);
        let (plan, selected) = regular.draw();
        assert_ne!(plan, InlinePlan::Full);
        assert_eq!(selected, [" [+] Thinking..."]);
        assert_eq!(regular.fulls, 0);

        // Ctrl+O reprints for its own sake, without the old highlight.
        control(&mut regular.app, &actions, 'o');
        serve_patches(&mut regular.app, &actions, &mut asked);
        let (plan, selected) = regular.draw();
        assert_eq!(plan, InlinePlan::Full);
        assert!(selected.is_empty(), "{selected:#?}");
        assert_eq!(regular.draw().0, InlinePlan::Unchanged);
        assert_eq!(regular.fulls, 1);
    }

    // Down from the rerun's row in scrollback to the thinking row inside
    // the window, then Esc there and quit.
    let mut regular = Regular::new();
    alt_o(&mut regular.app, &actions);
    press(&mut regular.app, &actions, KeyCode::Up);
    let (_, selected) = regular.draw();
    assert_eq!(selected.len(), 1);
    let rerun = selected[0].clone();
    assert!(rerun.starts_with(" Ran sleep 3;"), "{rerun:?}");
    assert!(regular.push_focus_above());
    press(&mut regular.app, &actions, KeyCode::Down);
    let (plan, selected) = regular.draw();
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(selected, [rerun.clone(), " [+] Thinking...".into()]);
    press(&mut regular.app, &actions, KeyCode::Esc);
    let (plan, selected) = regular.draw();
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(selected, std::slice::from_ref(&rerun));
    let (width, height) = regular.size;
    let lines = regular.app.exit_document(width, height);
    let (plan, selected) = regular.finish(lines);
    assert_ne!(plan, InlinePlan::Full);
    assert_eq!(selected, [rerun]);
    assert_eq!(regular.fulls, 0);
}
