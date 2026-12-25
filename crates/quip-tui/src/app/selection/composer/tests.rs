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
fn a_draft_drag_shows_a_short_copy_hint_until_release_or_focus_loss() {
    let (mut app, mut terminal) = chat("alpha beta gamma", 20, 0);
    let (tx, mut rx) = mpsc::channel(4);
    let (column, row) = cell(&terminal, "beta");
    let original = screen(&terminal)[18].clone();
    let drag = |app: &mut App, terminal: &mut Terminal<TestBackend>, x| {
        app.event(mouse(DOWN, x, row), &tx);
        app.event(mouse(DRAG, x + 4, row), &tx);
        redraw(app, terminal);
        assert_eq!(screen(terminal)[18].trim_end(), "Release to copy");
        assert_eq!(cell(terminal, "beta"), (column, row));
    };
    drag(&mut app, &mut terminal, column);
    assert!(rx.try_recv().is_err());
    app.event(mouse(UP, column + 4, row), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "beta"));
    redraw(&mut app, &mut terminal);
    assert_eq!(screen(&terminal)[18], original);
    assert_eq!(app.editor.selected_text(), Some("beta"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    drag(&mut app, &mut terminal, 0);
    assert_eq!(app.event(Event::FocusLost, &tx), (false, true));
    redraw(&mut app, &mut terminal);
    assert_eq!(screen(&terminal)[18], original);
    app.event(mouse(UP, 4, row), &tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn cut_hint_on_draft_drags_respects_bindings_and_available_space() {
    use crate::keymap::{Action::*, Keymap};
    use unicode_width::UnicodeWidthStr;
    for automatic in [true, false] {
        let (mut app, mut terminal) = chat("alpha beta gamma", 80, 0);
        app.preferences.ui.copy_on_select = automatic;
        let (tx, mut rx) = mpsc::channel(4);
        let (col, row) = cell(&terminal, "beta");
        app.event(mouse(DOWN, col, row), &tx);
        app.event(mouse(DRAG, col + 4, row), &tx);
        redraw(&mut app, &mut terminal);
        let copy = if automatic {
            "Release to copy to clipboard"
        } else {
            "Ctrl+C to copy selection"
        };
        let both = format!("{copy} · Ctrl+X to cut");
        assert_eq!(screen(&terminal)[18].trim_end(), both);
        assert_eq!(
            app.selection_hint(both.width()).as_deref(),
            Some(both.as_str())
        );
        assert_eq!(app.selection_hint(both.width() - 1).as_deref(), Some(copy));
        assert_eq!(cell(&terminal, "beta"), (col, row));
        for binding in [(AppMessageCopy, ""), (AppToolsExpand, "ctrl+x")] {
            app.set_keymap(Keymap::test_bindings(&[binding]));
            assert_eq!(app.selection_hint(80).as_deref(), Some(copy));
            assert!(!app.keymap.hotkeys(true).contains("`Ctrl+X` | Cut"));
        }
        if !automatic {
            app.set_keymap(Keymap::test_bindings(&[(TuiInputCopy, "ctrl+x")]));
            assert_eq!(app.selection_hint(80).as_deref(), Some("Ctrl+X to cut"));
            app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "beta"));
            app.update(Update::Copied(Ok(Delivery::Clipboard)));
            assert_eq!(app.editor.text(), "alpha  gamma");
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn ctrl_x_cuts_a_selected_word_when_copy_on_select_is_off() {
    let (mut app, terminal) = chat("one two/three four", 60, 0);
    app.preferences.ui.copy_on_select = false;
    let (tx, mut rx) = mpsc::channel(4);
    let at = cell(&terminal, "two/three");
    click(&mut app, &tx, (at.0 + 1, at.1));
    click(&mut app, &tx, (at.0 + 1, at.1));
    assert_eq!(app.editor.selected_text(), Some("two/three"));
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "two/three"));
    assert_eq!(app.editor.text(), "one two/three four");
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(app.editor.text(), "one  four");
    assert_eq!(app.editor.cursor(), 4);
    assert_eq!(app.editor.selection(), None);
    assert_eq!(app.flashes.last().unwrap().text(), "Cut to clipboard");
    app.editor.undo();
    assert_eq!(app.editor.text(), "one two/three four");
    // Right click still copies without removal.
    app.editor.select(4, 13);
    let right = MouseEventKind::Down(MouseButton::Right);
    app.event(mouse(right, at.0, at.1), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "two/three"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(app.editor.text(), "one two/three four");
    assert_eq!(app.editor.selection(), None);
}

#[test]
fn cut_reuses_a_pending_or_queued_mouse_release_and_undo_restores_the_selection_text() {
    for clicks in [2, 3] {
        let (mut app, terminal) = chat("one two three\nnext", 60, 0);
        let (tx, mut rx) = mpsc::channel(8);
        let at = cell(&terminal, "two");
        for _ in 0..clicks {
            click(&mut app, &tx, at);
        }
        app.key(key(KeyCode::Char('x'), KeyModifiers::SUPER), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "two"));
        assert!(rx.try_recv().is_err());
        if clicks == 3 {
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(rx.try_recv().is_err());
            assert_eq!(app.editor.selected_text(), Some("one two three\n"));
            app.worker_update(Update::Copied(Ok(Delivery::Clipboard)), &tx);
            assert_eq!(app.editor.text(), "one two three\nnext");
            // The normal worker tick may also dispatch background reads.
            let mut writes = Vec::new();
            while let Ok(action) = rx.try_recv() {
                if let Action::CopyText(text) = action {
                    writes.push(text);
                }
            }
            assert_eq!(writes, ["one two three\n"]);
        }
        app.worker_update(Update::Copied(Ok(Delivery::Clipboard)), &tx);
        assert_eq!(
            app.editor.text(),
            if clicks == 3 {
                "next"
            } else {
                "one  three\nnext"
            }
        );
        assert!(!app.copying.in_progress());
        app.editor.undo();
        assert_eq!(app.editor.text(), "one two three\nnext");
    }
}

#[test]
fn cut_keyboard_selection_is_grapheme_safe_and_works_in_both_layouts() {
    for fullscreen in [true, false] {
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::SUPER] {
            let (mut app, _) = chat("ok\n漢👩‍💻", 60, 2);
            app.fullscreen = fullscreen;
            let (tx, mut rx) = mpsc::channel(4);
            for _ in 0..3 {
                app.key(key(KeyCode::Left, KeyModifiers::SHIFT), &tx);
            }
            assert_eq!(app.editor.selected_text(), Some("\n漢👩‍💻"));
            app.key(key(KeyCode::Char('x'), modifiers), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "\n漢👩‍💻"));
            app.update(Update::Copied(Ok(Delivery::Clipboard)));
            assert_eq!(app.editor.text(), "ok");
            assert_eq!(app.editor.cursor(), 2);
            app.editor.undo();
            assert_eq!(app.editor.text(), "ok\n漢👩‍💻");
        }
    }
}

