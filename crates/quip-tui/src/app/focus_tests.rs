use super::super::tests::attached;
use super::*;
use ratatui::style::{Color, Stylize};
use ratatui::text::Span;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

/// An attached app whose focus is on a tool box that is not drawn.
fn focused() -> App {
    let mut app = attached();
    app.focus = Some(Focus {
        item: Item::Tool("call_00".into()),
        from: None,
        row: 0,
        reveal: Reveal::No,
    });
    app
}

#[test]
fn esc_and_alt_o_leave_focus_and_take_the_key() {
    for (code, modifiers) in [
        (KeyCode::Esc, KeyModifiers::NONE),
        (KeyCode::Char('o'), KeyModifiers::ALT),
    ] {
        let mut app = focused();
        assert!(
            app.focus_key(key(code, modifiers)),
            "{code:?} {modifiers:?}"
        );
        assert!(app.focus.is_none(), "{code:?} {modifiers:?}");
    }
}

#[test]
fn modified_keys_leave_focus_and_go_on_as_usual() {
    for (code, modifiers) in [
        // The exact action matcher leaves Alt+Shift+O available as a separate binding.
        (KeyCode::Char('o'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        (KeyCode::Up, KeyModifiers::SHIFT),
        (KeyCode::Down, KeyModifiers::ALT),
        (KeyCode::Enter, KeyModifiers::SHIFT),
        (KeyCode::Esc, KeyModifiers::ALT),
        (KeyCode::Char(' '), KeyModifiers::CONTROL),
        (
            KeyCode::Char('o'),
            KeyModifiers::ALT | KeyModifiers::CONTROL,
        ),
        (KeyCode::Char('o'), KeyModifiers::CONTROL),
        (KeyCode::Char('x'), KeyModifiers::NONE),
        (KeyCode::Tab, KeyModifiers::NONE),
    ] {
        let mut app = focused();
        assert!(
            !app.focus_key(key(code, modifiers)),
            "{code:?} {modifiers:?}"
        );
        assert!(app.focus.is_none(), "{code:?} {modifiers:?}");
    }
}

#[test]
fn focus_on_an_item_that_is_gone_ends_when_no_item_is_drawn() {
    let mut app = focused();
    assert!(app.focus_key(key(KeyCode::Down, KeyModifiers::NONE)));
    assert!(app.focus.is_none());
    let mut app = focused();
    assert!(app.focus_key(key(KeyCode::Char(' '), KeyModifiers::SHIFT)));
    assert!(app.focus.is_none());
}

#[test]
fn a_selector_over_the_chat_ends_focus_without_taking_the_key() {
    let mut app = focused();
    app.screen = Screen::Picker;
    assert!(!app.focus_allowed());
    assert!(!app.focus_key(key(KeyCode::Up, KeyModifiers::NONE)));
    assert!(app.focus.is_none());
}

#[test]
fn a_missing_directorys_question_over_the_chat_ends_focus_without_taking_the_key() {
    let mut app = focused();
    let session_id = app.session.as_ref().unwrap().id;
    app.ask_directory(Box::new(crate::network::DirectoryQuestion::for_tests(
        session_id,
        "/gone/project",
        "/here",
        false,
    )));
    assert!(!app.focus_allowed());
    assert!(!app.focus_key(key(KeyCode::Up, KeyModifiers::NONE)));
    assert!(app.focus.is_none());
}

#[test]
fn select_takes_the_background_of_boxes_and_keeps_the_text_colors() {
    let selected = Style::new().bg(Color::Blue);
    let mut line = Line::from(vec![
        Span::raw("plain").red(),
        Span::raw("boxed").green().on_dark_gray(),
    ]);
    select(&mut line, selected);
    assert_eq!(line.style.bg, Some(Color::Blue));
    assert_eq!(line.spans[0].style.bg, None);
    assert_eq!(line.spans[0].style.fg, Some(Color::Red));
    assert_eq!(line.spans[1].style.bg, Some(Color::Blue));
    assert_eq!(line.spans[1].style.fg, Some(Color::Green));
}

#[test]
fn select_reverses_the_line_without_a_background_role() {
    let mut line = Line::from(vec![Span::raw("row").red()]);
    select(&mut line, Style::new());
    assert!(line.style.add_modifier.contains(Modifier::REVERSED));
    assert_eq!(line.spans[0].style.fg, Some(Color::Red));
}
