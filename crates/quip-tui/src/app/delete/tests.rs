use super::super::tests::{attached, key, running};
use super::*;
use crate::network::{PickerRow, Update};
use crossterm::event::Event;
use quip_types::*;
use ratatui::{Terminal, backend::TestBackend};

const WORKING: &str = "This chat is still working. Press Esc to stop it, then delete it.";
const SHELL_RUNNING: &str = "A shell command in this chat is still running. Wait for it or press Esc to stop it, then delete the chat.";
const SUMMARIZING: &str =
    "This chat is still summarizing. Wait for it or press Esc to stop it, then delete it.";
const EXTENSION_RUNNING: &str = "An extension command in this chat is still running. Press Esc to cancel it, then delete the chat.";

#[test]
fn delete_refusals_point_to_the_active_interrupt_or_the_pause_command() {
    let mut app = attached();
    app.run = Some(running(&app));
    for (binding, instruction) in [("f7", "Press F7"), ("", "Use /pause")] {
        app.set_keymap(crate::keymap::Keymap::test_bindings(&[(
            AppInterrupt,
            binding,
        )]));
        assert!(!app.open_delete_dialog(""));
        assert!(app.status.contains(instruction), "{}", app.status);
        assert!(!app.status.contains("Esc"));
    }
}

fn screen(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The picker header's delete outcome and its kind.
fn flash(app: &App) -> Option<(&str, FlashKind)> {
    app.picker_flash
        .as_ref()
        .map(|flash| (flash.text.as_str(), flash.kind))
}

fn open(app: &mut App, actions: &mpsc::Sender<Action>) {
    app.editor.set_text("/delete").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), actions);
    assert!(app.delete_dialog.is_some(), "{}", app.status);
}

fn row(session: Session) -> PickerRow {
    PickerRow {
        ephemeral: false,
        shell: None,
        session,
        run: None,
        goal: None,
        first_prompt: Some("first prompt".into()),
        message_count: 1,
        coordination: Default::default(),
    }
}

fn other_chat(app: &App, name: &str) -> Session {
    let id = SessionId::new();
    Session {
        id,
        root_id: id,
        name: name.into(),
        ..app.session.clone().unwrap()
    }
}

#[test]
fn delete_dialog_names_the_chat_and_defaults_to_no() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    open(&mut app, &tx);
    assert!(app.editor.is_empty());
    let id = app.session.as_ref().unwrap().id;
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("Delete this chat?"), "{text}");
    assert!(text.contains("Name  A chat"), "{text}");
    assert!(text.contains("timers and background jobs"), "{text}");
    assert!(text.contains(&format!("ID    {id}")), "{text}");
    assert!(
        text.contains("y delete  n, enter, esc cancel (default)"),
        "{text}"
    );
    assert!(
        text.contains(&format!("quip session unarchive {id}")),
        "{text}"
    );
    assert!(!text.contains("cannot be restored"), "{text}");
    // The consequences wrap, and no width cuts the restore command's ID.
    let text = screen(&mut app, 80, 30);
    assert!(
        text.contains(&format!("   quip session unarchive {id}")),
        "{text}"
    );
    let text = screen(&mut app, 50, 30);
    assert!(
        text.contains(" Deleting archives the chat and cancels any"),
        "{text}"
    );
    assert!(text.contains(&format!("\n {id}")), "{text}");
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);

    let cancels = [
        key(KeyCode::Enter, KeyModifiers::NONE),
        key(KeyCode::Char('n'), KeyModifiers::NONE),
        key(KeyCode::Char('N'), KeyModifiers::SHIFT),
        key(KeyCode::Esc, KeyModifiers::NONE),
        key(KeyCode::Char('x'), KeyModifiers::NONE),
        key(KeyCode::Char(' '), KeyModifiers::NONE),
        key(KeyCode::Char('y'), KeyModifiers::CONTROL),
        key(KeyCode::Char('y'), KeyModifiers::ALT),
        key(
            KeyCode::Char('Y'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
    ];
    for cancel in cancels {
        open(&mut app, &tx);
        assert!(!app.key(cancel, &tx));
        assert!(app.delete_dialog.is_none(), "{cancel:?} kept the dialog");
        assert_eq!(app.status, "Delete cancelled.");
        assert!(app.editor.is_empty(), "{cancel:?} reached the editor");
        assert!(rx.try_recv().is_err(), "{cancel:?} deleted the chat");
        assert!(app.session.is_some());
    }
}

#[test]
fn an_ephemeral_dialog_says_the_chat_cannot_be_restored() {
    let mut app = attached();
    app.ephemeral = true;
    let (tx, mut rx) = mpsc::channel(4);
    open(&mut app, &tx);
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("Delete this chat?"), "{text}");
    assert!(
        text.contains("This ephemeral chat exists only in memory."),
        "{text}"
    );
    assert!(
        text.contains("Deleting discards it now; it cannot be restored."),
        "{text}"
    );
    assert!(!text.contains("unarchive"), "{text}");
    assert!(!text.contains("archives the chat"), "{text}");
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    let Action::Delete { ephemeral, .. } = rx.try_recv().unwrap() else {
        panic!("expected a delete request");
    };
    assert!(ephemeral);
}

