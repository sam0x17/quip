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
fn a_saved_picture_click_keeps_the_focused_agent_across_a_redraw() {
    use quip_types::{ActiveAgent, AgentState, MailboxSummary, SessionId};
    let bytes = png(80, 32);
    let image = source(&bytes, 'a');
    let mut app = history(&[], 0);
    let mut user = Message::text(Role::User, "Look");
    user.content.push(ContentBlock::Image {
        source: image.clone(),
    });
    let saved = nodes(&app, vec![user]);
    show(&mut app, saved);
    let id = SessionId::new();
    app.update(Update::MailboxSummary {
        session_id: app.session.as_ref().unwrap().id,
        summary: Some(Box::new(MailboxSummary {
            active_agents: vec![ActiveAgent {
                agent_id: id,
                assignment_event: Some(1),
                name: "Ada".into(),
                model: None,
                effort: None,
                context_tokens: None,
                run_id: None,
                started_at_ms: 1000,
                model_wait_started_at_ms: None,
                phase: None,
                state: AgentState::Running,
            }],
            ..Default::default()
        })),
    });
    app.toggle_agents();
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    let (tx, _) = mpsc::channel(8);
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), Some(image.clone()));
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
    redraw(&mut app, &mut terminal);
    assert_eq!(app.agent_panel.focus, Some(id));
    let (x, y) = (app.images.placed[0].x, app.images.placed[0].y);
    app.event(wheel(MouseEventKind::Down(LEFT), x, y), &tx);
    redraw(&mut app, &mut terminal);
    app.event(wheel(MouseEventKind::Up(LEFT), x, y), &tx);
    assert!(app.viewing_image());
    app.event(press(KeyCode::Esc), &tx);
    assert!(!app.viewing_image());
    assert_eq!(app.agent_panel.focus, Some(id));
}

#[test]
fn image_click_uses_the_placed_rectangle_and_a_drag_never_opens_the_viewer() {
    let (mut app, _, _, mut terminal) = ready('a');
    let (tx, _) = mpsc::channel(8);
    redraw(&mut app, &mut terminal);
    let y = app.images.placed[0].y + 3;
    app.event(wheel(MouseEventKind::Moved, 2, y), &tx);
    assert!(app.hand_pointer());
    app.event(wheel(MouseEventKind::Moved, FIT.columns, y), &tx);
    assert!(!app.hand_pointer());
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
    assert!(!app.hand_pointer());
    app.event(wheel(MouseEventKind::Moved, 1, 39), &tx);
    assert!(app.hand_pointer());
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
            app.supply_picture(
                source.sha256,
                protocol,
                Ok(Arc::new(prepare("image/png", bytes, protocol).unwrap())),
            );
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
    app.supply_picture(
        image.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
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

fn paste_picture(app: &mut App, label: &str, bytes: Vec<u8>, uploaded: bool) -> BlobRef {
    use crate::app::attachments::Pasted;
    use quip_runtime::prompt::Attachment;
    let file = Attachment::image(label.to_owned(), bytes).unwrap();
    let source = file.item.source.clone();
    let paste = if uploaded {
        Pasted::Uploaded(
            label.to_owned(),
            vec![Attachment::stored(file.item.clone())],
            vec![file],
        )
    } else {
        Pasted::Files(label.to_owned(), vec![file])
    };
    assert!(app.finish_paste(app.session.as_ref().unwrap().id, paste));
    source
}

fn prepare_paste(app: &mut App, source: &BlobRef, protocol: ImageProtocol) {
    let (tx, mut rx) = mpsc::channel(2);
    app.fetch_images(&tx);
    let crate::network::Action::PrepareDraftImage(file, target, scope) = rx.try_recv().unwrap()
    else {
        panic!("the preview should use local bytes");
    };
    assert_eq!(target, protocol);
    assert_eq!(&file.item.source, source);
    let prepared = prepare("image/png", file.pending_bytes().unwrap(), target).unwrap();
    app.update(Update::ImageFetched(
        source.sha256.clone(),
        target,
        Ok(Arc::new(prepared)),
        scope,
    ));
    assert!(rx.try_recv().is_err());
}

#[test]
fn pasted_images_open_before_enter_and_keep_the_same_draft_and_upload() {
    for protocol in [ImageProtocol::Kitty, ImageProtocol::Iterm2] {
        for uploaded in [false, true] {
            let mut app = history(&[], 0);
            app.capabilities.images = Some(protocol);
            let id = app.session.as_ref().unwrap().id;
            app.editor.set_text("Compare this").unwrap();
            let source = paste_picture(&mut app, "[Image 1]", png(100, 60), uploaded);
            let draft = app.editor.text().to_owned();
            let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
            redraw(&mut app, &mut terminal);
            prepare_paste(&mut app, &source, protocol);
            redraw(&mut app, &mut terminal);
            assert_eq!(app.images.placed.len(), 1);
            let preview = app.images.placed[0].clone();
            assert_eq!(&*preview.key, source.sha256);
            assert!(!app.take_image_commands().is_empty());
            let (tx, mut rx) = mpsc::channel(2);
            click(&mut app, preview.x + 1, preview.y + 1, &tx);
            assert!(app.viewing_image());
            redraw(&mut app, &mut terminal);
            assert!(app.images.placed[0].fit.rows > preview.fit.rows);
            app.event(press(KeyCode::Esc), &tx);
            redraw(&mut app, &mut terminal);
            assert_eq!(app.editor.text(), draft);
            assert!(rx.try_recv().is_err());
            let files = app.attachments.selected(id, &draft);
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].pending_bytes().is_none(), uploaded);
            app.editor.set_text("Compare this").unwrap();
            redraw(&mut app, &mut terminal);
            assert!(app.images.placed.is_empty());
            assert!(image_rows(&app).is_empty());
            app.event(open(), &tx);
            assert!(!app.viewing_image());
        }
    }
}

