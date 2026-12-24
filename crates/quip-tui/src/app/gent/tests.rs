use super::*;
use crate::app::{
    Update,
    frame_trace::Frames,
    tests::{attached, key, running, screen},
};
use crossterm::event::KeyModifiers;
use quip_types::{BranchId, MailboxSummary};
use ratatui::{Terminal, backend::TestBackend};

fn offer(app: &mut App, authorize: bool) -> GentSecretReview {
    let session_id = app.session.as_ref().unwrap().id;
    let mut request = GentSecretReview {
        id: CommandId::new(),
        purpose: "API integration".into(),
        request_id: CommandId::new().to_string(),
        chat_id: SessionId::new().to_string(),
        registration_generation: 12,
        node_id: SessionId::new().to_string(),
        node_name: "fixture-host".into(),
        recipient: Some(SessionId::new().to_string()),
        expires_at: 0,
        authorize,
    };
    request.expires_at = request
        .request_id
        .parse::<CommandId>()
        .unwrap()
        .0
        .get_timestamp()
        .unwrap()
        .to_unix()
        .0
        + 300;
    // The same run can move from a recipient review to private entry.
    if app.run.is_none() {
        app.update(Update::Run(Some(running(app))));
    }
    app.update(Update::MailboxSummary {
        session_id,
        summary: Some(Box::new(MailboxSummary {
            gent_secret: Some(Box::new(request.clone())),
            ..Default::default()
        })),
    });
    request
}

fn draw(app: &mut App, height: u16) -> String {
    app.fullscreen = true;
    let mut terminal = Terminal::new(TestBackend::new(96, height)).unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let mut frames = Frames::new(None);
    app.draw_tick(&tx, &mut frames, true, |app, frames, dirty| {
        frames.draw(&mut terminal, app, dirty).unwrap();
        Ok(())
    })
    .unwrap();
    screen(&terminal).join("\n")
}

fn press(code: KeyCode) -> Event {
    Event::Key(key(code, KeyModifiers::NONE))
}

fn settled(app: &mut App) {
    let at = app.gent.deadline().expect("waiting for idle input");
    app.gent.check_idle(at, true);
}

fn local_offer(tx: &mpsc::Sender<Action>) -> (App, CommandId) {
    let mut app = attached();
    app.paths = Some(quip_runtime::RuntimePaths::new("/fixture", "/fixture/config").unwrap());
    let request = offer(&mut app, false);
    app.event(Event::FocusGained, tx);
    let panel = draw(&mut app, 28);
    assert!(panel.contains("gent secret enter") && !panel.contains("F10"));
    let check = app.gent_check().unwrap();
    assert!(matches!(check, Check::Offer(id) if id == request.id));
    app.gent_checked(check, Some(gent::Target::fixture("/dev/a")), tx);
    // The old frame was manual only, even though preflight has since succeeded.
    app.event(press(KeyCode::F(10)), tx);
    assert!(app.gent_check().is_none());
    assert!(draw(&mut app, 28).contains("F10 open Gent here"));
    (app, request.id)
}

#[test]
fn explicit_open_requires_a_visible_shortcut_and_the_original_terminal() {
    let (tx, mut rx) = mpsc::channel(4);
    let (mut app, review_id) = local_offer(&tx);
    app.event(press(KeyCode::F(10)), &tx);
    let check = app.gent_check().unwrap();
    assert!(matches!(check, Check::Open(id) if id == review_id));
    assert!(rx.try_recv().is_err());
    app.gent_checked(check, Some(gent::Target::fixture("/dev/a")), &tx);
    assert!(
        matches!(rx.try_recv(), Ok(Action::GentDecision { review, decision: GentSecretDecision::Open, .. }) if review == review_id)
    );
    assert!(app.gent.take_target(review_id).is_some());
    assert!(app.gent.take_target(review_id).is_none());
}

