//! Dispatch through the same action IDs, keys and ordered matches that the client loads.

use super::*;
use crate::app::tests::{
    attached, fullscreen_chat, key, prime_patch_subscription, redraw, running, screen,
};
use crate::keymap::Platform;
use crossterm::event::Event;

fn bind(app: &mut App, bindings: &[(KeyAction, &str)]) {
    app.set_keymap(Keymap::test_bindings(bindings));
}

fn function(number: u8) -> KeyEvent {
    key(KeyCode::F(number), KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    key(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn plain(code: KeyCode) -> KeyEvent {
    key(code, KeyModifiers::NONE)
}

fn document(app: &mut App) -> String {
    app.inline_document(180, 50)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn suspend_precedes_paste_and_rebound_cancel_discards_the_waiting_events() {
    let mut app = attached();
    bind(&mut app, &[(AppSuspend, "f1"), (TuiSelectCancel, "f2")]);
    let (tx, mut rx) = mpsc::channel(4);
    app.attachments.reading = true;
    for event in [ctrl('z'), plain(KeyCode::Esc), ctrl('c')] {
        app.event(Event::Key(event), &tx);
        assert!(!app.input.suspend && app.attachments.reading);
    }
    app.event(Event::Key(function(1)), &tx);
    assert!(app.input.suspend && app.attachments.reading);
    app.event(Event::Key(function(2)), &tx);
    assert!(!app.attachments.reading);
    assert!(app.attachments.next_event().is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn clipboard_and_failed_paste_use_the_effective_send_keys() {
    let mut app = attached();
    bind(
        &mut app,
        &[
            (AppClipboardPasteImage, "f1"),
            (TuiInputSubmit, "f2"),
            (AppMessageFollowUp, "f3"),
            (TuiSelectConfirm, "f4"),
        ],
    );
    let (tx, mut rx) = mpsc::channel(4);
    app.key(ctrl('v'), &tx);
    assert!(app.attachments.paste.is_none());
    app.key(function(1), &tx);
    assert!(app.attachments.paste.is_some());
    app.attachments.reading = true;
    for event in [function(2), function(3), function(4), plain(KeyCode::Enter)] {
        app.event(Event::Key(event), &tx);
    }
    app.attachments.discard_submits(&app.keymap);
    assert_eq!(
        app.attachments.next_event(),
        Some(Event::Key(plain(KeyCode::Enter)))
    );
    assert!(app.attachments.next_event().is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn only_the_rebound_clear_passes_during_queue_restoration_and_arms_exit() {
    let mut app = attached();
    bind(&mut app, &[(AppClear, "f2"), (AppMessageDequeue, "f1")]);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("draft").unwrap();
    app.key(key(KeyCode::Up, KeyModifiers::ALT), &tx);
    assert!(rx.try_recv().is_err());
    app.key(function(1), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::TakeQueuedInputs { .. })));
    assert!(app.restoring_inputs);
    app.key(ctrl('c'), &tx);
    assert_eq!(app.editor.text(), "draft");
    assert!(!app.key(function(2), &tx));
    assert!(app.editor.is_empty());
    assert!(document(&mut app).contains("Press f2 again to close"));
    assert!(app.key(function(2), &tx));
}

#[test]
fn switching_limits_the_available_keys_and_exit_requires_an_empty_editor() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[(AppClear, "f1"), (AppExit, "f2"), (AppInterrupt, "f3")],
    );
    app.switching = true;
    app.editor.set_text("draft").unwrap();
    app.editor.home();
    for event in [ctrl('c'), ctrl('d'), plain(KeyCode::Char('c')), function(2)] {
        assert!(!app.key(event, &tx));
        assert_eq!(app.editor.text(), "draft");
    }
    app.run = Some(running(&app));
    app.key(plain(KeyCode::Esc), &tx);
    assert!(rx.try_recv().is_err());
    app.key(function(3), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))));
    app.key(function(1), &tx);
    assert!(app.editor.is_empty());
    assert!(!app.key(ctrl('d'), &tx));
    assert!(app.key(function(2), &tx));
}

#[test]
fn rebound_exit_falls_through_to_deletion_in_a_draft() {
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[(AppExit, "f2"), (TuiEditorDeleteCharForward, "f2")],
    );
    app.editor.set_text("x").unwrap();
    app.editor.home();
    assert!(!app.key(function(2), &tx));
    assert!(app.editor.is_empty());
    assert!(app.key(function(2), &tx));
}

#[test]
fn completion_takes_escape_before_manual_compaction() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    assert!(app.start_compaction("", &tx));
    let Action::Compact(request) = rx.try_recv().unwrap() else {
        panic!()
    };
    let esc = plain(KeyCode::Esc);
    app.key(plain(KeyCode::Char('/')), &tx);
    assert!(app.input.menu.open());
    let menu = document(&mut app);
    app.key(esc, &tx);
    assert!(rx.try_recv().is_err());
    assert!(!app.input.menu.active());
    assert!(!menu.contains("to cancel"));
    assert_eq!(app.editor.text(), "/");
    assert!(document(&mut app).contains("to cancel"));
    app.key(esc, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CancelSummary(id)) if id == request.id));
}

#[tokio::test]
async fn chat_menus_take_escape_before_the_turn() {
    use crate::app::tests::{chat_model_update, model_state};
    use quip_runtime::RuntimePaths;

    for command in [
        "/settings",
        "/permissions",
        "/rename",
        "/model",
        "/effort",
        "/thinking",
        "/import saved.jsonl",
    ] {
        let mut app = attached();
        app.run = Some(running(&app));
        app.paths = Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap());
        app.settings_source = Some(crate::app::settings::test_source());
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        // Opening the model menu can also request a model job snapshot.
        let (open, _requests) = mpsc::channel(8);
        app.command(command, &open);
        assert!(app.dialog_open(), "{command}");
        let (tx, mut rx) = mpsc::channel(4);
        let esc = plain(KeyCode::Esc);
        assert!(!app.key(esc, &tx));
        assert!(!app.dialog_open(), "{command}");
        assert!(rx.try_recv().is_err(), "{command}");
        assert!(!app.key(esc, &tx));
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))), "{command}");
    }
}

#[test]
fn nested_model_menu_takes_one_escape_per_level_before_the_turn() {
    use crate::app::tests::{chat_model_update, choose_model, model_state, panel_text};

    let mut app = attached();
    app.run = Some(running(&app));
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/model", &tx);
    choose_model(&mut app, &tx, "qwen-abliterated");
    let esc = plain(KeyCode::Esc);
    let mut held = esc;
    held.kind = KeyEventKind::Repeat;
    for key in [esc, held] {
        assert!(!app.key(key, &tx));
        assert!(app.models.modal.is_some());
        assert!(panel_text(&app, 110).contains("enter next"));
        assert!(rx.try_recv().is_err());
    }
    for key in [esc, held] {
        assert!(!app.key(key, &tx));
        assert!(!app.dialog_open());
        assert!(rx.try_recv().is_err());
    }
    assert!(!app.key(esc, &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))));
}

#[test]
fn visible_menu_takes_escape_before_a_selection_or_turn() {
    let (mut app, mut terminal) = fullscreen_chat(10, 100, 32);
    app.run = Some(running(&app));
    let (tx, mut rx) = mpsc::channel(4);
    app.key(plain(KeyCode::Char('/')), &tx);
    app.editor.select(0, 1);
    redraw(&mut app, &mut terminal);
    assert!(app.input.menu.open());
    let esc = plain(KeyCode::Esc);
    app.key(esc, &tx);
    assert!(!app.input.menu.active());
    assert_eq!(app.editor.selected_text(), Some("/"));
    app.key(esc, &tx);
    assert!(app.editor.selection().is_none());
    assert!(rx.try_recv().is_err());
    app.key(esc, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))));
}

#[test]
fn queued_picker_takes_escape_before_the_turn() {
    let mut app = attached();
    app.run = Some(running(&app));
    let branch = app.branch.as_ref().unwrap().id;
    app.input_queue = Some((branch, vec![queued("one"), queued("two")]));
    let (tx, mut rx) = mpsc::channel(4);
    app.event(Event::Key(key(KeyCode::Left, KeyModifiers::SHIFT)), &tx);
    assert!(app.input.queue_picker.is_some());
    let esc = Event::Key(plain(KeyCode::Esc));
    app.event(esc.clone(), &tx);
    assert!(app.input.queue_picker.is_none());
    assert!(rx.try_recv().is_err());
    assert_eq!(app.input_queue.as_ref().unwrap().1.len(), 2);
    app.event(esc, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))));
}

#[test]
fn a_repeated_navigation_key_still_moves_the_menu_when_it_interrupts_chat() {
    let mut app = attached();
    app.run = Some(running(&app));
    bind(&mut app, &[(AppInterrupt, "up")]);
    let branch = app.branch.as_ref().unwrap().id;
    app.input_queue = Some((branch, vec![queued("one"), queued("two")]));
    let (tx, mut rx) = mpsc::channel(4);
    app.key(key(KeyCode::Left, KeyModifiers::SHIFT), &tx);
    let selected = |app: &App| {
        app.input
            .queue_picker
            .as_ref()
            .unwrap()
            .list
            .selected_index()
    };
    assert_eq!(selected(&app), 1);
    let mut held = plain(KeyCode::Up);
    held.kind = KeyEventKind::Repeat;
    app.key(held, &tx);
    assert_eq!(selected(&app), 0);
    assert!(rx.try_recv().is_err());
}

#[test]
fn manual_compaction_keeps_interrupt_priority_over_a_shared_paste_key() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[(AppInterrupt, "f3"), (AppClipboardPasteImage, "f3")],
    );
    assert!(app.start_compaction("", &tx));
    let Action::Compact(request) = rx.try_recv().unwrap() else {
        panic!()
    };
    app.key(function(3), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CancelSummary(id)) if id == request.id));
}