#[test]
fn a_draft_image_is_never_fetched_for_a_stale_frame_or_another_chat() {
    let mut app = history(&[], 0);
    let source = paste_picture(&mut app, "[Image 1]", png(48, 24), false);
    let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
    let (tx, mut rx) = mpsc::channel(2);
    app.preferences.ui.terminal.show_images = false;
    redraw(&mut app, &mut terminal);
    assert!(image_rows(&app).is_empty());
    app.fetch_images(&tx);
    assert!(rx.try_recv().is_err());
    app.preferences.ui.terminal.show_images = true;
    redraw(&mut app, &mut terminal);
    assert!(app.images.draft.is_some());
    let label = app.editor.text().to_owned();
    app.editor.clear();
    app.fetch_images(&tx);
    assert!(rx.try_recv().is_err());
    app.editor.set_text(&label).unwrap();
    app.session.as_mut().unwrap().id = quip_types::SessionId::new();
    app.fetch_images(&tx);
    assert!(rx.try_recv().is_err());
    app.supply_picture(
        source.sha256,
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &png(48, 24), ImageProtocol::Kitty).unwrap(),
        )),
    );
    redraw(&mut app, &mut terminal);
    assert!(app.images.placed.is_empty());
}

#[test]
fn pasted_and_restored_images_share_the_regular_viewer_with_saved_user_messages() {
    let mut app = history(&[], 0);
    app.fullscreen = false;
    let bytes = png(80, 20);
    let saved = source(&bytes, 'a');
    let mut user = Message::text(Role::User, "Original");
    user.content.push(ContentBlock::Image {
        source: saved.clone(),
    });
    let history = nodes(&app, vec![user]);
    show(&mut app, history.clone());
    let mut inline = Inline::default();
    let (_, _, images) = draw_regular(&mut app, &mut inline);
    assert!(images.iter().all(Option::is_none));
    assert_eq!(fetched(&mut app), Some(saved.clone()));
    app.supply_picture(
        saved.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
    show(&mut app, history);
    let new = paste_picture(&mut app, "[Image 2]", png(80, 32), false);
    draw_regular(&mut app, &mut inline);
    prepare_paste(&mut app, &new, ImageProtocol::Kitty);
    let (_, lines, images) = draw_regular(&mut app, &mut inline);
    assert_eq!(images.iter().flatten().count(), 2);
    assert!(!lines.iter().any(|l| l.to_string().contains("blob aaaa")));
    let (tx, _) = mpsc::channel(2);
    app.event(open(), &tx);
    assert!(app.viewing_image());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    assert_eq!(&*app.images.placed[0].key, new.sha256);
    app.event(press(KeyCode::Left), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(&*app.images.placed[0].key, saved.sha256);
}

fn queue_picture(app: &mut App, source: BlobRef, reply: Option<&str>) {
    let branch_id = app.branch.as_ref().unwrap().id;
    app.update(Update::InputQueue {
        branch_id,
        items: vec![quip_types::QueuedInputPreview {
            id: Some(NodeId::new()),
            goal_id: None,
            waiting_for_workspace: false,
            observer_reply: false,
            reply_during_tool: reply.map(str::to_owned),
            kind: quip_types::QueuedInputKind::Steering,
            preview: "Check [Image 1]".into(),
            images: vec![source],
        }],
    });
}

#[test]
fn a_pasted_picture_shrinks_in_the_queue_and_regains_its_timeline_size() {
    for protocol in [ImageProtocol::Kitty, ImageProtocol::Iterm2] {
        let mut app = history(&[], 0);
        app.capabilities.images = Some(protocol);
        let source = paste_picture(&mut app, "[Image 1]", png(180, 90), false);
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        redraw(&mut app, &mut terminal);
        prepare_paste(&mut app, &source, protocol);
        app.editor.clear();
        let queued_id = NodeId::new();
        app.update(Update::SteeringAccepted {
            branch_id: app.branch.as_ref().unwrap().id,
            input_id: queued_id,
            preview: "Check [Image 1]".into(),
            images: vec![source.clone()],
            waiting_for_workspace: false,
        });
        redraw(&mut app, &mut terminal);
        assert_eq!(app.images.placed.len(), 1);
        let thumb = app.images.placed[0].clone();
        assert_eq!(&*thumb.key, source.sha256);
        assert!(thumb.fit.rows <= 3 && thumb.fit.columns <= 16);
        assert!(fetched(&mut app).is_none());
        let (tx, _) = mpsc::channel(2);
        app.event(open(), &tx);
        assert!(app.viewing_image());
        app.event(press(KeyCode::Esc), &tx);
        assert!(!app.viewing_image());

        // History can reach the client before the empty queue snapshot.
        let mut user = Message::text(Role::User, "Check [Image 1]");
        user.content.push(ContentBlock::Image {
            source: source.clone(),
        });
        let mut saved = nodes(&app, vec![user]);
        saved[0].id = queued_id;
        show(&mut app, saved);
        assert!(!app.images.chat_frame);
        assert!(app.input_queue.as_ref().unwrap().1.is_empty());
        redraw(&mut app, &mut terminal);
        assert_eq!(app.images.placed.len(), 1);
        let placed = &app.images.placed[0];
        assert_eq!(&*placed.key, source.sha256);
        assert!(placed.fit.rows > thumb.fit.rows);
        assert!(fetched(&mut app).is_none());
    }
}

#[test]
fn queued_pictures_load_from_the_saved_queue_and_obey_terminal_preferences() {
    let mut app = history(&[], 0);
    app.fullscreen = false;
    let bytes = png(180, 90);
    let source = source(&bytes, 'e');
    let mut inline = Inline::default();
    queue_picture(&mut app, source.clone(), None);
    app.preferences.ui.terminal.show_images = false;
    let (_, text, images) = draw_regular(&mut app, &mut inline);
    assert!(
        text.iter()
            .any(|line| line.to_string().contains("Check [Image 1]"))
    );
    assert_eq!(images.iter().flatten().count(), 0);
    assert!(fetched(&mut app).is_none());

    app.preferences.ui.terminal.show_images = true;
    draw_regular(&mut app, &mut inline);
    let branch_id = app.branch.as_ref().unwrap().id;
    app.update(Update::InputQueue {
        branch_id,
        items: Vec::new(),
    });
    assert!(
        fetched(&mut app).is_none(),
        "a removed row must not start a read"
    );
    queue_picture(&mut app, source.clone(), Some("Reply during tool"));
    draw_regular(&mut app, &mut inline);
    assert_eq!(fetched(&mut app).as_ref(), Some(&source));
    app.supply_picture(
        source.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &bytes, ImageProtocol::Kitty).unwrap(),
        )),
    );
    let (_, lines, images) = draw_regular(&mut app, &mut inline);
    let position = |text: &str| {
        lines
            .iter()
            .position(|line| line.to_string().contains(text))
            .unwrap()
    };
    let row = images.iter().position(Option::is_some).unwrap();
    assert!(position("Check [Image 1]") < row && row < position("Reply during tool"));
    assert!(images[row].as_ref().unwrap().fit.rows <= 3);
    assert!(fetched(&mut app).is_none());
}

