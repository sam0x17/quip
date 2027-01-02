use super::*;
use crate::{
    app::tests::{attached, key, redraw, wheel},
    network::Update,
};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use quip_types::{
    BlobRef, ContentBlock, ConversationNode, Message, NodePayload, Role, TextBlobKind,
};
use ratatui::{Terminal, backend::TestBackend};

fn history(app: &mut App, nodes: Vec<ConversationNode>, older: bool) {
    app.update(Update::History {
        branch: app.branch.clone().unwrap(),
        nodes,
        older,
        summaries: Vec::new(),
        names: Default::default(),
    });
}

fn chat(role: Role) -> (App, String) {
    let text = format!(
        "Start here\n{}\n\x1b[31mLast visible line\x1b[0m",
        "warm water ".repeat(2034)
    );
    let mut msg = Message::text(role, &text);
    if role == Role::Assistant {
        msg.content = vec![
            ContentBlock::Thinking {
                text: "private thought\n\nMore detail.\n\nLast paragraph.".into(),
                seal: None,
            },
            ContentBlock::TextBlob {
                source: BlobRef {
                    sha256: "a".repeat(64),
                    byte_length: text.len() as u64,
                    media_type: "text/plain".into(),
                },
                preview: text[..16384].into(),
                kind: TextBlobKind::Text,
                item: None,
                seal: None,
            },
        ];
    }
    (saved_chat(msg), text)
}

fn saved_chat(msg: Message) -> App {
    let mut app = attached();
    app.fullscreen = true;
    app.thinking = false;
    app.transcript.set_visibility(false, false);
    let node = ConversationNode {
        id: NodeId::new(),
        session_id: app.session.as_ref().unwrap().id,
        branch_id: app.branch.as_ref().unwrap().id,
        parent: None,
        created_at: 1,
        step_ms: None,
        payload: NodePayload::Message(msg),
    };
    history(&mut app, vec![node], false);
    app
}

fn controls(app: &App, label: &str) -> Vec<usize> {
    app.view
        .document
        .iter()
        .enumerate()
        .filter(|(_, line)| line.to_string().starts_with(label))
        .map(|(index, _)| index)
        .collect()
}

fn click(app: &mut App, row: usize, actions: &mpsc::Sender<Action>) {
    assert!(app.view.shown.contains(&row));
    let y = (row - app.view.shown.start) as u16;
    let button = MouseButton::Left;
    for kind in [MouseEventKind::Down(button), MouseEventKind::Up(button)] {
        app.event(wheel(kind, 2, y), actions);
    }
}

#[tokio::test]
async fn a_visual_row_limit_alone_offers_saved_inspection() {
    let text = format!("~~~\nfirst line\n{}last line\n~~~", "a\n".repeat(4200));
    for role in [Role::User, Role::Assistant] {
        let mut app = saved_chat(Message::text(role, &text));
        let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        redraw(&mut app, &mut terminal);
        let buttons = controls(&app, "Show saved text");
        assert_eq!(buttons.len(), 1);
        assert!(app.view.sources[buttons[0]].synthetic);
        assert!(
            app.view
                .document
                .iter()
                .all(|line| !line.to_string().contains("last line"))
        );
        click(&mut app, buttons[0], &tx);
        let Action::InspectSaved { node_id, reply, .. } = rx.try_recv().unwrap() else {
            panic!("expected saved text request")
        };
        assert_eq!(node_id, app.nodes[0].id);
        reply.send(Some(text.clone())).unwrap();
        let received = app.saved.read().await;
        app.received_saved(received);
        redraw(&mut app, &mut terminal);
        assert_eq!(controls(&app, "Collapse saved text").len(), 2);
        assert_eq!(controls(&app, "first line").len(), 1);
        assert_eq!(controls(&app, "last line").len(), 1);
        assert_eq!(app.view.sources.len(), app.view.document.len());
    }
}

