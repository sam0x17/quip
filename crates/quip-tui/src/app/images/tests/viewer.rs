use super::*;
use crate::{
    app::tests::{key, running, wheel},
    keymap::{Action, Keymap},
};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};

const LEFT: MouseButton = MouseButton::Left;

fn press(code: KeyCode) -> Event {
    Event::Key(key(code, KeyModifiers::NONE))
}

fn open() -> Event {
    Event::Key(key(KeyCode::Char('i'), KeyModifiers::ALT))
}

fn click(app: &mut App, x: u16, y: u16, tx: &mpsc::Sender<crate::network::Action>) {
    app.event(wheel(MouseEventKind::Down(LEFT), x, y), tx);
    app.event(wheel(MouseEventKind::Up(LEFT), x, y), tx);
}

#[test]
fn enlarging_during_a_turn_preserves_the_draft_and_scroll_and_escape_only_closes_the_picture() {
    let (mut app, source, _, mut terminal) = ready('a');
    let (tx, mut rx) = mpsc::channel(8);
    app.editor.set_text("unfinished reply").unwrap();
    app.observe_run(Some(running(&app)));
    redraw(&mut app, &mut terminal);
    let original = app.images.placed[0].clone();
    let first_row = app.scroll.top();
    app.take_image_commands();
    click(&mut app, original.x + 1, original.y + 1, &tx);
    assert!(app.viewing_image());
    redraw(&mut app, &mut terminal);
    let enlarged = &app.images.placed[0];
    assert_eq!(enlarged.id, original.id);
    assert_eq!(
        enlarged.fit,
        Fit {
            columns: 80,
            rows: 20
        }
    );
    let commands = app.take_image_commands();
    assert!(commands.contains(kitty::DELETE_PLACEMENTS));
    assert!(!commands.contains("a=t,"));
    let footer = screen(&terminal).pop().unwrap();
    assert!(
        footer.contains("Close") && footer.contains("90×45"),
        "{footer}"
    );
    app.event(Event::Paste("hidden input".into()), &tx);
    app.event(press(KeyCode::Char('!')), &tx);
    app.event(wheel(MouseEventKind::ScrollDown, 3, 1), &tx);
    let mut messages = vec![lines(40)];
    messages.extend(read(0, &source));
    messages.push(lines(90));
    let updated = nodes(&app, messages);
    show(&mut app, updated);
    app.update(Update::AgentNotice("Agent finished".into()));
    redraw(&mut app, &mut terminal);
    assert!(app.take_image_commands().is_empty());
    assert!(app.viewing_image());
    assert_eq!(app.event(press(KeyCode::Esc), &tx), (false, true));
    assert!(!app.viewing_image());
    assert!(app.is_working());
    assert!(rx.try_recv().is_err());
    redraw(&mut app, &mut terminal);
    assert_eq!(app.scroll.top(), first_row);
    assert_eq!(app.editor.text(), "unfinished reply");
    assert_eq!(app.images.placed[0].fit, original.fit);
    assert!(app.take_image_commands().contains(kitty::DELETE_PLACEMENTS));
}

#[test]
fn image_click_uses_the_placed_rectangle_and_a_drag_never_opens_the_viewer() {
    let (mut app, _, _, mut terminal) = ready('a');
    let (tx, _) = mpsc::channel(8);
    redraw(&mut app, &mut terminal);
    let y = app.images.placed[0].y + 3;
    click(&mut app, FIT.columns, y, &tx);
    assert!(!app.viewing_image());
    app.event(wheel(MouseEventKind::Down(LEFT), 2, y), &tx);
    app.event(wheel(MouseEventKind::Drag(LEFT), 7, y), &tx);
    app.event(wheel(MouseEventKind::Up(LEFT), 2, y), &tx);
    assert!(!app.viewing_image());
    app.scroll.scroll_by(4);
    redraw(&mut app, &mut terminal);
    assert_eq!(app.images.placed[0].crop.hidden, 4);
    click(&mut app, 10, 2, &tx);
    redraw(&mut app, &mut terminal);
    assert!(app.viewing_image());
    assert_eq!(app.images.placed[0].crop.hidden, 0);
    click(&mut app, 1, 39, &tx);
    assert!(!app.viewing_image());
}

#[test]
fn a_visible_preview_takes_priority_over_the_jump_button_under_it() {
    let (tx, _) = mpsc::channel(8);
    let (mut app, _, _, mut terminal) = ready('a');
    redraw(&mut app, &mut terminal);
    let (y, columns) = app.view.jump_button.clone().unwrap();
    app.scroll
        .scroll_to(anchor(&app) - usize::from(y) + 6, true);
    redraw(&mut app, &mut terminal);
    assert!(app.image_at(columns.start, y).is_some());
    click(&mut app, columns.start, y, &tx);
    assert!(app.viewing_image());
    assert!(!app.scroll.following());
}