#[test]
fn compaction_shows_and_uses_only_the_new_interrupt_key() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(&mut app, &[(AppInterrupt, "f3")]);
    assert!(app.start_compaction("", &tx));
    let Action::Compact(request) = rx.try_recv().unwrap() else {
        panic!()
    };
    assert!(document(&mut app).contains("Compacting context... (f3 to cancel)"));
    app.key(plain(KeyCode::Esc), &tx);
    assert!(rx.try_recv().is_err());
    app.key(function(3), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CancelSummary(id)) if id == request.id));
}

#[test]
fn a_rebound_submit_and_single_line_editing_drive_rename() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[
            (TuiInputSubmit, "f4"),
            (TuiEditorDeleteWordBackward, "f5"),
            (TuiSelectCancel, "f6"),
        ],
    );
    app.command("/rename", &tx);
    app.event(Event::Paste("new name".into()), &tx);
    app.key(plain(KeyCode::Esc), &tx);
    app.key(plain(KeyCode::Enter), &tx);
    app.key(ctrl('w'), &tx);
    assert_eq!(app.rename_dialog.as_ref().unwrap().text(), "new name");
    assert!(rx.try_recv().is_err());
    assert!(document(&mut app).contains("f4 submit  f6 cancel"));
    app.key(function(5), &tx);
    app.key(function(4), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Rename { name, .. }) if name == "new"));
}

#[test]
fn jump_and_undo_accept_legacy_control_bytes_and_a_motion_cancels_jump() {
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(4);
    app.editor.set_text("abc").unwrap();
    app.editor.home();
    app.key(ctrl('5'), &tx);
    app.key(plain(KeyCode::Char('c')), &tx);
    assert_eq!(app.editor.cursor(), 2);
    app.key(ctrl('5'), &tx);
    app.key(plain(KeyCode::Left), &tx);
    assert_eq!(app.editor.cursor(), 1);
    app.key(ctrl('5'), &tx);
    app.key(ctrl('5'), &tx);
    app.key(plain(KeyCode::Char('x')), &tx);
    assert_eq!(app.editor.text(), "axbc");
    app.key(ctrl('7'), &tx);
    assert_eq!(app.editor.text(), "abc");
}

#[test]
fn history_beats_model_cycling_and_restores_a_multiline_draft() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[
            (TuiEditorHistoryPrevious, "ctrl+p"),
            (TuiEditorHistoryNext, "ctrl+n"),
        ],
    );
    app.editor.record_history("older");
    app.editor.set_text("first\nsecond").unwrap();
    app.key(ctrl('p'), &tx);
    assert_eq!(app.editor.text(), "older");
    app.key(ctrl('n'), &tx);
    assert_eq!(app.editor.text(), "first\nsecond");
    assert!(rx.try_recv().is_err());
}

#[test]
fn file_overrides_control_the_header_and_removing_the_file_restores_it() {
    let config = tempfile::tempdir().unwrap();
    let file = config.path().join("keybindings.toml");
    std::fs::write(
        &file,
        r#"
        "app.tools.expand" = "ctrl+e"
        "tui.editor.cursorLineEnd" = []
        "app.message.followUp" = "f8"
    "#,
    )
    .unwrap();
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(4);
    let load = || crate::presentation::keybindings(config.path(), None, Platform::default());
    app.apply_keybindings(load());
    assert!(document(&mut app).contains("Press ctrl+e to show full startup help"));
    app.key(ctrl('o'), &tx);
    assert!(!app.startup_expanded);
    app.key(ctrl('e'), &tx);
    assert!(app.startup_expanded);
    let expanded = document(&mut app);
    assert!(expanded.contains("ctrl+e to expand tools"));
    assert!(expanded.contains("f8 to queue follow-up"));
    std::fs::write(&file, "bad = [").unwrap();
    app.apply_keybindings(load());
    assert!(document(&mut app).contains("ctrl+e to expand tools"));
    std::fs::remove_file(file).unwrap();
    app.apply_keybindings(load());
    assert!(document(&mut app).contains("ctrl+o to expand tools"));
}

#[test]
fn unbound_actions_leave_no_empty_instructions_in_the_header_or_working_row() {
    let mut app = attached();
    bind(
        &mut app,
        &[(AppToolsExpand, ""), (AppClear, ""), (AppInterrupt, "")],
    );
    app.run = Some(running(&app));
    let header = document(&mut app);
    assert!(header.contains("ctrl+d exit"));
    assert!(header.contains("Use /hotkeys"));
    assert!(header.contains("Working"));
    assert!(!header.contains(" to interrupt)"));
    assert!(!header.contains("Press  to"));
    app.startup_expanded = true;
    let expanded = document(&mut app);
    assert!(!expanded.contains("twice to exit"));
    assert!(!expanded.contains("to expand tools"));
}

#[test]
fn follow_up_and_submit_are_chosen_by_action_instead_of_alt() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    app.run = Some(running(&app));
    bind(
        &mut app,
        &[(AppMessageFollowUp, "f5"), (TuiInputSubmit, "alt+enter")],
    );
    for (event, expected) in [
        (function(5), QueuedInputKind::FollowUp),
        (
            key(KeyCode::Enter, KeyModifiers::ALT),
            QueuedInputKind::Steering,
        ),
    ] {
        app.pending = false;
        app.editor.set_text("queued").unwrap();
        app.key(plain(KeyCode::Enter), &tx);
        assert!(rx.try_recv().is_err());
        app.key(event, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::QueueInput { kind, .. }) if kind == expected));
    }
}

#[test]
fn search_owns_the_rebound_input_and_keeps_the_draft_separate() {
    let (mut app, mut terminal) = fullscreen_chat(10, 80, 24);
    let (tx, _rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[
            (TuiAltScreenSearch, "f1"),
            (TuiAltScreenSearchNext, "f2"),
            (TuiAltScreenSearchPrevious, "f3"),
            (TuiAltScreenSearchClose, "f4"),
            (TuiEditorDeleteCharBackward, "f5"),
        ],
    );
    app.editor.set_text("draft").unwrap();
    app.key(
        key(
            KeyCode::Char('f'),
            KeyModifiers::SHIFT | KeyModifiers::CONTROL,
        ),
        &tx,
    );
    assert!(app.search.is_none());
    app.key(function(1), &tx);
    app.event(Event::Paste("opalx".into()), &tx);
    app.key(plain(KeyCode::Backspace), &tx);
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("opalx"));
    app.key(function(5), &tx);
    redraw(&mut app, &mut terminal);
    let initial = screen(&terminal);
    assert!(initial.join("\n").contains("↑ F3 · ↓ F2"));
    app.key(function(2), &tx);
    redraw(&mut app, &mut terminal);
    assert_ne!(screen(&terminal)[2], initial[2]);
    app.key(function(3), &tx);
    redraw(&mut app, &mut terminal);
    assert_eq!(screen(&terminal)[2], initial[2]);
    app.key(plain(KeyCode::Esc), &tx);
    assert!(app.search.is_some());
    app.key(function(4), &tx);
    assert!(app.search.is_none());
    assert_eq!(app.editor.text(), "draft");
}

#[test]
fn viewport_bindings_yield_to_an_open_menu_and_support_half_pages_and_lines() {
    let (mut app, _terminal) = fullscreen_chat(12, 60, 20);
    let (tx, _rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[
            (TuiAltScreenPageUp, "f1"),
            (TuiAltScreenHalfPageUp, "f2"),
            (TuiAltScreenLineDown, "f3"),
            (TuiAltScreenBottom, "f4"),
            (TuiSelectPageDown, "f1"),
            (TuiSelectCancel, "f5"),
        ],
    );
    let end = app.scroll.end();
    app.key(plain(KeyCode::PageUp), &tx);
    assert_eq!(app.scroll.top(), end);
    app.key(function(1), &tx);
    assert_eq!(app.scroll.top(), end - 10);
    app.key(function(2), &tx);
    assert_eq!(app.scroll.top(), end - 17);
    app.key(function(3), &tx);
    assert_eq!(app.scroll.top(), end - 16);
    app.key(function(4), &tx);
    assert_eq!(app.scroll.top(), end);
    app.key(plain(KeyCode::Char('/')), &tx);
    let rows = |app: &App| app.completion_rows(60, Style::default(), Style::default());
    let before = rows(&app);
    assert!(!before.is_empty());
    app.key(function(1), &tx);
    assert_ne!(rows(&app), before);
    assert_eq!(app.scroll.top(), end);
    app.key(function(5), &tx);
    assert!(!app.input.menu.open());
}

#[test]
fn named_session_actions_preserve_the_draft_and_respect_super() {
    let (tx, mut rx) = mpsc::channel(4);
    for action in [
        AppSessionNew,
        AppSessionResume,
        AppSessionTree,
        AppSessionFork,
    ] {
        let mut app = attached();
        bind(&mut app, &[(action, "super+s")]);
        app.editor.set_text("draft").unwrap();
        for modifiers in [
            KeyModifiers::META,
            KeyModifiers::HYPER,
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        ] {
            app.key(key(KeyCode::Char('s'), modifiers), &tx);
            assert!(rx.try_recv().is_err());
        }
        app.key(key(KeyCode::Char('s'), KeyModifiers::SUPER), &tx);
        match action {
            AppSessionNew => assert!(matches!(rx.try_recv(), Ok(Action::New { .. }))),
            AppSessionResume => assert!(matches!(rx.try_recv(), Ok(Action::Picker))),
            _ => {
                assert!(matches!(rx.try_recv(), Ok(Action::ReadTree { .. })));
                assert_eq!(
                    app.tree.as_ref().unwrap().mode == tree::Mode::Fork,
                    action == AppSessionFork
                );
            }
        }
        assert_eq!(app.editor.text(), "draft");
    }
}