#[test]
fn cut_keeps_the_selection_if_the_clipboard_cannot_confirm_delivery() {
    for fullscreen in [true, false] {
        let (mut app, _) = chat("draft words", 60, 0);
        app.fullscreen = fullscreen;
        let (tx, mut rx) = mpsc::channel(1);
        app.editor.select(5, 0);
        let cut = key(KeyCode::Char('x'), KeyModifiers::CONTROL);
        for delivery in [Ok(Delivery::Terminal), Err("refused".into())] {
            app.key(cut, &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "draft"));
            app.update(Update::Copied(delivery));
            assert_eq!(app.editor.text(), "draft words");
            assert_eq!(app.editor.selected_text(), Some("draft"));
            if !fullscreen {
                assert!(!app.status.is_empty());
            }
        }
        assert_eq!(
            app.flashes.last().unwrap().text(),
            "Cut failed · draft kept"
        );
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.selected_text(), Some("draft"));
        drop(rx);
        app.key(cut, &tx);
        assert!(!app.copying.in_progress());
        assert_eq!(app.editor.selected_text(), Some("draft"));
        assert_eq!(
            app.flashes.last().unwrap().text(),
            "Cut failed · draft kept"
        );
        if !fullscreen {
            assert_eq!(app.status, "Cut failed · draft kept");
        }
    }
}