#[test]
fn only_an_unmodified_or_shifted_y_deletes_the_pinned_chat() {
    for confirm in [
        key(KeyCode::Char('y'), KeyModifiers::NONE),
        key(KeyCode::Char('Y'), KeyModifiers::SHIFT),
        key(KeyCode::Char('Y'), KeyModifiers::NONE),
    ] {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        open(&mut app, &tx);
        // A rename from another client updates the revision, not the target.
        let mut renamed = app.session.clone().unwrap();
        renamed.metadata_revision = 4;
        app.update(Update::Session(renamed.clone()));
        assert!(!app.key(confirm, &tx));
        let Action::Delete { session, ephemeral } = rx.try_recv().unwrap() else {
            panic!("expected a delete request");
        };
        assert_eq!(session.id, renamed.id);
        assert_eq!(session.metadata_revision, 4);
        assert!(!ephemeral);
        assert!(app.pending);
        assert_eq!(app.status, "Deleting chat…");
        // While the receipt is pending, keys neither cancel nor resend.
        app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(app.delete_dialog.is_some());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn delete_dialog_verifies_the_pinned_chat_and_reports_a_full_queue() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(1);
    open(&mut app, &tx);
    let other = other_chat(&app, "other");
    app.session = Some(other);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(app.delete_dialog.is_none());
    assert_eq!(
        app.status,
        "The attached chat changed, so nothing was deleted."
    );
    assert!(rx.try_recv().is_err());

    let mut app = attached();
    open(&mut app, &tx);
    tx.try_send(Action::Latest).unwrap();
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(app.delete_dialog.is_none());
    assert!(!app.pending);
    assert_eq!(app.status, "Client queue is busy; try again shortly.");
    assert!(matches!(rx.try_recv().unwrap(), Action::Latest));
}

#[test]
fn ctrl_c_cancels_once_and_detaches_twice() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    let interrupt = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    open(&mut app, &tx);
    assert!(!app.key(interrupt, &tx));
    assert!(app.delete_dialog.is_none());
    assert_eq!(app.status, "Delete cancelled.");
    assert!(app.key(interrupt, &tx));

    let mut app = attached();
    open(&mut app, &tx);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::Delete { .. }));
    // A pending delete still honors the double interrupt.
    assert!(!app.key(interrupt, &tx));
    assert!(app.delete_dialog.is_some());
    assert!(app.key(interrupt, &tx));
}