#[test]
fn switching_by_shortcut_preserves_command_drafts_and_their_attachments() {
    let (tx, mut rx) = mpsc::channel(2);
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    bind(&mut app, &[(AppSessionResume, "f2"), (AppSessionNew, "f3")]);
    let draft = "/new unfinished\nnotes.txt";
    app.editor.set_text(draft).unwrap();
    let file = quip_runtime::prompt::Attachment::text("notes.txt".into(), "draft file".into());
    app.attachments.restore(id, vec![file.clone()]);
    app.key(function(2), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
    app.update(crate::network::Update::Picker(vec![]));
    app.key(plain(KeyCode::Esc), &tx);
    assert_eq!(app.editor.text(), draft);
    assert!(app.attachments.selected(id, draft) == vec![file]);

    app.editor.set_text("/resume unfinished").unwrap();
    app.key(function(3), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::New { .. })));
    assert_eq!(app.drafts[&id], "/resume unfinished");
}

#[test]
fn only_a_successfully_submitted_switch_command_consumes_the_draft() {
    for command in ["/resume", "/new", "/agents open Hume", "/agents parent"] {
        let (tx, mut rx) = mpsc::channel(1);
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.editor.set_text(command).unwrap();
        tx.try_send(Action::Picker).unwrap();
        app.key(plain(KeyCode::Enter), &tx);
        assert_eq!(app.editor.text(), command);
        assert!(!app.switching);
        rx.try_recv().unwrap();
        app.key(plain(KeyCode::Enter), &tx);
        assert!(app.switching && app.editor.is_empty());
        assert!(!app.drafts.contains_key(&id));
    }
}

#[test]
fn picker_queries_and_rename_keep_the_byte_limit_on_typing_and_yanking() {
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(2);
    bind(&mut app, &[(TuiEditorYank, "f1")]);
    // The picker shares the composer's kill ring.
    app.editor.set_text(&"x".repeat(1025)).unwrap();
    app.editor.kill_to_start();
    app.update(crate::network::Update::Picker(vec![]));
    for rename in [false, true] {
        if rename {
            app.picker_rename = Some((app.session.clone().unwrap(), String::new()));
        }
        app.editor.set_text("").unwrap();
        app.key(function(1), &tx);
        assert!(app.editor.is_empty());
        app.event(Event::Paste("x".repeat(1023)), &tx);
        app.key(plain(KeyCode::Char('λ')), &tx);
        assert_eq!(app.editor.text().len(), 1023);
        app.key(plain(KeyCode::Char('y')), &tx);
        app.key(plain(KeyCode::Char('z')), &tx);
        assert_eq!(app.editor.text().len(), 1024);
        assert!(app.editor.text().ends_with('y'));
    }
}

#[test]
fn tree_uses_the_rebound_clear_for_double_press_exit() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(&mut app, &[(AppClear, "f6")]);
    app.open_tree(tree::Mode::Tree, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::ReadTree { .. })));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(app.input.close_deadline.is_none());
    assert!(!app.key(function(6), &tx));
    assert!(app.tree.is_none());
    assert!(app.key(function(6), &tx));
}

#[test]
fn a_printable_shortcut_consumes_only_its_bound_key() {
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[(AppEditorExternal, "g"), (TuiEditorCursorLeft, "f7")],
    );
    app.key(ctrl('g'), &tx);
    assert!(!app.input.edit_external);
    app.key(plain(KeyCode::Char('g')), &tx);
    assert!(app.input.edit_external);
    assert!(app.editor.is_empty());
    app.key(plain(KeyCode::Char('λ')), &tx);
    app.key(plain(KeyCode::Left), &tx);
    assert_eq!(app.editor.cursor(), 'λ'.len_utf8());
    app.key(function(7), &tx);
    assert_eq!(app.editor.cursor(), 0);
}

#[test]
fn legacy_newlines_and_backslash_on_rebound_submit_keep_the_draft() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[(AppMessageFollowUp, ""), (TuiInputSubmit, "f1")],
    );
    app.editor.set_text("text\\").unwrap();
    app.key(function(1), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx);
    app.key(plain(KeyCode::Char('\n')), &tx);
    assert_eq!(app.editor.text(), "text\n\n\n");
    assert!(rx.try_recv().is_err());
}

#[test]
fn hotkeys_capture_the_current_labels_and_keep_old_notices_intact() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(&mut app, &[(AppToolsExpand, "f1"), (AppItemsInspect, "f2")]);
    app.command("/hotkeys", &tx);
    let table = |app: &mut App| {
        app.transcript
            .rows(160)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let first = table(&mut app);
    assert!(first.contains("F1") && first.contains("F2"));
    bind(&mut app, &[(AppToolsExpand, "f3")]);
    assert_eq!(table(&mut app), first);
    app.command("/help", &tx);
    let both = table(&mut app);
    assert!(both.contains("F1") && both.contains("F3"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn super_bound_in_chat_cannot_confirm_a_modal_question() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(&mut app, &[(AppToolsExpand, "super+enter")]);
    app.command("/import saved.jsonl", &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::SUPER), &tx);
    assert!(app.import_prompt.is_some());
    assert!(!app.startup_expanded);
    assert!(rx.try_recv().is_err());
}

#[test]
fn import_honors_the_rebound_confirmation_and_no_longer_accepts_legacy_aliases() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[
            (TuiSelectDown, "f1"),
            (TuiSelectConfirm, "super+enter"),
            (TuiSelectCancel, "f2"),
        ],
    );
    app.command("/import saved.jsonl", &tx);
    for event in [
        plain(KeyCode::Enter),
        ctrl('j'),
        plain(KeyCode::Esc),
        plain(KeyCode::Down),
    ] {
        app.key(event, &tx);
    }
    let dialog = app.import_prompt.as_ref().unwrap().rows(120, &app.keymap);
    assert!(dialog.iter().any(|line| {
        line.to_string()
            .contains("up/f1 navigate  super+enter select  f2 cancel")
    }));
    assert!(rx.try_recv().is_err());
    app.key(function(1), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::SUPER), &tx);
    assert!(app.import_prompt.is_none());
    assert!(rx.try_recv().is_err(), "No cancels the import");
    app.command("/import saved.jsonl", &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::SUPER), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Import { .. })));
}

#[test]
fn delete_never_treats_a_configured_cancel_or_confirm_as_consent() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    bind(
        &mut app,
        &[(TuiSelectConfirm, "f1"), (TuiSelectCancel, "y")],
    );
    for event in [function(1), plain(KeyCode::Char('y'))] {
        app.command("/delete", &tx);
        assert!(app.delete_dialog.is_some());
        app.key(event, &tx);
        assert!(app.delete_dialog.is_none());
        assert!(rx.try_recv().is_err());
    }
    bind(&mut app, &[(TuiSelectCancel, "f2")]);
    app.command("/delete", &tx);
    app.key(plain(KeyCode::Char('y')), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Delete { .. })));
}

#[test]
fn picker_rebindings_keep_scope_priority_and_protect_a_nonempty_query() {
    let mut app = attached();
    let mut session = app.session.clone().unwrap();
    session.id = quip_types::SessionId::new();
    session.root_id = session.id;
    session.name = "Project notes".into();
    app.update(crate::network::Update::Picker(vec![
        crate::network::PickerRow {
            ephemeral: false,
            shell: None,
            session,
            run: None,
            goal: None,
            first_prompt: None,
            message_count: 0,
            coordination: Default::default(),
        },
    ]));
    bind(
        &mut app,
        &[
            (TuiInputTab, "f1"),
            (AppSessionToggleSort, "f1 f2"),
            (AppSessionDeleteNoninvasive, "f3"),
            (AppSessionDelete, ""),
            (TuiSelectConfirm, "f4"),
            (TuiSelectCancel, "f5"),
            (AppSessionRename, "f6"),
            (TuiInputSubmit, "f7"),
        ],
    );
    let (tx, mut rx) = mpsc::channel(4);
    let sort = app.picker_sort;
    app.picker_all = false;
    app.key(plain(KeyCode::Tab), &tx);
    assert!(!app.picker_all);
    app.key(function(1), &tx);
    assert!(app.picker_all);
    assert!(app.picker_sort == sort);
    app.key(function(2), &tx);
    assert!(app.picker_sort != sort);
    app.key(plain(KeyCode::Char('p')), &tx);
    app.key(function(3), &tx);
    assert!(app.picker_delete.is_none());
    app.key(plain(KeyCode::Backspace), &tx);
    app.key(ctrl('d'), &tx);
    assert!(app.picker_delete.is_none());
    app.key(function(3), &tx);
    assert!(app.picker_delete.is_some());
    // The configurable confirmation cannot bypass the literal delete key.
    app.key(function(4), &tx);
    assert!(app.picker_delete.is_none());
    assert!(rx.try_recv().is_err());
    app.key(function(6), &tx);
    assert!(app.picker_rename.is_some());
    app.key(plain(KeyCode::Enter), &tx);
    assert!(rx.try_recv().is_err());
    app.key(function(7), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Rename { .. })));
}

fn goal_chat(status: quip_types::GoalStatusKind) -> App {
    let mut app = attached();
    app.run = Some(running(&app));
    app.goal = Some(quip_types::GoalCard {
        id: Some(quip_types::GoalId::new()),
        objective: "Finish the fixture".into(),
        status,
        blocked_on: None,
    });
    app.goal_loaded = true;
    app
}

