use super::*;
use crate::app::{
    Update,
    tests::{attached, fullscreen_chat, key, redraw, running, screen, wheel},
};
use crossterm::event::{Event, KeyCode, KeyModifiers};

fn press(app: &mut App, tx: &mpsc::Sender<Action>, code: KeyCode) {
    assert!(!app.key(key(code, KeyModifiers::NONE), tx));
}

fn open(
    app: &mut App,
    tx: &mpsc::Sender<Action>,
    rx: &mut mpsc::Receiver<Action>,
) -> oneshot::Sender<Result<ObserverSettings, String>> {
    app.editor.set_text("/observer").unwrap();
    press(app, tx, KeyCode::Enter);
    let Ok(Action::ObserverSettings {
        session_id,
        change: None,
        reply,
    }) = rx.try_recv()
    else {
        panic!("expected a settings read");
    };
    assert_eq!(session_id, app.session.as_ref().unwrap().id);
    assert!(app.dialog_open() && app.editor.is_empty());
    reply
}

fn load(app: &mut App, tx: &mpsc::Sender<Action>, rx: &mut mpsc::Receiver<Action>) {
    open(app, tx, rx)
        .send(Ok(ObserverSettings::default()))
        .unwrap();
    assert!(app.poll_observer());
}

#[test]
fn observer_save_is_separate_from_a_pending_turn_receipt() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    app.update(Update::Run(Some(running(&app))));
    app.pending = true;
    load(&mut app, &tx, &mut rx);
    for code in [
        KeyCode::Right,
        KeyCode::Down,
        KeyCode::End,
        KeyCode::Right,
        KeyCode::Left,
        KeyCode::Enter,
        KeyCode::Enter,
    ] {
        press(&mut app, &tx, code);
    }
    let Ok(Action::ObserverSettings {
        session_id,
        change: Some(settings),
        reply,
    }) = rx.try_recv()
    else {
        panic!("expected a save");
    };
    assert_eq!(session_id, app.session.as_ref().unwrap().id);
    assert!(settings.enabled);
    assert_eq!(settings.context_percent, 49);
    assert!(app.dialog_open() && app.pending && app.is_working());
    reply.send(Ok(settings)).unwrap();
    assert!(app.poll_observer());
    assert!(app.status.contains("49%"));
    assert!(!app.dialog_open() && app.pending && app.is_working());
    assert!(rx.try_recv().is_err());
}

#[test]
fn observer_click_and_drag_fit_a_narrow_chat_and_cancel_discards_the_edit() {
    let (mut app, mut terminal) = fullscreen_chat(0, 20, 12);
    let (tx, mut rx) = mpsc::channel(4);
    load(&mut app, &tx, &mut rx);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    let row = rows
        .iter()
        .position(|line| line.contains("Context 10%"))
        .unwrap() as u16;
    assert!(rows[usize::from(row)].contains('●'));
    let down = MouseEventKind::Down(MouseButton::Left);
    let drag = MouseEventKind::Drag(MouseButton::Left);
    for event in [
        wheel(down, 2, row - 1),
        wheel(down, LEFT, row),
        wheel(drag, 19, row),
    ] {
        assert_eq!(app.event(event, &tx), (false, true));
    }
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("Enabled on") && rows.contains("Context 50%"),
        "{rows}"
    );
    press(&mut app, &tx, KeyCode::Home);
    press(&mut app, &tx, KeyCode::Left);
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("Context  1%"));
    app.event(Event::Paste("hidden".into()), &tx);
    press(&mut app, &tx, KeyCode::Esc);
    assert!(app.editor.is_empty() && !app.dialog_open());
    assert!(rx.try_recv().is_err());
}

#[test]
fn cancelled_and_stale_observer_reads_cannot_reopen_a_dialog() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    let cancelled = open(&mut app, &tx, &mut rx);
    press(&mut app, &tx, KeyCode::Esc);
    let failed = open(&mut app, &tx, &mut rx);
    assert!(cancelled.is_closed());
    failed.send(Err("Service busy".into())).unwrap();
    assert!(app.poll_observer());
    assert!(!app.dialog_open() && app.status.contains("Service busy"));
    let late = open(&mut app, &tx, &mut rx);
    app.update(Update::Picker(Vec::new()));
    assert!(late.is_closed());
    assert!(!app.poll_observer());
    assert!(rx.try_recv().is_err());
}

#[test]
fn observer_hints_and_controls_follow_the_keymap() {
    let mut app = attached();
    app.set_keymap(Keymap::test_bindings(&[
        (TuiEditorCursorRight, "f2"),
        (TuiSelectConfirm, "f3"),
        (TuiSelectCancel, "f4"),
    ]));
    let (tx, mut rx) = mpsc::channel(4);
    load(&mut app, &tx, &mut rx);
    press(&mut app, &tx, KeyCode::Right);
    press(&mut app, &tx, KeyCode::Enter);
    let dialog = app.input.observer.as_mut().unwrap();
    assert_eq!(dialog.draft, Some(ObserverSettings::default()));
    let rows = dialog.rows(80, 10, &app.keymap);
    let hints = rows.last().unwrap().to_string();
    for key in ["f2", "f3", "f4"] {
        assert!(hints.contains(key), "{hints}");
    }
    press(&mut app, &tx, KeyCode::F(2));
    assert!(app.input.observer.as_ref().unwrap().draft.unwrap().enabled);
    press(&mut app, &tx, KeyCode::F(4));
    assert!(!app.dialog_open() && rx.try_recv().is_err());
}

#[test]
fn observer_requires_a_saved_parent_for_settings_and_questions() {
    for ephemeral in [false, true] {
        let mut app = attached();
        app.ephemeral = ephemeral;
        if !ephemeral {
            app.session.as_mut().unwrap().parent_id = Some(SessionId::new());
        }
        let (tx, mut rx) = mpsc::channel(4);
        for text in ["/observer", "/observer Review the plan"] {
            app.editor.set_text(text).unwrap();
            press(&mut app, &tx, KeyCode::Enter);
            assert!(app.status.contains("saved parent"));
            assert!(!app.dialog_open());
            assert_eq!(app.editor.text(), text);
            assert!(rx.try_recv().is_err());
        }
    }
}

#[test]
fn observer_address_is_one_ordinary_prompt_or_steer() {
    let text = "/observer /stop or keep going?";
    assert!(crate::prompt_template_name(text).is_none());
    for working in [false, true] {
        let mut app = attached();
        if working {
            app.update(Update::Run(Some(running(&app))));
        }
        let (tx, mut rx) = mpsc::channel(4);
        for ch in text.chars() {
            press(&mut app, &tx, KeyCode::Char(ch));
        }
        press(&mut app, &tx, KeyCode::Enter);
        match rx.try_recv().unwrap() {
            Action::Submit { text: sent, .. } if !working => assert_eq!(sent, text),
            Action::QueueInput { text: sent, .. } if working => assert_eq!(sent, text),
            _ => panic!("expected one parent message"),
        }
        assert!(rx.try_recv().is_err());
        assert!(app.editor.is_empty() && !app.dialog_open());
    }
}