#[test]
fn paste_and_drop_cancel_the_dialog_without_touching_the_editor() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    for text in ["y", "/tmp/dropped file.png"] {
        open(&mut app, &tx);
        app.event(Event::Paste(text.into()), &tx);
        assert!(app.delete_dialog.is_none());
        assert_eq!(app.status, "Delete cancelled.");
        assert!(app.editor.is_empty());
        assert!(app.attachments.paste.is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn delete_refuses_arguments_missing_chats_and_owned_work() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    app.command("/delete foo", &tx);
    assert!(app.delete_dialog.is_none());
    assert_eq!(
        app.status,
        "Usage: /delete (deletes the current chat after a y/N confirmation)"
    );
    assert_eq!(app.editor.text(), "");

    let mut app = App::default();
    app.command("/delete", &tx);
    assert!(app.delete_dialog.is_none());
    assert_eq!(app.status, "Open a chat before deleting it.");

    let mut app = attached();
    app.run = Some(running(&app));
    app.command("/delete", &tx);
    assert_eq!(app.status, WORKING);
    assert!(app.delete_dialog.is_none());

    let mut app = attached();
    let session = app.session.clone().unwrap();
    app.shells.push(UserShellRecord {
        request: UserShellRequest {
            id: CommandId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
            command: "sleep 10".into(),
            exclude_from_context: false,
        },
        status: UserShellStatus::Running,
        output: String::new(),
        truncated: false,
        artifact: None,
        output_offset: 0,
        printed_bytes: None,
        output_raw_end: None,
    });
    app.command("/delete", &tx);
    assert_eq!(app.status, SHELL_RUNNING);

    let mut app = attached();
    app.session.as_mut().unwrap().parent_id = Some(SessionId::new());
    app.command("/delete", &tx);
    assert_eq!(app.status, DELEGATED);
    assert!(app.delete_dialog.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn delete_refuses_while_the_chat_summarizes_or_runs_an_extension_command() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    app.command("/compact", &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Compact(_))));
    assert!(app.compaction.is_some());
    app.pending = false;
    app.command("/delete", &tx);
    assert_eq!(app.status, SUMMARIZING);
    assert!(app.delete_dialog.is_none());

    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    app.tree = Some(super::super::tree::Picker::summarizing(id));
    assert!(app.branch_summary_working());
    app.command("/delete", &tx);
    assert_eq!(app.status, SUMMARIZING);
    assert!(app.delete_dialog.is_none());

    let mut app = attached();
    app.extension_running = Some("hello".into());
    app.command("/delete", &tx);
    assert_eq!(app.status, EXTENSION_RUNNING);
    assert!(app.delete_dialog.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn reattaching_the_same_chat_keeps_its_running_extension_command() {
    let mut app = attached();
    let session = app.session.clone().unwrap();
    let branch = app.branch.clone().unwrap();
    let reattach = |app: &mut App, session: &Session| {
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(session.clone()),
            branch: branch.clone(),
            nodes: Vec::new(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        });
    };
    app.extension_running = Some("hello".into());
    reattach(&mut app, &session);
    // Esc still reaches the command the worker kept.
    assert_eq!(app.extension_running.as_deref(), Some("hello"));
    let other = other_chat(&app, "other");
    reattach(&mut app, &other);
    assert!(app.extension_running.is_none());
}

#[test]
fn errors_attachments_and_other_actions_close_the_dialog() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    open(&mut app, &tx);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::Delete { .. }));
    app.update(Update::Error {
        message: "This chat is still working. Press Esc to stop it, then delete it.".into(),
        draft: None,
    });
    assert!(app.delete_dialog.is_none());
    assert!(!app.pending);
    assert!(app.session.is_some());
    assert_eq!(app.status, WORKING);

    open(&mut app, &tx);
    let session = app.session.clone().unwrap();
    let branch = app.branch.clone().unwrap();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session),
        branch,
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert!(app.delete_dialog.is_none());

    open(&mut app, &tx);
    assert!(app.send(&tx, Action::Picker));
    assert!(app.delete_dialog.is_none());
    assert!(matches!(rx.try_recv().unwrap(), Action::Picker));
}

#[test]
fn a_deleted_chat_leaves_no_state_and_its_notice_survives_the_picker() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let session = app.session.clone().unwrap();
    let other = other_chat(&app, "other");
    app.drafts.insert(session.id, "old draft".into());
    app.drafts.insert(other.id, "kept draft".into());
    app.attachments.restore(
        session.id,
        vec![quip_runtime::prompt::Attachment::text(
            "/tmp/a.txt".into(),
            "a".into(),
        )],
    );
    app.goal = Some(GoalCard {
        id: None,
        objective: "goal".into(),
        status: GoalStatusKind::Paused,
        blocked_on: None,
    });
    app.input_queue = Some((session.active_branch, Vec::new()));
    app.editor.set_text("unsent words").unwrap();
    app.rows = vec![row(session.clone()), row(other.clone())];
    let extension = ExtensionCommandInfo {
        extension: "hello".into(),
        name: "hello".into(),
        description: "Greet someone".into(),
        argument_hint: None,
    };
    app.extension_commands = vec![extension.clone()];
    app.input.menu.set_extension_commands(&[extension]);
    app.extension_issues = vec!["Extension broken".into()];
    open(&mut app, &tx);
    // A command can start in the moment between the dialog and the receipt.
    app.extension_running = Some("hello".into());
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::Delete { .. }));

    let mut deleted = session.clone();
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    assert!(app.session.is_none() && app.branch.is_none() && app.run.is_none());
    assert!(app.goal.is_none() && app.agent.is_none() && app.input_queue.is_none());
    assert!(app.delete_dialog.is_none() && app.rename_dialog.is_none());
    assert!(!app.pending);
    assert!(app.editor.is_empty());
    assert!(!app.drafts.contains_key(&session.id));
    assert_eq!(app.drafts[&other.id], "kept draft");
    assert!(app.attachments.selected(session.id, "[a.txt]").is_empty());
    assert!(app.extension_commands.is_empty() && app.extension_issues.is_empty());
    assert!(app.extension_running.is_none());
    app.input.menu.refresh("/hello");
    assert!(!app.input.menu.open());
    app.input.menu.close();
    assert_eq!(app.rows.len(), 1);
    assert_eq!(app.status, "Deleted chat A chat.");

    app.update(Update::Picker(vec![row(other.clone())]));
    assert!(app.screen == super::super::Screen::Picker);
    assert_eq!(app.status, "Deleted chat A chat.");
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("Deleted chat A chat."), "{text}");
    app.update(Update::Picker(vec![row(other)]));
    assert!(app.status.starts_with("Search chats."));
}