#[test]
fn rename_from_the_menu_or_with_a_name_only_changes_the_current_goals_chat() {
    use crate::network::Update;
    use quip_types::GoalStatusKind::{Blocked, Running};
    let enter = plain(KeyCode::Enter);
    for state in [Running, Blocked] {
        let mut app = goal_chat(state);
        if state == Blocked {
            app.run.as_mut().unwrap().state = quip_types::RunState::Blocked;
        }
        let (tx, mut rx) = mpsc::channel(4);
        let original_run = app.run.clone();
        let original_goal = app.goal.clone();
        for (input, expected) in [
            ("/ren", "Dialog title"),
            ("/rename New title", "New title"),
            ("/name Alias title", "Alias title"),
        ] {
            for ch in input.chars() {
                app.key(plain(KeyCode::Char(ch)), &tx);
            }
            if input == "/ren" {
                assert!(document(&mut app).contains("[name] — Rename the current chat"));
                app.key(enter, &tx);
                assert!(document(&mut app).contains("Rename this chat"));
                assert!(rx.try_recv().is_err());
                app.event(Event::Paste(expected.into()), &tx);
            }
            app.key(enter, &tx);
            let Ok(Action::Rename {
                mut session, name, ..
            }) = rx.try_recv()
            else {
                panic!("expected a rename for {input}");
            };
            assert_eq!(Some(&session), app.session.as_ref());
            assert_eq!(name, expected);
            session.name = name;
            session.metadata_revision += 1;
            app.update(Update::Renamed(session));
            app.update(Update::Accepted);
            assert_eq!(app.session.as_ref().unwrap().name, expected);
            assert_eq!(app.run, original_run);
            assert_eq!(app.goal, original_goal);
            assert!(rx.try_recv().is_err());
        }
        app.editor.set_text("/name").unwrap();
        app.key(enter, &tx);
        assert!(app.status.contains("Alias title"));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn rename_before_attachment_leaves_the_draft_in_place() {
    let mut app = App::default();
    let (tx, mut rx) = mpsc::channel(1);
    app.editor.set_text("/rename Keep me").unwrap();
    app.key(plain(KeyCode::Enter), &tx);
    assert!(app.status.contains("Open a chat"));
    assert_eq!(app.editor.text(), "/rename Keep me");
    assert!(rx.try_recv().is_err());
}

#[test]
fn double_clear_pauses_the_goal_once_and_exits_only_after_its_receipt() {
    use quip_types::GoalStatusKind::{Running, Waiting};
    for (state, press) in [(Running, ctrl('c')), (Waiting, function(2))] {
        let mut app = goal_chat(state);
        if state == Waiting {
            bind(&mut app, &[(AppClear, "f2")]);
            app.run = None;
        }
        app.editor.set_text("unfinished draft").unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let shown = app.displayed_goal_id().unwrap();
        assert!(!app.key(press, &tx));
        assert!(app.input.close_deadline.is_some());
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
            session_id,
            action: crate::goal::Action::Change(Some(id), crate::goal::Change::Pause),
            ..
        }) if session_id == app.session.as_ref().unwrap().id && id == shown));
        assert!(!app.key(press, &tx));
        assert!(app.input.closing && app.input.close_deadline.is_some());
        assert_eq!(app.editor.text(), "unfinished draft");
        assert!(app.worker_update(
            crate::network::Update::GoalNotice("Goal paused.".into()),
            &tx
        ));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn held_turn_redirects_enter_and_interrupt_before_history_catches_up() {
    use crate::network::{QueueTarget, Update};
    use quip_types::GoalStatusKind::{Blocked, Running};
    for starting in [true, false] {
        for interrupt in [true, false] {
            let mut app = goal_chat(Running);
            let id = app.displayed_goal_id().unwrap();
            let session_id = app.session.as_ref().unwrap().id;
            if starting {
                app.update(Update::GoalStarted(session_id, id));
            }
            let (tx, mut rx) = mpsc::channel(2);
            app.editor.set_text("first").unwrap();
            assert!(!app.key(plain(KeyCode::Enter), &tx));
            assert!(
                matches!(rx.try_recv(),Ok(Action::QueueInput{target:QueueTarget::Goal(target),..}) if target==id)
            );
            let mut card = app.goal.clone().unwrap();
            card.status = Blocked;
            app.update(Update::GoalCard {
                session_id,
                goal: Some(card),
            });
            let run = running(&app);
            app.update(Update::Run(Some(run.clone())));
            app.update(Update::Accepted);
            if interrupt {
                assert!(!app.key(ctrl('c'), &tx));
                assert!(rx.try_recv().is_err());
                assert!(!app.key(ctrl('c'), &tx));
                assert!(matches!(rx.try_recv(),Ok(Action::Pause(lease)) if lease==run.lease()));
            } else {
                app.editor.set_text("second").unwrap();
                assert!(!app.key(plain(KeyCode::Enter), &tx));
                assert!(
                    matches!(rx.try_recv(),Ok(Action::QueueInput{target:QueueTarget::Run(lease),..}) if lease==run.lease())
                );
            }
        }
    }
}

#[test]
fn held_turn_keeps_clear_targeted_before_the_first_full_card() {
    use crate::{
        goal::{Action as GoalAction, Change},
        network::Update,
    };
    let mut app = attached();
    let id = quip_types::GoalId::new();
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::GoalStarted(session_id, id));
    app.update(Update::GoalCard {
        session_id,
        goal: Some(quip_types::GoalCard {
            id: Some(id),
            status: quip_types::GoalStatusKind::Blocked,
            objective: String::new(),
            blocked_on: None,
        }),
    });
    app.update(Update::Run(Some(running(&app))));
    app.update(Update::Accepted);
    let (tx, mut rx) = mpsc::channel(1);
    app.editor.set_text("/goal clear").unwrap();
    assert!(!app.key(plain(KeyCode::Enter), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Goal {
        action: GoalAction::Change(Some(target), Change::Cancel), ..
    }) if target == id));
}

#[test]
fn enter_steers_the_active_work_even_between_goal_attempts() {
    use crate::network::QueueTarget;
    use quip_types::GoalStatusKind::{Blocked, Paused, Running, Waiting};
    for status in [Running, Waiting, Paused, Blocked] {
        for working in [true, false] {
            for follow_up in [true, false] {
                let mut app = goal_chat(status);
                let id = app.displayed_goal_id().unwrap();
                let lease = app.run.as_ref().unwrap().lease();
                if !working {
                    app.run = None;
                }
                let (tx, mut rx) = mpsc::channel(1);
                app.editor.set_text("consider this").unwrap();
                let modifiers = if follow_up {
                    KeyModifiers::ALT
                } else {
                    KeyModifiers::NONE
                };
                assert!(!app.key(key(KeyCode::Enter, modifiers), &tx));
                let action = rx.try_recv().unwrap();
                if !working && !follow_up && matches!(status, Paused | Blocked) {
                    assert!(matches!(
                        action,
                        Action::Submit {
                            supersede: None,
                            ..
                        }
                    ));
                } else {
                    let expected = if working && matches!(status, Paused | Blocked) {
                        QueueTarget::Run(lease)
                    } else {
                        QueueTarget::Goal(id)
                    };
                    let Action::QueueInput {
                        target, kind, text, ..
                    } = action
                    else {
                        panic!("expected queued input")
                    };
                    assert_eq!(target, expected);
                    assert_eq!(
                        kind,
                        if follow_up {
                            QueuedInputKind::FollowUp
                        } else {
                            QueuedInputKind::Steering
                        }
                    );
                    assert_eq!(text, "consider this");
                }
                assert!(app.editor.is_empty() && rx.try_recv().is_err());
            }
        }
    }
}

#[test]
fn goal_controls_do_not_confuse_a_blocked_goal_with_a_standalone_run() {
    use crate::goal::{Action as GoalAction, Change};
    use quip_types::GoalStatusKind;
    let mut app = goal_chat(GoalStatusKind::Blocked);
    app.run.as_mut().unwrap().state = quip_types::RunState::Blocked;
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("keep this draft").unwrap();
    assert!(!app.key(plain(KeyCode::Enter), &tx));
    assert!(
        matches!(rx.try_recv(), Ok(Action::Submit { text, supersede:Some(lease), .. })
        if text == "keep this draft" && lease == app.run.as_ref().unwrap().lease())
    );
    assert!(app.editor.is_empty());
    let shown = app.goal.as_ref().unwrap().id.unwrap();
    for (text, name) in [
        ("/run-resume", "run"),
        ("/goal resume", "resume"),
        ("/goal pause", "pause"),
        ("/goal cancel", "cancel"),
        ("/goal clear", "cancel"),
    ] {
        app.pending = false;
        app.editor.set_text(text).unwrap();
        assert!(!app.key(plain(KeyCode::Enter), &tx));
        let Ok(Action::Goal {
            action: GoalAction::Change(Some(target), change),
            ..
        }) = rx.try_recv()
        else {
            panic!("missing goal command for {text}")
        };
        assert_eq!(target, shown);
        assert!(matches!(
            (name, change),
            ("run", Change::ResumeRun(_))
                | ("resume", Change::Resume(None, Some(_)))
                | ("pause", Change::Pause)
                | ("cancel", Change::Cancel)
        ));
    }
    let explicit = quip_types::GoalId::new();
    app.pending = false;
    app.editor
        .set_text(&format!("/goal cancel {explicit}"))
        .unwrap();
    app.key(plain(KeyCode::Enter), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Goal {
        action: GoalAction::Change(Some(id), Change::Cancel), ..
    }) if id == explicit));
}

