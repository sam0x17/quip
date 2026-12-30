use super::*;
use crate::{
    app::tests::{attached, fullscreen_chat, key, redraw, running, wheel},
    network::Update,
};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use quip_types::PreviewToolCall;
use ratatui::{Terminal, backend::TestBackend};

fn preview() -> (App, TurnPreview) {
    let mut app = attached();
    app.fullscreen = true;
    let full = start_preview(&mut app);
    (app, full)
}

fn start_preview(app: &mut App) -> TurnPreview {
    let run = running(app);
    let lease = run.lease();
    app.update(Update::Run(Some(run)));
    let earlier = "old context\n".repeat(90);
    let mut p = TurnPreview {
        lease,
        stream_id: "reply".into(),
        revision: 20,
        phase: TurnPhase::Generating,
        steerable: true,
        settled_tools: None,
        cache_apart: None,
        text: "tail".into(),
        thinking: String::new(),
        tools: Vec::new(),
        usage: Default::default(),
        truncated: true,
        notices: Vec::new(),
        text_offset: earlier.len() as u64,
        thinking_offset: 0,
        settings_keys: None,
        summarized_bytes: None,
        prefill: None,
        wait: None,
    };
    app.update(Update::Preview(p.clone()));
    p.text.insert_str(0, &earlier);
    p.text_offset = 0;
    p.truncated = false;
    p
}

fn click(app: &mut App, doc: usize, actions: &mpsc::Sender<Action>) {
    assert!(app.view.shown.contains(&doc));
    let y = (doc - app.view.shown.start) as u16;
    let button = MouseButton::Left;
    for kind in [MouseEventKind::Down(button), MouseEventKind::Up(button)] {
        app.event(wheel(kind, 2, y), actions);
    }
}

