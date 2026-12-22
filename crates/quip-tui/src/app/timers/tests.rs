use super::*;
use crate::app::{
    Update,
    render::Clock,
    tests::{attached, fullscreen_chat, key, redraw, running, screen, wheel},
};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use quip_types::{MailboxSummary, SessionId};
use std::time::Duration;

fn scheduled(name: &str) -> WakeTimer {
    WakeTimer {
        invocation: ToolInvocationId::new(),
        name: name.into(),
        prompt: format!("Check {name}"),
        next_at: 841_000,
        every_seconds: Some(840),
    }
}

fn show(app: &mut App, wake_timers: Vec<WakeTimer>) {
    app.update(Update::MailboxSummary {
        session_id: app.session.as_ref().unwrap().id,
        summary: Some(Box::new(MailboxSummary {
            wake_timers,
            ..Default::default()
        })),
    });
}

fn press(app: &mut App, tx: &mpsc::Sender<Action>, code: KeyCode) {
    assert!(!app.key(key(code, KeyModifiers::NONE), tx));
}

#[test]
fn wake_countdown_shows_the_next_timer_and_leaves_chat_available() {
    let (mut app, mut terminal) = fullscreen_chat(0, 96, 18);
    let clock = |now_ms| Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms,
    };
    let (tx, mut rx) = mpsc::channel(4);
    assert!(!app.refresh_wake_clock());
    app.clock = clock(1_000);
    let later = WakeTimer {
        every_seconds: None,
        next_at: 901_000,
        ..scheduled("later")
    };
    let first = scheduled("monitor");
    show(&mut app, vec![later.clone(), first.clone()]);
    assert!(app.refresh_wake_clock());
    assert!(app.standalone_timer().is_none());
    assert!(!app.is_working());
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("Wake in 14m 00s · monitor · every 14m · +1 · /timers"),
        "{rows}"
    );
    assert!(!rows.contains("Waiting on a timer"));
    app.clock = clock(2_001);
    assert!(app.wake_label(33).unwrap().starts_with("Wake in 13m 59s"));
    for width in 0..100 {
        assert!(app.wake_label(width).unwrap().width() <= width);
    }
    app.clock = clock(841_000);
    assert!(app.wake_label(80).unwrap().starts_with("Wake due"));
    app.editor.set_text("A normal message").unwrap();
    press(&mut app, &tx, KeyCode::Enter);
    assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, .. }) if text == "A normal message"));
    assert_eq!(app.wake_timers(), [later, first]);
    assert!(rx.try_recv().is_err());
    show(&mut app, vec![]);
    assert!(!app.refresh_wake_clock());
    assert_eq!(app.wake_label(80), None);
}

#[test]
fn clicking_the_wake_row_preserves_the_draft_and_escape_only_closes_the_menu() {
    let (mut app, mut terminal) = fullscreen_chat(0, 90, 24);
    let (tx, mut rx) = mpsc::channel(4);
    app.update(Update::Run(Some(running(&app))));
    app.editor.set_text("a draft").unwrap();
    show(&mut app, vec![scheduled("monitor")]);
    redraw(&mut app, &mut terminal);
    let row = screen(&terminal)
        .iter()
        .position(|line| line.contains("/timers"))
        .unwrap();
    let click = wheel(MouseEventKind::Down(MouseButton::Left), 4, row as u16);
    assert_eq!(app.event(click, &tx), (false, true));
    assert!(app.dialog_open());
    app.event(Event::Paste("hidden".into()), &tx);
    press(&mut app, &tx, KeyCode::Esc);
    assert!(!app.dialog_open());
    assert_eq!(app.editor.text(), "a draft");
    assert!(app.is_working());
    assert!(rx.try_recv().is_err());
}

#[test]
fn wake_picker_tracks_the_invocation_while_rows_move_and_rejects_replacement() {
    let (mut app, mut terminal) = fullscreen_chat(0, 90, 24);
    let (tx, mut rx) = mpsc::channel(4);
    app.clock = Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 1_000,
    };
    let mut monitor = scheduled("monitor");
    let second = WakeTimer {
        prompt: "Check dashboard\nagain\x1b[2J".into(),
        every_seconds: None,
        next_at: 901_000,
        ..scheduled("report")
    };
    show(&mut app, vec![monitor.clone(), second.clone()]);
    app.editor.set_text("/timers").unwrap();
    press(&mut app, &tx, KeyCode::Enter);
    assert!(app.refresh_wake_clock());
    press(&mut app, &tx, KeyCode::Down);
    monitor.next_at += 840_000;
    show(&mut app, vec![second, monitor.clone()]);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    for expected in [
        "Wake timers",
        "→ report · in 15m 00s · once",
        "Check dashboard again",
        "monitor · in 28m 00s · every 14m",
    ] {
        assert!(rows.contains(expected), "missing {expected} in {rows}");
    }
    assert!(!rows.contains('\x1b'));
    press(&mut app, &tx, KeyCode::Enter);
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("→ Keep timer"));
    press(&mut app, &tx, KeyCode::Down);
    show(&mut app, vec![scheduled("report"), monitor]);
    press(&mut app, &tx, KeyCode::Enter);
    assert!(!app.dialog_open());
    assert!(app.status.contains("changed"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn command_and_picker_cancel_only_the_selected_wake_even_during_a_turn() {
    for picker in [false, true] {
        let mut app = attached();
        let session_id = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(4);
        let first = scheduled("first");
        let second = scheduled("second");
        app.update(Update::Run(Some(running(&app))));
        show(&mut app, vec![first.clone(), second.clone()]);
        if picker {
            app.editor.set_text("/timers").unwrap();
            press(&mut app, &tx, KeyCode::Enter);
            assert!(app.wake_picker_wheel(true));
            press(&mut app, &tx, KeyCode::Enter);
            press(&mut app, &tx, KeyCode::Down);
        } else {
            app.editor.set_text("/timers cancel sec").unwrap();
            press(&mut app, &tx, KeyCode::Enter);
            assert!(rx.try_recv().is_err());
            assert_eq!(app.editor.text(), "/timers cancel sec");
            app.editor.set_text("/timers cancel second").unwrap();
        }
        press(&mut app, &tx, KeyCode::Enter);
        let Ok(Action::CancelWakeTimer(timer)) = rx.try_recv() else {
            panic!("missing cancellation");
        };
        assert_eq!(
            timer,
            Timer {
                session_id,
                invocation: second.invocation
            }
        );
        assert!(app.editor.is_empty() && app.pending);
        app.update(Update::WakeTimerCancelled {
            timer: Timer {
                session_id: SessionId::new(),
                ..timer
            },
            cancelled: true,
        });
        assert!(app.pending);
        assert_eq!(app.wake_timers().len(), 2);
        app.update(Update::WakeTimerCancelled {
            timer,
            cancelled: true,
        });
        assert!(!app.pending);
        assert_eq!(app.wake_timers(), [first]);
        assert!(app.is_working());
        assert!(rx.try_recv().is_err());
    }
}
