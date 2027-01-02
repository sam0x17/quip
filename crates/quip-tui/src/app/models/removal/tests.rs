use super::*;
use crate::{
    app::{
        frame_trace::Frames,
        models::tests::{flat, notices},
        tests::{attached, drawn_screen as compose, key},
    },
    keymap::{
        Action::{TuiSelectConfirm, TuiSelectDown},
        Keymap,
    },
    network::Update,
};
use crossterm::event::{KeyCode, KeyModifiers};

const MODEL: &str = "qwen4-standard";

fn drawn_screen(app: &mut App, width: u16, height: u16) -> String {
    let mut text = String::new();
    let (actions, _messages) = mpsc::channel(8);
    app.draw_tick(&actions, &mut Frames::new(None), true, |app, _, _| {
        text = compose(app, width, height);
        Ok(())
    })
    .unwrap();
    text
}

fn plan() -> RemovalPreview {
    RemovalPreview {
        model: MODEL.into(),
        location: "/Local Models/qwen4-standard".into(),
        removable_bytes: 62_060_000_000,
        kept_files: vec!["shared/projector.gguf".into(), "tokenizer.json".into()],
        owned: true,
        revision: "checked-plan".into(),
    }
}

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) {
    assert!(!app.key(key(code, KeyModifiers::NONE), actions));
}

fn request(
    app: &mut App,
    actions: &mpsc::Sender<Action>,
    messages: &mut mpsc::Receiver<Action>,
) -> CommandId {
    app.command(&format!("/model remove {MODEL}"), actions);
    let Action::ModelJobs(ModelJobs::PreviewRemoval { model, request }) =
        messages.try_recv().unwrap()
    else {
        panic!("expected a removal preview");
    };
    assert_eq!(model, MODEL);
    request
}

fn reply(app: &mut App, request: CommandId, plan: RemovalPreview) {
    app.update(Update::ModelRemoval {
        request,
        result: Ok(Box::new(ModelReply::RemovalPreview(Box::new(plan)))),
    });
}

fn removed(model: &str) -> Box<ModelReply> {
    Box::new(ModelReply::Removed {
        model: model.into(),
        removed_bytes: plan().removable_bytes,
        kept_files: true,
        message: format!("Removed {model}. Kept the shared files."),
    })
}

#[test]
fn removal_takes_one_id_and_cancel_is_the_default() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(4);
    for command in ["/model remove", "/model remove one two"] {
        app.command(command, &actions);
        assert_eq!(app.status, "Usage: /model remove ID");
        assert!(messages.try_recv().is_err());
    }
    let id = request(&mut app, &actions, &mut messages);
    assert!(drawn_screen(&mut app, 80, 24).contains("Checking qwen4-standard"));
    press(&mut app, KeyCode::Enter, &actions);
    reply(&mut app, id, plan());
    let screen = flat(&drawn_screen(&mut app, 42, 24));
    for part in [
        "Remove model?",
        MODEL,
        "Location: \"/Local Models/qwen4-standard\"",
        "Estimated space freed: 62.1 GB",
        "Files to keep: shared/projector.gguf, tokenizer.json",
        "Shared disk blocks",
        "→ No (cancel)",
    ] {
        assert!(screen.contains(part), "{screen}");
    }
    press(&mut app, KeyCode::Enter, &actions);
    assert!(!app.models.shown());
    assert!(messages.try_recv().is_err());
}