fn text(app: &App) -> String {
    app.view
        .document
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn inspecting_a_long_stream_reveals_its_start_and_both_controls_collapse_it() {
    let (mut app, full) = preview();
    let (tx, mut rx) = mpsc::channel(4);
    let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
    app.editor.set_text("unsent").unwrap();
    for bottom in [false, true] {
        redraw(&mut app, &mut terminal);
        let first = app.view.stream.as_ref().unwrap().rows.start;
        assert!(
            app.view.document[first]
                .to_string()
                .contains("Show earlier output")
        );
        let y = (first - app.view.shown.start) as u16;
        app.event(wheel(MouseEventKind::Moved, 2, y), &tx);
        assert!(app.hand_pointer());
        click(&mut app, first, &tx);
        let Action::InspectTurnPreview {
            reply,
            lease,
            stream_id,
            session_id,
        } = rx.try_recv().unwrap()
        else {
            panic!("unexpected command")
        };
        assert_eq!(app.session.as_ref().unwrap().id, session_id);
        assert_eq!(lease, full.lease);
        assert_eq!(stream_id, full.stream_id);
        assert!(reply.send(Some(full.clone())).is_ok());
        let received = app.stream.read().await;
        app.received_stream(received);
        redraw(&mut app, &mut terminal);
        let hit = app.view.stream.clone().unwrap();
        assert_eq!(app.scroll.top(), hit.rows.start);
        assert!(hit.bottom && !app.scroll.following());
        for row in [hit.rows.start, hit.rows.end] {
            assert!(
                app.view.document[row]
                    .to_string()
                    .contains("Collapse preview")
            );
            assert!(app.view.sources[row].synthetic);
        }
        assert_eq!(app.view.sources.len(), app.view.document.len());
        assert_eq!(text(&app).matches("old context").count(), 90);
        if bottom {
            app.scroll.scroll_to_end();
            redraw(&mut app, &mut terminal);
            click(&mut app, hit.rows.end, &tx);
        } else {
            click(&mut app, hit.rows.start, &tx);
        }
        redraw(&mut app, &mut terminal);
        assert!(app.scroll.following() && !app.stream.open());
        assert!(!text(&app).contains("old context"));
        assert_eq!(app.editor.text(), "unsent");
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn background_job_clicks_follow_the_inspected_prefix_and_bottom_stream_button() {
    use quip_types::{BackgroundJob, JobId, MailboxSummary};

    // A tall preview inserts a button even before inspection. Inspection
    // adds a shared prefix, whether or not the second button is needed.
    for (inspect, height, bottom) in [(false, 26, true), (true, 160, false), (true, 26, true)] {
        let (mut app, full) = preview();
        let (tx, mut rx) = mpsc::channel(4);
        app.tools = false;
        let mut terminal = Terminal::new(TestBackend::new(72, height)).unwrap();
        let job = JobId::new();
        app.update(Update::MailboxSummary {
            session_id: app.session.as_ref().unwrap().id,
            summary: Some(Box::new(MailboxSummary {
                running_jobs: 1,
                jobs: vec![BackgroundJob {
                    id: job,
                    label: "cargo build".into(),
                    started_at: 1,
                    last_line: Some("latest package".into()),
                    recent_lines: vec!["earlier package".into(), "latest package".into()],
                }],
                ..Default::default()
            })),
        });
        if inspect {
            assert!(app.toggle_stream(&tx));
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::InspectTurnPreview { .. })
            ));
            app.received_stream(Some(full));
        } else {
            let mut live = app.preview.clone().unwrap();
            live.revision += 1;
            live.text = format!("~~~\nactive\n{}~~~", "line\n".repeat(50));
            app.update(Update::Preview(live));
        }
        redraw(&mut app, &mut terminal);
        app.scroll.scroll_to_end();
        redraw(&mut app, &mut terminal);
        assert_eq!(app.view.stream.as_ref().unwrap().bottom, bottom);
        let header = app
            .view
            .document
            .iter()
            .position(|line| line.to_string().contains("[+] Background: cargo build"))
            .unwrap();
        let y = (header - app.view.shown.start) as u16;
        for (row, active) in [(y - 1, false), (y + 1, false), (y, true)] {
            app.event(wheel(MouseEventKind::Moved, 2, row), &tx);
            assert_eq!(app.hand_pointer(), active);
        }
        click(&mut app, header + 1, &tx);
        assert!(app.job_toggles.is_empty());
        click(&mut app, header, &tx);
        redraw(&mut app, &mut terminal);
        assert!(text(&app).contains("earlier package"));
        assert_eq!(app.stream.open(), inspect);
        if inspect {
            app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
            assert!(!app.stream.open());
            assert!(app.job_toggles.contains(&job));
        }
    }
}