fn restored_queue_picture() -> (App, BlobRef) {
    let mut app = history(&[], 0);
    let file = quip_runtime::prompt::Attachment::image("[Image 1]".into(), png(60, 25)).unwrap();
    let source = file.item.source.clone();
    app.update(Update::RestoredInputs(vec![quip_types::QueuedInput {
        id: NodeId::new(),
        kind: quip_types::QueuedInputKind::FollowUp,
        text: "Check [Image 1]".into(),
        expanded: None,
        attachments: vec![file.item],
    }]));
    (app, source)
}

#[test]
fn a_restored_queue_picture_is_only_fetched_while_selected_in_its_chat() {
    let (mut app, source) = restored_queue_picture();
    let id = app.session.as_ref().unwrap().id;
    let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
    redraw(&mut app, &mut terminal);
    let draft = app.editor.text().to_owned();
    assert!(
        app.attachments.selected(id, &draft)[0]
            .pending_bytes()
            .is_none()
    );
    let (tx, mut rx) = mpsc::channel(2);
    app.editor.clear();
    app.fetch_images(&tx);
    assert!(rx.try_recv().is_err());
    app.editor.set_text(&draft).unwrap();
    app.session.as_mut().unwrap().id = quip_types::SessionId::new();
    app.fetch_images(&tx);
    assert!(rx.try_recv().is_err());
    app.session.as_mut().unwrap().id = id;
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), Some(source.clone()));
    app.supply_picture(source.sha256, ImageProtocol::Kitty, Err("Missing".into()));
    redraw(&mut app, &mut terminal);
    assert!(app.images.placed.is_empty());
    assert_eq!(app.editor.text(), draft);
    app.fetch_images(&tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_restored_picture_waits_for_a_connected_client_and_matching_branch_after_redraw() {
    for fullscreen in [true, false] {
        for change in [0, 1, 2] {
            let (mut app, source) = restored_queue_picture();
            app.fullscreen = fullscreen;
            let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
            let mut inline = Inline::default();
            let mut draw = |app: &mut App| {
                if fullscreen {
                    redraw(app, &mut terminal);
                } else {
                    draw_regular(app, &mut inline);
                }
            };
            draw(&mut app);
            assert!(app.images.draft.is_some());
            let mut session = app.session.clone().unwrap();
            let mut branch = app.branch.clone().unwrap();
            let (interrupted, recovered) = match change {
                0 => (
                    Update::Connection(Some(crate::network::ConnectionView {
                        transition: quip_runtime::daemon_state::DaemonTransition::Starting,
                        since_ms: 0,
                        draining: false,
                        verification: Default::default(),
                    })),
                    Update::Connection(None),
                ),
                1 => {
                    session.active_branch = quip_types::BranchId::new();
                    branch.id = session.active_branch;
                    (
                        Update::Session(session),
                        Update::History {
                            branch,
                            nodes: vec![],
                            older: false,
                            summaries: vec![],
                            names: Default::default(),
                        },
                    )
                }
                _ => {
                    assert!(app.save_draft());
                    (
                        Update::Upgrade { draft: None },
                        Update::Attached {
                            ephemeral: false,
                            session: Box::new(session),
                            branch,
                            nodes: vec![],
                            run: None,
                            summaries: vec![],
                            names: Default::default(),
                        },
                    )
                }
            };
            // Both worker updates and completed frames can request the next image.
            let (tx, mut rx) = mpsc::channel(2);
            app.update(interrupted);
            app.fetch_images(&tx);
            assert!(rx.try_recv().is_err());
            draw(&mut app);
            app.fetch_images(&tx);
            assert!(rx.try_recv().is_err());
            app.update(recovered);
            draw(&mut app);
            assert_eq!(app.editor.text(), "Check [Image 1]");
            app.fetch_images(&tx);
            assert!(
                matches!(rx.try_recv(), Ok(crate::network::Action::FetchImage(saved, ..)) if saved == source)
            );
            app.fetch_images(&tx);
            assert!(rx.try_recv().is_err());
        }
    }
}

#[test]
fn removing_a_label_blocks_keyboard_and_mouse_before_the_next_frame() {
    for fullscreen in [true, false] {
        let mut app = history(&[], 0);
        app.fullscreen = fullscreen;
        let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
        let mut inline = Inline::default();
        let source = paste_picture(&mut app, "[Image 1]", png(48, 24), false);
        let mut draw = |app: &mut App| {
            if fullscreen {
                redraw(app, &mut terminal);
            } else {
                draw_regular(app, &mut inline);
            }
        };
        draw(&mut app);
        prepare_paste(&mut app, &source, ImageProtocol::Kitty);
        draw(&mut app);
        let (tx, _) = mpsc::channel(2);
        let hit = app.images.placed.first().map(|image| (image.x, image.y));
        if let Some((x, y)) = hit {
            app.event(wheel(MouseEventKind::Down(LEFT), x, y), &tx);
        }
        app.editor.clear();
        if let Some((x, y)) = hit {
            app.event(wheel(MouseEventKind::Up(LEFT), x, y), &tx);
            assert!(!app.viewing_image());
        }
        app.event(open(), &tx);
        assert!(!app.viewing_image());
    }
}

#[test]
fn an_earlier_receipt_and_a_failed_blob_read_do_not_hide_a_new_ssh_paste() {
    let mut app = history(&[], 0);
    let id = app.session.as_ref().unwrap().id;
    let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
    redraw(&mut app, &mut terminal);
    let source = paste_picture(&mut app, "[Image 1]", png(72, 32), true);
    app.supply_picture(
        source.sha256.clone(),
        ImageProtocol::Kitty,
        Err("Connection lost".into()),
    );
    app.update(Update::Accepted);
    redraw(&mut app, &mut terminal);
    prepare_paste(&mut app, &source, ImageProtocol::Kitty);
    redraw(&mut app, &mut terminal);
    assert_eq!(app.images.placed.len(), 1);
    assert_eq!(&*app.images.placed[0].key, source.sha256);
    assert!(
        app.attachments.selected(id, app.editor.text())[0]
            .pending_bytes()
            .is_none()
    );
}

#[test]
fn previews_follow_the_editor_while_reading_earlier_messages_and_resizing() {
    let mut app = history(&[], 80);
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    app.scroll.scroll_to(2, true);
    let first = paste_picture(&mut app, "[Image 1]", png(48, 24), false);
    let second = paste_picture(&mut app, "[Image 2]", png(80, 70), false);
    for source in [&first, &second] {
        redraw(&mut app, &mut terminal);
        prepare_paste(&mut app, source, ImageProtocol::Kitty);
    }
    for (width, height) in [(80, 40), (39, 17)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 2);
        assert_eq!(app.images.placed.len(), 2);
        let [a, b] = app.images.placed.as_slice() else {
            panic!()
        };
        assert!(a.x + a.fit.columns <= b.x);
        assert!(b.x + b.fit.columns <= width);
        assert!(a.y >= app.view.area.bottom());
        assert!(b.y + b.fit.rows < height);
        assert_eq!(&*a.key, first.sha256);
        assert_eq!(&*b.key, second.sha256);
    }
}