#[tokio::test]
async fn saved_reply_replaces_its_preview_and_collapses_at_either_end() {
    let (mut app, text) = chat(Role::Assistant);
    let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("unsent").unwrap();
    for bottom in [false, true] {
        redraw(&mut app, &mut terminal);
        let row = controls(&app, "Show saved text")[0];
        assert!(controls(&app, "Last visible line").is_empty());
        click(&mut app, row, &tx);
        let Action::InspectSaved {
            session_id,
            node_id,
            reply,
        } = rx.try_recv().unwrap()
        else {
            panic!("unexpected action")
        };
        assert_eq!(session_id, app.session.as_ref().unwrap().id);
        assert_eq!(node_id, app.nodes[0].id);
        reply.send(Some(text.clone())).unwrap();
        let received = app.saved.read().await;
        app.received_saved(received);
        redraw(&mut app, &mut terminal);
        let buttons = controls(&app, "Collapse saved text");
        assert_eq!(buttons.len(), 2);
        assert_eq!(app.scroll.top(), buttons[0]);
        assert!(buttons.iter().all(|&row| app.view.sources[row].synthetic));
        assert_eq!(app.view.sources.len(), app.view.document.len());
        assert_eq!(controls(&app, "Start here").len(), 1);
        assert_eq!(controls(&app, "Last visible line").len(), 1);
        assert!(app.view.document.iter().all(|line| {
            let text = line.to_string();
            !text.contains("private thought") && !text.contains('\x1b')
        }));
        if bottom {
            app.scroll.scroll_to_end();
            redraw(&mut app, &mut terminal);
        }
        click(&mut app, buttons[usize::from(bottom)], &tx);
        assert!(!app.saved.open());
        assert!(app.scroll.following());
        assert_eq!(app.editor.text(), "unsent");
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn replacing_a_saved_preview_cancels_its_drag_but_keeps_a_drag_in_earlier_history() {
    for earlier in [false, true] {
        let (mut app, text) = chat(Role::Assistant);
        let mut saved = app.nodes[0].clone();
        let prompt = ConversationNode {
            id: NodeId::new(),
            created_at: 0,
            payload: NodePayload::Message(Message::text(Role::User, "Older prompt")),
            ..saved.clone()
        };
        saved.parent = Some(prompt.id);
        history(&mut app, vec![prompt, saved], false);
        let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        redraw(&mut app, &mut terminal);
        let row = controls(&app, "Show saved text")[0];
        click(&mut app, row, &tx);
        let Action::InspectSaved { reply, .. } = rx.try_recv().unwrap() else {
            panic!("expected saved text request")
        };
        redraw(&mut app, &mut terminal);
        let target = if earlier {
            "Older prompt"
        } else {
            "Start here"
        };
        let (row, x) = app
            .view
            .document
            .iter()
            .enumerate()
            .find_map(|(row, line)| line.to_string().find(target).map(|x| (row, x as u16)))
            .unwrap();
        app.scroll.scroll_to(row - 1, true);
        redraw(&mut app, &mut terminal);
        let y = (row - app.view.shown.start) as u16;
        let button = MouseButton::Left;
        app.event(wheel(MouseEventKind::Down(button), x, y), &tx);
        app.event(wheel(MouseEventKind::Drag(button), x + 4, y), &tx);
        assert!(app.selection_hint(72).is_some());

        reply.send(Some(text)).unwrap();
        let received = app.saved.read().await;
        app.received_saved(received);
        redraw(&mut app, &mut terminal);
        assert_eq!(controls(&app, "Collapse saved text").len(), 2);
        app.event(wheel(MouseEventKind::Up(button), x + 4, y), &tx);
        if earlier {
            assert_eq!(app.scroll.top(), row - 1);
            assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "Older"));
        } else {
            assert!(app.selection.bounds().is_none());
            assert!(rx.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn inspect_saved_user_text_from_the_keyboard_and_drop_late_reads() {
    let (mut app, _) = chat(Role::User);
    let mut terminal = Terminal::new(TestBackend::new(72, 20)).unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    for old_page in [false, true] {
        redraw(&mut app, &mut terminal);
        app.key(key(KeyCode::Char('o'), KeyModifiers::ALT), &tx);
        assert!(matches!(
            app.focus.as_ref().map(|f| &f.item),
            Some(Item::Saved { .. })
        ));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let Action::InspectSaved { reply, .. } = rx.try_recv().unwrap() else {
            panic!("unexpected action")
        };
        if old_page {
            history(&mut app, vec![], true);
            assert!(reply.is_closed());
            app.received_saved(Some("late reply".into()));
            redraw(&mut app, &mut terminal);
            assert!(controls(&app, "late reply").is_empty());
        } else {
            reply.send(Some("One short row".into())).unwrap();
            let received = app.saved.read().await;
            app.received_saved(received);
            redraw(&mut app, &mut terminal);
            assert_eq!(controls(&app, "Collapse saved text").len(), 1);
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        }
        assert!(!app.saved.open());
        assert!(rx.try_recv().is_err());
    }
}