#[test]
fn a_visual_row_limit_alone_offers_live_inspection() {
    let (mut app, mut full) = preview();
    let (tx, mut rx) = mpsc::channel(4);
    let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
    full.text = format!("~~~\nfirst line\n{}last line\n~~~", "a\n".repeat(4200));
    full.revision += 1;
    full.stream_id = "many-lines".into();
    app.update(Update::Preview(full.clone()));
    redraw(&mut app, &mut terminal);
    assert!(!app.preview.as_ref().unwrap().truncated);
    assert!(!text(&app).contains("first line"));
    assert!(text(&app).contains("last line"));
    assert!(text(&app).contains("Show earlier output"));
    assert!(app.toggle_stream(&tx));
    assert!(rx.try_recv().is_err());
    assert!(!app.stream.loading());
    redraw(&mut app, &mut terminal);
    assert!(text(&app).contains("first line"));
    assert!(text(&app).contains("Collapse preview"));
    full.revision += 1;
    full.text.push_str("\nStill arriving");
    app.update(Update::Preview(full));
    redraw(&mut app, &mut terminal);
    assert_eq!(text(&app).matches("Still arriving").count(), 1);
    assert!(app.toggle_stream(&tx));
    redraw(&mut app, &mut terminal);
    assert!(!text(&app).contains("first line"));
    assert!(text(&app).contains("Show earlier output"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn stream_inspection_is_per_generation_and_escape_does_not_pause() {
    let (mut app, full) = preview();
    let (tx, mut rx) = mpsc::channel(4);
    let expand = key(KeyCode::Char('o'), KeyModifiers::CONTROL);
    app.key(expand, &tx);
    let Action::InspectTurnPreview { reply, .. } = rx.try_recv().unwrap() else {
        panic!()
    };
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(reply.is_closed() && rx.try_recv().is_err());
    app.key(expand, &tx);
    let Action::InspectTurnPreview { reply, .. } = rx.try_recv().unwrap() else {
        panic!()
    };
    let mut next = app.preview.clone().unwrap();
    next.stream_id = "replacement".into();
    app.update(Update::Preview(next));
    assert!(reply.send(Some(full.clone())).is_err());
    assert!(!app.stream.open());
    assert!(app.toggle_stream(&tx));
    app.received_stream(Some(full));
    assert!(!app.stream.open());
    assert!(app.stream_button(80).to_string().contains("Retry"));
}

#[test]
fn inspecting_live_text_retains_utf8_and_tool_arguments_without_hidden_thinking_or_duplicates() {
    let (mut app, mut full) = preview();
    app.thinking = false;
    full.text = "first🚲".into();
    full.thinking = "private thought".into();
    full.tools = vec![PreviewToolCall {
        index: 4,
        call_id: "call".into(),
        name: "write".into(),
        arguments: "args\u{1b}]52;c;secret\u{7}".into(),
        arguments_offset: 0,
    }];
    let mut live = app.preview.clone().unwrap();
    live.text = "🚲second".into();
    live.text_offset = 5;
    live.tools = full.tools.clone();
    live.tools[0].arguments.push_str("continued");
    let (tx, _rx) = mpsc::channel(1);
    assert!(app.toggle_stream(&tx));
    app.received_stream(Some(full));
    app.update(Update::Preview(live.clone()));
    let mut terminal = Terminal::new(TestBackend::new(80, 50)).unwrap();
    redraw(&mut app, &mut terminal);
    let view = text(&app);
    for item in ["first🚲", "second", "args", "continued"] {
        assert_eq!(view.matches(item).count(), 1, "{view}");
    }
    assert!(
        !view.contains("private thought") && !view.contains("secret") && !view.contains('\u{1b}')
    );
    assert!(!app.view.stream.as_ref().unwrap().bottom);
    app.thinking = true;
    let mut small = Terminal::new(TestBackend::new(40, 12)).unwrap();
    redraw(&mut app, &mut small);
    assert!(app.view.stream.as_ref().unwrap().bottom);
    assert!(text(&app).contains("private thought"));
    live.text_offset = 500;
    app.update(Update::Preview(live));
    redraw(&mut app, &mut small);
    assert!(text(&app).contains("Reopen to refresh"));
    app.update(Update::Run(None));
    assert!(!app.stream.open());
}

#[test]
fn a_mid_word_snapshot_stays_one_line_on_screen_and_on_the_clipboard() {
    let (mut app, mut full) = preview();
    let (tx, mut rx) = mpsc::channel(4);
    full.text = "first🚲".into();
    let mut live = app.preview.clone().unwrap();
    live.text = "🚲second".into();
    live.text_offset = 5;
    app.update(Update::Preview(live));
    assert!(app.toggle_stream(&tx));
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::InspectTurnPreview { .. })
    ));
    app.received_stream(Some(full));
    let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
    redraw(&mut app, &mut terminal);
    let row = app
        .view
        .document
        .iter()
        .position(|line| line.to_string() == "first🚲second")
        .unwrap();
    let y = (row - app.view.shown.start) as u16;
    let button = MouseButton::Left;
    for (kind, column) in [
        (MouseEventKind::Down(button), 0),
        (MouseEventKind::Drag(button), 16),
        (MouseEventKind::Up(button), 16),
    ] {
        app.event(wheel(kind, column, y), &tx);
    }
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "first🚲second"));
}