#[test]
fn removal_escapes_control_characters_and_rejects_incomplete_locations() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(4);
    let id = request(&mut app, &actions, &mut messages);
    let mut preview = plan();
    preview.location = "/model\n\x1b[2J\u{202e}store".into();
    reply(&mut app, id, preview);
    let screen = drawn_screen(&mut app, 80, 24);
    assert!(
        screen.contains(r#"Location: "/model\n\u{1b}[2J\u{202e}store""#),
        "{screen}"
    );
    press(&mut app, KeyCode::Esc, &actions);
    for location in [
        String::new(),
        "relative".into(),
        format!("/{}", "x".repeat(17_000)),
    ] {
        let id = request(&mut app, &actions, &mut messages);
        reply(
            &mut app,
            id,
            RemovalPreview {
                location: location.into(),
                ..plan()
            },
        );
        assert!(!app.models.shown());
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn an_unowned_location_keeps_every_file_and_an_owned_one_lists_only_kept_files() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(4);
    for owned in [false, true] {
        let id = request(&mut app, &actions, &mut messages);
        reply(
            &mut app,
            id,
            RemovalPreview {
                owned,
                removable_bytes: 0,
                kept_files: Vec::new(),
                ..plan()
            },
        );
        let screen = flat(&drawn_screen(&mut app, 80, 24));
        assert!(screen.contains("Estimated space freed: 0 B"));
        assert!(screen.contains(if owned {
            "No model files will be kept."
        } else {
            "keep all files"
        }));
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Esc, &actions);
        assert!(!app.models.shown());
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn a_dismissed_or_invalid_preview_cannot_arm_removal() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(4);
    let stale = request(&mut app, &actions, &mut messages);
    press(&mut app, KeyCode::Esc, &actions);
    for invalid in [
        RemovalPreview {
            model: "another-model".into(),
            ..plan()
        },
        RemovalPreview {
            revision: " ".into(),
            ..plan()
        },
        RemovalPreview {
            owned: false,
            ..plan()
        },
    ] {
        let id = request(&mut app, &actions, &mut messages);
        reply(&mut app, stale, plan());
        assert!(drawn_screen(&mut app, 80, 24).contains("Checking qwen4-standard"));
        reply(&mut app, id, invalid);
        assert!(!app.models.shown());
        assert!(
            notices(&mut app)
                .join(" ")
                .contains("Unexpected model removal reply")
        );
        assert!(messages.try_recv().is_err());
    }
    let id = request(&mut app, &actions, &mut messages);
    app.update(Update::ModelRemoval {
        request: id,
        result: Ok(removed(MODEL)),
    });
    assert!(!app.models.shown());
    assert!(
        !notices(&mut app)
            .join(" ")
            .contains("Removed qwen4-standard")
    );
    assert!(messages.try_recv().is_err());
}

#[test]
fn a_removal_needs_a_successful_unclipped_draw_after_resize_or_focus_loss() {
    use crossterm::event::Event;
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    let id = request(&mut app, &actions, &mut messages);
    reply(&mut app, id, plan());
    let ignored = |app: &mut App| {
        press(app, KeyCode::Down, &actions);
        press(app, KeyCode::Enter, &actions);
        assert!(matches!(
            app.models.removal,
            Some(Removal::Confirm { visible: false, .. })
        ));
    };
    app.composed_lines(80, 24);
    ignored(&mut app);
    assert!(
        app.draw_tick(&actions, &mut Frames::new(None), true, |app, _, _| {
            compose(app, 80, 24);
            Err(crate::TuiError::Message("write failed".into()))
        })
        .is_err()
    );
    ignored(&mut app);
    app.draw_tick(
        &actions,
        &mut Frames::new(None),
        true,
        |app, frames, dirty| {
            frames.draw_inline(app, ratatui::layout::Size::new(80, 24), dirty, |_, _, _| {
                Ok(3)
            })
        },
    )
    .unwrap();
    ignored(&mut app);
    drawn_screen(&mut app, 80, 24);
    app.event(Event::Resize(20, 5), &actions);
    ignored(&mut app);
    app.event(Event::FocusLost, &actions);
    drawn_screen(&mut app, 80, 24);
    ignored(&mut app);
    assert_eq!(app.event(Event::FocusGained, &actions), (false, true));
    ignored(&mut app);
    // The first successful draw also synchronizes the attached chat's edits.
    while let Ok(action) = messages.try_recv() {
        assert!(matches!(action, Action::ToolPatches { tool_ids, .. } if tool_ids.is_empty()));
    }
    assert!(drawn_screen(&mut app, 80, 24).contains("→ No (cancel)"));
    assert!(matches!(
        app.models.removal,
        Some(Removal::Confirm { visible: true, .. })
    ));
}

#[test]
fn only_a_visible_selection_confirms_the_displayed_revision_once() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, "f1"),
        (TuiSelectDown, "f2"),
        (TuiSelectCancel, "/"),
    ]));
    let first = request(&mut app, &actions, &mut messages);
    reply(&mut app, first, plan());
    assert!(drawn_screen(&mut app, 80, 24).contains("→ No (cancel)"));
    press(&mut app, KeyCode::Char('/'), &actions);
    assert!(!app.models.shown());
    let id = request(&mut app, &actions, &mut messages);
    reply(&mut app, id, plan());
    assert!(drawn_screen(&mut app, 50, 10).contains("Enlarge the terminal"));
    press(&mut app, KeyCode::F(2), &actions);
    press(&mut app, KeyCode::F(1), &actions);
    assert!(messages.try_recv().is_err());
    assert!(drawn_screen(&mut app, 80, 24).contains("→ No (cancel)"));
    press(&mut app, KeyCode::F(2), &actions);
    assert!(drawn_screen(&mut app, 80, 24).contains("→ Yes (remove model)"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(messages.try_recv().is_err());
    let mut held = key(KeyCode::F(1), KeyModifiers::NONE);
    held.kind = KeyEventKind::Repeat;
    assert!(!app.key(held, &actions));
    assert!(messages.try_recv().is_err());
    press(&mut app, KeyCode::F(1), &actions);
    let Action::ModelJobs(ModelJobs::ConfirmRemoval {
        request,
        model,
        revision,
    }) = messages.try_recv().unwrap()
    else {
        panic!("expected a conditional removal");
    };
    assert_ne!(request, id);
    assert_eq!(model, MODEL);
    assert_eq!(revision, plan().revision);
    press(&mut app, KeyCode::F(1), &actions);
    press(&mut app, KeyCode::Char('/'), &actions);
    reply(&mut app, id, plan());
    assert!(drawn_screen(&mut app, 80, 24).contains("Removing qwen4-standard"));
    app.update(Update::ModelRemoval {
        request,
        result: Ok(removed(MODEL)),
    });
    assert!(!app.models.shown());
    assert!(
        notices(&mut app)
            .join(" ")
            .contains("Removed qwen4-standard. Kept the shared files.")
    );
    app.send_install_requests(&actions);
    assert!(
        matches!(messages.try_recv(), Ok(Action::ReadChatModels(session)) if session == app.session.as_ref().unwrap().id)
    );
    assert!(messages.try_recv().is_err());
}

#[test]
fn refusals_at_either_step_stay_in_the_transcript_and_wrong_results_are_rejected() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(4);
    let id = request(&mut app, &actions, &mut messages);
    app.update(Update::ModelRemoval {
        request: id,
        result: Err("Choose another default first.".into()),
    });
    assert!(drawn_screen(&mut app, 80, 24).contains("Choose another default first."));
    for (result, expected) in [
        (
            Err("The installation changed. Review it again.".into()),
            "The installation changed.",
        ),
        (
            Ok(removed("another-model")),
            "Unexpected model removal reply",
        ),
    ] {
        let id = request(&mut app, &actions, &mut messages);
        reply(&mut app, id, plan());
        drawn_screen(&mut app, 80, 24);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        let Action::ModelJobs(ModelJobs::ConfirmRemoval { request, .. }) =
            messages.try_recv().unwrap()
        else {
            panic!("expected a conditional removal");
        };
        app.update(Update::ModelRemoval { request, result });
        assert!(!app.models.shown());
        let lines = notices(&mut app).join(" ");
        assert!(lines.contains(expected), "{lines}");
        assert!(!lines.contains("Removed another-model"));
        app.send_install_requests(&actions);
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn removal_key_previews_only_installed_rows_and_no_keeps_the_model() {
    use crate::app::models::tests::managed_panel;
    use crate::settings::CatalogModelState;
    for state in [
        CatalogModelState::Installed,
        CatalogModelState::NotDownloaded,
    ] {
        let mut app = managed_panel(state.clone());
        let (tx, mut rx) = mpsc::channel(32);
        app.command("/model", &tx);
        press(&mut app, KeyCode::Down, &tx);
        let hint = drawn_screen(&mut app, 110, 30);
        assert_eq!(
            hint.contains("x to remove"),
            state == CatalogModelState::Installed,
            "{hint}"
        );
        let mut held = key(KeyCode::Char('x'), KeyModifiers::NONE);
        held.kind = crossterm::event::KeyEventKind::Repeat;
        app.key(held, &tx);
        assert!(app.models.removal.is_none());
        press(&mut app, KeyCode::Char('x'), &tx);
        let mut previews = Vec::new();
        while let Ok(action) = rx.try_recv() {
            if let Action::ModelJobs(ModelJobs::PreviewRemoval { model, request }) = action {
                assert_eq!(model, MODEL);
                previews.push(request);
            }
        }
        if state == CatalogModelState::Installed {
            assert_eq!(previews.len(), 1);
            reply(&mut app, previews[0], plan());
            let text = drawn_screen(&mut app, 110, 30);
            assert!(
                text.contains("→ No (cancel)") && text.contains("Yes (remove model)"),
                "{text}"
            );
            press(&mut app, KeyCode::Enter, &tx);
            assert!(app.models.removal.is_none());
            assert!(rx.try_recv().is_err());
        } else {
            assert!(previews.is_empty());
        }
    }
}

#[test]
fn removal_preview_identifies_the_remote_host_and_requires_the_same_connection() {
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    };
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(8);
    let mut paths = quip_runtime::RuntimePaths::new("/fixture/client", "/fixture/unused").unwrap();
    paths.remote = true;
    app.paths = Some(paths);
    let live = Arc::new(AtomicU8::new(1));
    let current = live.clone();
    app.remote_settings = Some(Arc::new(crate::settings::RemoteSettings {
        host: "workstation".into(),
        connection_id: Arc::new(move || Some([current.load(Ordering::Relaxed); 32])),
        open: Arc::new(|| panic!("removal opened settings")),
        prepare_model: Arc::new(|_| panic!("removal started preparation")),
    }));
    let id = request(&mut app, &tx, &mut rx);
    reply(&mut app, id, plan());
    let screen = drawn_screen(&mut app, 100, 30);
    assert!(screen.contains("Remote host \"workstation\""), "{screen}");
    press(&mut app, KeyCode::Down, &tx);
    assert!(drawn_screen(&mut app, 100, 30).contains("→ Yes"));
    live.store(2, Ordering::Relaxed);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(app.status.contains("connection changed"));
    assert!(rx.try_recv().is_err());

    // A reconnect during preview also invalidates that reply. A fresh
    // request should bind to the new connection without reopening the chat.
    let id = request(&mut app, &tx, &mut rx);
    live.store(3, Ordering::Relaxed);
    reply(&mut app, id, plan());
    assert!(app.status.contains("connection changed"));
    assert!(app.models.removal.is_none());
    let id = request(&mut app, &tx, &mut rx);
    reply(&mut app, id, plan());
    assert!(drawn_screen(&mut app, 100, 30).contains("→ No"));
    press(&mut app, KeyCode::Down, &tx);
    assert!(drawn_screen(&mut app, 100, 30).contains("→ Yes"));
    press(&mut app, KeyCode::Enter, &tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::ModelJobs(ModelJobs::ConfirmRemoval { .. }))
    ));
}