#[test]
fn changed_or_unavailable_terminal_keeps_manual_entry_without_claiming_open() {
    for target in [None, Some(gent::Target::fixture("/dev/b"))] {
        let (tx, mut rx) = mpsc::channel(4);
        let (mut app, review_id) = local_offer(&tx);
        app.event(press(KeyCode::F(10)), &tx);
        let check = app.gent_check().unwrap();
        app.gent_checked(check, target, &tx);
        assert!(app.gent.target(review_id).is_none());
        let panel = draw(&mut app, 28);
        assert!(panel.contains("gent secret enter") && !panel.contains("F10"));
        app.event(press(KeyCode::F(10)), &tx);
        assert!(app.gent_check().is_none());
        assert!(rx.try_recv().is_err());
        app.event(press(KeyCode::F(8)), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::GentDecision { review, decision: GentSecretDecision::Done, .. }) if review == review_id)
        );
    }
}

#[test]
fn losing_focus_clears_the_shortcut_and_requires_a_new_preflight() {
    let (tx, mut rx) = mpsc::channel(4);
    let (mut app, id) = local_offer(&tx);
    app.event(press(KeyCode::F(10)), &tx);
    app.event(Event::FocusLost, &tx);
    assert!(app.gent.target(id).is_none());
    assert!(app.gent_check().is_none());
    app.event(Event::FocusGained, &tx);
    app.event(press(KeyCode::F(10)), &tx);
    assert!(rx.try_recv().is_err());
    assert!(!draw(&mut app, 28).contains("F10"));
    assert!(matches!(app.gent_check(), Some(Check::Offer(review)) if review == id));
}

#[test]
fn remote_entry_always_shows_manual_host_and_cannot_launch_or_accept_text() {
    let mut app = attached();
    let mut paths = quip_runtime::RuntimePaths::new("/fixture", "/fixture/config").unwrap();
    paths.remote = true;
    app.paths = Some(paths);
    app.editor.set_text("preserved draft").unwrap();
    let request = offer(&mut app, false);
    let rows = draw(&mut app, 28);
    for label in [
        "fixture-host",
        "API integration",
        "private file",
        "F8 done",
        request.recipient.as_deref().unwrap(),
        &format!("gent secret enter {}", request.request_id),
    ] {
        assert!(rows.contains(label), "missing {label} in {rows}");
    }
    assert!(!rows.contains("F10"));
    let (tx, mut rx) = mpsc::channel(4);
    for event in [
        press(KeyCode::F(10)),
        press(KeyCode::Enter),
        Event::Paste("discard me".into()),
        press(KeyCode::Char('a')),
    ] {
        app.event(event, &tx);
    }
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.text(), "preserved draft");
    app.event(press(KeyCode::F(8)), &tx);
    assert!(
        matches!(rx.try_recv(), Ok(Action::GentDecision {review, decision:GentSecretDecision::Done, ..}) if review == request.id)
    );
    assert!(!draw(&mut app, 28).contains("Gent Secrets"));
}

#[test]
fn only_a_complete_focused_authorization_frame_can_approve_once() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    let request = offer(&mut app, true);
    app.event(press(KeyCode::F(6)), &tx);
    assert!(draw(&mut app, 4).contains("Enlarge"));
    app.event(press(KeyCode::F(6)), &tx);
    let rows = draw(&mut app, 28);
    assert!(rows.contains("F6 authorize") && !rows.contains("gent secret enter"));
    app.event(Event::FocusLost, &tx);
    app.event(press(KeyCode::F(6)), &tx);
    app.event(Event::FocusGained, &tx);
    app.event(press(KeyCode::F(6)), &tx);
    draw(&mut app, 28);
    let mut held = key(KeyCode::F(6), KeyModifiers::NONE);
    held.kind = KeyEventKind::Repeat;
    app.event(Event::Key(held), &tx);
    app.event(press(KeyCode::Enter), &tx);
    assert!(rx.try_recv().is_err());
    app.event(press(KeyCode::F(6)), &tx);
    app.event(press(KeyCode::Enter), &tx);
    assert!(rx.try_recv().is_err());
    assert!(draw(&mut app, 28).contains("Enter to confirm"));
    app.event(press(KeyCode::F(6)), &tx);
    assert!(rx.try_recv().is_err());
    app.event(press(KeyCode::Enter), &tx);
    assert!(
        matches!(rx.try_recv(), Ok(Action::GentDecision {review, decision:GentSecretDecision::Allow, ..}) if review == request.id)
    );
    assert!(!draw(&mut app, 28).contains("Gent Secrets"));
}

