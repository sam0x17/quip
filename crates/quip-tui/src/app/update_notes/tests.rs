use super::*;
use crate::app::{
    Update,
    tests::{fullscreen_chat, key, redraw, running, screen, wheel},
};
use crate::keymap::Keymap;
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

#[derive(Default)]
struct Profile(AtomicU64);
impl UpdateNotesStore for Profile {
    fn dismissed_through(&self) -> Result<u64, String> {
        Ok(self.0.load(Ordering::Relaxed))
    }
    fn dismiss_through(&self, edition: u64) -> Result<(), String> {
        self.0.fetch_max(edition, Ordering::Relaxed);
        Ok(())
    }
}

#[test]
fn update_notes_are_passive_until_dismissed_and_never_touch_the_draft() {
    let profile = Arc::new(Profile::default());
    let (mut app, mut term) = fullscreen_chat(1, 96, 24);
    let (tx, mut rx) = mpsc::channel(4);
    app.update_notes = Notes::load(profile.clone());
    app.editor.set_text("work in progress").unwrap();
    redraw(&mut app, &mut term);
    let shown = screen(&term).join("\n");
    assert!(
        shown.contains("What’s new in Quip") && shown.contains("F8 dismiss"),
        "{shown}"
    );
    assert!(shown.contains(EDITIONS.last().unwrap()[0]));
    assert_eq!(profile.dismissed_through(), Ok(0));
    assert!(Notes::load(profile.clone()).is_some());
    app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
    redraw(&mut app, &mut term);
    assert!(!screen(&term).join("\n").contains("F8 dismiss"));
    assert!(Notes::load(profile.clone()).is_none());
    assert_eq!(app.editor.text(), "work in progress");
    assert!(rx.try_recv().is_err());
    assert!(changelog().contains(EDITIONS.last().unwrap()[0]));
    profile
        .0
        .store(EDITIONS.len() as u64 - 1, Ordering::Relaxed);
    assert!(Notes::load(profile.clone()).is_some());
    profile.0.store(u64::MAX, Ordering::Relaxed);
    assert!(Notes::load(profile).is_none());
}

