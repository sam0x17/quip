use super::super::tests::{fullscreen_chat, key, redraw, screen, wheel};
use super::*;
use crate::{network::Update, terminal::Delivery};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use quip_types::*;
use ratatui::{Terminal, backend::TestBackend, style::Color, text::Span};
use tokio::sync::mpsc;

fn lines(rows: &[&str]) -> Vec<Line<'static>> {
    rows.iter().map(|row| Line::raw(row.to_string())).collect()
}

fn point(row: usize, col: usize) -> DocPoint {
    DocPoint::at(row, col)
}

/// Press at `from`, drag to `to` and release there.
fn dragged(rows: &Rows<'_>, from: DocPoint, to: DocPoint) -> Selection {
    let mut selection = Selection::default();
    selection.press(from, rows, Instant::now());
    assert!(selection.drag(to, rows));
    assert_eq!(selection.release(to, rows), Some(false));
    selection
}

/// Press `count` times on `at` in quick succession and release each press there.
fn clicked(rows: &Rows<'_>, at: DocPoint, count: usize) -> Selection {
    let mut selection = Selection::default();
    let start = Instant::now();
    for press in 0..count {
        selection.press(at, rows, start + Duration::from_millis(100 * press as u64));
        selection.release(at, rows);
    }
    selection
}

#[test]
fn rows_read_as_drawn_and_padded_like_upstream_lines() {
    let document = vec![
        Line::from(vec![Span::raw("ab"), Span::raw("漢字")]),
        Line::raw(""),
        Line::raw("abcdefgh"),
        Line::raw("abcd漢"),
    ];
    let rows = Rows::new(&document, 5);
    assert_eq!(rows.text(0), "ab漢 ");
    assert_eq!(rows.text(1), "");
    assert_eq!(rows.text(2), "abcde");
    assert_eq!(rows.text(3), "abcd ");
    assert_eq!(rows.text(9), "");
    // On screen, the scrollbar takes the last column of every row, as upstream paints it.
    // A wide character the scrollbar cuts leaves a blank cell.
    assert_eq!(rows.screen_text(0, false), "ab漢 ");
    assert_eq!(rows.screen_text(0, true), "ab漢│");
    assert_eq!(rows.screen_text(1, true), "    │");
    assert_eq!(rows.screen_text(2, true), "abcd│");
    let cut = lines(&["abc漢"]);
    let rows = Rows::new(&cut, 5);
    assert_eq!(rows.text(0), "abc漢");
    assert_eq!(rows.screen_text(0, true), "abc │");
}

#[test]
fn a_drag_selects_cells_and_copies_rows_without_trailing_spaces() {
    let document = lines(&["first row", "second", "third row here"]);
    let rows = Rows::new(&document, 20);
    // The head's own cell is included, whichever way the drag went.
    let selection = dragged(&rows, point(0, 6), point(2, 4));
    assert_eq!(selection.text(&rows).as_deref(), Some("row\nsecond\nthird"));
    let selection = dragged(&rows, point(2, 4), point(0, 6));
    assert_eq!(selection.text(&rows).as_deref(), Some("row\nsecond\nthird"));
    // Past the end of a row, only padding is selected, and padding is trimmed.
    let selection = dragged(&rows, point(1, 3), point(1, 15));
    assert_eq!(selection.text(&rows).as_deref(), Some("ond"));
    let selection = dragged(&rows, point(1, 8), point(1, 15));
    assert_eq!(selection.text(&rows), None);
    // A drag back onto the pressed cell selects nothing.
    let selection = dragged(&rows, point(0, 2), point(0, 2));
    assert_eq!(selection.bounds(), None);
}

#[test]
fn wide_characters_are_selected_whole() {
    let document = lines(&["ab漢字cd"]);
    let rows = Rows::new(&document, 20);
    // The second cell of 漢 starts the selection at its first cell, and the first cell of 字
    // ends it after 字.
    let selection = dragged(&rows, point(0, 3), point(0, 4));
    assert_eq!(selection.text(&rows).as_deref(), Some("漢字"));
    assert_eq!(
        selected_columns("ab漢字cd", 0, selection.bounds().unwrap(), 0, 20),
        (2, 6)
    );
    let selection = dragged(&rows, point(0, 5), point(0, 0));
    assert_eq!(selection.text(&rows).as_deref(), Some("ab漢字"));
}

#[test]
fn trailing_whitespace_is_trimmed_as_javascript_trims_it() {
    assert_eq!(js_trim_end("a \t\u{feff}\u{3000}"), "a");
    assert_eq!(js_trim_end("a\u{0085}"), "a\u{0085}");
    assert_eq!(js_trim_end("   "), "");
}

#[test]
fn words_join_across_iterm2_word_characters() {
    assert_eq!(word_at("see a/b-c.d now", 6), Some((4, 11)));
    assert_eq!(word_at("~/src/quip_tui+x\\y", 3), Some((0, 18)));
    assert_eq!(word_at("foo, bar", 1), Some((0, 3)));
    // A comma is not a joiner, so it is a word of its own.
    assert_eq!(word_at("foo, bar", 3), Some((3, 4)));
    // Spaces form one segment, and there is no word past the end of the text.
    assert_eq!(word_at("foo   bar", 4), Some((3, 6)));
    assert_eq!(word_at("foo", 3), None);
    // Joiners join only selectable neighbors.
    assert_eq!(word_at("a -b", 2), Some((2, 4)));
}

#[test]
fn a_long_inspected_path_selects_across_thousands_of_soft_wraps() {
    let mut document = Vec::new();
    let mut sources = Vec::new();
    let path = "ab/cd-".repeat(4096);
    let text = format!("界 {path}end, next");
    assert!(crate::transcript::wrap_inspection(
        &text,
        7,
        Default::default(),
        &mut document,
        &mut sources,
    ));
    assert!(document.len() > 3000);
    let rows = Rows::sourced(&document, &sources, 7);
    let selection = clicked(&rows, point(document.len() / 2, 2), 2);
    assert_eq!(selection.text(&rows).unwrap(), format!("{path}end"));
    let comma = text.find(',').unwrap();
    assert_eq!(word_bytes(&text, comma), Some(comma..comma + 1));
}