#[test]
fn a_deleted_chat_closes_transcript_search_so_the_picker_gets_keys() {
    let (tx, _rx) = mpsc::channel(4);
    let mut app = attached();
    app.fullscreen = true;
    let search = KeyModifiers::CONTROL.union(KeyModifiers::SHIFT);
    app.key(key(KeyCode::Char('f'), search), &tx);
    assert!(app.search.is_some());
    let mut session = app.session.clone().unwrap();
    session.archived = true;
    session.metadata_revision += 1;
    app.update(Update::Session(session));
    assert!(app.search.is_none());
    app.update(Update::Picker(Vec::new()));
    app.key(key(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert_eq!(app.editor.text(), "q");
}

#[test]
fn a_deleted_chat_closes_an_import_question_hidden_by_the_picker() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    app.command("/import saved.jsonl", &tx);
    assert!(app.import_prompt.is_some());
    let mut session = app.session.clone().unwrap();
    session.archived = true;
    session.metadata_revision += 1;
    app.update(Update::Session(session));
    assert!(app.import_prompt.is_none());
    app.update(Update::Picker(Vec::new()));
    app.key(key(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.editor.text(), "j");
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_deleted_chat_closes_settings_so_the_picker_gets_keys() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let other = other_chat(&app, "other");
    let third = other_chat(&app, "third");
    app.settings = Some(super::super::settings::test_modal());
    let mut session = app.session.clone().unwrap();
    session.archived = true;
    session.metadata_revision += 1;
    app.update(Update::Session(session));
    assert!(app.settings.is_none());
    app.update(Update::Picker(vec![row(other), row(third)]));
    app.picker_all = true;
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    assert_eq!(app.selected, 1);

    // Keys and pastes follow the drawing order even if a modal outlives its chat.
    app.settings = Some(super::super::settings::test_modal());
    app.key(key(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    app.event(Event::Paste("rs".into()), &tx);
    assert_eq!(app.editor.text(), "qrs");
    assert!(app.settings.is_some());
    assert!(rx.try_recv().is_err());
}

#[test]
fn another_client_deleting_the_chat_returns_to_the_picker() {
    let mut app = attached();
    let mut session = app.session.clone().unwrap();
    session.archived = true;
    session.metadata_revision += 1;
    app.update(Update::Session(session));
    assert!(app.session.is_none());
    assert_eq!(app.status, "This chat was deleted in another client.");
    app.update(Update::Picker(Vec::new()));
    assert_eq!(app.status, "This chat was deleted in another client.");
}

#[test]
fn picker_delete_warns_about_stopping_jobs_and_timers() {
    let mut app = attached();
    let other = other_chat(&app, "Build");
    let mut work = row(other.clone());
    work.coordination.background.running_job = true;
    work.coordination.background.standalone_timer = true;
    app.update(Update::Picker(vec![work]));
    let [question, _] = app.picker_delete_hint(&other, false, 80);
    assert_eq!(
        question.to_string(),
        "Stop jobs, cancel timer and delete chat Build?"
    );
}

#[test]
fn picker_ctrl_d_confirms_with_y_and_cancels_on_any_other_key() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let current = app.session.clone().unwrap();
    let other = other_chat(&app, "Old plans");
    let mut child = other_chat(&app, "Child agent");
    child.parent_id = Some(other.id);
    child.root_id = other.id;
    app.update(Update::Picker(vec![
        row(current.clone()),
        row(other.clone()),
        row(child.clone()),
    ]));
    app.picker_all = true;
    let select = |app: &mut App, id: SessionId| {
        app.selected = app
            .filtered_rows()
            .iter()
            .position(|row| row.session.id == id)
            .unwrap();
    };
    let ctrl_d = key(KeyCode::Char('d'), KeyModifiers::CONTROL);

    select(&mut app, current.id);
    app.key(ctrl_d, &tx);
    assert!(app.picker_delete.is_none());
    assert_eq!(
        flash(&app),
        Some((
            "Cannot delete the currently active session",
            FlashKind::Error
        ))
    );

    select(&mut app, child.id);
    app.key(ctrl_d, &tx);
    assert!(app.picker_delete.is_none());
    assert_eq!(flash(&app), Some((DELEGATED, FlashKind::Error)));

    select(&mut app, other.id);
    for cancel in [
        key(KeyCode::Enter, KeyModifiers::NONE),
        key(KeyCode::Esc, KeyModifiers::NONE),
        key(KeyCode::Char('n'), KeyModifiers::NONE),
        key(KeyCode::Down, KeyModifiers::NONE),
        key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        key(KeyCode::Char('y'), KeyModifiers::CONTROL),
    ] {
        app.key(ctrl_d, &tx);
        assert!(app.picker_delete.is_some());
        let text = screen(&mut app, 100, 30);
        assert!(text.contains("Delete chat Old plans?\n"), "{text}");
        assert!(
            text.contains("\ny delete · any other key cancels"),
            "{text}"
        );
        assert!(!app.key(cancel, &tx));
        assert!(
            app.picker_delete.is_none(),
            "{cancel:?} kept the confirmation"
        );
        assert_eq!(flash(&app), Some((CANCELLED, FlashKind::Cancelled)));
        assert!(app.screen == super::super::Screen::Picker);
        assert!(app.editor.is_empty());
        assert!(rx.try_recv().is_err(), "{cancel:?} deleted the chat");
    }
    // Ctrl+Backspace starts the same confirmation while the query is empty.
    app.key(key(KeyCode::Backspace, KeyModifiers::CONTROL), &tx);
    assert!(app.picker_delete.is_some());
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    let Action::Delete { session, ephemeral } = rx.try_recv().unwrap() else {
        panic!("expected a delete request");
    };
    assert_eq!(session.id, other.id);
    assert!(!ephemeral);
    assert!(app.pending);
    assert_eq!(flash(&app), Some(("Deleting chat…", FlashKind::Working)));
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("\nDeleting chat…\n"), "{text}");

    let mut deleted = other.clone();
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    // The attached chat is untouched; the row and its delegated child leave.
    assert_eq!(app.session.as_ref().map(|s| s.id), Some(current.id));
    assert_eq!(app.rows.len(), 1);
    assert_eq!(
        flash(&app),
        Some(("Deleted chat Old plans.", FlashKind::Done))
    );
    assert!(!app.pending);
    // The header shows the result once, and the transcript behind the
    // picker does not repeat it.
    let text = screen(&mut app, 100, 30);
    assert_eq!(text.matches("Deleted chat Old plans.").count(), 1, "{text}");
    // It expires as the upstream header status does.
    app.picker_flash.as_mut().unwrap().until = Some(std::time::Instant::now());
    assert!(app.poll_flash());
    let text = screen(&mut app, 100, 30);
    assert!(!text.contains("Deleted chat"), "{text}");
    assert!(text.contains("tab scope"), "{text}");
    // No picker reload follows a row delete, so nothing waits for one.
    assert!(app.picker_notice.is_none());
    app.update(Update::Picker(vec![row(current)]));
    assert!(app.status.starts_with("Search chats."), "{}", app.status);
}

#[test]
fn a_picker_delete_keeps_the_query_scope_and_nearest_selection() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let current = app.session.clone().unwrap();
    let first = other_chat(&app, "plans one");
    let second = other_chat(&app, "plans two");
    let third = other_chat(&app, "plans three");
    app.update(Update::Picker(vec![
        row(current),
        row(first.clone()),
        row(second.clone()),
        row(third.clone()),
    ]));
    app.picker_all = true;
    app.editor.set_text("plans").unwrap();
    let names = |app: &App| {
        app.filtered_rows()
            .iter()
            .map(|row| row.session.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&app).len(), 3, "{:?}", names(&app));
    app.selected = 1;
    let target = app.filtered_rows()[1].session.clone();
    app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(
        matches!(rx.try_recv().unwrap(), Action::Delete { session, .. } if session.id == target.id)
    );
    let mut deleted = target.clone();
    deleted.archived = true;
    app.update(Update::Deleted(deleted));

    assert!(app.screen == super::super::Screen::Picker);
    assert!(app.picker_all, "the scope reset");
    assert_eq!(app.editor.text(), "plans");
    let remaining = names(&app);
    assert_eq!(remaining.len(), 2);
    assert!(!remaining.contains(&target.name));
    // The row after the deleted one moves up into the selection.
    assert_eq!(app.selected, 1);

    // Deleting the last match selects the new last row.
    app.selected = 1;
    let last = app.filtered_rows()[1].session.clone();
    app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::Delete { .. }));
    let mut deleted = last;
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    assert_eq!(names(&app).len(), 1);
    assert_eq!(app.selected, 0);
    assert_eq!(app.editor.text(), "plans");
}