#[test]
fn goal_clear_during_thinking_only_cancels_the_displayed_goal() {
    use crate::{
        goal::{Action as GoalAction, Change},
        network::Update,
    };
    use quip_types::{GoalStatusKind, TurnPhase, TurnPreview};
    for (pending, advanced) in [(false, false), (true, false), (true, true)] {
        let mut app = goal_chat(GoalStatusKind::Running);
        let id = app.displayed_goal_id().unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        app.update(Update::Preview(TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: app.run.as_ref().unwrap().lease(),
            stream_id: "live".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: String::new(),
            thinking: "working".into(),
            tools: Vec::new(),
            usage: Default::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        }));
        assert!(app.is_working());
        app.pending = pending;
        for ch in "/goal clear".chars() {
            app.key(plain(KeyCode::Char(ch)), &tx);
        }
        assert!(!app.key(plain(KeyCode::Enter), &tx));
        assert!(app.editor.is_empty());
        if pending {
            assert!(rx.try_recv().is_err());
            app.editor.set_text("next draft").unwrap();
            if advanced {
                app.goal.as_mut().unwrap().id = Some(quip_types::GoalId::new());
            }
            app.update(Update::GoalNotice("accepted".into()));
            app.follow_goal_commands(&tx);
            assert_eq!(app.editor.text(), "next draft");
        }
        if !advanced {
            assert!(matches!(rx.try_recv(), Ok(Action::Goal {
                action: GoalAction::Change(Some(target), Change::StopAfterTool {lease,cancel:true}), ..
            }) if target == id && lease == app.run.as_ref().unwrap().lease()));
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn goal_creation_binds_the_paused_chat_lease_at_enter() {
    use crate::{goal::Action as GoalAction, network::Update};
    for pending in [false, true] {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let mut run = running(&app);
        run.state = quip_types::RunState::Paused;
        let lease = run.lease();
        app.update(Update::Run(Some(run.clone())));
        app.pending = pending;
        let draft = "/goal finish λ\n- Tests pass";
        app.editor.set_text(draft).unwrap();
        app.key(plain(KeyCode::Enter), &tx);
        assert!(app.editor.is_empty());
        if pending {
            assert!(rx.try_recv().is_err());
            run.epoch += 1;
            app.update(Update::Run(Some(run)));
            app.update(Update::GoalNotice("accepted".into()));
            app.follow_goal_commands(&tx);
        }
        let Action::Goal {
            action: GoalAction::CreateAfterChat { spec, lease: seen },
            draft: submitted,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected a goal bound to the paused chat")
        };
        assert_eq!(seen, lease);
        assert_eq!(spec.objective, "finish λ");
        assert_eq!(spec.criteria, ["Tests pass"]);
        assert_eq!(submitted, draft);
        app.update(Update::Error {
            message: "turn changed".into(),
            draft: Some(submitted),
        });
        assert_eq!(app.editor.text(), draft);
        assert!(!app.pending);
    }
}

#[test]
fn goal_creation_never_picks_up_an_unseen_pause_or_replaces_a_held_goal() {
    use crate::{goal::Action as GoalAction, network::Update};
    use quip_types::{GoalStatusKind, RunState};
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    let mut run = running(&app);
    app.update(Update::Run(Some(run.clone())));
    app.editor.set_text("/goal later").unwrap();
    app.key(plain(KeyCode::Enter), &tx);
    // No unseen pause can authorize replacing the chat. A queue
    // request owns neither the current run nor a later stopped run.
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::Goal {
            action: GoalAction::Queue(_),
            ..
        })
    ));
    run.state = RunState::Paused;
    app.update(Update::Run(Some(run)));
    app.follow_goal_commands(&tx);
    assert!(rx.try_recv().is_err());

    for status in [GoalStatusKind::Paused, GoalStatusKind::Blocked] {
        let mut app = goal_chat(status);
        app.run.as_mut().unwrap().state = RunState::Paused;
        app.editor.set_text("/goal later").unwrap();
        app.key(plain(KeyCode::Enter), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: GoalAction::Create(_),
                ..
            })
        ));
    }

    let mut app = attached();
    let mut run = running(&app);
    run.state = RunState::Paused;
    app.update(Update::Run(Some(run)));
    app.editor.set_text("/goal queue later").unwrap();
    app.key(plain(KeyCode::Enter), &tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::Goal {
            action: GoalAction::Queue(_),
            ..
        })
    ));
}

#[test]
fn goal_clear_while_starting_waits_for_the_accepted_goal_id() {
    use crate::network::Update;
    let goal = quip_types::GoalId::new();
    let mut app = attached();
    let session = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    for command in ["/goal finish a fixture", "/goal clear"] {
        app.editor.set_text(command).unwrap();
        app.key(plain(KeyCode::Enter), &tx);
        assert!(app.editor.is_empty());
    }
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::Goal {
            action: crate::goal::Action::Create(_),
            ..
        })
    ));
    app.update(Update::GoalStarted(session, goal));
    app.follow_goal_commands(&tx);
    assert!(rx.try_recv().is_err());
    app.update(Update::GoalNotice("Goal started".into()));
    app.follow_goal_commands(&tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Goal {
        action: crate::goal::Action::Change(Some(id), crate::goal::Change::Cancel), ..
    }) if id == goal));
}

#[test]
fn clear_while_starting_a_goal_pauses_only_the_accepted_goal() {
    use crate::network::Update;
    let goal = quip_types::GoalId::new();
    for command in [
        "/goal finish the fixture",
        "/goal queue finish the fixture",
        &format!("/goal reopen {goal}"),
    ] {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let session = app.session.as_ref().unwrap().id;
        app.editor.set_text(command).unwrap();
        app.key(plain(KeyCode::Enter), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal { .. })));
        app.editor.set_text("keep me").unwrap();
        assert!(!app.key(ctrl('c'), &tx));
        app.update(Update::GoalStarted(session, goal));
        app.follow_pause(&tx);
        assert!(rx.try_recv().is_err());
        app.update(Update::GoalNotice("Goal started".into()));
        app.follow_pause(&tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
        action: crate::goal::Action::Change(Some(id), crate::goal::Change::Pause), ..
    }) if id == goal));
        assert_eq!(app.editor.text(), "keep me");
    }
}

#[test]
fn clear_during_queue_keeps_targeting_the_current_active_goal() {
    use crate::network::Update;
    let mut app = goal_chat(quip_types::GoalStatusKind::Running);
    let active = app.displayed_goal_id().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("/goal queue later").unwrap();
    app.key(plain(KeyCode::Enter), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Goal { .. })));
    app.editor.set_text("keep me").unwrap();
    assert!(!app.key(ctrl('c'), &tx));
    app.update(Update::GoalNotice("Goal added to the queue".into()));
    app.follow_pause(&tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Goal {
        action: crate::goal::Action::Change(Some(id), crate::goal::Change::Pause), ..
    }) if id == active));
    assert_eq!(app.editor.text(), "keep me");
}

#[test]
fn clear_before_the_first_card_preserves_the_draft_and_checks_the_lease() {
    use crate::network::Update;
    for (has_goal, changed) in [(true, false), (true, true), (false, false)] {
        let mut app = goal_chat(quip_types::GoalStatusKind::Running);
        let session_id = app.session.as_ref().unwrap().id;
        let lease = app.run.as_ref().unwrap().lease();
        let goal = app.goal.take().filter(|_| has_goal);
        app.goal_loaded = false;
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("keep me").unwrap();
        assert!(!app.key(ctrl('c'), &tx));
        if changed {
            app.run.as_mut().unwrap().epoch += 1;
        }
        app.update(Update::GoalCard { session_id, goal });
        app.follow_pause(&tx);
        assert_eq!(app.editor.text(), "keep me");
        if has_goal && !changed {
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == lease));
        }
        assert!(rx.try_recv().is_err());
        if !has_goal {
            assert!(!app.key(ctrl('c'), &tx));
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == lease));
        }
    }
}

#[test]
fn the_clear_key_waits_for_a_receipt_but_never_pauses_the_next_goal() {
    for replacement in [false, true] {
        let mut app = goal_chat(quip_types::GoalStatusKind::Running);
        let id = app.goal.as_ref().unwrap().id.unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        app.pending = true;
        assert!(!app.key(ctrl('c'), &tx));
        app.follow_pause(&tx);
        assert!(rx.try_recv().is_err());
        if replacement {
            app.goal.as_mut().unwrap().id = Some(quip_types::GoalId::new());
        }
        app.pending = false;
        app.follow_pause(&tx);
        if !replacement {
            assert!(matches!(rx.try_recv(), Ok(Action::Goal {
                action: crate::goal::Action::Change(Some(target), crate::goal::Change::Pause), ..
            }) if target == id));
        }
        app.pending = false;
        app.follow_pause(&tx);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn goal_menu_lists_controls_and_does_not_intercept_complete_commands() {
    let app = attached();
    let items = app.argument_items("goal", "").unwrap();
    for verb in ["pause", "resume", "cancel"] {
        assert!(items.iter().any(|item| item.value == verb));
        assert!(app.argument_items("goal", verb).is_none());
    }
    assert!(app.argument_items("goal", "finish the work").is_none());
}

#[test]
fn tab_queues_a_follow_up_only_for_an_active_turn_and_enter_steers() {
    use crate::network::QueueTarget;
    for (code, kind) in [
        (KeyCode::Enter, QueuedInputKind::Steering),
        (KeyCode::Tab, QueuedInputKind::Steering),
    ] {
        let mut app = attached();
        let run = running(&app);
        let lease = run.lease();
        app.run = Some(run);
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("test that change").unwrap();
        app.key(plain(code), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::QueueInput {
            target: QueueTarget::Run(target), kind: received, text, ..
        }) if target == lease && received == kind && text == "test that change"));
        assert!(app.editor.is_empty());
    }
}