#[test]
fn completing_an_inspected_stream_cancels_a_held_press_before_it_can_copy_other_text() {
    for drag in [false, true] {
        let (mut app, full) = preview();
        let (tx, mut rx) = mpsc::channel(4);
        let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
        assert!(app.toggle_stream(&tx));
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::InspectTurnPreview { .. })
        ));
        app.received_stream(Some(full));
        redraw(&mut app, &mut terminal);
        let row = app
            .view
            .document
            .iter()
            .position(|line| line.to_string() == "old context")
            .unwrap();
        let y = (row - app.view.shown.start) as u16;
        let button = MouseButton::Left;
        app.event(wheel(MouseEventKind::Down(button), 0, y), &tx);
        if drag {
            app.event(wheel(MouseEventKind::Drag(button), 5, y), &tx);
            assert!(app.selection_hint(72).is_some());
        }

        app.update(Update::Run(None));
        app.status = "Finished\nUnrelated status".into();
        redraw(&mut app, &mut terminal);
        assert!(text(&app).contains("Unrelated status"));
        app.event(wheel(MouseEventKind::Up(button), 5, y), &tx);
        assert!(app.selection.bounds().is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn completing_an_inspected_stream_preserves_a_drag_in_earlier_history() {
    let (mut app, mut terminal) = fullscreen_chat(6, 72, 20);
    let full = start_preview(&mut app);
    let (tx, mut rx) = mpsc::channel(4);
    assert!(app.toggle_stream(&tx));
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::InspectTurnPreview { .. })
    ));
    app.received_stream(Some(full));
    redraw(&mut app, &mut terminal);
    let (row, x) = app
        .view
        .document
        .iter()
        .enumerate()
        .find_map(|(row, line)| {
            line.to_string()
                .find("Reply 02 line one")
                .map(|x| (row, x as u16))
        })
        .unwrap();
    app.scroll.scroll_to(row - 1, true);
    redraw(&mut app, &mut terminal);
    let y = (row - app.view.shown.start) as u16;
    let button = MouseButton::Left;
    app.event(wheel(MouseEventKind::Down(button), x, y), &tx);
    app.event(wheel(MouseEventKind::Drag(button), x + 4, y), &tx);
    app.update(Update::Run(None));
    redraw(&mut app, &mut terminal);
    app.event(wheel(MouseEventKind::Up(button), x + 4, y), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "Reply"));
}

#[test]
fn a_clipped_new_tool_marks_the_gap_and_completion_respects_history_scroll() {
    let (mut app, full) = preview();
    let (tx, _rx) = mpsc::channel(1);
    assert!(app.toggle_stream(&tx));
    app.received_stream(Some(full));
    let mut live = app.preview.clone().unwrap();
    live.tools.push(PreviewToolCall {
        index: 1,
        call_id: "late".into(),
        name: "write".into(),
        arguments: "visible end".into(),
        arguments_offset: 200,
    });
    app.update(Update::Preview(live));
    let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
    redraw(&mut app, &mut terminal);
    assert!(text(&app).contains("Reopen to refresh"));
    assert!(text(&app).contains("visible end"));
    assert!(app.view.stream.as_ref().unwrap().rows.start > 0);
    app.scroll.scroll_to(0, true);
    app.update(Update::Run(None));
    assert!(!app.stream.open());
    assert_eq!(app.scroll.top(), 0);
    assert!(!app.scroll.following());
}

#[test]
fn stream_inspection_bounds_row_storage_even_for_empty_lines() {
    let (mut app, mut full) = preview();
    full.text = "\n".repeat(1 << 20);
    let (tx, _rx) = mpsc::channel(1);
    assert!(app.toggle_stream(&tx));
    app.received_stream(Some(full));
    let (first, _) = app.stream_rows(80).unwrap();
    assert_eq!(first.lines.len(), ROW_LIMIT + 1);
    assert!(
        first
            .lines
            .last()
            .unwrap()
            .to_string()
            .contains("Display limit")
    );
    let (second, _) = app.stream_rows(80).unwrap();
    assert!(Arc::ptr_eq(&first.lines, &second.lines));
    assert!(Arc::ptr_eq(&first.sources, &second.sources));
}