#[test]
fn the_picker_names_the_work_that_blocks_a_delete() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let busy = other_chat(&app, "Busy");
    let shell = other_chat(&app, "Shell");
    let parent = other_chat(&app, "Parent");
    let mut busy_row = row(busy.clone());
    busy_row.run = Some(Run {
        session_id: busy.id,
        branch_id: busy.active_branch,
        ..running(&app)
    });
    let mut shell_row = row(shell.clone());
    shell_row.shell = Some(SessionShellActivity::Running);
    let mut parent_row = row(parent.clone());
    parent_row.coordination.active_descendants = 1;
    app.update(Update::Picker(vec![busy_row, shell_row, parent_row]));
    app.picker_all = true;
    for (id, expected) in [
        (busy.id, PICKER_WORKING),
        (shell.id, PICKER_WORKING),
        (parent.id, DELEGATED_WORKING),
    ] {
        app.selected = app
            .filtered_rows()
            .iter()
            .position(|row| row.session.id == id)
            .unwrap();
        app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx);
        assert!(app.picker_delete.is_none());
        assert_eq!(flash(&app), Some((expected, FlashKind::Error)));
        assert!(!expected.contains("Esc"));
        let text = screen(&mut app, 100, 30);
        assert_eq!(text.matches(expected).count(), 1, "{text}");
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn an_ephemeral_picker_row_warns_that_it_cannot_be_restored() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let current = app.session.clone().unwrap();
    let scratch = other_chat(&app, "Scratch");
    let mut scratch_row = row(scratch.clone());
    scratch_row.ephemeral = true;
    app.update(Update::Picker(vec![row(current), scratch_row]));
    app.picker_all = true;
    app.selected = app
        .filtered_rows()
        .iter()
        .position(|row| row.session.id == scratch.id)
        .unwrap();
    app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx);
    let text = screen(&mut app, 120, 30);
    assert!(
        text.contains("Discard ephemeral chat Scratch? It cannot be restored.\n"),
        "{text}"
    );
    assert!(
        text.contains("\ny delete · any other key cancels"),
        "{text}"
    );
    // A long name shortens; the warning and the keys stay whole.
    let mut long = scratch.clone();
    long.name = "Refactor the session transfer importer and its staging cleanup paths".into();
    let [question, keys] = app.picker_delete_hint(&long, true, 80);
    let question: String = question.spans.iter().map(|span| &*span.content).collect();
    assert_eq!(
        question,
        "Discard ephemeral chat Refactor the session transfer im…? It cannot be restored."
    );
    assert_eq!(question.chars().count(), 80);
    let keys: String = keys.spans.iter().map(|span| &*span.content).collect();
    assert_eq!(keys, "y delete · any other key cancels");
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    let Action::Delete { session, ephemeral } = rx.try_recv().unwrap() else {
        panic!("expected a delete request");
    };
    assert_eq!(session.id, scratch.id);
    assert!(ephemeral);
}