fn queued(text: &str) -> quip_types::QueuedInputPreview {
    quip_types::QueuedInputPreview {
        images: Vec::new(),
        observer_reply: false,
        reply_during_tool: None,
        waiting_for_workspace: false,
        id: Some(quip_types::NodeId::new()),
        goal_id: None,
        kind: QueuedInputKind::FollowUp,
        preview: text.into(),
    }
}

#[test]
fn observer_reply_has_one_speaker_while_the_tool_runs_and_as_history_arrives() {
    use crate::network::Update;
    use quip_types::{
        ContentBlock, ConversationNode, Message, NodeId, NodePayload, OBSERVER_KIND, Role,
    };
    let mut app = attached();
    app.run = Some(running(&app));
    let branch = app.branch.clone().unwrap();
    let mut question = queued("/observer Ready?");
    question.kind = QueuedInputKind::Steering;
    question.observer_reply = true;
    question.reply_during_tool = Some("Observer: Still waiting.".into());
    let mut other = queued("Quote that.");
    other.kind = QueuedInputKind::Steering;
    other.reply_during_tool = Some("Observer: Quoted.".into());
    app.update(Update::InputQueue {
        branch_id: branch.id,
        items: vec![question.clone(), other],
    });
    let shown = document(&mut app);
    assert_eq!(shown.matches("Observer: Still waiting.").count(), 1);
    assert!(!shown.contains("Quip · Observer: Still waiting."));
    assert!(shown.contains("Quip · Observer: Quoted."));
    let rows = app.inline_document(180, 50);
    let speaker = rows
        .iter()
        .flat_map(|row| &row.spans)
        .find(|span| span.content.contains("Observer:"))
        .unwrap();
    assert_eq!(speaker.style.fg, crate::palette::role("mdHeading").fg);

    let id = question.id.unwrap();
    let node = |id, parent, payload| ConversationNode {
        id,
        parent,
        session_id: branch.session_id,
        branch_id: branch.id,
        created_at: 1,
        step_ms: None,
        payload,
    };
    let nodes = vec![
        node(
            id,
            None,
            NodePayload::Message(Message::text(Role::User, question.preview)),
        ),
        node(
            NodeId::new(),
            Some(id),
            NodePayload::CustomMessage {
                kind: OBSERVER_KIND.into(),
                display: true,
                content: vec![ContentBlock::text("Observer: Still waiting.")],
            },
        ),
    ];
    app.update(Update::History {
        branch,
        nodes,
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
    let shown = document(&mut app);
    assert_eq!(shown.matches("Observer: Still waiting.").count(), 1);
    assert_eq!(shown.matches("/observer Ready?").count(), 1);
    assert!(shown.contains("Quip · Observer: Quoted."));
}

#[test]
fn answered_steering_shows_one_reply_and_only_pending_messages_can_be_edited() {
    use crate::network::Update;
    let mut app = attached();
    app.run = Some(running(&app));
    let branch_id = app.branch.as_ref().unwrap().id;
    let mut items = vec![queued("Still running?"), queued("How far along?")];
    for item in &mut items {
        item.kind = QueuedInputKind::Steering;
        item.reply_during_tool = Some(String::new());
    }
    items[1].reply_during_tool = Some("Yes.\n\x1b[32mHalfway there.\x1b[0m".into());
    app.update(Update::InputQueue {
        branch_id,
        items: items.clone(),
    });
    let shown = document(&mut app);
    assert!(shown.contains("You · Still running?"));
    assert!(shown.contains("You · How far along?"));
    assert_eq!(shown.matches("Quip · Yes.").count(), 1);
    assert!(shown.lines().any(|row| row.trim() == "Halfway there."));
    assert!(!shown.contains("[32m"));
    assert!(!shown.contains("Queued for") && !shown.contains("edit queued"));
    let (tx, mut rx) = mpsc::channel(4);
    let edit = key(KeyCode::Left, KeyModifiers::SHIFT);
    app.key(edit, &tx);
    app.key(key(KeyCode::Up, KeyModifiers::ALT), &tx);
    assert!(!app.dialog_open() && rx.try_recv().is_err());

    let pending = queued("Summarize the results.");
    let expected = pending.id.unwrap();
    items.push(pending);
    app.update(Update::InputQueue { branch_id, items });
    let shown = document(&mut app);
    assert!(shown.contains("Queued follow-ups"));
    assert!(shown.contains("Shift+Left edit queued message"));
    app.key(edit, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::TakeQueuedInput { id, .. }) if id == expected));
}

#[test]
fn shift_left_edits_a_single_identified_message_directly_only_in_an_empty_editor() {
    let mut app = attached();
    let branch = app.branch.as_ref().unwrap().id;
    let only = queued("draft");
    app.input_queue = Some((branch, vec![only.clone()]));
    let (tx, mut rx) = mpsc::channel(4);
    let edit = key(KeyCode::Left, KeyModifiers::SHIFT);
    app.editor.set_text("unsent").unwrap();
    app.key(edit, &tx);
    assert!(rx.try_recv().is_err());
    assert!(!app.dialog_open());
    assert_eq!(app.editor.text(), "unsent");
    app.editor.clear();
    assert!(document(&mut app).contains("Shift+Left edit queued message"));
    app.key(edit, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::TakeQueuedInput {
        branch_id, id, ..
    }) if Some(id) == only.id && branch_id == branch));
}

#[test]
fn queued_picker_keeps_display_order_and_edits_the_chosen_id_across_a_refresh() {
    use crate::{editor::QueuedText, network::Update};
    let mut app = attached();
    app.run = Some(running(&app));
    let branch = app.branch.as_ref().unwrap().id;
    let mut earlier = queued("same preview");
    earlier.kind = QueuedInputKind::Steering;
    let chosen = queued("same preview");
    let id = chosen.id.unwrap();
    let last = queued("last");
    app.input_queue = Some((branch, vec![earlier, chosen.clone(), last.clone()]));
    let (tx, mut rx) = mpsc::channel(4);
    app.key(key(KeyCode::Left, KeyModifiers::SHIFT), &tx);
    assert!(document(&mut app).contains("→ 3. Follow-up · last"));
    assert!(document(&mut app).contains("1. Steering · same preview"));
    app.key(plain(KeyCode::Up), &tx);
    assert!(document(&mut app).contains("→ 2. Follow-up · same preview"));
    // The earlier message was consumed, and a new one arrived.
    let new = queued("new");
    app.update(Update::InputQueue {
        branch_id: branch,
        items: vec![chosen, last.clone(), new.clone()],
    });
    assert!(rx.try_recv().is_err());
    app.key(plain(KeyCode::Enter), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::TakeQueuedInput {
        id: taken, branch_id, ..
    }) if taken == id && branch_id == branch));
    assert!(app.restoring_inputs && !app.dialog_open());
    app.update(Update::RestoredInputs(vec![quip_types::QueuedInput {
        id,
        kind: QueuedInputKind::FollowUp,
        text: "/close\ncomplete text".into(),
        expanded: None,
        attachments: vec![],
    }]));
    assert_eq!(app.input_queue, Some((branch, vec![last, new])));
    app.editor.insert(" edited").unwrap();
    let handoff = app.snapshot_for_update().unwrap();
    app.editor.clear();
    app.restore_after_update(handoff);
    assert_eq!(app.editor.text(), "/close\ncomplete text edited");
    assert_eq!(app.editor.queued, Some(QueuedText::Literal));
    assert!(rx.try_recv().is_err());
}

