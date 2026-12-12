use super::super::super::tests::{fullscreen_chat, key, redraw, screen, wheel};
use super::*;
use crate::{network::Update, terminal::Delivery};
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use ratatui::{Terminal, backend::TestBackend, style::Modifier};

const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
    wheel(kind, column, row)
}

/// A fullscreen chat whose editor holds `text`, drawn `width` columns wide.
fn chat(text: &str, width: u16, padding: u8) -> (App, Terminal<TestBackend>) {
    let (mut app, mut terminal) = fullscreen_chat(2, width, 20);
    app.preferences.ui.editor_padding_x = padding;
    app.editor.set_text(text).unwrap();
    redraw(&mut app, &mut terminal);
    (app, terminal)
}

/// The screen cell where `needle` starts.
fn cell(terminal: &Terminal<TestBackend>, needle: &str) -> (u16, u16) {
    let rows = screen(terminal);
    let row = rows
        .iter()
        .rposition(|row| row.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} is not on screen: {rows:#?}"));
    let byte = rows[row].find(needle).unwrap();
    let column = unicode_width::UnicodeWidthStr::width(&rows[row][..byte]);
    (column as u16, row as u16)
}

fn click(app: &mut App, tx: &mpsc::Sender<Action>, (column, row): (u16, u16)) {
    app.event(mouse(DOWN, column, row), tx);
    app.event(mouse(UP, column, row), tx);
}

/// The editor's text after its cursor.
fn after_cursor(app: &App) -> &str {
    &app.editor.text()[app.editor.cursor()..]
}

#[test]
fn a_click_in_the_editor_moves_its_cursor_over_wraps_wide_characters_and_padding() {
    for padding in [0, 2] {
        // 30 columns wrap the first line; the second holds wide characters.
        let (mut app, mut terminal) = chat(
            "first line of the prompt that wraps here\n漢字 and more",
            30,
            padding,
        );
        let (tx, _rx) = mpsc::channel(4);
        let (column, row) = cell(&terminal, "wraps");
        click(&mut app, &tx, (column + 1, row));
        assert_eq!(after_cursor(&app), "raps here\n漢字 and more");
        // The second cell of 漢 puts the cursor before it.
        let (column, row) = cell(&terminal, "漢");
        click(&mut app, &tx, (column + 1, row));
        assert_eq!(after_cursor(&app), "漢字 and more");
        // Past the end of a row, even in the right padding, the cursor goes to its end.
        click(&mut app, &tx, (29, row));
        assert_eq!(after_cursor(&app), "");
        // A click in the left padding goes to the row's start, and the cursor is drawn there.
        let (_, first) = cell(&terminal, "first line");
        if padding > 0 {
            click(&mut app, &tx, (0, first));
            assert_eq!(app.editor.cursor(), 0);
        }
        redraw(&mut app, &mut terminal);
        let (column, row) = cell(&terminal, "line of");
        click(&mut app, &tx, (column, row));
        redraw(&mut app, &mut terminal);
        let buffer = terminal.backend().buffer();
        assert!(buffer[(column, row)].modifier.contains(Modifier::REVERSED));
        assert_eq!(
            after_cursor(&app),
            "line of the prompt that wraps here\n漢字 and more"
        );
    }
}

#[test]
fn double_and_triple_clicks_and_drags_select_in_the_editor_and_copy_on_release() {
    let (mut app, mut terminal) = chat("one two/three four\nsecond line", 60, 0);
    let (tx, mut rx) = mpsc::channel(4);
    let at = cell(&terminal, "two/three");
    click(&mut app, &tx, (at.0 + 1, at.1));
    assert_eq!(app.editor.selected_text(), None);
    // A second click on the same word selects it, joined across `/` as in the transcript.
    app.event(mouse(DOWN, at.0 + 2, at.1), &tx);
    assert_eq!(app.editor.selected_text(), Some("two/three"));
    app.event(mouse(UP, at.0 + 2, at.1), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "two/three"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    // The third selects the logical line with its newline.
    app.event(mouse(DOWN, at.0 + 2, at.1), &tx);
    assert_eq!(app.editor.selected_text(), Some("one two/three four\n"));
    // A drag after it extends by lines.
    let second = cell(&terminal, "second");
    app.event(mouse(DRAG, second.0, second.1), &tx);
    assert_eq!(
        app.editor.selected_text(),
        Some("one two/three four\nsecond line")
    );
    app.event(mouse(UP, second.0, second.1), &tx);
    assert!(rx.try_recv().is_ok());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    // The selection is drawn reversed and stays; typing replaces it.
    redraw(&mut app, &mut terminal);
    let buffer = terminal.backend().buffer();
    assert!(
        buffer[(second.0 + 1, second.1)]
            .modifier
            .contains(Modifier::REVERSED)
    );
    app.key(key(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    assert_eq!(app.editor.text(), "x");

    // A plain drag selects from the press, and a click past a row's end places the cursor
    // without selecting.
    app.editor.set_text("alpha beta gamma").unwrap();
    redraw(&mut app, &mut terminal);
    let beta = cell(&terminal, "beta");
    app.event(mouse(DOWN, beta.0, beta.1), &tx);
    app.event(mouse(DRAG, beta.0 + 7, beta.1), &tx);
    app.event(mouse(UP, beta.0 + 7, beta.1), &tx);
    assert_eq!(app.editor.selected_text(), Some("beta ga"));
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "beta ga"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    app.key(key(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.editor.text(), "alpha mma");
    for _ in 0..3 {
        click(&mut app, &tx, (50, beta.1));
    }
    assert_eq!(app.editor.selected_text(), None);
    assert_eq!(after_cursor(&app), "");
}

#[test]
fn editor_and_transcript_selections_drop_each_other_and_copy_keys_take_either() {
    let (mut app, terminal) = chat("draft words", 60, 0);
    let (tx, mut rx) = mpsc::channel(4);
    let draft = cell(&terminal, "draft");
    let reply = cell(&terminal, "Reply 01 line one");
    app.event(mouse(DOWN, reply.0, reply.1), &tx);
    app.event(mouse(DRAG, reply.0 + 4, reply.1), &tx);
    app.event(mouse(UP, reply.0 + 4, reply.1), &tx);
    assert!(rx.try_recv().is_ok());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert!(app.selection.bounds().is_some());
    // A press in the editor drops the transcript's selection.
    app.event(mouse(DOWN, draft.0, draft.1), &tx);
    app.event(mouse(DRAG, draft.0 + 5, draft.1), &tx);
    assert_eq!(app.selection.bounds(), None);
    app.event(mouse(UP, draft.0 + 5, draft.1), &tx);
    assert!(rx.try_recv().is_ok());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    // A right click or a copy key copies the editor's selection; a confirmed copy clears it.
    let right = MouseEventKind::Down(MouseButton::Right);
    app.event(mouse(right, draft.0, draft.1), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "draft"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(app.editor.selected_text(), None);
    // Shift+click in the editor does nothing, as in Codex.
    let shifted = crossterm::event::MouseEvent {
        kind: DOWN,
        column: draft.0 + 3,
        row: draft.1,
        modifiers: KeyModifiers::SHIFT,
    };
    let cursor = app.editor.cursor();
    assert_eq!(app.event(Event::Mouse(shifted), &tx), (false, false));
    assert_eq!(app.editor.cursor(), cursor);
    // A press in the transcript drops the editor's selection.
    app.editor.select(0, 5);
    app.event(mouse(DOWN, reply.0, reply.1), &tx);
    assert_eq!(app.editor.selection(), None);
    // Regular mode leaves the mouse to the terminal.
    app.fullscreen = false;
    let before = app.editor.cursor();
    click(&mut app, &tx, draft);
    assert_eq!(app.editor.cursor(), before);
}