#[test]
fn paste_and_drop_cancel_the_picker_confirmation_without_touching_the_query() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let current = app.session.clone().unwrap();
    let other = other_chat(&app, "Old plans");
    app.update(Update::Picker(vec![row(current), row(other.clone())]));
    app.picker_all = true;
    app.editor.set_text("old").unwrap();
    app.selected = 0;
    assert_eq!(app.filtered_rows()[0].session.id, other.id);
    for text in ["y", "/tmp/dropped file.png"] {
        app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx);
        assert!(app.picker_delete.is_some());
        app.event(Event::Paste(text.into()), &tx);
        assert!(app.picker_delete.is_none(), "{text} kept the confirmation");
        assert_eq!(flash(&app), Some((CANCELLED, FlashKind::Cancelled)));
        assert_eq!(app.editor.text(), "old");
        assert!(app.attachments.paste.is_none());
        assert!(app.screen == super::super::Screen::Picker);
        assert!(rx.try_recv().is_err(), "{text} deleted the chat");
    }
}

#[test]
fn a_failed_picker_reload_or_attach_drops_the_delete_notice() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let session = app.session.clone().unwrap();
    let branch = app.branch.clone().unwrap();
    open(&mut app, &tx);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::Delete { .. }));
    let mut deleted = session.clone();
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    assert!(app.picker_notice.is_some());
    // The listing after the delete fails, so the notice must not wait for a
    // later, unrelated picker.
    app.update(Update::Error {
        message: "daemon response timed out; reconnecting".into(),
        draft: None,
    });
    assert!(app.picker_notice.is_none());
    app.update(Update::Picker(Vec::new()));
    assert!(app.status.starts_with("Search chats."), "{}", app.status);

    let mut app = attached();
    let mut deleted = app.session.clone().unwrap();
    deleted.archived = true;
    let other = other_chat(&app, "other");
    app.update(Update::Deleted(deleted));
    assert!(app.picker_notice.is_some());
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(other),
        branch,
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert!(app.picker_notice.is_none());
    app.update(Update::Picker(Vec::new()));
    assert!(app.status.starts_with("Search chats."), "{}", app.status);
}