#[test]
fn stale_authority_and_buffered_input_cannot_proceed() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(8);
    offer(&mut app, true);
    draw(&mut app, 28);
    let request = offer(&mut app, true);
    app.event(press(KeyCode::F(6)), &tx);
    assert!(rx.try_recv().is_err());
    app.attachments.queue(press(KeyCode::Enter)).unwrap();
    assert!(app.gent_available().is_none());
    app.attachments.cancel();
    assert!(app.gent_available().is_some());
    app.gent.opening = Some(request.id);
    app.event(Event::FocusLost, &tx);
    app.event(Event::FocusGained, &tx);
    assert!(app.gent.interrupted);
    app.gent_finished(app.session.as_ref().unwrap().id, request.id, false);
    app.event(Event::Paste("unconsumed tail".into()), &tx);
    app.event(press(KeyCode::Enter), &tx);
    assert!(app.editor.is_empty());
    assert!(rx.try_recv().is_err());
    app.event(press(KeyCode::Esc), &tx);
    assert!(app.gent.busy());
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to resume"));
    app.event(press(KeyCode::Esc), &tx);
    app.event(Event::Paste("another tail".into()), &tx);
    assert!(app.editor.is_empty());
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to resume"));
    app.event(press(KeyCode::Esc), &tx);
    settled(&mut app);
    draw(&mut app, 28);
    assert!(!app.gent.busy());
    app.branch.as_mut().unwrap().id = BranchId::new();
    assert!(app.gent_available().is_none());
}

#[test]
fn only_public_ids_and_single_line_labels_reach_the_manual_command() {
    let mut app = attached();
    let good = offer(&mut app, false);
    let now = good.expires_at - 300;
    assert!(valid_review(&good, now));
    for change in 0..5 {
        let mut review = good.clone();
        match change {
            0 => review.request_id.push_str(" && echo"),
            1 => review.node_name.push('\n'),
            2 => review.recipient = Some("device\u{202e}".into()),
            3 => review.expires_at += 1,
            _ => review.purpose.push('\r'),
        }
        assert!(!valid_review(&review, now));
    }
    assert!(!valid_review(&good, good.expires_at));
}