#[test]
fn cut_confirmation_does_not_delete_a_different_draft_or_a_new_selection() {
    for change in 0..5 {
        let (mut app, _) = chat("one two", 60, 0);
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.select(0, 3);
        app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "one"));
        match change {
            0 => app.editor.select(4, 7),
            1 => app.editor.select(0, 3),
            2 => app.session.as_mut().unwrap().id = quip_types::SessionId::new(),
            3 => app.branch.as_mut().unwrap().id = quip_types::BranchId::new(),
            _ => app.editor.insert("new").unwrap(),
        }
        let saved = (app.editor.text().to_owned(), app.editor.selection());
        app.update(Update::Copied(Ok(Delivery::Clipboard)));
        assert_eq!(app.editor.text(), saved.0);
        assert_eq!(app.editor.selection(), saved.1);
    }
}

#[test]
fn cut_respects_unbound_ctrl_x_and_reassigned_cmd_x() {
    use crate::keymap::{Action::*, Keymap};
    let (mut app, _) = chat("one two", 60, 0);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (AppMessageCopy, ""),
        (TuiEditorCursorLineStart, "super+x"),
    ]));
    app.editor.select(4, 7);
    app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
    assert_eq!(app.editor.selected_text(), Some("two"));
    app.key(key(KeyCode::Char('x'), KeyModifiers::SUPER), &tx);
    assert_eq!(app.editor.cursor(), 0);
    assert_eq!(app.editor.text(), "one two");
    assert!(rx.try_recv().is_err());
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
    // The right edge and logo are outside the editable area.
    for col in 49..60 {
        click(&mut app, &tx, (col, beta.1));
        assert_eq!(after_cursor(&app), "mma");
    }
    for _ in 0..3 {
        click(&mut app, &tx, (48, beta.1));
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

#[test]
fn a_wide_character_wrapped_to_a_row_start_takes_a_click_on_either_cell() {
    for padding in [0, 2] {
        let (mut app, mut terminal) = chat("", 30, padding);
        let layout = usize::from(app.view.composer.as_ref().unwrap().size.0);
        // The wide character does not fit in the last cell of the first row.
        let text = format!("{}界尾", "x".repeat(layout - 1));
        app.editor.set_text(&text).unwrap();
        redraw(&mut app, &mut terminal);
        let (tx, _rx) = mpsc::channel(4);
        let (column, row) = cell(&terminal, "界");
        assert_eq!(column, u16::from(padding), "{:#?}", screen(&terminal));
        for cells in 0..2 {
            app.editor.set_text(&text).unwrap();
            // Each a first click, not a double click.
            app.composer_pointer = ComposerPointer::default();
            click(&mut app, &tx, (column + cells, row));
            assert_eq!(after_cursor(&app), "界尾");
        }
        // The blank cell it left at the end of the row above is past that row's end.
        app.composer_pointer = ComposerPointer::default();
        click(&mut app, &tx, (column + layout as u16 - 1, row - 1));
        assert_eq!(after_cursor(&app), "界尾");
    }
}

#[test]
fn a_click_closes_the_completion_menu_so_enter_completes_nothing() {
    let (mut app, mut terminal) = chat("", 60, 0);
    let (tx, _rx) = mpsc::channel(8);
    for ch in "/mod".chars() {
        app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert!(app.input.menu.open());
    redraw(&mut app, &mut terminal);
    // The editor's row, above the menu's commands.
    let row = screen(&terminal)
        .iter()
        .position(|row| {
            row.split_once('│')
                .is_some_and(|(draft, _)| draft.trim_end() == "/mod")
        })
        .unwrap() as u16;
    click(&mut app, &tx, (1, row));
    assert!(!app.input.menu.open());
    assert_eq!(after_cursor(&app), "mod");
    // Enter takes the text as typed, an unknown command, and runs no other.
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.editor.text(), "/mod");
    assert!(
        app.status.starts_with("Unknown command /mod"),
        "{}",
        app.status
    );
    assert!(app.models.modal.is_none());
}

#[test]
fn copy_keys_and_escape_leave_dialogs_and_search_their_keys() {
    let (mut app, mut terminal) = chat("draft words", 60, 0);
    let (tx, mut rx) = mpsc::channel(8);
    let draft = cell(&terminal, "draft");
    app.event(mouse(DOWN, draft.0, draft.1), &tx);
    app.event(mouse(DRAG, draft.0 + 5, draft.1), &tx);
    app.event(mouse(UP, draft.0 + 5, draft.1), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "draft"));
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    // The rename dialog replaces the editor, which drops its selection, and takes Ctrl+C.
    app.rename_dialog = Some(crate::editor::Editor::new());
    redraw(&mut app, &mut terminal);
    assert_eq!(app.editor.selection(), None);
    app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx);
    assert!(app.rename_dialog.is_none());
    assert!(rx.try_recv().is_err());
    // With search open, Escape closes search and leaves a transcript selection alone.
    redraw(&mut app, &mut terminal);
    let reply = cell(&terminal, "Reply 01 line one");
    app.event(mouse(DOWN, reply.0, reply.1), &tx);
    app.event(mouse(DRAG, reply.0 + 4, reply.1), &tx);
    app.event(mouse(UP, reply.0 + 4, reply.1), &tx);
    assert!(rx.try_recv().is_ok());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    let selected = app.selection.bounds();
    app.key(
        key(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        &tx,
    );
    assert!(app.search.is_some());
    redraw(&mut app, &mut terminal);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.search.is_none());
    assert_eq!(app.selection.bounds(), selected);
    // Once the editor takes keys again, Escape drops the selection.
    redraw(&mut app, &mut terminal);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert_eq!(app.selection.bounds(), None);
    // And an editor selection's.
    app.editor.select(0, 5);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert_eq!(app.editor.selection(), None);
    assert_eq!(app.editor.text(), "draft words");
}

