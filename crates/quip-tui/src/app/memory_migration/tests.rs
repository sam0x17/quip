use super::*;
use crate::app::{
    Update,
    tests::{attached, fullscreen_chat, key, redraw, running, screen, wheel},
};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use quip_types::{McpReload, ResourceInventory, ResourceReload};

const PROMPT: &str = "Read this chat's saved history.\nKeep the user's durable preferences.";

fn offer(app: &mut App, text: &str) -> SessionId {
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::Resources {
        session_id,
        inventory: ResourceInventory {
            memory_migration: Some(text.into()),
            ..Default::default()
        },
    });
    session_id
}

fn press(app: &mut App, tx: &mpsc::Sender<Action>, code: KeyCode) {
    assert!(!app.key(key(code, KeyModifiers::NONE), tx));
}

#[test]
fn memory_migration_is_passive_and_leaving_preserves_the_draft() {
    let (mut app, mut terminal) = fullscreen_chat(0, 96, 20);
    let (tx, mut rx) = mpsc::channel(4);
    app.update(Update::Run(Some(running(&app))));
    offer(&mut app, PROMPT);
    redraw(&mut app, &mut terminal);
    let row = screen(&terminal)
        .iter()
        .position(|s| s.contains("New Quip upgrade migration available · F9 to view"))
        .unwrap();
    let rule = "─".repeat(96);
    assert_eq!(screen(&terminal)[row - 1], rule);
    assert_eq!(screen(&terminal)[row + 1], rule);
    press(&mut app, &tx, KeyCode::Char('1'));
    app.event(
        wheel(MouseEventKind::Down(MouseButton::Left), 4, row as u16),
        &tx,
    );
    assert!(app.dialog_open());
    app.event(Event::Paste("must not enter the draft".into()), &tx);
    press(&mut app, &tx, KeyCode::Esc);
    assert!(!app.dialog_open());
    press(&mut app, &tx, KeyCode::F(9));
    redraw(&mut app, &mut terminal);
    let lines = screen(&terminal);
    let index = |label: &str| lines.iter().position(|s| s.contains(label)).unwrap();
    assert_eq!(lines[index("Quip upgrade") - 1], rule);
    assert!(lines[index("Read this chat") - 1].starts_with("── Agent prompt ─"));
    assert_eq!(lines[index("→ Later") - 1], rule);
    assert_eq!(lines.last().unwrap(), &rule);
    let rows = screen(&terminal).join("\n");
    for text in PROMPT.lines().chain(["→ Later", "Run", "Skip"]) {
        assert!(rows.contains(text), "missing {text} in {rows}");
    }
    press(&mut app, &tx, KeyCode::Enter);
    assert!(!app.dialog_open());
    assert!(app.migration_available());
    assert!(app.is_working());
    assert_eq!(app.editor.text(), "1");
    assert!(rx.try_recv().is_err());
}

#[test]
fn memory_migration_pins_the_prompt_and_only_sends_an_explicit_choice_once() {
    for run in [true, false] {
        let (mut app, mut terminal) = fullscreen_chat(0, 90, 20);
        let (tx, mut rx) = mpsc::channel(4);
        let id = offer(&mut app, PROMPT);
        app.editor.set_text("continued draft").unwrap();
        press(&mut app, &tx, KeyCode::F(9));
        redraw(&mut app, &mut terminal);
        press(&mut app, &tx, KeyCode::Down);
        if !run {
            press(&mut app, &tx, KeyCode::Down);
        }
        let mut repeat = key(KeyCode::Enter, KeyModifiers::NONE);
        repeat.kind = KeyEventKind::Repeat;
        app.key(repeat, &tx);
        assert!(rx.try_recv().is_err());
        press(&mut app, &tx, KeyCode::Enter);
        assert!(
            matches!(rx.try_recv(), Ok(Action::DecideMemoryMigration {session_id, prompt, run: requested}) if session_id == id && prompt == PROMPT && requested == run)
        );
        assert!(!app.dialog_open());
        for answered in [false, true] {
            if answered {
                app.update(Update::MemoryMigration {
                    session_id: id,
                    result: Ok(run.then(AgentId::new)),
                });
                assert!(app.status.contains(if run { "started" } else { "skipped" }));
            }
            offer(&mut app, PROMPT);
            press(&mut app, &tx, KeyCode::F(9));
            assert!(!app.dialog_open());
            assert!(!app.migration_available());
            assert!(rx.try_recv().is_err());
            assert_eq!(app.editor.text(), "continued draft");
        }
    }
}