#[test]
fn transfer_confirmation_requires_the_same_unobscured_recipient() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    offer(&mut app, true);
    draw(&mut app, 28);
    app.event(press(KeyCode::F(6)), &tx);
    assert!(draw(&mut app, 28).contains("Enter to confirm"));
    offer(&mut app, true);
    assert!(!draw(&mut app, 28).contains("Enter to confirm"));
    app.event(press(KeyCode::Enter), &tx);
    app.screen_flash("Copying", std::time::Duration::from_secs(5));
    app.event(press(KeyCode::F(6)), &tx);
    draw(&mut app, 28);
    assert!(app.gent.visible.is_none());
    assert!(app.gent.confirming.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn refused_open_needs_a_fresh_focused_frame_before_resuming() {
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(4);
    let review = offer(&mut app, false);
    app.gent.opening = Some(review.id);
    app.gent.decided = Some(review.id);
    app.gent_finished(app.session.as_ref().unwrap().id, review.id, false);
    app.event(press(KeyCode::Esc), &tx);
    app.event(Event::FocusLost, &tx);
    draw(&mut app, 28);
    app.event(press(KeyCode::Esc), &tx);
    app.event(Event::FocusGained, &tx);
    app.event(press(KeyCode::Esc), &tx);
    app.event(press(KeyCode::Char('a')), &tx);
    assert!(app.editor.is_empty());
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to resume"));
    app.event(press(KeyCode::Esc), &tx);
    app.event(press(KeyCode::Char('b')), &tx);
    draw(&mut app, 28);
    assert!(app.editor.is_empty());
    assert!(app.gent.busy());
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to resume"));
    app.event(press(KeyCode::Esc), &tx);
    assert!(app.gent.reader_paused() && app.gent.needs_probe());
    settled(&mut app);
    draw(&mut app, 28);
    assert!(!app.gent.busy());
    app.event(press(KeyCode::Char('c')), &tx);
    assert_eq!(app.editor.text(), "c");
}

#[test]
fn queued_escape_and_a_delayed_paste_cannot_reopen_the_editor_on_a_redraw() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("existing draft").unwrap();
    app.gent.handed_off(true);
    app.gent.require_resume();

    // Even if the display throttle lets a frame through, a queued Esc
    // before the idle interval and the first complete prompt is inert.
    let first = app.gent.deadline().unwrap();
    app.gent.check_idle(first - Duration::from_millis(1), true);
    assert!(!draw(&mut app, 28).contains("Esc to resume"));
    app.event(press(KeyCode::Esc), &tx);
    assert!(!app.gent.reader_paused());
    settled(&mut app);
    app.event(press(KeyCode::Esc), &tx);
    assert!(!app.gent.reader_paused());
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to resume"));

    app.event(press(KeyCode::Esc), &tx);
    assert!(app.gent.reader_paused() && app.gent.needs_probe());
    for _ in 0..3 {
        draw(&mut app, 28);
        assert!(app.gent.busy());
    }
    // A suffix arriving after Esc is found by the final decoder check.
    // Resume the stream solely to discard that input and ask again.
    app.gent.check_idle(app.gent.deadline().unwrap(), false);
    assert!(!app.gent.reader_paused());
    app.event(Event::Paste("late suffix".into()), &tx);
    app.event(press(KeyCode::Enter), &tx);
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to retry"));
    assert_eq!(app.editor.text(), "existing draft");
    assert!(rx.try_recv().is_err());

    app.event(press(KeyCode::Esc), &tx);
    assert!(app.gent.needs_probe());
    settled(&mut app);
    assert!(app.gent.busy());
    draw(&mut app, 28);
    assert!(!app.gent.busy());
    app.event(press(KeyCode::Char('!')), &tx);
    assert_eq!(app.editor.text(), "existing draft!");
}