#[test]
fn a_triple_click_copies_its_line_after_the_word_copy_still_running() {
    let (mut app, terminal) = chat("one two/three four\nsecond line", 60, 0);
    let (tx, mut rx) = mpsc::channel(8);
    let at = cell(&terminal, "two/three");
    for _ in 0..3 {
        click(&mut app, &tx, (at.0 + 2, at.1));
    }
    assert_eq!(app.editor.selected_text(), Some("one two/three four\n"));
    // The word's copy went out; the line waits for it, then replaces it.
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "two/three"));
    assert!(rx.try_recv().is_err());
    app.worker_update(Update::Copied(Ok(Delivery::Clipboard)), &tx);
    let mut copied = Vec::new();
    while let Ok(action) = rx.try_recv() {
        if let Action::CopyText(text) = action {
            copied.push(text);
        }
    }
    assert_eq!(copied, ["one two/three four\n"]);
    assert!(app.flashes.is_empty());
}

#[test]
fn an_editor_selection_draws_the_cursor_underlined_beside_it() {
    let (mut app, mut terminal) = chat("alpha beta gamma", 60, 0);
    let (tx, _rx) = mpsc::channel(4);
    let beta = cell(&terminal, "beta");
    app.event(mouse(DOWN, beta.0, beta.1), &tx);
    app.event(mouse(DRAG, beta.0 + 7, beta.1), &tx);
    app.event(mouse(UP, beta.0 + 7, beta.1), &tx);
    assert_eq!(app.editor.selected_text(), Some("beta ga"));
    redraw(&mut app, &mut terminal);
    let buffer = terminal.backend().buffer();
    let reversed: String = (0..60)
        .filter(|&x| buffer[(x, beta.1)].modifier.contains(Modifier::REVERSED))
        .map(|x| buffer[(x, beta.1)].symbol().to_owned())
        .collect();
    assert_eq!(reversed, "beta ga");
    let cursor = &buffer[(beta.0 + 7, beta.1)];
    assert_eq!(cursor.symbol(), "m");
    assert!(cursor.modifier.contains(Modifier::UNDERLINED));
}