#[test]
fn a_rebound_shortcut_enlarges_the_latest_image_and_browses_visible_results_in_order() {
    let (tx, _) = mpsc::channel(8);
    for protocol in [ImageProtocol::Kitty, ImageProtocol::Iterm2] {
        let wide = png(120, 40);
        let tall = png(30, 90);
        let a = source(&wide, 'a');
        let b = source(&tall, 'b');
        let mut app = history(&[(a.clone(), SIZE), (b.clone(), SIZE)], 0);
        app.set_keymap(Keymap::test_bindings(&[(Action::AppImagesView, "f8")]));
        app.capabilities.images = Some(protocol);
        app.preferences.ui.terminal.image_width_cells = 16;
        for (source, bytes) in [(a, &wide), (b, &tall)] {
            app.update(Update::ImageFetched(
                source.sha256,
                protocol,
                Ok(Arc::new(prepare("image/png", bytes, protocol).unwrap())),
            ));
        }
        let mut terminal = Terminal::new(TestBackend::new(108, 38)).unwrap();
        redraw(&mut app, &mut terminal);
        assert_eq!(app.images.placed.len(), 2);
        assert!(
            screen(&terminal)
                .iter()
                .any(|row| row.contains("F8 to enlarge"))
        );
        app.take_image_commands();
        app.event(press(KeyCode::F(8)), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!(app.images.placed.len(), 1);
        assert_eq!(app.images.placed[0].fit.rows, 37);
        assert_eq!(app.images.placed[0].dimensions.height, 90);
        assert!(screen(&terminal)[37].contains("2 / 2"));
        assert!(!app.take_image_commands().is_empty());
        app.event(press(KeyCode::Left), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!(
            app.images.placed[0].fit,
            Fit {
                columns: 108,
                rows: 18
            }
        );
        assert!(screen(&terminal)[37].contains("1 / 2"));
        app.take_image_commands();
        let mut narrow = Terminal::new(TestBackend::new(42, 10)).unwrap();
        redraw(&mut app, &mut narrow);
        assert_eq!(
            app.images.placed[0].fit,
            Fit {
                columns: 42,
                rows: 7
            }
        );
        assert!(!app.take_image_commands().is_empty());
        redraw(&mut app, &mut narrow);
        assert!(app.take_image_commands().is_empty());
        app.event(press(KeyCode::Down), &tx);
        redraw(&mut app, &mut narrow);
        assert_eq!(app.images.placed[0].fit.rows, 9);
        assert_eq!(app.images.placed[0].dimensions.height, 90);
        app.event(press(KeyCode::Esc), &tx);
        assert!(!app.viewing_image());
    }
}

#[test]
fn regular_viewer_uses_the_printed_image_after_cache_eviction_and_keeps_scrollback() {
    let bytes = png(90, 45);
    let image = source(&bytes, 'd');
    let mut app = regular(|app| nodes(app, read(0, &image).into()), &image);
    let mut inline = Inline::default();
    let (tx, _) = mpsc::channel(8);
    app.update(Update::ImageFetched(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    ));
    let (_, _, printed) = draw_regular(&mut app, &mut inline);
    app.images.cache = Cache::new(71);
    assert!(!app.images.cache.contains(&image.sha256));
    app.event(open(), &tx);
    assert!(app.viewing_image());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    assert_eq!(app.images.placed[0].fit.columns, 80);
    assert!(app.take_image_commands().contains("a=t,"));
    app.event(press(KeyCode::Esc), &tx);
    assert!(app.take_image_commands().contains(kitty::DELETE_ALL));
    let (plan, _, after) = draw_regular(&mut app, &mut inline);
    assert_eq!(plan, InlinePlan::Unchanged);
    assert_eq!(printed, after);
}

#[test]
fn image_viewer_obeys_the_graphics_setting_search_and_chat_switches() {
    let (mut app, _, _, mut terminal) = ready('a');
    let (tx, _) = mpsc::channel(8);
    redraw(&mut app, &mut terminal);
    app.search = Some(crate::app::search::Search::new(&app.keymap));
    click(&mut app, 12, 3, &tx);
    assert!(!app.viewing_image());
    app.search = None;
    redraw(&mut app, &mut terminal);
    app.event(open(), &tx);
    assert!(app.viewing_image());
    app.preferences.ui.terminal.show_images = false;
    redraw(&mut app, &mut terminal);
    assert!(!app.viewing_image());
    assert!(app.images.placed.is_empty());
    app.event(open(), &tx);
    assert!(!app.viewing_image());
    app.preferences.ui.terminal.show_images = true;
    redraw(&mut app, &mut terminal);
    app.event(open(), &tx);
    assert!(app.viewing_image());
    app.update(Update::Picker(Vec::new()));
    assert!(!app.viewing_image());
}

#[test]
fn output_behind_an_enlarged_image_does_not_move_a_following_chat_past_it() {
    let (mut app, source, _, mut terminal) = ready('f');
    let (tx, _) = mpsc::channel(8);
    let mut messages = vec![lines(40)];
    messages.extend(read(0, &source));
    let before = nodes(&app, messages);
    show(&mut app, before.clone());
    app.scroll.scroll_to_end();
    redraw(&mut app, &mut terminal);
    assert!(app.scroll.following());
    let top = app.scroll.top();
    app.event(open(), &tx);
    assert!(app.viewing_image());
    let mut more = before;
    more.extend(nodes(&app, vec![lines(60)]));
    show(&mut app, more);
    app.update(Update::AgentNotice("Agent finished".into()));
    redraw(&mut app, &mut terminal);
    app.event(press(KeyCode::Esc), &tx);
    redraw(&mut app, &mut terminal);
    assert!(!app.scroll.following());
    assert_eq!(app.scroll.top(), top);
    assert_eq!(app.images.placed.len(), 1);
}

#[test]
fn losing_the_chat_invalidates_image_shortcuts_even_before_the_next_paint() {
    let (mut app, _, _, mut terminal) = ready('b');
    let (tx, _) = mpsc::channel(8);
    redraw(&mut app, &mut terminal);
    app.event(open(), &tx);
    assert!(app.viewing_image());
    let mut other = app.branch.clone().unwrap();
    other.id = quip_types::BranchId::new();
    app.update(Update::History {
        branch: other,
        nodes: vec![],
        older: false,
        summaries: vec![],
        names: Default::default(),
    });
    assert!(!app.viewing_image());
    app.event(open(), &tx);
    assert!(!app.viewing_image());
    redraw(&mut app, &mut terminal);
    assert!(app.images.placed.is_empty());

    let (mut app, _, _, mut terminal) = ready('c');
    redraw(&mut app, &mut terminal);
    app.event(open(), &tx);
    assert!(app.viewing_image());
    app.update(Update::Deleted(app.session.clone().unwrap()));
    assert!(app.session.is_none());
    assert!(!app.viewing_image());
    app.enlarge_image(None);
    assert!(!app.viewing_image());
}

#[test]
fn rapid_confirmation_cannot_submit_a_draft_while_the_viewer_is_dismissing() {
    let (mut app, _, _, mut terminal) = ready('a');
    let (tx, mut rx) = mpsc::channel(8);
    app.editor.set_text("leave this unsent").unwrap();
    redraw(&mut app, &mut terminal);
    app.event(open(), &tx);
    redraw(&mut app, &mut terminal);
    app.event(press(KeyCode::Esc), &tx);
    assert!(app.images.dismissed);
    app.event(press(KeyCode::Enter), &tx);
    app.event(press(KeyCode::Esc), &tx);
    click(&mut app, 1, 39, &tx);
    assert!(!app.viewing_image());
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.text(), "leave this unsent");
    redraw(&mut app, &mut terminal);
    assert!(!app.images.dismissed);
}

#[test]
fn outage_and_metadata_changes_reveal_the_chat_before_the_next_history_fetch() {
    let (tx, _) = mpsc::channel(8);
    for update in [0, 1, 2] {
        let (mut app, _, _, mut terminal) = ready('a');
        redraw(&mut app, &mut terminal);
        app.event(open(), &tx);
        redraw(&mut app, &mut terminal);
        assert!(app.viewing_image());
        let mut session = app.session.clone().unwrap();
        session.active_branch = quip_types::BranchId::new();
        app.update(match update {
            0 => Update::Connection(Some(crate::network::ConnectionView {
                transition: quip_runtime::daemon_state::DaemonTransition::Starting,
                since_ms: 0,
                draining: false,
                verification: Default::default(),
            })),
            1 => Update::Upgrade { draft: None },
            _ => Update::Session(session),
        });
        assert!(!app.viewing_image());
        redraw(&mut app, &mut terminal);
        app.enlarge_image(None);
        assert!(!app.viewing_image());
    }
}