#[test]
fn a_plain_terminal_without_focus_evidence_only_offers_manual_entry() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    app.paths = Some(quip_runtime::RuntimePaths::new("/fixture", "/fixture/config").unwrap());
    let review = offer(&mut app, false);
    draw(&mut app, 28);
    let check = app.gent_check().unwrap();
    app.gent_checked(check, Some(gent::Target::fixture("/dev/a")), &tx);
    let manual = draw(&mut app, 28);
    assert!(manual.contains(&review.request_id));
    assert!(!manual.contains("F10"));
    app.event(press(KeyCode::F(10)), &tx);
    assert!(app.gent_check().is_none());
    assert!(app.event(Event::FocusGained, &tx).1);
    assert!(draw(&mut app, 28).contains("F10 open"));
    app.event(press(KeyCode::F(10)), &tx);
    let check = app.gent_check().unwrap();
    // The same terminal name after suspension no longer proves ownership.
    app.before_terminal_stop();
    app.gent_checked(check, Some(gent::Target::fixture("/dev/a")), &tx);
    assert!(!draw(&mut app, 28).contains("F10"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_refused_launch_keeps_the_bound_manual_command_only_until_resume() {
    for spawned in [false, true] {
        let (tx, mut rx) = mpsc::channel(4);
        let (mut app, id) = local_offer(&tx);
        let session = app.session.as_ref().unwrap().id;
        let request_id = app.gent_available().unwrap().request_id.clone();
        app.event(press(KeyCode::F(10)), &tx);
        let check = app.gent_check().unwrap();
        app.gent_checked(check, Some(gent::Target::fixture("/dev/a")), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::GentDecision {
                decision: GentSecretDecision::Open,
                ..
            })
        ));
        app.before_terminal_stop();
        app.gent.handed_off(spawned);
        app.gent_finished(session, id, true);
        settled(&mut app);
        let resume = draw(&mut app, 28);
        assert_eq!(resume.contains("fixture-host"), !spawned);
        assert_eq!(
            resume.contains(&format!("gent secret enter {request_id}")),
            !spawned
        );
        assert!(!resume.contains("F10"));
        app.event(press(KeyCode::Esc), &tx);
        settled(&mut app);
        assert!(!draw(&mut app, 28).contains(&request_id));
        assert!(app.gent.fallback.is_none() && !app.gent.busy());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn missing_cursor_reports_allow_a_quiet_detach_without_reopening_the_editor() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    app.editor.set_text("existing draft").unwrap();
    let detach = || Event::Key(key(KeyCode::Char('d'), KeyModifiers::CONTROL));
    app.gent.handed_off(true);
    app.gent.require_resume();
    settled(&mut app);
    assert!(!draw(&mut app, 28).contains("Ctrl+D"));
    app.event(press(KeyCode::Esc), &tx);
    assert!(app.gent.needs_probe());
    assert!(!app.gent.check_idle(app.gent.deadline().unwrap(), false));
    // A queued Ctrl+D is inert until the user has seen the new choices.
    app.event(detach(), &tx);
    assert!(!app.gent.check_idle(app.gent.deadline().unwrap(), true));
    assert!(draw(&mut app, 28).contains("Ctrl+D to detach"));
    app.event(detach(), &tx);
    app.event(Event::Paste("delayed paste".into()), &tx);
    assert!(!app.gent.check_idle(app.gent.deadline().unwrap(), true));
    assert!(draw(&mut app, 28).contains("Ctrl+D to detach"));
    app.event(detach(), &tx);
    assert!(!app.gent.needs_probe());
    assert!(app.gent.reader_paused());
    let deadline = app.gent.deadline().unwrap();
    for _ in 0..3 {
        assert!(draw(&mut app, 28).contains("Waiting for input"));
        assert_eq!(app.gent.deadline(), Some(deadline));
    }
    assert!(app.gent.check_idle(deadline, true));
    assert!(app.gent.busy());
    assert_eq!(app.editor.text(), "existing draft");
    assert!(rx.try_recv().is_err());
}

#[test]
fn signals_during_open_and_resume_keep_the_terminal_private() {
    let (tx, mut rx) = mpsc::channel(4);
    let (mut app, id) = local_offer(&tx);
    let session = app.session.as_ref().unwrap().id;
    app.event(press(KeyCode::F(10)), &tx);
    let check = app.gent_check().unwrap();
    app.gent_checked(check, Some(gent::Target::fixture("/dev/a")), &tx);
    assert!(rx.try_recv().is_ok());
    assert!(app.gent.intercept_signal());
    assert!(app.gent.interrupted && app.gent.target(id).is_none());
    app.gent_finished(session, id, false);
    settled(&mut app);
    draw(&mut app, 28);
    app.event(press(KeyCode::Esc), &tx);
    assert!(app.gent.intercept_signal());
    app.event(Event::Paste("discarded".into()), &tx);
    settled(&mut app);
    draw(&mut app, 28);
    assert!(app.gent.busy() && !app.input.suspend);
    assert!(app.editor.is_empty());
    assert!(rx.try_recv().is_err());
}

#[test]
fn manual_decisions_drain_buffered_input_until_a_fresh_frame() {
    use GentSecretDecision::{Allow, Done, Skip};
    for (decision, confirm) in [
        (Done, KeyCode::F(8)),
        (Skip, KeyCode::Esc),
        (Allow, KeyCode::Enter),
    ] {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        app.editor.set_text("existing draft").unwrap();
        let review = offer(&mut app, decision == Allow);
        assert!(draw(&mut app, 28).contains("Gent Secrets"));
        if decision == Allow {
            app.event(press(KeyCode::F(6)), &tx);
            assert!(draw(&mut app, 28).contains("Enter to confirm"));
        }
        app.event(press(confirm), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::GentDecision { review: id, decision: actual, .. })
                if id == review.id && actual == decision
        ));
        // Retiring the mailbox offer must not expose the old editor.
        app.update(Update::MailboxSummary {
            session_id: app.session.as_ref().unwrap().id,
            summary: None,
        });
        app.event(Event::Paste("discard me".into()), &tx);
        app.event(press(KeyCode::Enter), &tx);
        assert!(draw(&mut app, 28).contains("Waiting for input"));
        assert!(app.gent.needs_probe());
        assert!(!app.gent.reader_paused());
        // A key arriving after the idle check still precedes the new frame.
        settled(&mut app);
        app.event(press(KeyCode::Char('x')), &tx);
        assert!(app.gent.busy());
        assert!(draw(&mut app, 28).contains("Waiting for input"));
        settled(&mut app);
        assert!(draw(&mut app, 28).contains("existing draft"));
        assert!(!app.gent.busy());
        assert_eq!(app.editor.text(), "existing draft");
        assert!(rx.try_recv().is_err());
        app.event(press(KeyCode::Char('!')), &tx);
        assert_eq!(app.editor.text(), "existing draft!");
    }
}