#[test]
fn a_narrow_draft_only_reads_the_newest_visible_images_and_keeps_every_attachment() {
    let mut app = history(&[], 0);
    let id = app.session.as_ref().unwrap().id;
    let files: Vec<_> = (1..=6)
        .map(|i| {
            quip_runtime::prompt::Attachment::image(format!("[Image {i}]"), png(44, i * 3))
                .unwrap()
                .item
        })
        .collect();
    let text = files
        .iter()
        .map(|f| f.label.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    app.update(Update::RestoredInputs(vec![quip_types::QueuedInput {
        id: NodeId::new(),
        kind: quip_types::QueuedInputKind::FollowUp,
        text: text.clone().into(),
        expanded: None,
        attachments: files.clone(),
    }]));
    let mut terminal = Terminal::new(TestBackend::new(24, 32)).unwrap();
    redraw(&mut app, &mut terminal);
    for file in &files[4..] {
        assert_eq!(fetched(&mut app), Some(file.source.clone()));
        app.supply_picture(
            file.source.sha256.clone(),
            ImageProtocol::Kitty,
            Err("Unavailable".into()),
        );
        redraw(&mut app, &mut terminal);
    }
    assert!(fetched(&mut app).is_none());
    assert_eq!(
        app.attachments.selected(id, app.editor.text()).len(),
        files.len()
    );
    app.editor
        .set_text(&text[..text.rfind(" [Image").unwrap()])
        .unwrap();
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), Some(files[3].source.clone()));
}