#[test]
fn an_unnamed_chat_is_named_by_its_first_prompt() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let current = app.session.clone().unwrap();
    let unnamed = other_chat(&app, "");
    let mut unnamed_row = row(unnamed.clone());
    unnamed_row.first_prompt =
        Some("first   chat\nprompt that runs on past the forty column label".into());
    app.update(Update::Picker(vec![row(current), unnamed_row]));
    app.picker_all = true;
    app.selected = app
        .filtered_rows()
        .iter()
        .position(|row| row.session.id == unnamed.id)
        .unwrap();
    app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx);
    let label = "first chat prompt that runs on past the…";
    let text = screen(&mut app, 100, 30);
    assert!(text.contains(&format!("Delete chat {label}?\n")), "{text}");
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Delete { .. })));
    let mut deleted = unnamed;
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    assert_eq!(
        flash(&app),
        Some((format!("Deleted chat {label}.").as_str(), FlashKind::Done))
    );

    // The attached chat's dialog uses its first prompt from the transcript.
    let mut app = attached();
    let mut session = app.session.clone().unwrap();
    session.name.clear();
    let branch = app.branch.clone().unwrap();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session.clone()),
        branch: branch.clone(),
        nodes: vec![ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: session.id,
            branch_id: branch.id,
            parent: None,
            payload: NodePayload::Message(Message::text(Role::User, "Plan the release")),
            created_at: 1,
        }],
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    open(&mut app, &tx);
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("Name  Plan the release"), "{text}");
}

#[test]
fn a_skill_commands_chat_has_the_same_name_with_or_without_its_picker_row() {
    let (tx, _rx) = mpsc::channel(4);
    let text =
        "<skill name=\"fixture\" location=\"/skills/fixture/SKILL.md\">\nDo it.\n</skill>\n\nhi";
    let mut app = attached();
    let mut session = app.session.clone().unwrap();
    session.name.clear();
    let branch = app.branch.clone().unwrap();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session.clone()),
        branch: branch.clone(),
        nodes: vec![ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: session.id,
            branch_id: branch.id,
            parent: None,
            payload: NodePayload::Message(Message::text(Role::User, text)),
            created_at: 1,
        }],
        run: None,
        names: Default::default(),
        summaries: Default::default(),
    });
    // Without a picker row the transcript names the chat, which shows the
    // message as a skill card.
    assert!(app.rows.is_empty());
    let label = "<skill name=\"fixture\" location=\"/skills…";
    assert_eq!(app.chat_label(&session), label);
    open(&mut app, &tx);
    let screen = screen(&mut app, 100, 30);
    assert!(screen.contains(&format!("Name  {label}")), "{screen}");
    // The store gives the row the message's text, as the reference agent's
    // picker shows it.
    let mut picker_row = row(session.clone());
    picker_row.first_prompt = Some(text.into());
    app.rows = vec![picker_row];
    assert_eq!(app.chat_label(&session), label);
}