#[test]
fn queued_picker_cancels_locally_and_keeps_the_rebound_keys_on_a_short_screen() {
    let (mut app, mut terminal) = fullscreen_chat(1, 24, 7);
    app.run = Some(running(&app));
    let branch = app.branch.as_ref().unwrap().id;
    app.input_queue = Some((branch, (0..15).map(|_| queued("wide 絵\nnext")).collect()));
    let original = app.input_queue.clone();
    let (tx, mut rx) = mpsc::channel(4);
    app.key(key(KeyCode::Left, KeyModifiers::SHIFT), &tx);
    app.event(Event::Paste("never inserted".into()), &tx);
    app.key(plain(KeyCode::PageUp), &tx);
    redraw(&mut app, &mut terminal);
    assert!(
        screen(&terminal)
            .join("\n")
            .contains("→ 9. Follow-up · wide")
    );
    app.key(plain(KeyCode::Esc), &tx);
    assert!(!app.dialog_open() && app.editor.is_empty());
    assert_eq!(app.input_queue, original);

    bind(
        &mut app,
        &[
            (AppEditQueued, "f2"),
            (TuiSelectUp, "f3"),
            (TuiSelectConfirm, "f4"),
            (TuiSelectCancel, "f6"),
        ],
    );
    assert!(
        app.keymap
            .hotkeys(true)
            .contains("Choose a queued message to edit")
    );
    assert!(document(&mut app).contains("F2 choose a queued message to edit"));
    app.key(function(2), &tx);
    app.key(function(3), &tx);
    app.key(plain(KeyCode::Enter), &tx);
    let shown = document(&mut app);
    assert!(shown.contains("→ 14. Follow-up · wide 絵 next"));
    assert!(shown.contains("f4 edit  f6 cancel"));
    app.key(plain(KeyCode::Down), &tx);
    assert!(document(&mut app).contains("→ 15. Follow-up · wide"));
    app.key(function(6), &tx);
    assert!(!app.dialog_open() && app.editor.is_empty());
    bind(
        &mut app,
        &[
            (AppEditQueued, "f2"),
            (TuiSelectConfirm, "f2"),
            (TuiSelectCancel, ""),
        ],
    );
    app.key(function(2), &tx);
    assert!(document(&mut app).contains("ctrl+c cancel"));
    app.key(ctrl('c'), &tx);
    assert!(!app.dialog_open() && app.editor.is_empty());
    bind(
        &mut app,
        &[(AppEditQueued, "f2"), (TuiSelectCancel, ""), (AppClear, "")],
    );
    app.key(function(2), &tx);
    assert!(document(&mut app).contains("f2 cancel"));
    app.key(function(2), &tx);
    assert!(!app.dialog_open() && app.editor.is_empty());
    assert_eq!(app.input_queue, original);
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_delayed_model_panel_waits_for_the_queue_chooser() {
    use crate::app::tests::{chat_model_update, model_state};
    let mut app = attached();
    let branch = app.branch.as_ref().unwrap().id;
    app.input_queue = Some((branch, vec![queued("first"), queued("second")]));
    let (tx, mut rx) = mpsc::channel(4);
    app.command("/model", &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::ReadChatModels(_))));
    app.key(key(KeyCode::Left, KeyModifiers::SHIFT), &tx);
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    assert!(!app.chat_model_needs_tick());
    assert!(!app.apply_requested_chat_model(&tx));
    assert!(document(&mut app).contains("Edit queued message"));
    app.key(plain(KeyCode::Esc), &tx);
    assert!(app.chat_model_needs_tick());
    assert!(app.apply_requested_chat_model(&tx));
    assert!(document(&mut app).contains("Select Model"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn queued_picker_never_substitutes_a_neighbor_or_overwrites_a_new_draft() {
    let (tx, mut rx) = mpsc::channel(4);
    for change in 0..5 {
        let mut app = attached();
        let branch = app.branch.as_ref().unwrap().id;
        let mut items = vec![queued("other"), queued("selected")];
        app.input_queue = Some((branch, items.clone()));
        app.key(key(KeyCode::Left, KeyModifiers::SHIFT), &tx);
        match change {
            0 => items[1] = queued("selected"),
            1 => items[1].preview = "changed".into(),
            2 => {
                items.pop();
            }
            3 => app.editor.set_text("arrived on reconnect").unwrap(),
            _ => app.session.as_mut().unwrap().active_branch = quip_types::BranchId::new(),
        }
        app.update(crate::network::Update::InputQueue {
            branch_id: branch,
            items,
        });
        app.key(plain(KeyCode::Enter), &tx);
        assert!(rx.try_recv().is_err());
        assert!(!app.dialog_open());
        assert!(app.status.contains("No message was taken"));
        if change == 3 {
            assert_eq!(app.editor.text(), "arrived on reconnect");
        }
    }
}

#[test]
fn reattaching_discards_the_unconfirmed_choice_and_legacy_rows_cannot_be_taken_by_position() {
    use crate::network::Update;
    let mut app = attached();
    let branch = app.branch.clone().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let edit = key(KeyCode::Left, KeyModifiers::SHIFT);
    app.input_queue = Some((branch.id, vec![queued("one"), queued("two")]));
    app.key(edit, &tx);
    assert!(app.dialog_open());
    app.update(Update::Attached {
        session: Box::new(app.session.clone().unwrap()),
        branch: branch.clone(),
        ephemeral: false,
        nodes: vec![],
        run: None,
        summaries: vec![],
        names: Default::default(),
    });
    let mut legacy = queued("older daemon");
    legacy.id = None;
    app.update(Update::InputQueue {
        branch_id: branch.id,
        items: vec![legacy],
    });
    app.key(edit, &tx);
    assert!(!app.dialog_open());
    assert!(document(&mut app).contains("edit all queued messages"));
    assert!(app.editor.is_empty());
    assert!(rx.try_recv().is_err());
}

#[test]
fn ctrl_d_detaches_without_interrupting_a_saved_turn_on_linux_and_mac() {
    for darwin in [false, true] {
        let (tx, mut rx) = mpsc::channel(8);
        let mut app = goal_chat(quip_types::GoalStatusKind::Running);
        let run = app.run.clone();
        let goal = app.goal.clone();
        app.set_keymap(Keymap::defaults(Platform {
            darwin,
            ..Default::default()
        }));
        app.editor.set_text("unsent").unwrap();
        assert!(!app.key(ctrl('d'), &tx));
        app.editor.set_text("").unwrap();
        assert!(app.key(ctrl('d'), &tx));
        assert_eq!(app.run, run);
        assert_eq!(app.goal, goal);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn close_is_a_local_command_even_during_saved_work() {
    let (tx, mut rx) = mpsc::channel(8);
    assert!(completion::is_builtin("close"));
    assert!(crate::prompt_template_name("/close").is_none());
    for pending in [false, true] {
        let mut app = goal_chat(quip_types::GoalStatusKind::Running);
        app.pending = pending;
        let run = app.run.clone();
        let goal = app.goal.clone();
        app.editor.set_text("/close").unwrap();
        app.refresh_completion();
        assert!(app.input.menu.open());
        assert!(document(&mut app).contains("leave saved work running"));
        assert!(app.key(plain(KeyCode::Enter), &tx));
        assert_eq!(app.run, run);
        assert_eq!(app.goal, goal);
        assert!(rx.try_recv().is_err());
    }
    assert!(attached().keymap.hotkeys(false).contains("`/close`"));
}

#[test]
fn leaving_a_saved_chat_with_jobs_never_sends_a_stop_or_pause() {
    let (tx, mut rx) = mpsc::channel(4);
    for active in [false, true] {
        for shortcut in [false, true] {
            let mut app = attached();
            let turn = active.then(|| running(&app));
            app.run = turn.clone();
            app.mailbox = Some(Box::new(quip_types::MailboxSummary {
                running_jobs: 2,
                ..Default::default()
            }));
            let exit = if shortcut {
                bind(&mut app, &[(AppExit, "f2")]);
                function(2)
            } else {
                app.editor.set_text("/close").unwrap();
                plain(KeyCode::Enter)
            };
            assert!(app.key(exit, &tx));
            assert_eq!(app.run, turn);
            assert_eq!(app.mailbox.as_ref().unwrap().running_jobs, 2);
            assert!(rx.try_recv().is_err());
        }
    }
}

#[test]
fn close_as_an_attached_path_never_detaches() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(2);
    let file = quip_runtime::prompt::Attachment::text("/close".into(), "example".into());
    assert!(app.finish_paste(
        id,
        crate::app::attachments::Pasted::Files("/close".into(), vec![file])
    ));
    app.pending = true;
    assert!(!app.key(plain(KeyCode::Enter), &tx));
    assert!(rx.try_recv().is_err());
    app.pending = false;
    assert!(!app.key(plain(KeyCode::Enter), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, .. }) if text.trim() == "/close"));
}

#[test]
fn double_clear_across_a_dialog_still_stops_the_same_turn() {
    let mut app = goal_chat(quip_types::GoalStatusKind::Blocked);
    let lease = app.run.as_ref().unwrap().lease();
    let (tx, mut rx) = mpsc::channel(4);
    assert!(!app.command("/rename", &tx));
    assert!(app.rename_dialog.is_some());
    assert!(!app.key(ctrl('c'), &tx));
    assert!(app.rename_dialog.is_none());
    assert!(!app.key(ctrl('c'), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == lease));
}

#[test]
fn the_second_clear_can_follow_a_fast_goal_pause_receipt() {
    use crate::network::Update;
    let mut app = goal_chat(quip_types::GoalStatusKind::Running);
    prime_patch_subscription(&mut app);
    let (tx, mut rx) = mpsc::channel(8);
    assert!(!app.key(ctrl('c'), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Goal { .. })));
    // The fresh goal card may lag the command receipt.
    assert!(!app.worker_update(Update::GoalNotice("Goal paused.".into()), &tx));
    assert!(app.key(ctrl('c'), &tx));
    assert!(rx.try_recv().is_err());
}

#[test]
fn double_clear_during_goal_start_waits_for_both_receipts() {
    use crate::network::Update;
    let mut app = attached();
    prime_patch_subscription(&mut app);
    let session = app.session.as_ref().unwrap().id;
    let id = quip_types::GoalId::new();
    let (tx, mut rx) = mpsc::channel(8);
    app.editor.set_text("/goal finish this").unwrap();
    assert!(!app.key(plain(KeyCode::Enter), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Goal { .. })));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(!app.worker_update(Update::GoalStarted(session, id), &tx));
    assert!(rx.try_recv().is_err());
    assert!(!app.worker_update(Update::GoalNotice("Goal started.".into()), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Goal {
        action: crate::goal::Action::Change(Some(target), crate::goal::Change::Pause), ..
    }) if target == id));
    assert!(app.worker_update(Update::GoalNotice("Goal paused.".into()), &tx));
    assert!(rx.try_recv().is_err());
}