#[test]
fn dragging_over_an_ssh_preview_never_opens_it() {
    let mut app = history(&[], 0);
    let source = paste_picture(&mut app, "[Image 1]", png(60, 35), true);
    let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
    redraw(&mut app, &mut terminal);
    prepare_paste(&mut app, &source, ImageProtocol::Kitty);
    redraw(&mut app, &mut terminal);
    let preview = app.images.placed[0].clone();
    let (tx, _) = mpsc::channel(2);
    app.event(wheel(MouseEventKind::Down(LEFT), preview.x, preview.y), &tx);
    app.event(
        wheel(MouseEventKind::Drag(LEFT), preview.x + 1, preview.y),
        &tx,
    );
    app.event(wheel(MouseEventKind::Up(LEFT), preview.x, preview.y), &tx);
    assert!(!app.viewing_image());
}

#[test]
fn leaving_the_last_chat_frame_stops_saved_picture_reads_before_redraw() {
    let mut app = history(&[], 0);
    let mut user = Message::text(Role::User, "Attached");
    user.content.push(ContentBlock::Image {
        source: source(&png(70, 30), 'f'),
    });
    let sent = nodes(&app, vec![user]);
    show(&mut app, sent);
    let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
    redraw(&mut app, &mut terminal);
    assert!(!image_rows(&app).is_empty());
    app.leave_image_frame();
    let (tx, mut rx) = mpsc::channel(2);
    app.fetch_images(&tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn replacing_an_interrupted_draft_ignores_the_old_reply_for_the_same_picture() {
    let (mut app, source) = restored_queue_picture();
    let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
    let (tx, mut rx) = mpsc::channel(2);
    redraw(&mut app, &mut terminal);
    let mut read = |app: &mut App| {
        app.fetch_images(&tx);
        let Ok(crate::network::Action::FetchImage(saved, protocol, scope)) = rx.try_recv() else {
            panic!("expected a stored image read")
        };
        assert_eq!(saved, source);
        assert_eq!(protocol, ImageProtocol::Kitty);
        scope
    };
    let old = read(&mut app);
    assert!(app.owns_image_read(&old));
    let draft = app.editor.text().to_owned();
    app.editor.clear();
    app.fetch_images(&tx);
    assert!(old.upgrade().is_none());
    app.editor.set_text(&draft).unwrap();
    redraw(&mut app, &mut terminal);
    let current = read(&mut app);
    app.update(Update::ImageReadStopped(old.clone()));
    app.update(Update::ImageFetched(
        source.sha256.clone(),
        ImageProtocol::Kitty,
        Err("Late reply".into()),
        old,
    ));
    assert!(app.owns_image_read(&current));
    assert!(!app.images.failed.contains_key(&source.sha256));
    app.update(Update::ImageFetched(
        source.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &png(60, 25), ImageProtocol::Kitty).unwrap(),
        )),
        current,
    ));
    redraw(&mut app, &mut terminal);
    assert_eq!(app.images.placed.len(), 1);
    assert_eq!(&*app.images.placed[0].key, source.sha256);
}