#[test]
fn an_unverified_manual_return_needs_a_new_escape_after_the_paste() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    offer(&mut app, false);
    draw(&mut app, 28);
    app.event(press(KeyCode::F(8)), &tx);
    rx.try_recv().unwrap();
    app.update(Update::MailboxSummary {
        session_id: app.session.as_ref().unwrap().id,
        summary: None,
    });
    // The decoder reported no complete event but the cursor check failed.
    assert!(app.gent.needs_probe());
    assert!(!app.gent.check_idle(app.gent.deadline().unwrap(), false));
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to resume"));
    app.event(Event::Paste("synthetic tail".into()), &tx);
    app.event(press(KeyCode::Enter), &tx);
    assert!(app.editor.is_empty() && rx.try_recv().is_err());
    settled(&mut app);
    assert!(draw(&mut app, 28).contains("Esc to resume"));
    app.event(press(KeyCode::Esc), &tx);
    assert!(app.gent.reader_paused() && !app.gent.needs_probe());
    settled(&mut app);
    draw(&mut app, 28);
    assert!(!app.gent.busy() && app.editor.is_empty());
}

#[test]
fn a_held_skip_cannot_decline_the_next_review_before_redraw() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    offer(&mut app, false);
    draw(&mut app, 28);
    app.event(press(KeyCode::Esc), &tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::GentDecision {
            decision: GentSecretDecision::Skip,
            ..
        })
    ));
    let next = offer(&mut app, false);
    app.event(press(KeyCode::Esc), &tx);
    assert!(draw(&mut app, 28).contains("Waiting for input"));
    settled(&mut app);
    app.event(press(KeyCode::F(8)), &tx);
    assert!(rx.try_recv().is_err());
    settled(&mut app);
    assert!(draw(&mut app, 28).contains(&next.request_id));
    app.event(press(KeyCode::F(8)), &tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::GentDecision { review, decision: GentSecretDecision::Done, .. }) if review == next.id
    ));
}

#[test]
fn the_small_screen_hint_only_allows_skip_for_the_displayed_request() {
    for authorize in [false, true] {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        offer(&mut app, authorize);
        app.event(press(KeyCode::Esc), &tx);
        assert!(rx.try_recv().is_err());
        assert!(draw(&mut app, 4).contains("Esc to skip"));
        for code in [KeyCode::F(6), KeyCode::Enter, KeyCode::F(8), KeyCode::F(10)] {
            app.event(press(code), &tx);
        }
        assert!(app.gent.confirming.is_none());
        assert!(rx.try_recv().is_err());

        let next = offer(&mut app, authorize);
        app.event(press(KeyCode::Esc), &tx);
        assert!(rx.try_recv().is_err());
        assert!(draw(&mut app, 4).contains("Esc to skip"));
        app.event(press(KeyCode::Esc), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::GentDecision { review, decision: GentSecretDecision::Skip, .. })
                if review == next.id
        ));
    }
}

#[test]
fn a_replaced_request_cannot_inherit_an_escape_before_its_first_frame() {
    for confirming in [false, true] {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        offer(&mut app, true);
        draw(&mut app, 28);
        if confirming {
            app.event(press(KeyCode::F(6)), &tx);
        }
        let replacement = offer(&mut app, true);
        app.event(press(KeyCode::Esc), &tx);
        assert!(rx.try_recv().is_err());
        assert!(draw(&mut app, 28).contains("F6 authorize"));
        app.event(press(KeyCode::Esc), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::GentDecision { review, decision: GentSecretDecision::Skip, .. })
                if review == replacement.id
        ));
    }
}