#[test]
fn memory_migration_allows_retry_when_reload_confirms_a_new_offer() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(16);
    let id = offer(&mut app, PROMPT);
    app.migration.pending = Some(id);
    app.update(Update::MemoryMigration {
        session_id: id,
        result: Ok(Some(AgentId::new())),
    });
    // A late read cannot re-open the offer while the reviewer is running.
    offer(&mut app, PROMPT);
    assert!(!app.migration_available());

    assert!(app.start_reload(&tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(chat)) if chat == id));
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceReload {
            inventory: ResourceInventory {
                memory_migration: Some(PROMPT.into()),
                ..Default::default()
            },
            mcp: McpReload::Unavailable,
            settings: None,
        }),
    });
    assert!(app.poll_reload(&tx));
    assert!(app.migration_available());
    press(&mut app, &tx, KeyCode::F(9));
    assert!(app.migration.review.is_some());
    while let Ok(action) = rx.try_recv() {
        assert!(!matches!(action, Action::DecideMemoryMigration { .. }));
    }
}

#[test]
fn memory_migration_pages_through_the_entire_prompt_and_rejects_a_stale_decision() {
    let (mut app, mut terminal) = fullscreen_chat(0, 48, 14);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[(AppMemoryMigration, "f8")]));
    offer(&mut app, &format!("{}\nlast line", "summary\n".repeat(15)));
    assert!(app.migration_label(45).unwrap().contains("F8"));
    press(&mut app, &tx, KeyCode::F(9));
    assert!(!app.dialog_open());
    press(&mut app, &tx, KeyCode::F(8));
    redraw(&mut app, &mut terminal);
    assert!(!screen(&terminal).join("\n").contains("last line"));
    for _ in 0..10 {
        press(&mut app, &tx, KeyCode::PageDown);
    }
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("last line"));
    press(&mut app, &tx, KeyCode::Down);
    offer(&mut app, "new instructions");
    press(&mut app, &tx, KeyCode::Enter);
    assert!(app.status.contains("changed"));
    assert!(rx.try_recv().is_err());
    assert!(app.migration_available());
}

#[test]
fn memory_migration_never_approves_a_hidden_or_shortened_prompt() {
    let (mut app, mut terminal) = fullscreen_chat(0, 28, 5);
    let (tx, mut rx) = mpsc::channel(4);
    offer(&mut app, "Read this.\x1b[2JKeep the rest.");
    press(&mut app, &tx, KeyCode::F(9));
    assert!(!app.dialog_open());
    assert!(app.status.contains("cannot display"));
    offer(&mut app, PROMPT);
    press(&mut app, &tx, KeyCode::F(9));
    redraw(&mut app, &mut terminal);
    press(&mut app, &tx, KeyCode::Down);
    press(&mut app, &tx, KeyCode::Enter);
    assert!(app.dialog_open());
    press(&mut app, &tx, KeyCode::Esc);
    assert!(!app.dialog_open());
    assert!(rx.try_recv().is_err());
}

#[test]
fn memory_migration_refusals_and_late_replies_do_not_affect_other_chats() {
    let mut app = attached();
    let id = offer(&mut app, PROMPT);
    app.migration.pending = Some(id);
    app.update(Update::MemoryMigration {
        session_id: id,
        result: Err("Busy".into()),
    });
    assert_eq!(app.status, "Busy");
    assert!(app.migration_available());
    app.migration.pending = Some(id);
    let other = SessionId::new();
    app.session.as_mut().unwrap().id = other;
    offer(&mut app, PROMPT);
    app.status = "Another chat".into();
    app.update(Update::MemoryMigration {
        session_id: id,
        result: Ok(None),
    });
    assert_eq!(app.status, "Another chat");
    assert!(app.migration_available());
    app.ephemeral = true;
    assert!(!app.migration_available());
    app.ephemeral = false;
    app.session.as_mut().unwrap().parent_id = Some(id);
    assert!(!app.migration_available());
}