#[test]
fn double_and_triple_clicks_select_a_word_then_a_line() {
    let document = lines(&["open a/b-c.d now", "next"]);
    let rows = Rows::new(&document, 20);
    let selection = clicked(&rows, point(0, 7), 1);
    assert_eq!(selection.bounds(), None);
    let selection = clicked(&rows, point(0, 7), 2);
    assert_eq!(selection.text(&rows).as_deref(), Some("a/b-c.d"));
    let selection = clicked(&rows, point(0, 7), 3);
    assert_eq!(selection.text(&rows).as_deref(), Some("open a/b-c.d now"));
    // The line runs to the row's padded end, as the upstream padded lines do.
    assert_eq!(selection.bounds().unwrap().1.col, 20);
    // A fourth click starts over.
    let selection = clicked(&rows, point(0, 7), 4);
    assert_eq!(selection.bounds(), None);
    // A double click on spaces selects them, which copies nothing.
    let selection = clicked(&rows, point(0, 4), 2);
    assert!(selection.bounds().is_some());
    assert_eq!(selection.text(&rows), None);
}

#[test]
fn clicks_count_up_only_on_the_same_word_within_half_a_second() {
    let document = lines(&["alpha beta", "alpha beta", ""]);
    let rows = Rows::new(&document, 20);
    let start = Instant::now();
    let mut selection = Selection::default();
    selection.press(point(0, 1), &rows, start);
    selection.release(point(0, 1), &rows);
    // Another cell of the same word continues the click.
    selection.press(point(0, 3), &rows, start + Duration::from_millis(500));
    assert_eq!(selection.text(&rows).as_deref(), Some("alpha"));
    selection.release(point(0, 3), &rows);
    // Too late: a single click again.
    selection.press(point(0, 3), &rows, start + Duration::from_millis(1001));
    assert_eq!(selection.bounds(), None);
    selection.release(point(0, 3), &rows);
    // The same text on another row, or another word, starts over.
    selection.press(point(1, 3), &rows, start + Duration::from_millis(1100));
    assert_eq!(selection.bounds(), None);
    selection.release(point(1, 3), &rows);
    selection.press(point(1, 7), &rows, start + Duration::from_millis(1200));
    assert_eq!(selection.bounds(), None);
    selection.release(point(1, 7), &rows);
    selection.press(point(1, 7), &rows, start + Duration::from_millis(1300));
    assert_eq!(selection.text(&rows).as_deref(), Some("beta"));
    // A drag forgets the clicks.
    assert!(selection.drag(point(1, 8), &rows));
    selection.release(point(1, 8), &rows);
    selection.press(point(1, 8), &rows, start + Duration::from_millis(1400));
    assert_eq!(selection.bounds(), None);
    selection.release(point(1, 8), &rows);
    // An empty row has no word, so a press there is forgotten.
    selection.press(point(2, 0), &rows, start + Duration::from_millis(1500));
    assert_eq!(selection.clicks, None);
    selection.release(point(2, 0), &rows);
    selection.press(point(2, 0), &rows, start + Duration::from_millis(1600));
    assert_eq!((selection.unit, selection.bounds()), (Unit::Char, None));
}

#[test]
fn a_drag_after_a_double_or_triple_click_extends_by_words_or_lines() {
    let document = lines(&["one two three", "four five", "", "six"]);
    let rows = Rows::new(&document, 20);
    let start = Instant::now();
    let mut selection = Selection::default();
    selection.press(point(0, 5), &rows, start);
    selection.release(point(0, 5), &rows);
    selection.press(point(0, 5), &rows, start + Duration::from_millis(50));
    assert!(selection.drag(point(0, 9), &rows));
    assert_eq!(selection.text(&rows).as_deref(), Some("two three"));
    assert!(selection.drag(point(0, 1), &rows));
    assert_eq!(selection.text(&rows).as_deref(), Some("one two"));
    assert!(selection.drag(point(1, 6), &rows));
    assert_eq!(
        selection.text(&rows).as_deref(),
        Some("two three\nfour five")
    );
    // An empty row has no word, so the head stays.
    assert!(selection.drag(point(2, 10), &rows));
    assert_eq!(
        selection.text(&rows).as_deref(),
        Some("two three\nfour five")
    );
    assert_eq!(selection.release(point(2, 10), &rows), Some(false));

    let mut selection = Selection::default();
    for offset in [0, 50, 100] {
        selection.press(point(1, 2), &rows, start + Duration::from_millis(offset));
        if offset < 100 {
            selection.release(point(1, 2), &rows);
        }
    }
    assert!(selection.drag(point(0, 0), &rows));
    assert_eq!(
        selection.text(&rows).as_deref(),
        Some("one two three\nfour five")
    );
    assert!(selection.drag(point(3, 0), &rows));
    assert_eq!(selection.text(&rows).as_deref(), Some("four five\n\nsix"));
    // A release on the pressed cell after a triple click is not a plain click.
    assert_eq!(selection.release(point(1, 0), &rows), Some(false));
}

#[test]
fn only_a_single_press_released_in_place_is_a_click() {
    let document = lines(&["text here"]);
    let rows = Rows::new(&document, 20);
    let mut selection = Selection::default();
    assert_eq!(selection.release(point(0, 1), &rows), None);
    assert!(!selection.drag(point(0, 1), &rows));
    selection.press(point(0, 1), &rows, Instant::now());
    assert_eq!(selection.release(point(0, 1), &rows), Some(true));
    // A release elsewhere without a reported drag selects up to it.
    selection.press(point(0, 1), &rows, Instant::now() + CLICK_INTERVAL * 2);
    assert_eq!(selection.release(point(0, 3), &rows), Some(false));
    assert_eq!(selection.text(&rows).as_deref(), Some("ext"));
}

#[test]
fn losing_focus_ends_a_drag_and_keeps_every_selection() {
    let document = lines(&["some text"]);
    let rows = Rows::new(&document, 20);
    let mut selection = dragged(&rows, point(0, 0), point(0, 3));
    selection.focus_lost();
    assert_eq!(selection.text(&rows).as_deref(), Some("some"));
    selection.press(point(0, 5), &rows, Instant::now());
    selection.focus_lost();
    assert_eq!(selection.bounds(), None);
    selection.press(point(0, 5), &rows, Instant::now());
    assert!(selection.drag(point(0, 8), &rows));
    selection.focus_lost();
    assert_eq!(selection.text(&rows).as_deref(), Some("text"));
    assert!(!selection.drag(point(0, 2), &rows));
    assert_eq!(selection.release(point(0, 2), &rows), None);
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> crossterm::event::Event {
    wheel(kind, column, row)
}

const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

fn reversed(terminal: &Terminal<TestBackend>, row: u16) -> String {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.width)
        .map(|x| &buffer[(x, row)])
        .filter(|cell| cell.modifier.contains(Modifier::REVERSED))
        .map(|cell| cell.symbol())
        .collect()
}

fn find_row(terminal: &Terminal<TestBackend>, text: &str) -> u16 {
    screen(terminal)
        .iter()
        .position(|row| row.contains(text))
        .unwrap_or_else(|| panic!("{text:?} is not on screen")) as u16
}