#[test]
fn a_refused_picker_delete_shows_red_in_the_header() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let current = app.session.clone().unwrap();
    let other = other_chat(&app, "Old plans");
    app.update(Update::Picker(vec![row(current), row(other.clone())]));
    app.picker_all = true;
    app.selected = app
        .filtered_rows()
        .iter()
        .position(|row| row.session.id == other.id)
        .unwrap();
    app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Delete { .. })));
    let refusal = "This chat is still summarizing. Wait for it to finish, then delete it.";
    app.update(Update::Error {
        message: refusal.into(),
        draft: None,
    });
    assert!(!app.pending);
    assert!(app.picker_delete.is_none());
    assert_eq!(flash(&app), Some((refusal, FlashKind::Error)));
    let text = screen(&mut app, 100, 30);
    assert_eq!(text.matches(refusal).count(), 1, "{text}");
    assert_eq!(app.rows.len(), 2);
}

fn remote_chat(root: &tempfile::TempDir) -> App {
    let mut app = attached();
    let mut paths =
        quip_runtime::RuntimePaths::new(root.path(), root.path().join("config")).unwrap();
    paths.remote = true;
    app.paths = Some(paths);
    app
}

fn archive_in_another_client(app: &mut App) {
    let mut session = app.session.clone().unwrap();
    let replacement = other_chat(app, &session.name);
    session.archived = true;
    session.metadata_revision += 1;
    app.update(Update::Session(session));
    app.update(Update::Picker(vec![row(replacement)]));
}

#[test]
fn external_remote_deletion_keeps_unsent_text_out_of_the_picker_until_copied() {
    let root = tempfile::tempdir().unwrap();
    let mut app = remote_chat(&root);
    app.editor.set_text("private draft").unwrap();
    app.attachments.reading = true;
    app.attachments
        .queue(Event::Paste(" and later edits".into()))
        .unwrap();
    app.attachments
        .queue(Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)))
        .unwrap();
    archive_in_another_client(&mut app);
    assert!(app.editor.is_empty());
    let shown = screen(&mut app, 120, 20);
    assert!(!shown.contains("private draft"));
    assert!(shown.contains("F7 copy draft text"), "{shown}");
    let (tx, mut rx) = mpsc::channel(2);
    assert!(!app.picker_key(key(KeyCode::F(7), KeyModifiers::NONE), &tx));
    assert!(
        matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == "private draft and later edits")
    );
    assert!(!app.attachments.reading);
    assert!(app.attachments.next_event().is_none());
    assert!(rx.try_recv().is_err());
    assert!(app.editor.is_empty());
}

#[test]
fn remote_deletion_copies_the_unfinished_edit_behind_history() {
    use crate::editor::QueuedText;

    let root = tempfile::tempdir().unwrap();
    for (draft, source, expected) in [
        ("new notes", None, "new notes"),
        ("!edited", Some(QueuedText::Literal), "!edited"),
        ("", None, "older prompt"),
    ] {
        let mut app = remote_chat(&root);
        app.editor.record_history("older prompt");
        app.editor.set_draft(draft, source).unwrap();
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "older prompt");

        archive_in_another_client(&mut app);
        let shown = screen(&mut app, 120, 20);
        assert!(shown.contains("F7 copy draft text"), "{shown}");
        assert!(!shown.contains("older prompt"));
        assert!(!shown.contains(expected));
        let (tx, mut rx) = mpsc::channel(2);
        assert!(!app.key(key(KeyCode::F(7), KeyModifiers::NONE), &tx));
        assert!(matches!(rx.try_recv(), Ok(Action::CopyText(text)) if text == expected));
        assert!(rx.try_recv().is_err());
        assert!(app.editor.is_empty());
    }
}

#[test]
fn remote_deletion_uses_the_cached_draft_instead_of_the_picker_query() {
    let root = tempfile::tempdir().unwrap();
    let mut app = remote_chat(&root);
    app.editor.set_text("cached draft").unwrap();
    assert!(app.save_draft());
    app.update(Update::Picker(Vec::new()));
    app.editor.set_text("picker query").unwrap();
    archive_in_another_client(&mut app);
    assert_eq!(app.orphaned_draft.as_deref(), Some("cached draft"));
}

#[test]
fn remote_deletion_recovery_excludes_local_ephemeral_and_empty_drafts() {
    let root = tempfile::tempdir().unwrap();
    for (remote, ephemeral, draft) in [
        (false, false, "local draft"),
        (true, true, "private draft"),
        (true, false, ""),
    ] {
        let mut app = if remote {
            remote_chat(&root)
        } else {
            attached()
        };
        app.ephemeral = ephemeral;
        app.editor.set_text(draft).unwrap();
        archive_in_another_client(&mut app);
        assert!(app.orphaned_draft.is_none());
        assert!(!screen(&mut app, 120, 20).contains("F7 copy draft text"));
    }
}