#[test]
fn a_skipped_update_is_shown_after_newer_notes_unless_already_dismissed() {
    let last = EDITIONS.len() - 1;
    let latest = EDITIONS[last][0];
    let older = EDITIONS[last - 1][0];
    let (tx, mut rx) = mpsc::channel(4);
    for seen in [last - 1, last] {
        let profile = Arc::new(Profile(AtomicU64::new(seen as u64)));
        let (mut app, mut term) = fullscreen_chat(1, 120, 40);
        app.update_notes = Notes::load(profile.clone());
        redraw(&mut app, &mut term);
        let shown = screen(&term).join("\n");
        let first = shown.find(latest).unwrap();
        if seen < last {
            assert!(first < shown.find(older).unwrap());
        } else {
            assert!(!shown.contains(older));
        }
        app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
        assert_eq!(profile.dismissed_through(), Ok(EDITIONS.len() as u64));
        assert!(Notes::load(profile).is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn the_changelog_keeps_recent_notes_and_build_details_on_the_last_page() {
    let all = changelog();
    let mut rest = all.as_str();
    for change in EDITIONS.iter().flat_map(|edition| edition.iter()) {
        rest = rest.split_once(*change).expect("chronological change").1;
    }
    let (tx, mut rx) = mpsc::channel(4);
    let (mut app, mut terminal) = fullscreen_chat(10, 100, 16);
    app.command("/changelog", &tx);
    redraw(&mut app, &mut terminal);
    let text = screen(&terminal).join("\n");
    let change = EDITIONS.last().unwrap().last().unwrap();
    let version = format!("Quip {}", env!("CARGO_PKG_VERSION"));
    assert!(text.contains(change), "{text}");
    assert!(text.contains(&version), "{text}");
    assert!(text.contains("Source revision:"), "{text}");
    assert!(
        text.contains("https://github.com/sam0x17/quip/commits/main"),
        "{text}"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn unread_notes_leave_the_latest_reply_visible_on_a_short_terminal() {
    let (mut app, mut term) = fullscreen_chat(1, 80, 24);
    app.update_notes = Notes::load(Arc::new(Profile::default()));
    redraw(&mut app, &mut term);
    let rows = screen(&term);
    let start = rows.iter().position(|s| s.contains("F8 dismiss")).unwrap();
    let end = rows
        .iter()
        .position(|s| s.contains("More in /changelog"))
        .unwrap();
    assert!(
        rows[..start]
            .iter()
            .any(|s| s.contains("Reply 00 line two"))
    );
    assert!((start + 2..start + 8).contains(&end));
}

#[test]
fn update_notes_wait_for_room_and_do_not_take_interrupts() {
    let (mut app, mut term) = fullscreen_chat(0, 64, 24);
    let (tx, mut rx) = mpsc::channel(4);
    let profile = Arc::new(Profile::default());
    app.update_notes = Notes::load(profile.clone());
    app.update(Update::Run(Some(running(&app))));
    redraw(&mut app, &mut term);
    assert!(!app.can_dismiss_update_notes());
    app.key(key(KeyCode::F(8), KeyModifiers::NONE), &tx);
    assert_eq!(profile.dismissed_through(), Ok(0));
    assert!(rx.try_recv().is_err());
    let (mut small, mut term) = fullscreen_chat(1, 32, 8);
    small.update_notes = Notes::load(profile);
    redraw(&mut small, &mut term);
    assert!(!small.can_dismiss_update_notes());
    assert!(!screen(&term).join("\n").contains("dismiss"));
}

#[test]
fn typing_reuses_update_notes_and_moves_the_dismiss_button_with_the_editor() {
    let (mut app, mut term) = fullscreen_chat(1, 120, 40);
    app.update_notes = Notes::load(Arc::new(Profile::default()));
    redraw(&mut app, &mut term);
    let first = screen(&term)
        .iter()
        .position(|s| s.contains("F8 dismiss"))
        .unwrap();

    app.editor.set_text("first\nsecond").unwrap();
    app.set_keymap(Keymap::test_bindings(&[(AppDismissUpdateNotes, "f4")]));
    redraw(&mut app, &mut term);
    let rows = screen(&term);
    let row = rows.iter().position(|s| s.contains("F4 dismiss")).unwrap();
    let col = rows[row].split_once("F4 dismiss").unwrap().0.width() as u16;
    assert_eq!(app.update_notes.as_ref().unwrap().wraps, 1);
    assert_eq!(row + 1, first);
    assert!(!app.agent_hit_at(col, first as u16));
    let (tx, mut rx) = mpsc::channel(4);
    app.event(
        wheel(MouseEventKind::Down(MouseButton::Left), col, row as u16),
        &tx,
    );
    assert!(app.update_notes.is_none());
    assert_eq!(app.editor.text(), "first\nsecond");
    assert!(rx.try_recv().is_err());
}

#[test]
fn resizing_and_recoloring_rewrap_update_notes() {
    use crate::palette::TestPalette;
    use ratatui::style::{Color, Style};

    let (mut app, mut term) = fullscreen_chat(1, 120, 40);
    app.update_notes = Notes::load(Arc::new(Profile::default()));
    for (width, height, wraps) in [(120, 40, 1), (56, 40, 2), (56, 20, 3)] {
        term.backend_mut().resize(width, height);
        redraw(&mut app, &mut term);
        let rows = screen(&term);
        let top = rows.iter().position(|s| s.contains("F8 dismiss")).unwrap();
        let bottom = rows
            .iter()
            .position(|s| s.contains("/changelog") && s.ends_with('╯'))
            .unwrap();
        assert!(bottom - top < usize::from(height / 3));
        assert!(rows[top + 1..bottom].iter().all(|s| s.ends_with('│')));
        assert_eq!(app.update_notes.as_ref().unwrap().wraps, wraps);
    }
    let color = Color::Rgb(13, 42, 77);
    let _palette = TestPalette::Dark.install_with("text", Style::new().fg(color));
    redraw(&mut app, &mut term);
    let row = screen(&term)
        .iter()
        .position(|s| s.contains("F8 dismiss"))
        .unwrap() as u16
        + 1;
    assert_eq!(app.update_notes.as_ref().unwrap().wraps, 4);
    assert!((0..56).any(|x| term.backend().buffer()[(x, row)].fg == color));
}

#[test]
fn update_notes_do_not_retain_oversized_layouts() {
    let mut notes = Notes::load(Arc::new(Profile::default())).unwrap();
    assert!(notes.body(120, 13).is_some());
    assert!(notes.body.is_some());
    assert!(notes.body(1024, 17).is_some());
    assert!(notes.body.is_none());
}

#[test]
fn update_notes_click_target_tracks_the_visible_button_beside_the_migration() {
    let (mut app, mut term) = fullscreen_chat(0, 78, 24);
    let (tx, mut rx) = mpsc::channel(4);
    app.update_notes = Notes::load(Arc::new(Profile::default()));
    app.resources.memory_migration = Some("Review this chat".into());
    app.set_keymap(Keymap::test_bindings(&[(AppDismissUpdateNotes, "f4")]));
    redraw(&mut app, &mut term);
    let rows = screen(&term);
    let row = rows.iter().position(|s| s.contains("F4 dismiss")).unwrap();
    let col = rows[row].split_once("F4 dismiss").unwrap().0.width();
    assert!(rows.iter().any(|s| s.contains("F9 to view")));
    assert!(app.agent_hit_at(col as u16, row as u16));
    assert!(!app.agent_hit_at(5, row as u16));
    app.event(
        wheel(
            MouseEventKind::Down(MouseButton::Left),
            col as u16,
            row as u16,
        ),
        &tx,
    );
    redraw(&mut app, &mut term);
    assert!(app.update_notes.is_none() && app.migration_available());
    assert!(rx.try_recv().is_err());
}

#[test]
fn update_notes_in_regular_mode_wrap_inside_both_borders() {
    let (mut app, _) = fullscreen_chat(1, 39, 26);
    app.fullscreen = false;
    app.update_notes = Notes::load(Arc::new(Profile::default()));
    let rows = app.composed_lines(39, 26);
    let start = rows
        .iter()
        .position(|l| l.to_string().contains("F8 dismiss"))
        .unwrap();
    for line in &rows[start..] {
        assert_eq!(line.width(), 39, "{line:?}");
        if line.to_string().ends_with('╯') {
            return;
        }
    }
    panic!("missing lower border");
}