#[test]
fn a_fullscreen_drag_reverses_its_cells_and_stays_on_its_text_while_scrolling() {
    let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
    let (tx, _rx) = mpsc::channel(4);
    let row = find_row(&terminal, "Reply 10 line two");
    let column = screen(&terminal)[usize::from(row)]
        .find("Reply 10")
        .unwrap() as u16;
    assert_eq!(app.event(mouse(DOWN, column + 6, row), &tx), (false, true));
    assert_eq!(
        app.event(mouse(DRAG, column + 7, row + 2), &tx),
        (false, true)
    );
    redraw(&mut app, &mut terminal);
    let start = &screen(&terminal)[usize::from(row)];
    assert_eq!(
        reversed(&terminal, row).trim_end(),
        start[usize::from(column) + 6..].trim_end()
    );
    let selected = app.selection.text(&app.selection_rows()).unwrap();
    // The blank rows after the reply are spacers, which hold no text.
    assert_eq!(selected, "10 line two");
    // The wheel moves the view, and the highlight moves with the text.
    assert_eq!(
        app.event(wheel(MouseEventKind::ScrollUp, 5, 5), &tx),
        (false, true)
    );
    redraw(&mut app, &mut terminal);
    let moved = find_row(&terminal, "Reply 10 line two");
    assert_eq!(moved, row + 3);
    // As upstream does, the highlight runs through the scrollbar's cell, which now shows, and covers
    // the whole of the blank row between, up to the scrollbar.
    let shown = screen(&terminal);
    assert!(app.view.scrollbar);
    assert_eq!(
        reversed(&terminal, moved),
        shown[usize::from(moved)][usize::from(column) + 6..]
    );
    assert!(shown[usize::from(moved) + 1].ends_with(['│', '█']));
    assert_eq!(
        reversed(&terminal, moved + 1),
        shown[usize::from(moved) + 1]
    );
    assert_eq!(
        reversed(&terminal, moved + 2),
        shown[usize::from(moved) + 2][..usize::from(column) + 8]
    );
    // Rows the selection leaves alone keep their scrollbar cell as it was.
    for y in (0..20).filter(|y| !(moved..moved + 3).contains(y)) {
        assert!(
            !terminal.backend().buffer()[(59, y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }
    // A press in the dock drops the selection; one there with none redraws nothing.
    assert_eq!(app.event(mouse(DOWN, 3, 19), &tx), (false, true));
    assert_eq!(app.selection.bounds(), None);
    assert_eq!(app.event(mouse(DOWN, 3, 19), &tx), (false, false));
    redraw(&mut app, &mut terminal);
    assert!((0..app.view.area.height).all(|y| reversed(&terminal, y).is_empty()));
    // Wheel events still scroll, and a plain click selects nothing.
    assert_eq!(app.event(mouse(DOWN, 3, 2), &tx), (false, true));
    assert_eq!(app.event(mouse(UP, 3, 2), &tx), (false, true));
    assert_eq!(app.selection.bounds(), None);
    // Other buttons, moves and a release with no press are not the selection's.
    let right = MouseEventKind::Down(MouseButton::Right);
    assert_eq!(app.event(mouse(right, 3, 2), &tx), (false, false));
    assert_eq!(
        app.event(mouse(MouseEventKind::Moved, 3, 2), &tx),
        (false, false)
    );
    assert_eq!(app.event(mouse(UP, 3, 2), &tx), (false, false));
}

#[test]
fn a_selection_covers_a_blank_row_behind_the_search_panel_as_upstream_pads_it() {
    // Find a height at which the header's blank row sits behind the panel while the view
    // follows output, so no scrollbar pads the row.
    let (mut app, mut terminal, blank) = (8..30)
        .find_map(|height| {
            let (mut app, mut terminal) = fullscreen_chat(1, 100, height);
            let (tx, _rx) = mpsc::channel(4);
            app.key(
                key(
                    KeyCode::Char('f'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ),
                &tx,
            );
            redraw(&mut app, &mut terminal);
            let panel = crate::app::search::overlay_rect(terminal.backend().buffer().area)?;
            let top = app.scroll.top();
            // Inside the transcript rows, with one above and one below to drag across.
            let blank = (panel.y..panel.bottom().min(app.view.area.bottom() - 1))
                .find(|y| app.selection_rows().text(top + usize::from(*y)).is_empty())?;
            Some((app, terminal, blank))
        })
        .unwrap();
    assert!(!app.view.scrollbar);
    let (tx, _rx) = mpsc::channel(4);
    app.event(mouse(DOWN, 3, blank - 1), &tx);
    app.event(mouse(DRAG, 3, blank + 1), &tx);
    app.event(mouse(UP, 3, blank + 1), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(reversed(&terminal, blank).chars().count(), 100);
    // Without the panel, the upstream blank row stays empty and nothing on it is reversed.
    app.search = None;
    redraw(&mut app, &mut terminal);
    assert_eq!(reversed(&terminal, blank), "");
}

#[test]
fn regular_mode_leaves_the_mouse_alone() {
    let (mut app, _terminal) = fullscreen_chat(3, 60, 20);
    let (tx, _rx) = mpsc::channel(4);
    app.fullscreen = false;
    assert_eq!(app.event(mouse(DOWN, 3, 2), &tx), (false, false));
    assert_eq!(app.selection, Selection::default());
}

#[test]
fn dragging_onto_the_edge_rows_scrolls_one_row_per_interval() {
    let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
    let (tx, _rx) = mpsc::channel(4);
    app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
    redraw(&mut app, &mut terminal);
    let top = app.scroll.top();
    let area = app.view.area;
    assert!(top > 2 && area.height > 2);
    app.event(mouse(DOWN, 4, 5), &tx);
    app.event(mouse(DRAG, 4, 4), &tx);
    assert_eq!(app.pointer_deadline(), None);
    app.event(mouse(DRAG, 4, 0), &tx);
    let deadline = app.pointer_deadline().unwrap();
    // Nothing moves before the interval, and a late tick catches up row by row.
    assert!(!app.poll_pointer(deadline - Duration::from_millis(1)));
    assert!(app.poll_pointer(deadline + AUTO_SCROLL_INTERVAL));
    assert_eq!(app.scroll.top(), top - 2);
    assert_eq!(app.selection.bounds().unwrap().0, DocPoint::at(top - 2, 4));
    // Holding still at the top until it cannot scroll stops the timer.
    assert!(app.poll_pointer(deadline + AUTO_SCROLL_INTERVAL * 200));
    assert_eq!((app.scroll.top(), app.pointer_deadline()), (0, None));
    // Moving off the edge stops it too, and so does a release.
    app.event(mouse(DRAG, 4, area.bottom() - 1), &tx);
    assert!(app.pointer_deadline().is_some());
    app.event(mouse(DRAG, 4, 6), &tx);
    assert_eq!(app.pointer_deadline(), None);
    app.event(mouse(DRAG, 4, area.bottom() + 1), &tx);
    assert!(app.pointer_deadline().is_some());
    // The head is held to the last transcript row, not the dock under it.
    assert_eq!(
        app.selection.head.unwrap().row,
        usize::from(area.bottom() - 1)
    );
    app.event(mouse(UP, 4, area.bottom() + 1), &tx);
    assert_eq!(app.pointer_deadline(), None);
}

#[test]
fn a_new_transcript_a_suspend_or_a_new_width_drops_the_selection() {
    let (mut app, mut terminal) = fullscreen_chat(6, 60, 20);
    let (tx, _rx) = mpsc::channel(4);
    let select = |app: &mut App| {
        app.event(mouse(DOWN, 1, 3), &tx);
        app.event(mouse(DRAG, 8, 4), &tx);
        app.event(mouse(UP, 8, 4), &tx);
        assert!(app.selection.bounds().is_some());
    };
    select(&mut app);
    // A shorter terminal draws the same rows, which keep the selection. A narrower one wraps
    // the transcript again, which would move its text out from under the selected cells, so
    // the selection goes rather than cover, and copy, text nobody selected.
    let selected = app.selection.bounds();
    let mut shorter = Terminal::new(TestBackend::new(60, 18)).unwrap();
    redraw(&mut app, &mut shorter);
    assert_eq!(app.selection.bounds(), selected);
    let mut narrow = Terminal::new(TestBackend::new(50, 18)).unwrap();
    redraw(&mut app, &mut narrow);
    assert_eq!(app.selection.bounds(), None);

    redraw(&mut app, &mut terminal);
    app.selection.reset();
    select(&mut app);
    app.before_terminal_stop();
    assert_eq!(app.selection, Selection::default());

    // New nodes on the live branch keep it; another branch replaces the transcript.
    select(&mut app);
    let mut branch = app.branch.clone().unwrap();
    let nodes = app.nodes.clone();
    app.update(Update::History {
        branch: branch.clone(),
        nodes: nodes.clone(),
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert!(app.selection.bounds().is_some());
    branch.id = BranchId::new();
    app.update(Update::History {
        branch,
        nodes,
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert_eq!(app.selection.bounds(), None);
}

#[test]
fn fullscreen_redraw_drops_a_selection_when_only_the_link_destination_changes() {
    fn show(app: &mut App, target: &str) {
        let mut nodes = app.nodes.clone();
        let reply = nodes.last_mut().unwrap();
        reply.id = NodeId::new();
        reply.payload = NodePayload::Message(Message::text(
            Role::Assistant,
            format!("Read [docs]({target}) here."),
        ));
        app.update(Update::History {
            branch: app.branch.clone().unwrap(),
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
    }

    for dragging in [false, true] {
        let (mut app, mut terminal) = fullscreen_chat(1, 60, 20);
        app.apply_ui(UiPreferences {
            copy_on_select: dragging,
            ..UiPreferences::default()
        });
        app.capabilities.hyperlinks = true;
        let (tx, mut rx) = mpsc::channel(4);
        show(&mut app, "https://one.example");
        redraw(&mut app, &mut terminal);
        let row = find_row(&terminal, "Read ");
        let index = app.scroll.top() + usize::from(row);
        let link = &app.view.sources[index].links.as_ref().unwrap()[0];
        let (first, last) = (link.start, link.end - 1);
        app.event(mouse(DOWN, first, row), &tx);
        app.event(mouse(DRAG, last, row), &tx);
        if dragging {
            // A redraw with the same destination keeps the drag active.
            redraw(&mut app, &mut terminal);
        } else {
            // The very first redraw after release will have the new destination.
            app.event(mouse(UP, last, row), &tx);
        }
        assert_eq!(
            app.selection.text(&app.selection_rows()).as_deref(),
            Some("[docs](https://one.example)")
        );

        show(&mut app, "https://two.example");
        assert!(app.selection.bounds().is_some());
        redraw(&mut app, &mut terminal);
        assert_eq!(app.selection.bounds(), None);
        if dragging {
            app.event(mouse(UP, last, row), &tx);
        } else {
            app.event(
                mouse(MouseEventKind::Down(MouseButton::Right), first, row),
                &tx,
            );
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn selecting_transcript_text_shows_the_release_hint_without_moving_the_document() {
    let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
    let (tx, mut rx) = mpsc::channel(4);
    let row = find_row(&terminal, "Reply 02 line one");
    let column = screen(&terminal)[usize::from(row)]
        .find("Reply 02")
        .unwrap() as u16;
    let footer = |terminal: &Terminal<TestBackend>| screen(terminal)[18].trim_end().to_owned();
    let original = footer(&terminal);
    let area = app.view.area;
    app.event(mouse(DOWN, column, row), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(footer(&terminal), original);
    app.event(mouse(DRAG, column + 4, row), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(footer(&terminal), "Release to copy to clipboard");
    assert_eq!(app.view.area, area);
    assert_eq!(find_row(&terminal, "Reply 02 line one"), row);
    assert!(app.flashes.is_empty() && rx.try_recv().is_err());
    app.event(mouse(UP, column + 4, row), &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply"));
    redraw(&mut app, &mut terminal);
    assert_eq!(footer(&terminal), original);
    assert_eq!(flash_rows(&terminal, 1), [" Copying… "]);
    assert_eq!(reversed(&terminal, row), "Reply");
    // A range consisting only of right padding has no clipboard payload.
    app.event(mouse(DOWN, 45, row), &tx);
    app.event(mouse(DRAG, 49, row), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(footer(&terminal), original);
    app.event(mouse(DRAG, column, row), &tx);
    assert!(app.selection_hint(60).is_some());
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.selection_hint(60).is_none());
    app.event(mouse(UP, column, row), &tx);
    assert!(app.selection.bounds().is_none());
    assert!(app.copying.next.is_none());
}

#[test]
fn dragging_across_controls_and_padding_neither_offers_nor_dispatches_a_copy() {
    let (mut app, _terminal) = fullscreen_chat(1, 60, 20);
    app.view.document = DocumentView::new(
        lines(&["Expand", "Collapse", "", "    ", "│ text"]),
        Arc::default(),
        0,
        Vec::new(),
    );
    app.view.sources = DocumentView::new(
        vec![
            RowSource::SYNTHETIC,
            RowSource::SYNTHETIC,
            RowSource::default(),
            RowSource::default(),
            RowSource::from(2),
        ],
        Arc::default(),
        0,
        Vec::new(),
    );
    let (tx, mut rx) = mpsc::channel(4);
    for end in [point(1, 6), point(3, 2), point(4, 1)] {
        let rows = app.selection_rows();
        let mut selection = Selection::default();
        selection.press(point(0, 0), &rows, Instant::now());
        assert!(selection.drag(end, &rows));
        assert!(selection.text(&rows).is_none());
        app.selection = selection;
        for automatic in [true, false] {
            app.preferences.ui.copy_on_select = automatic;
            assert!(app.selection_hint(60).is_none());
        }
        // An empty selection must not fall through to copying the last reply.
        app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
        assert!(rx.try_recv().is_err());
    }
    let rows = app.selection_rows();
    let real = dragged(&rows, point(0, 0), point(4, 5));
    assert!(real.has_text(&rows));
    assert_eq!(real.text(&rows).as_deref(), Some("\n\ntext"));
}

#[test]
fn manual_copy_shows_the_bound_key_during_a_drag() {
    use crate::keymap::{Action::AppMessageCopy, Keymap};
    let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
    app.preferences.ui.copy_on_select = false;
    app.set_keymap(Keymap::test_bindings(&[(AppMessageCopy, "ctrl+y")]));
    let (tx, mut rx) = mpsc::channel(4);
    let row = find_row(&terminal, "Reply 02 line one");
    app.event(mouse(DOWN, 1, row), &tx);
    app.event(mouse(DRAG, 9, row), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(screen(&terminal)[18].trim_end(), "Ctrl+Y to copy selection");
    app.set_keymap(Keymap::test_bindings(&[(AppMessageCopy, "")]));
    redraw(&mut app, &mut terminal);
    assert!(!screen(&terminal)[18].contains("copy"));
    app.event(mouse(UP, 9, row), &tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_release_copies_the_selection_through_the_worker() {
    let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
    let (tx, mut rx) = mpsc::channel(1);
    let row = find_row(&terminal, "Reply 02 line one");
    let column = screen(&terminal)[usize::from(row)]
        .find("Reply 02")
        .unwrap() as u16;
    // A plain click copies nothing.
    app.event(mouse(DOWN, column, row), &tx);
    app.event(mouse(UP, column, row), &tx);
    assert!(rx.try_recv().is_err());
    // A second click on the same word copies it on release, and a drag copies what it
    // covers.
    app.event(mouse(DOWN, column + 1, row), &tx);
    assert!(rx.try_recv().is_err());
    app.event(mouse(UP, column + 1, row), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "Reply"));
    // One copy runs at a time: a third click's line waits for the word's copy, and then
    // replaces it, while only the line's copy is reported.
    app.event(mouse(DOWN, column + 1, row), &tx);
    app.event(mouse(UP, column + 1, row), &tx);
    assert!(rx.try_recv().is_err());
    assert!(flash_texts(&app).is_empty());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    app.send_next_copy(&tx);
    assert!(flash_texts(&app).is_empty());
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "Reply 02 line one"));
    // A copy key while it runs only says so.
    app.key(
        key(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        &tx,
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(flash_texts(&app), ["Copy already in progress"]);
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    app.send_next_copy(&tx);
    assert_eq!(
        flash_texts(&app),
        ["Copy already in progress", "Copied 17 chars"]
    );
    app.flashes.clear();
    app.event(mouse(DOWN, column + 6, row), &tx);
    app.event(mouse(DRAG, column + 3, row + 2), &tx);
    app.event(mouse(UP, column + 3, row + 2), &tx);
    // The message's padding is not copied, its blank line between paragraphs is.
    assert_eq!(copied_text(&mut rx).as_deref(), Some("02 line one\n\nRepl"));
    // The highlight stays after the copy.
    redraw(&mut app, &mut terminal);
    assert_eq!(reversed(&terminal, row).trim_end(), "02 line one");
    // When the worker's queue is full, the copy fails at once.
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    app.flashes.clear();
    tx.try_send(Action::Latest).unwrap();
    app.event(mouse(DOWN, column + 6, row), &tx);
    app.event(mouse(DRAG, column + 9, row), &tx);
    app.event(mouse(UP, column + 9, row), &tx);
    assert_eq!(flash_texts(&app), [COPY_FAILED]);
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal)[0].ends_with(" Copy failed · try again "));
    assert_eq!(
        app.copying.last_error.as_deref(),
        Some("the worker's queue is full")
    );
}

/// The text of the copy the worker was asked for, if any.
fn copied_text(rx: &mut mpsc::Receiver<Action>) -> Option<String> {
    match rx.try_recv() {
        Ok(Action::CopyText(text)) => Some(text),
        _ => None,
    }
}

#[test]
fn fullscreen_drag_and_ctrl_x_copy_a_wrapped_table_as_markdown() {
    let table = "| Item | Notes |\n| :--- | ---: |\n| One | **ready** |\n| Two | Start a long note that wraps over several lines to the finish |";
    for copy_on_select in [true, false] {
        let (mut app, mut terminal) = fullscreen_chat(1, 42, 26);
        app.apply_ui(UiPreferences {
            copy_on_select,
            ..UiPreferences::default()
        });
        let mut nodes = app.nodes.clone();
        let reply = nodes.last_mut().unwrap();
        reply.id = NodeId::new();
        reply.payload = NodePayload::Message(Message::text(
            Role::Assistant,
            format!("Before.\n\n{table}\n\nAfter."),
        ));
        app.update(Update::History {
            branch: app.branch.clone().unwrap(),
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        redraw(&mut app, &mut terminal);

        let rows = screen(&terminal);
        let first = find_row(&terminal, "Item");
        let last = find_row(&terminal, "finish");
        assert!(rows[usize::from(first) + 1].contains('━'));
        assert!(last > find_row(&terminal, "Two"));
        let start = rows[usize::from(first)].find("Item").unwrap() as u16;
        let end = (rows[usize::from(last)].find("finish").unwrap() + "finish".len() - 1) as u16;
        let (tx, mut rx) = mpsc::channel(4);
        app.event(mouse(DOWN, start, first), &tx);
        app.event(mouse(DRAG, end, last), &tx);
        assert!(rx.try_recv().is_err());
        app.event(mouse(UP, end, last), &tx);
        if !copy_on_select {
            assert!(rx.try_recv().is_err());
            redraw(&mut app, &mut terminal);
            app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
        }
        assert_eq!(copied_text(&mut rx).as_deref(), Some(table));
        assert!(rx.try_recv().is_err());
    }
}

fn flash_rows(terminal: &Terminal<TestBackend>, rows: u16) -> Vec<String> {
    (0..rows).map(|row| reversed(terminal, row)).collect()
}

#[test]
fn copy_results_flash_at_the_top_right_and_stack_downward() {
    let (mut app, mut terminal) = fullscreen_chat(3, 40, 12);
    let (tx, _rx) = mpsc::channel(8);
    // A copy in progress shows until the worker reports it.
    assert!(app.copy_text("ab漢".into(), None, &tx));
    redraw(&mut app, &mut terminal);
    assert_eq!(flash_rows(&terminal, 1), [" Copying… "]);
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    let deadline = app.pointer_deadline().unwrap();
    let shown = deadline - FLASH_DURATION;
    app.copy_text("x".into(), None, &tx);
    app.update(Update::Copied(Ok(Delivery::Terminal)));
    app.copy_text("x".into(), None, &tx);
    app.update(Update::Copied(Err(
        "pbcopy exited with exit status: 1 after a long wait".into(),
    )));
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    assert!(rows[0].ends_with(" Copied 3 chars "));
    assert_eq!(rows[0].chars().count(), 40);
    assert_eq!(
        flash_rows(&terminal, 3),
        [
            " Copied 3 chars ",
            // Upstream cuts a flash to the width without an ellipsis.
            " Copy sent to terminal · paste to verify",
            " Copy failed · try again "
        ]
    );
    // The clipboard's error is kept for `/debug` rather than shown.
    assert_eq!(
        app.copying.last_error.as_deref(),
        Some("pbcopy exited with exit status: 1 after a long wait")
    );
    // Only the flash's own cells are reversed, with no other style.
    let buffer = terminal.backend().buffer();
    let cell = &buffer[(24, 0)];
    assert_eq!(cell.modifier, Modifier::REVERSED);
    assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
    assert!(!buffer[(23, 0)].modifier.contains(Modifier::REVERSED));
    // A copy lasts one second, the others five.
    assert!(!app.poll_pointer(shown + Duration::from_millis(999)));
    assert!(app.poll_pointer(shown + FLASH_DURATION));
    redraw(&mut app, &mut terminal);
    assert_eq!(
        flash_rows(&terminal, 3),
        [
            " Copy sent to terminal · paste to verify",
            " Copy failed · try again ",
            ""
        ]
    );
    let errors = app.pointer_deadline().unwrap();
    assert!(errors >= shown + ERROR_FLASH_DURATION);
    assert!(app.poll_pointer(errors + Duration::from_secs(1)));
    assert_eq!((app.flashes.len(), app.pointer_deadline()), (0, None));
    redraw(&mut app, &mut terminal);
    assert!(flash_rows(&terminal, 3).iter().all(String::is_empty));
    // One character is a char.
    app.copy_text("x".into(), None, &tx);
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(flash_texts(&app), ["Copied 1 char"]);
}

#[test]
fn flashes_beyond_the_height_show_the_newest_and_cut_wide_characters_cleanly() {
    let (mut app, mut terminal) = fullscreen_chat(1, 20, 3);
    for index in 0..5 {
        app.screen_flash(&format!("flash {index}"), FLASH_DURATION);
    }
    redraw(&mut app, &mut terminal);
    assert_eq!(
        flash_rows(&terminal, 3),
        [" flash 2 ", " flash 3 ", " flash 4 "]
    );
    // A wide character that the flash's left edge cuts leaves a blank cell.
    let mut app = App::default();
    let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
    buffer.set_string(0, 0, "漢字漢字漢字", Style::new());
    app.screen_flash("abc", FLASH_DURATION);
    let area = buffer.area;
    app.draw_flashes(&mut buffer, area);
    let row: String = (0..12).map(|x| buffer[(x, 0)].symbol()).collect();
    assert_eq!(row, "漢 字 漢   abc ");
    assert_eq!(buffer[(6, 0)].symbol(), " ");
    // Leaving fullscreen drops flashes along with the selection.
    app.before_terminal_stop();
    assert!(app.flashes.is_empty() && app.pointer_deadline().is_none());
}

fn transcript_text(app: &mut App) -> String {
    app.transcript
        .rows(80)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn flash_texts(app: &App) -> Vec<&str> {
    app.flashes
        .iter()
        .map(|flash| flash.text.as_str())
        .collect()
}

#[test]
fn ctrl_x_flashes_copied_in_fullscreen_while_copy_and_regular_mode_add_a_notice() {
    const NOTICE: &str = "Copied last agent message to clipboard";
    let ctrl_x = key(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let clipboard = |message: &str, copied| Update::Clipboard {
        message: message.into(),
        copied,
    };
    let (mut app, _terminal) = fullscreen_chat(1, 60, 20);
    let (tx, mut rx) = mpsc::channel(4);
    app.key(ctrl_x, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyLastAssistant(_))));
    app.update(clipboard(NOTICE, true));
    assert_eq!(flash_texts(&app), ["Copied!"]);
    assert!(!transcript_text(&mut app).contains(NOTICE));
    // Failures and an empty chat keep the upstream error lines.
    app.key(ctrl_x, &tx);
    app.update(clipboard("Clipboard write failed: denied", false));
    app.key(ctrl_x, &tx);
    app.update(clipboard("No agent messages to copy yet.", false));
    assert_eq!(flash_texts(&app), ["Copied!"]);
    let text = transcript_text(&mut app);
    assert!(text.contains("Clipboard write failed: denied"));
    assert!(text.contains("No agent messages to copy yet."));
    // `/copy` reports in the transcript even in fullscreen, as the upstream command does.
    while rx.try_recv().is_ok() {}
    app.editor.set_text("/copy").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyLastAssistant(_))));
    app.update(clipboard(NOTICE, true));
    assert_eq!(flash_texts(&app), ["Copied!"]);
    assert!(transcript_text(&mut app).contains(NOTICE));
    // A copy that ends in an error does not turn a later tree copy into a flash.
    app.key(ctrl_x, &tx);
    app.update(Update::Error {
        message: "chat is gone".into(),
        draft: None,
    });
    app.update(clipboard("Copied entry text", true));
    assert!(transcript_text(&mut app).contains("Copied entry text"));
    assert_eq!(flash_texts(&app), ["Copied!"]);

    // Regular mode keeps the notice.
    let (mut app, _terminal) = fullscreen_chat(1, 60, 20);
    app.fullscreen = false;
    app.key(ctrl_x, &tx);
    app.update(clipboard(NOTICE, true));
    assert!(app.flashes.is_empty());
    assert!(transcript_text(&mut app).contains(NOTICE));
}

#[test]
fn with_copy_on_select_off_a_release_copies_nothing_and_ctrl_x_copies_the_selection() {
    const NOTICE: &str = "Copied last agent message to clipboard";
    let ctrl_x = key(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
    app.apply_ui(UiPreferences {
        copy_on_select: false,
        ..UiPreferences::default()
    });
    let (tx, mut rx) = mpsc::channel(4);
    // Without a selection, Ctrl+X copies the last assistant message.
    app.key(ctrl_x, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyLastAssistant(_))));
    app.update(Update::Clipboard {
        message: NOTICE.into(),
        copied: true,
    });
    assert_eq!(flash_texts(&app), ["Copied!"]);
    app.flashes.clear();

    // A drag selects without copying, and the highlight shows what Ctrl+X takes.
    let row = find_row(&terminal, "Reply 02 line one");
    let column = screen(&terminal)[usize::from(row)]
        .find("Reply 02")
        .unwrap() as u16;
    app.event(mouse(DOWN, column, row), &tx);
    app.event(mouse(DRAG, column + 7, row), &tx);
    app.event(mouse(UP, column + 7, row), &tx);
    assert!(rx.try_recv().is_err());
    redraw(&mut app, &mut terminal);
    assert_eq!(reversed(&terminal, row).trim_end(), "Reply 02");
    // Ctrl+X copies the selection through the worker and keeps it. It shows the selection's
    // `Copying…` while the copy runs, and then the upstream key's `Copied!`, as for the last
    // assistant message, also after an OSC 52 copy; a failure keeps the selection's state.
    app.key(ctrl_x, &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply 02"));
    redraw(&mut app, &mut terminal);
    assert_eq!(flash_rows(&terminal, 1), [" Copying… "]);
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(flash_texts(&app), ["Copied!"]);
    assert!(app.selection.bounds().is_some());
    redraw(&mut app, &mut terminal);
    assert_eq!(reversed(&terminal, row).trim_end(), "Reply 02");
    app.flashes.clear();
    app.key(ctrl_x, &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply 02"));
    app.update(Update::Copied(Ok(Delivery::Terminal)));
    assert_eq!(flash_texts(&app), ["Copied!"]);
    app.flashes.clear();
    app.key(ctrl_x, &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply 02"));
    app.update(Update::Copied(Err("denied".into())));
    assert_eq!(flash_texts(&app), ["Copy failed · try again"]);
    assert_eq!(app.copying.last_error.as_deref(), Some("denied"));
    assert!(app.selection.bounds().is_some());
    app.flashes.clear();
    app.key(ctrl_x, &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply 02"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(flash_texts(&app), ["Copied!"]);
    // A double and a triple click select a word and a line without copying either.
    app.event(mouse(DOWN, column + 1, row), &tx);
    app.event(mouse(UP, column + 1, row), &tx);
    app.event(mouse(DOWN, column + 1, row), &tx);
    app.event(mouse(UP, column + 1, row), &tx);
    assert_eq!(
        app.selection.text(&app.selection_rows()).as_deref(),
        Some("Reply")
    );
    app.event(mouse(DOWN, column + 1, row), &tx);
    app.event(mouse(UP, column + 1, row), &tx);
    assert_eq!(
        app.selection.text(&app.selection_rows()).as_deref(),
        Some("Reply 02 line one")
    );
    assert!(rx.try_recv().is_err());
    // A second Ctrl+X while the copy runs only says so.
    app.key(ctrl_x, &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply 02 line one"));
    app.key(ctrl_x, &tx);
    assert!(rx.try_recv().is_err());
    assert_eq!(flash_texts(&app), ["Copied!", "Copy already in progress"]);
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    app.flashes.clear();

    // Turned back on, a release copies, and Ctrl+X copies the last assistant message even
    // with a selection, as before.
    app.apply_ui(UiPreferences::default());
    app.event(mouse(DOWN, column, row), &tx);
    app.event(mouse(DRAG, column + 4, row), &tx);
    app.event(mouse(UP, column + 4, row), &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    app.key(ctrl_x, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyLastAssistant(_))));
    app.update(Update::Clipboard {
        message: NOTICE.into(),
        copied: true,
    });

    // Regular mode has no selection, so Ctrl+X copies the last assistant message there, even
    // when a selection made in fullscreen outlived a `/settings` switch to regular mode, which
    // changes the layout without dropping it.
    let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
    app.apply_ui(UiPreferences {
        copy_on_select: false,
        ..UiPreferences::default()
    });
    let row = find_row(&terminal, "Reply 02 line one");
    let column = screen(&terminal)[usize::from(row)]
        .find("Reply 02")
        .unwrap() as u16;
    app.event(mouse(DOWN, column, row), &tx);
    app.event(mouse(DRAG, column + 7, row), &tx);
    app.event(mouse(UP, column + 7, row), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(
        app.selection.text(&app.selection_rows()).as_deref(),
        Some("Reply 02")
    );
    app.fullscreen = false;
    app.key(ctrl_x, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyLastAssistant(_))));
    assert!(rx.try_recv().is_err());
    app.update(Update::Clipboard {
        message: NOTICE.into(),
        copied: true,
    });
    assert!(app.flashes.is_empty());
    assert!(transcript_text(&mut app).contains(NOTICE));
}

#[test]
fn focus_loss_ends_a_drag_and_keeps_what_it_selected_without_copying() {
    use crossterm::event::Event;
    let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
    let (tx, mut rx) = mpsc::channel(4);
    let row = find_row(&terminal, "Reply 02 line one");
    app.event(mouse(DOWN, 2, row), &tx);
    app.event(mouse(DRAG, 9, row), &tx);
    let selected = app.selection.bounds();
    assert!(selected.is_some());
    assert_eq!(app.event(Event::FocusLost, &tx), (false, true));
    assert!(app.selection_hint(60).is_none());
    assert_eq!(app.selection.bounds(), selected);
    assert!(rx.try_recv().is_err());
    // The release that follows refocusing is not the drag's, so it copies nothing.
    assert_eq!(app.event(Event::FocusGained, &tx), (false, false));
    assert_eq!(app.event(mouse(UP, 9, row), &tx), (false, false));
    assert!(rx.try_recv().is_err());
    redraw(&mut app, &mut terminal);
    assert!(!reversed(&terminal, row).is_empty());
    // A press that selected nothing is dropped.
    app.event(mouse(DOWN, 2, 3), &tx);
    app.event(Event::FocusLost, &tx);
    assert_eq!(app.selection.bounds(), None);
    assert_eq!(app.event(mouse(UP, 2, 3), &tx), (false, false));
}

#[test]
fn shift_click_extends_and_copy_keys_and_a_right_click_copy_the_selection() {
    let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
    let (tx, mut rx) = mpsc::channel(4);
    let row = find_row(&terminal, "Reply 02 line one");
    let column = screen(&terminal)[usize::from(row)]
        .find("Reply 02")
        .unwrap() as u16;
    app.event(mouse(DOWN, column, row), &tx);
    app.event(mouse(DRAG, column + 4, row), &tx);
    app.event(mouse(UP, column + 4, row), &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    // Shift+click extends it from its anchor, and holding the button keeps dragging.
    let shift = |kind, column, row| {
        let mut event = crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::SHIFT,
        };
        if kind != DOWN {
            event.modifiers = KeyModifiers::NONE;
        }
        crossterm::event::Event::Mouse(event)
    };
    app.event(shift(DOWN, column + 10, row), &tx);
    app.event(shift(DRAG, column + 13, row), &tx);
    app.event(shift(UP, column + 13, row), &tx);
    // Column 13 is the literal space before the next word. A Markdown
    // selection keeps that space on both clipboard paths.
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply 02 line "));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    // The selection stays after copy-on-release; plain Ctrl+C copies it again, and a
    // confirmed explicit copy clears it.
    redraw(&mut app, &mut terminal);
    assert_eq!(reversed(&terminal, row), "Reply 02 line ");
    app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx);
    assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply 02 line "));
    assert!(app.selection.bounds().is_some());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(app.selection.bounds(), None);
    // Without a selection, Ctrl+C keeps its meaning and a right click does nothing.
    app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx);
    assert!(copied_text(&mut rx).is_none());
    let right = MouseEventKind::Down(MouseButton::Right);
    assert_eq!(app.event(mouse(right, column, row), &tx), (false, false));
    // Cmd+C, Ctrl+Shift+C, Ctrl+Insert and a right click copy; an unconfirmed copy keeps it.
    for copy in [
        key(KeyCode::Char('c'), KeyModifiers::SUPER),
        key(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        key(KeyCode::Insert, KeyModifiers::CONTROL),
    ]
    .map(Some)
    .into_iter()
    .chain([None])
    {
        app.event(mouse(DOWN, column, row), &tx);
        app.event(mouse(DRAG, column + 4, row), &tx);
        app.event(mouse(UP, column + 4, row), &tx);
        assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply"));
        app.update(Update::Copied(Ok(Delivery::Clipboard)));
        match copy {
            Some(copy) => {
                app.key(copy, &tx);
            }
            None => {
                app.event(mouse(right, column + 20, row), &tx);
            }
        }
        assert_eq!(copied_text(&mut rx).as_deref(), Some("Reply"));
        app.update(Update::Copied(Ok(Delivery::Terminal)));
        assert!(app.selection.bounds().is_some());
    }
    // Esc drops the selection rather than reaching the chat.
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert_eq!(app.selection.bounds(), None);
}

#[test]
fn focus_loss_drops_the_hover_on_a_search_label() {
    use crossterm::event::Event;
    let (mut app, mut terminal) = fullscreen_chat(3, 100, 20);
    let (tx, _rx) = mpsc::channel(4);
    app.key(
        key(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        &tx,
    );
    assert!(app.search.is_some());
    redraw(&mut app, &mut terminal);
    let row = find_row(&terminal, "↓ Enter");
    let column = screen(&terminal)[usize::from(row)]
        .chars()
        .position(|ch| ch == '↓')
        .unwrap() as u16;
    let underlined = |terminal: &Terminal<TestBackend>| {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width).any(|x| buffer[(x, row)].modifier.contains(Modifier::UNDERLINED))
    };
    assert_eq!(
        app.event(mouse(MouseEventKind::Moved, column, row), &tx),
        (false, true)
    );
    redraw(&mut app, &mut terminal);
    assert!(underlined(&terminal));
    assert_eq!(app.event(Event::FocusLost, &tx), (false, true));
    redraw(&mut app, &mut terminal);
    assert!(!underlined(&terminal));
    assert_eq!(app.event(Event::FocusLost, &tx), (false, false));
}

#[test]
fn a_selection_follows_its_text_to_other_rows_and_goes_when_the_text_does() {
    let before = lines(&["alpha", "bravo charlie", "⠋ running", "delta echo"]);
    let rows = Rows::new(&before, 20);
    let mut selection = dragged(&rows, point(1, 6), point(3, 4));
    assert_eq!(
        selection.text(&rows).as_deref(),
        Some("charlie\n⠋ running\ndelta")
    );
    selection.hold(&rows);
    // Rows added above move it with its text, and a spinner inside it may move on.
    let after = lines(&[
        "new one",
        "new two",
        "alpha",
        "bravo charlie",
        "⠙ running",
        "delta echo",
    ]);
    let rows = Rows::new(&after, 20);
    selection.follow(&rows);
    assert_eq!(
        selection.text(&rows).as_deref(),
        Some("charlie\n⠙ running\ndelta")
    );
    // The same rows keep it in place.
    selection.hold(&rows);
    selection.follow(&rows);
    assert_eq!(selection.bounds().map(|bounds| bounds.0.row), Some(3));
    // When its text is gone, it goes, so a later copy cannot take other text.
    let gone = lines(&["new one", "something else"]);
    selection.hold(&rows);
    selection.follow(&Rows::new(&gone, 20));
    assert_eq!(selection.bounds(), None);
    // So it does at another width, while a drag in progress keeps its place.
    let rows = Rows::new(&before, 20);
    let mut selection = dragged(&rows, point(1, 6), point(3, 4));
    selection.hold(&rows);
    selection.follow(&Rows::new(&before, 30));
    assert_eq!(selection.bounds(), None);
    let mut selection = Selection::default();
    selection.press(point(1, 6), &rows, Instant::now());
    assert!(selection.drag(point(3, 4), &rows));
    selection.hold(&rows);
    selection.follow(&Rows::new(&gone, 20));
    assert!(selection.bounds().is_some());
}

#[test]
fn a_running_shell_card_on_screen_copies_without_its_borders_or_spinner() {
    let (mut app, mut terminal) = fullscreen_chat(1, 60, 24);
    let branch = app.branch.clone().unwrap();
    app.update_shell(UserShellRecord {
        request: UserShellRequest {
            id: CommandId::new(),
            session_id: branch.session_id,
            branch_id: branch.id,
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
    });
    redraw(&mut app, &mut terminal);
    let (tx, mut rx) = mpsc::channel(4);
    let top = find_row(&terminal, "$ make check");
    let bottom = find_row(&terminal, "Running...");
    app.event(mouse(DOWN, 0, top - 1), &tx);
    app.event(mouse(DRAG, 59, bottom + 1), &tx);
    app.event(mouse(UP, 59, bottom + 1), &tx);
    assert_eq!(
        copied_text(&mut rx).as_deref(),
        Some("$ make check\nfirst output\n  second output")
    );
}