#[test]
fn a_removed_label_cancels_the_read_before_a_redraw_or_a_worker_reply() {
    for keyboard in [true, false] {
        let (mut app, source) = restored_queue_picture();
        let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        redraw(&mut app, &mut terminal);
        app.fetch_images(&tx);
        let Ok(crate::network::Action::FetchImage(_, protocol, scope)) = rx.try_recv() else {
            panic!("expected the restored image")
        };
        let draft = app.editor.text().to_owned();
        if keyboard {
            app.event(press(KeyCode::Backspace), &tx);
            assert!(scope.upgrade().is_none());
        } else {
            // The editor can change outside a terminal event too.
            app.editor.clear();
        }
        let late = Update::ImageFetched(
            source.sha256.clone(),
            protocol,
            Err("Lost while away".into()),
            scope,
        );
        assert!(!app.worker_update(late, &tx));
        assert!(!app.images.failed.contains_key(&source.sha256));
        app.editor.set_text(&draft).unwrap();
        redraw(&mut app, &mut terminal);
        assert_eq!(fetched(&mut app), Some(source));
    }
}

#[test]
fn a_fresh_chat_retries_a_missing_picture_without_retrying_on_every_history_refresh() {
    let mut app = history(&[], 0);
    let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
    let mut message = Message::text(Role::User, "Saved picture");
    let source = source(&png(60, 25), 'c');
    message.content.push(ContentBlock::Image {
        source: source.clone(),
    });
    let saved = nodes(&app, vec![message.clone()]);
    show(&mut app, saved.clone());
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), Some(source.clone()));
    app.supply_picture(
        source.sha256.clone(),
        ImageProtocol::Kitty,
        Err("Missing".into()),
    );
    show(&mut app, saved);
    redraw(&mut app, &mut terminal);
    assert!(fetched(&mut app).is_none());

    let other = history(&[], 0);
    let nodes = nodes(&other, vec![message]);
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(other.session.unwrap()),
        branch: other.branch.unwrap(),
        nodes,
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    redraw(&mut app, &mut terminal);
    assert_eq!(fetched(&mut app), Some(source.clone()));
    app.supply_picture(
        source.sha256.clone(),
        ImageProtocol::Kitty,
        Ok(Arc::new(
            prepare("image/png", &png(60, 25), ImageProtocol::Kitty).unwrap(),
        )),
    );
    redraw(&mut app, &mut terminal);
    assert_eq!(&*app.images.placed[0].key, source.sha256);
}