#[test]
fn cut_cannot_edit_a_protected_field_or_copy_from_it() {
    let (mut app, _) = chat("one two", 60, 0);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.select(0, 3);
    let cut = key(KeyCode::Char('x'), KeyModifiers::CONTROL);
    app.key(cut, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "one"));
    app.protected.feedback = Some(crate::terminal::input::Feedback::Blocked);
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(app.editor.text(), "one two");
    app.key(cut, &tx);
    app.key(key(KeyCode::Char('x'), KeyModifiers::SUPER), &tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn holding_ctrl_x_does_not_overwrite_the_cut_with_the_last_reply() {
    let (mut app, _) = chat("one two", 60, 0);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.select(0, 3);
    let mut cut = key(KeyCode::Char('x'), KeyModifiers::CONTROL);
    app.key(cut, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "one"));
    // A second C0 byte can arrive on either side of the clipboard reply.
    app.key(cut, &tx);
    assert!(rx.try_recv().is_err());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    assert_eq!(app.editor.text(), " two");
    app.key(cut, &tx);
    assert!(rx.try_recv().is_err());
    cut.kind = crossterm::event::KeyEventKind::Repeat;
    app.key(cut, &tx);
    assert!(rx.try_recv().is_err());

    // Moving the cursor ends the gesture. The normal copy shortcut works.
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyLastAssistant(..))));
}

#[test]
fn cut_blocks_an_early_submit_including_queued_input_and_shell_commands() {
    use super::super::super::tests::running;
    for (prefix, submit, busy) in [
        ("keep", KeyModifiers::NONE, false),
        ("!echo", KeyModifiers::NONE, false),
        ("steer", KeyModifiers::NONE, true),
        ("follow", KeyModifiers::ALT, true),
    ] {
        let draft = format!("{prefix} discard");
        let (mut app, _) = chat(&draft, 80, 0);
        if busy {
            app.run = Some(running(&app));
        }
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.select(prefix.len(), draft.len());
        app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == " discard"));
        let enter = key(KeyCode::Enter, submit);
        app.key(enter, &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.text(), draft);
        assert_eq!(app.editor.selected_text(), Some(" discard"));
        app.update(Update::Copied(Ok(Delivery::Clipboard)));
        assert_eq!(app.editor.text(), prefix);
        assert!(rx.try_recv().is_err());
        if !prefix.starts_with('!') {
            app.key(enter, &tx);
            match rx.try_recv().unwrap() {
                Action::Submit { text, .. } if !busy => assert_eq!(text, prefix),
                Action::QueueInput { text, .. } if busy => assert_eq!(text, prefix),
                _ => panic!("expected only the remaining draft"),
            }
        }
    }
}

#[test]
fn cut_refusal_requires_a_selection_change_before_submitting_the_original_text() {
    let (mut app, _) = chat("keep draft", 80, 0);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.select(0, 4);
    app.key(key(KeyCode::Char('x'), KeyModifiers::SUPER), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "keep"));
    app.update(Update::Copied(Ok(Delivery::Terminal)));
    let enter = key(KeyCode::Enter, KeyModifiers::NONE);
    app.key(enter, &tx);
    assert!(rx.try_recv().is_err());
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &tx);
    app.key(enter, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Submit {text, ..}) if text == "keep draft"));
}

#[test]
fn cut_during_first_attach_cannot_submit_or_delete_the_original_selection() {
    let (mut app, _) = chat("keep draft", 80, 0);
    let session = app.session.take().unwrap();
    let branch = app.branch.take().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.select(5, 10);
    app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "draft"));
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session),
        branch,
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    let enter = key(KeyCode::Enter, KeyModifiers::NONE);
    app.key(enter, &tx);
    assert!(rx.try_recv().is_err());
    app.update(Update::Copied(Ok(Delivery::Clipboard)));
    app.key(enter, &tx);
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.selected_text(), Some("draft"));
    assert_eq!(app.editor.text(), "keep draft");
}