#[test]
fn before_the_first_card_or_without_a_goal_id_only_the_observed_run_is_paused() {
    use crate::network::Update;
    for card in [true, false] {
        let mut app = goal_chat(quip_types::GoalStatusKind::Running);
        prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        let mut run = app.run.clone().unwrap();
        if card {
            app.goal.as_mut().unwrap().id = None;
        } else {
            app.goal = None;
            app.goal_loaded = false;
        }
        assert!(!app.key(ctrl('c'), &tx));
        if !card {
            assert!(rx.try_recv().is_err());
        }
        assert!(!app.key(ctrl('c'), &tx));
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
        run.pause_requested = true;
        assert!(!app.worker_update(Update::Run(Some(run)), &tx));
        assert!(app.worker_update(Update::Accepted, &tx));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn a_pending_command_cannot_redirect_a_double_clear_to_another_run() {
    use crate::network::Update;
    for changed in [false, true] {
        let mut app = goal_chat(quip_types::GoalStatusKind::Blocked);
        prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        app.pending = true;
        let mut run = app.run.clone().unwrap();
        assert!(!app.key(ctrl('c'), &tx));
        assert!(!app.key(ctrl('c'), &tx));
        assert!(rx.try_recv().is_err());
        if changed {
            run.epoch += 1;
            assert!(!app.worker_update(Update::Run(Some(run.clone())), &tx));
        }
        assert_eq!(app.worker_update(Update::Accepted, &tx), changed);
        if !changed {
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
            run.pause_requested = true;
            assert!(!app.worker_update(Update::Run(Some(run)), &tx));
            assert!(app.worker_update(Update::Accepted, &tx));
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn another_signal_or_rebound_clear_detaches_once_without_retrying_the_pause() {
    for signal in [false, true] {
        let mut app = attached();
        bind(&mut app, &[(AppClear, "f2")]);
        let run = running(&app);
        app.run = Some(run.clone());
        app.goal_loaded = true;
        let (tx, mut rx) = mpsc::channel(4);
        let press = |app: &mut App| {
            if signal {
                app.interrupt_signal(&tx)
            } else {
                app.key(function(2), &tx)
            }
        };
        assert!(!press(&mut app));
        assert!(!press(&mut app));
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
        assert!(document(&mut app).contains("f2 detach now"));
        assert!(press(&mut app));
        assert!(app.exit_warning().unwrap().contains("Stop unconfirmed"));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn typing_disarms_a_stalled_close_but_explicit_detach_keeps_its_warning() {
    for detach in [false, true] {
        let mut app = attached();
        app.goal_loaded = true;
        app.run = Some(running(&app));
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!app.key(ctrl('c'), &tx));
        assert!(!app.key(ctrl('c'), &tx));
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))));
        if detach {
            assert!(app.key(ctrl('d'), &tx));
            assert!(app.exit_warning().is_some());
        } else {
            assert!(!app.key(plain(KeyCode::Char('a')), &tx));
            assert!(app.input.close_deadline.is_none() && !app.input.closing);
            assert_eq!(app.editor.text(), "a");
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn an_unacknowledged_first_message_leaves_a_warning_and_resume_command() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("pending text").unwrap();
    assert!(!app.key(plain(KeyCode::Enter), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Submit { .. })));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(app.key(ctrl('c'), &tx));
    let warning = app.exit_warning().unwrap();
    assert!(warning.contains("delivery unconfirmed") && !warning.contains("pending text"));
    for fullscreen in [false, true] {
        app.fullscreen = fullscreen;
        let lines = app.exit_document(100, 32);
        assert_eq!(
            lines.last().unwrap().to_string(),
            format!("quip resume {id}")
        );
        assert!(lines.iter().all(|line| {
            let text = line.to_string();
            !text.contains("pending text") && !text.contains("Sending ·")
        }));
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_refused_message_during_close_keeps_the_recovered_draft_open() {
    use crate::network::Update;
    let mut app = attached();
    prime_patch_subscription(&mut app);
    let (tx, mut rx) = mpsc::channel(4);
    app.run = Some(running(&app));
    app.goal_loaded = true;
    app.editor.set_text("pending follow-up").unwrap();
    assert!(!app.key(plain(KeyCode::Enter), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::QueueInput { .. })));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(app.input.closing);
    assert!(!app.worker_update(
        Update::Error {
            message: "Message refused".into(),
            draft: Some("pending follow-up".into()),
        },
        &tx
    ));
    assert!(app.input.close_deadline.is_none());
    assert_eq!(app.editor.text(), "pending follow-up");
    assert!(app.exit_warning().is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn pause_rejection_keeps_chat_open_and_preserves_the_error() {
    use crate::network::Update;
    for status in [
        quip_types::GoalStatusKind::Running,
        quip_types::GoalStatusKind::Paused,
    ] {
        let mut app = goal_chat(status);
        prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        assert!(!app.key(ctrl('c'), &tx));
        assert!(!app.key(ctrl('c'), &tx));
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Pause(_) | Action::Goal { .. })
        ));
        assert!(!app.worker_update(
            Update::Error {
                message: "Pause refused.".into(),
                draft: None
            },
            &tx
        ));
        assert!(!app.input.closing && app.input.close_deadline.is_none());
        assert!(app.exit_warning().is_none());
        assert_eq!(app.status, "Pause refused.");
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn full_control_queue_cannot_make_double_clear_detach() {
    let mut app = goal_chat(quip_types::GoalStatusKind::Paused);
    let (tx, mut rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::CheckEphemeral).is_ok());
    assert!(!app.key(ctrl('c'), &tx));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(!app.pending && app.needs_close_slot() && app.status.contains("busy"));
    let deadline = app.input.close_deadline;
    assert!(document(&mut app).contains("detach now"));
    assert!(!app.finish_close(&tx));
    assert_eq!(app.input.close_deadline, deadline);
    assert!(app.input.close_deadline_elapsed());
    assert!(app.exit_warning().unwrap().contains("Stop unconfirmed"));
    assert!(matches!(rx.try_recv(), Ok(Action::CheckEphemeral)));
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_full_channel_keeps_the_original_stop_until_space_or_detach() {
    for detach in [false, true] {
        let mut app = attached();
        let run = running(&app);
        app.run = Some(run.clone());
        app.goal_loaded = true;
        let (tx, mut rx) = mpsc::channel(1);
        assert!(tx.try_send(Action::Latest).is_ok());
        app.editor.set_text("follow up").unwrap();
        assert!(!app.key(plain(KeyCode::Enter), &tx));
        assert_eq!(app.editor.text(), "follow up");
        assert!(app.status.contains("Draft not sent"));
        assert!(!app.pending);
        assert!(!app.key(ctrl('c'), &tx));
        assert!(!app.key(ctrl('c'), &tx));
        assert!(app.needs_close_slot());
        if detach {
            assert!(app.key(ctrl('c'), &tx));
            assert!(app.exit_warning().is_some());
        }
        assert!(matches!(rx.try_recv(), Ok(Action::Latest)));
        if !detach {
            assert!(!app.finish_close(&tx));
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
            assert!(!app.needs_close_slot());
            assert!(!app.finish_close(&tx));
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn a_full_channel_at_first_clear_preserves_a_goal_pause_and_the_exit_deadline() {
    let mut app = goal_chat(quip_types::GoalStatusKind::Running);
    let (tx, mut rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::CheckEphemeral).is_ok());
    assert!(!app.key(ctrl('c'), &tx));
    assert!(!app.key(ctrl('c'), &tx));
    assert!(app.input.closing && app.goal_commands_need_tick());
    let deadline = app.input.close_deadline;
    assert!(matches!(rx.try_recv(), Ok(Action::CheckEphemeral)));
    assert!(app.retry_goal_commands(&tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Goal { .. })));
    assert!(app.pending && app.input.closing);
    assert_eq!(app.input.close_deadline, deadline);
    assert!(app.key(ctrl('c'), &tx));
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_goal_without_an_id_retries_the_same_turn_on_a_silent_drain() {
    for replaced in [false, true] {
        let mut app = goal_chat(quip_types::GoalStatusKind::Running);
        app.goal.as_mut().unwrap().id = None;
        let lease = app.run.as_ref().unwrap().lease();
        let (tx, mut rx) = mpsc::channel(1);
        assert!(tx.try_send(Action::Latest).is_ok());
        assert!(!app.key(ctrl('c'), &tx));
        assert!(app.goal_commands_need_tick());
        assert!(!app.retry_goal_commands(&tx));
        assert!(matches!(rx.try_recv(), Ok(Action::Latest)));
        if replaced {
            app.run.as_mut().unwrap().epoch += 1;
        }
        assert!(app.retry_goal_commands(&tx));
        if !replaced {
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == lease));
        }
        assert!(!app.goal_commands_need_tick());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn interrupt_signal_and_rebound_clear_wait_for_the_original_turn() {
    use crate::network::Update;
    for signal in [true, false] {
        let mut app = attached();
        prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        bind(&mut app, &[(AppClear, "f8")]);
        let mut run = running(&app);
        run.state = quip_types::RunState::Waiting;
        app.run = Some(run.clone());
        app.goal_loaded = true;
        for _ in 0..2 {
            let exited = if signal {
                app.interrupt_signal(&tx)
            } else {
                app.key(function(8), &tx)
            };
            assert!(!exited);
        }
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
        let mut stale = run;
        stale.epoch += 1;
        stale.pause_requested = true;
        assert!(!app.worker_update(Update::Run(Some(stale)), &tx));
        assert!(!app.worker_update(Update::Accepted, &tx));
        assert!(!app.input.closing);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn ssh_tip_uses_the_bound_key_and_yields_to_running_work() {
    let (mut app, mut terminal) = fullscreen_chat(0, 80, 24);
    app.session.as_mut().unwrap().name = "copy".into();
    app.git_branch = Some("work".into());
    bind(&mut app, &[(AppInterrupt, "f6")]);
    assert!(!app.show_ssh_tip());
    app.ssh_tip = true;
    assert!(app.show_ssh_tip());
    let (tx, mut rx) = mpsc::channel(4);
    redraw(&mut app, &mut terminal);
    let screen = screen(&terminal).join("\n");
    assert!(screen.contains("(work) • copy"), "{screen}");
    assert!(
        screen.contains("quip connect") && screen.to_lowercase().contains("f6 dismiss"),
        "{screen}"
    );
    app.event(Event::Key(function(6)), &tx);
    assert!(!app.ssh_tip && rx.try_recv().is_err());
    app.ssh_tip = true;
    app.run = Some(running(&app));
    assert!(!app.show_ssh_tip());
}
