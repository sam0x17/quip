use super::*;
use base64::Engine;
use quip_types::{BlobRef, InputAttachment, MAX_UPLOAD_IMAGE_BYTES};
use std::fs;

fn stored(label: &str, size: usize) -> Attachment {
    Attachment::stored(InputAttachment {
        label: label.into(),
        source: BlobRef {
            media_type: "image/png".into(),
            byte_length: size as u64,
            sha256: "a".repeat(64),
        },
    })
}

fn nearly_full(room: usize) -> Vec<Attachment> {
    vec![
        stored("first", MAX_UPLOAD_IMAGE_BYTES),
        stored("second", MAX_UPLOAD_IMAGE_BYTES - room),
    ]
}

fn png(width: u32) -> Vec<u8> {
    let mut seed = 11u32;
    let pixels = image::RgbImage::from_fn(width, width / 2, |_, _| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        image::Rgb([(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8])
    });
    let mut bytes = std::io::Cursor::new(Vec::new());
    pixels
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

#[tokio::test]
async fn mixed_drop_fits_pending_images_after_text_and_restored_files_in_drop_order() {
    let root = tempfile::tempdir().unwrap();
    let paths =
        ["wide.png", "other.png", "tiny.png", "notes.txt"].map(|name| root.path().join(name));
    let wide = png(240);
    let other = png(208);
    let tiny = png(12);
    let notes = "important".repeat(1800);
    let room = 48 * 1024;
    assert!(wide.len() > room && other.len() > room);
    fs::write(&paths[0], &wide).unwrap();
    fs::write(&paths[1], &other).unwrap();
    fs::write(&paths[2], &tiny).unwrap();
    fs::write(&paths[3], &notes).unwrap();
    let text = paths
        .iter()
        .map(|path| path.to_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");

    let id = SessionId::new();
    let mut registry = Attachments::default();
    let mut editor = Editor::new();
    registry.restore(id, nearly_full(room));
    editor
        .set_text(&format!("{} first second ", "x".repeat(2 * 1024 * 1024)))
        .unwrap();
    let paste = Paste::Drop {
        text: text.clone(),
        paths: paths.to_vec(),
    };
    let read = Read::start(id, paste, None, &editor, &mut registry);
    let Pasted::Files(label, files) = read.future.await.unwrap() else {
        panic!()
    };
    assert_eq!(text, label);
    assert_eq!(files.len(), paths.len());
    for (file, path) in files.iter().zip(&paths) {
        assert_eq!(file.item.label, path.to_str().unwrap());
    }
    registry.stage(id, files, &editor).unwrap();
    editor.insert(&label).unwrap();
    let draft = editor.text();
    let all = registry.selected(id, draft);
    assert_eq!(all.len(), 6);
    let (_, uploads) = UserPrompt::new(draft.into(), all).prepare().unwrap();
    // Prompt text has its own upload, with room for 2 MiB plus the labels.
    assert_eq!(uploads.len(), 5);
    assert!(uploads[0].reference.byte_length > 2 * 1024 * 1024);
    for (upload, width) in uploads[1..3].iter().zip([240u32, 208]) {
        let ClientAction::StoreImageBlob { base64 } = upload.action() else {
            panic!()
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(base64)
            .unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert!(decoded.width() < width && decoded.width() > 60);
        assert!(decoded.width().abs_diff(decoded.height() * 2) <= 3);
    }
    let ClientAction::StoreImageBlob { base64 } = uploads[3].action() else {
        panic!()
    };
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(base64)
            .unwrap(),
        tiny
    );
    let ClientAction::StoreTextBlob { base64 } = uploads[4].action() else {
        panic!()
    };
    let body = base64::engine::general_purpose::STANDARD
        .decode(base64)
        .unwrap();
    assert!(String::from_utf8(body).unwrap().contains(&notes));
    assert_eq!(fs::read(&paths[0]).unwrap(), wide);
    assert_eq!(fs::read(&paths[1]).unwrap(), other);
}

#[test]
fn displaced_and_pending_files_share_the_chat_budget_until_released() {
    let id = SessionId::new();
    let mut registry = Attachments::default();
    let mut editor = Editor::new();
    let files = nearly_full(0);
    registry.restore(id, files.clone());
    registry.submitted = Some((id, files));
    editor.remember_unsent(id, "first second", None);
    editor.set_text("other").unwrap();
    let draft = registry.draft(id, &editor);
    assert_eq!(draft.files.len(), 2);
    assert_eq!(draft.remaining, 0);
    let changed = Attachment::text("first".into(), "different".into());
    registry.submitted = None;
    assert_eq!(registry.draft(id, &editor).remaining, 0);
    assert!(
        registry
            .stage(id, vec![stored("third", 1)], &editor)
            .is_err()
    );
    editor.history_previous();
    editor.history_next();
    registry.submitted = Some((id, nearly_full(0)));
    assert!(registry.stage(id, vec![changed], &editor).is_err());
    registry.submitted = None;
    registry
        .stage(id, vec![stored("third", 1)], &editor)
        .unwrap();
    assert!(registry.selected(id, "first second").is_empty());
}

#[test]
fn clipboard_respects_other_chats_and_only_reclaims_a_fully_replaced_label() {
    let id = SessionId::new();
    let mut registry = Attachments::default();
    let mut editor = Editor::new();
    let bytes = png(200);
    let room = 16 * 1024;
    registry.restore(SessionId::new(), nearly_full(0));
    registry.restore(SessionId::new(), nearly_full(room));
    registry.restore(id, vec![stored("old", room)]);
    editor.set_text("old old").unwrap();
    editor.select(0, 3);
    let full = registry.draft(id, &editor);
    assert_eq!(full.remaining, 0);
    assert!(full.read(Clipboard::Image(bytes.clone())).is_err());
    assert!(matches!(
        registry
            .draft(id, &editor)
            .read(Clipboard::Text("ok".into())),
        Ok(Pasted::Text(_))
    ));
    editor.select(0, 7);
    let draft = registry.draft(id, &editor);
    assert_eq!(draft.remaining, room);
    let Pasted::Files(label, files) = draft.read(Clipboard::Image(bytes)).unwrap() else {
        panic!()
    };
    assert!(files[0].item.source.byte_length <= room as u64);
    registry.stage(id, files, &editor).unwrap();
    assert!(registry.selected(id, "old").is_empty());
    assert_eq!(registry.selected(id, &label).len(), 1);
}

#[test]
fn exact_fit_repeated_path_consumes_room_once_and_never_replaces_a_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let small = root.path().join("small");
    let large = root.path().join("large");
    let bytes = png(160);
    let little = png(28);
    fs::write(&small, &little).unwrap();
    fs::write(&large, &bytes).unwrap();
    let id = SessionId::new();
    let mut registry = Attachments::default();
    registry.restore(id, nearly_full(bytes.len() + little.len()));
    let mut editor = Editor::new();
    editor.set_text("first second ").unwrap();
    let (labels, files) = capture(
        vec![large.clone(), small, large.clone()],
        registry.draft(id, &editor),
    )
    .unwrap();
    assert_eq!(files.len(), 2);
    assert!(files[0] == Attachment::image(large.to_str().unwrap().into(), bytes).unwrap());
    registry.stage(id, files, &editor).unwrap();
    editor.insert(&labels).unwrap();
    assert_eq!(registry.draft(id, &editor).remaining, 0);
    let (_, again) = capture(vec![large.clone()], registry.draft(id, &editor)).unwrap();
    assert_eq!(again.len(), 1);
    registry.stage(id, again, &editor).unwrap();
    assert_eq!(registry.selected(id, editor.text()).len(), 4);
    fs::write(&large, little).unwrap();
    assert!(
        matches!(capture(vec![large],registry.draft(id,&editor)),Err(e) if e.contains("earlier version"))
    );
    assert_eq!(registry.selected(id, editor.text()).len(), 4);
}

#[tokio::test]
async fn failed_drop_cannot_select_an_older_drafts_file_by_path() {
    use crate::app::{Action, tests::attached};
    use quip_types::QueuedInputKind;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("note.txt");
    let label = path.to_str().unwrap().to_owned();
    fs::write(&path, "old").unwrap();
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let paste = || Paste::Drop {
        text: label.clone(),
        paths: vec![path.clone()],
    };
    let read = Read::start(id, paste(), None, &app.editor, &mut app.attachments);
    assert_eq!(read.dropped_text.as_ref(), Some(&label));
    assert!(app.finish_paste(id, read.future.await.unwrap()));
    app.editor.remember_unsent(id, &label, None);
    app.editor.set_text("next ").unwrap();
    fs::write(&path, "new").unwrap();
    let read = Read::start(id, paste(), None, &app.editor, &mut app.attachments);
    assert!(matches!(read.future.await, Err(e) if e.contains("earlier version")));
    assert!(read.dropped_text.is_none());
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    assert!(!app.submit(&tx, QueuedInputKind::Steering));
    assert!(matches!(
        rx.try_recv(), Ok(Action::Submit { text, attachments, .. })
            if text == "next " && attachments.is_empty()
    ));
}

#[tokio::test]
async fn failed_drop_cannot_restore_an_erased_attachment_by_path() {
    use crate::app::tests::attached;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("note.txt");
    let label = path.to_str().unwrap().to_owned();
    let paste = || Paste::Drop {
        text: label.clone(),
        paths: vec![path.clone()],
    };
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    fs::write(&path, "original contents").unwrap();
    let read = Read::start(id, paste(), None, &app.editor, &mut app.attachments);
    assert!(app.finish_paste(id, read.future.await.unwrap()));
    let old = app.attachments.selected(id, &label);
    assert_eq!(old.len(), 1);
    app.editor.set_text("next ").unwrap();
    assert!(app.attachments.draft(id, &app.editor).files.is_empty());

    // The file disappeared between the drop and the asynchronous read.
    let read = Read::start(id, paste(), None, &app.editor, &mut app.attachments);
    fs::remove_file(&path).unwrap();
    assert!(read.future.await.is_err());
    assert!(read.dropped_text.is_none());
    assert!(app.attachments.selected(id, app.editor.text()).is_empty());

    // The erased snapshot must not block a later successful read.
    fs::write(&path, "replacement contents").unwrap();
    let read = Read::start(id, paste(), None, &app.editor, &mut app.attachments);
    assert!(app.finish_paste(id, read.future.await.unwrap()));
    let current = app.attachments.selected(id, app.editor.text());
    assert_eq!(current.len(), 1);
    assert!(current != old);
}

#[test]
fn failed_drop_text_cannot_complete_a_partly_erased_attachment() {
    let mut app = crate::app::tests::attached();
    let id = app.session.as_ref().unwrap().id;
    let label = "/data/tmp/note.txt";
    app.attachments.drafts.insert(id, vec![stored(label, 8)]);
    app.editor.set_text("next /data").unwrap();
    app.restore_drop_text(id, "/tmp/note.txt");
    assert_eq!(app.editor.text(), "next /data");
    app.restore_drop_text(id, "/tmp/other.txt");
    assert_eq!(app.editor.text(), "next /data/tmp/other.txt");
    app.editor.set_text("next /data/tmp/note.txt").unwrap();
    app.restore_drop_text(id, " /another.txt");
    assert_eq!(app.editor.text(), "next /data/tmp/note.txt /another.txt");
}

#[test]
fn failed_drop_checks_pending_snapshots_only_in_this_chat() {
    let mut app = crate::app::tests::attached();
    let id = app.session.as_ref().unwrap().id;
    let label = "/data/tmp/note.txt";
    app.editor.set_text("next /data").unwrap();
    assert!(!app.attachments.drafts.contains_key(&id));
    app.attachments.submitted = Some((id, vec![stored(label, 8)]));
    app.restore_drop_text(id, "/tmp/note.txt");
    assert_eq!(app.editor.text(), "next /data");
    app.attachments.submitted = Some((SessionId::new(), vec![stored(label, 8)]));
    app.restore_drop_text(id, "/tmp/note.txt");
    assert_eq!(app.editor.text(), "next /data/tmp/note.txt");
}

#[tokio::test]
async fn a_repeat_drop_keeps_the_file_when_an_acceptance_overtakes_the_read() {
    use crate::app::{Action, Update, tests::attached};
    use quip_types::QueuedInputKind;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("note.txt");
    let label = path.to_str().unwrap().to_owned();
    fs::write(&path, "contents").unwrap();
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let paste = || Paste::Drop {
        text: label.clone(),
        paths: vec![path.clone()],
    };
    let read = Read::start(id, paste(), None, &app.editor, &mut app.attachments);
    assert!(app.finish_paste(id, read.future.await.unwrap()));
    assert!(!app.submit(&tx, QueuedInputKind::Steering));
    let Ok(Action::Submit { attachments, .. }) = rx.try_recv() else {
        panic!()
    };
    assert_eq!(attachments.len(), 1);
    app.editor.insert("next ").unwrap();
    let read = Read::start(id, paste(), None, &app.editor, &mut app.attachments);
    app.update(Update::Accepted);
    assert!(app.attachments.selected(id, &label).is_empty());
    assert!(app.finish_paste(id, read.future.await.unwrap()));
    assert!(app.attachments.selected(id, app.editor.text()) == attachments);
}

#[tokio::test]
async fn impossible_drop_is_rejected_before_the_remote_connection() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("test.png");
    fs::write(&path, png(100)).unwrap();
    let mut remote = RuntimePaths::new(root.path(), root.path()).unwrap();
    remote.remote = true;
    let id = SessionId::new();
    let mut registry = Attachments::default();
    registry.restore(id, nearly_full(0));
    let mut editor = Editor::new();
    editor.set_text("first second").unwrap();
    let paste = Paste::Drop {
        text: path.to_str().unwrap().into(),
        paths: vec![path],
    };
    let read = Read::start(id, paste, Some(remote), &editor, &mut registry);
    assert!(matches!(read.future.await,Err(e) if e==LIMIT));
    assert!(registry.progress.label().is_none());
    assert_eq!(registry.selected(id, editor.text()).len(), 2);
}

#[tokio::test]
async fn no_label_room_stops_before_upload_and_preserves_a_selection() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("space.png");
    fs::write(&path, png(10)).unwrap();
    let mut remote = RuntimePaths::new(root.path(), root.path()).unwrap();
    remote.remote = true;
    let mut registry = Attachments::default();
    let mut editor = Editor::new();
    editor
        .set_text(&"x".repeat(crate::editor::MAX_INPUT_BYTES))
        .unwrap();
    editor.select(1, 2);
    let paste = Paste::Drop {
        text: path.to_str().unwrap().into(),
        paths: vec![path],
    };
    let read = Read::start(
        SessionId::new(),
        paste,
        Some(remote),
        &editor,
        &mut registry,
    );
    assert!(read.dropped_text.is_none());
    assert!(matches!(read.future.await,Err(e) if e==LABEL_LIMIT));
    assert!(registry.progress.label().is_none());
    assert_eq!(editor.selected_text(), Some("x"));
}

#[test]
fn marked_paths_carry_captured_contents_without_rereading_an_edit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("λ screenshot.txt");
    fs::write(&path, "original body").unwrap();
    let escaped = shell_words::quote(path.to_str().unwrap()).into_owned();
    assert_eq!(dropped_paths(&escaped), Some(vec![path.clone()]));
    let id = SessionId::new();
    let mut registry = Attachments::default();
    let editor = Editor::new();
    let (label, files) = capture(vec![path.clone()], registry.draft(id, &editor)).unwrap();
    fs::write(path, "changed body").unwrap();
    registry.stage(id, files, &editor).unwrap();
    assert!(registry.selected(SessionId::new(), &label).is_empty());
    assert!(registry.selected(id, &format!("{label}.backup")).is_empty());
    let draft = format!("inspect {label}");
    let files = registry.selected(id, &draft);
    let prompt = UserPrompt::new(draft, files);
    let (message, uploads) = prompt.prepare().unwrap();
    assert!(
        matches!(&message.content[1], quip_types::ContentBlock::TextBlob { preview, .. } if preview == &label)
    );
    let quip_types::ClientAction::StoreTextBlob { base64 } = uploads[0].action() else {
        panic!()
    };
    let body = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(base64)
            .unwrap(),
    )
    .unwrap();
    assert!(body.contains("original body"));
    assert!(!body.contains("changed body"));
}

#[test]
fn escape_keeps_edits_after_a_slow_paste_without_running_shortcuts_or_submitting() {
    use crate::app::tests::attached;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = attached();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    app.editor.set_text("original ").unwrap();
    app.attachments.reading = true;
    let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    for _ in 0..300 {
        app.event(key(KeyCode::Char('x')), &tx);
    }
    app.event(key(KeyCode::Backspace), &tx);
    app.event(Event::Paste(" pasted".into()), &tx);
    app.event(key(KeyCode::Enter), &tx);
    app.event(key(KeyCode::Esc), &tx);
    assert_eq!(
        app.editor.text(),
        format!("original {} pasted", "x".repeat(299))
    );
    assert!(!app.attachments.reading);
    assert!(app.attachments.next_event().is_none());
    assert!(rx.try_recv().is_err());

    // The editor may have switched to another chat during an outstanding read.
    app.attachments.reading = true;
    app.attachments.progress = Arc::new(Progress {
        target: Some(SessionId::new()),
        ..Default::default()
    });
    app.event(Event::Paste("for another editor".into()), &tx);
    app.event(key(KeyCode::Esc), &tx);
    assert_eq!(
        app.editor.text(),
        format!("original {} pasted", "x".repeat(299))
    );
    assert!(app.attachments.next_event().is_none());
}

#[tokio::test]
async fn interrupted_upload_rebinds_before_retrying_the_snapshot_and_requires_fresh_enter() {
    use crate::app::tests::attached;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use quip_types::{ClientRequest, ServerResponse};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};

    async fn request(socket: &mut BufReader<UnixStream>) -> ClientRequest {
        let mut line = String::new();
        assert!(socket.read_line(&mut line).await.unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }

    async fn reply(
        socket: &mut BufReader<UnixStream>,
        request: &ClientRequest,
        result: ServerResult,
    ) {
        let mut frame = serde_json::to_vec(&ServerResponse {
            version: request.version,
            request_id: request.request_id,
            result: Ok(result),
        })
        .unwrap();
        frame.push(b'\n');
        socket.get_mut().write_all(&frame).await.unwrap();
    }

    for wrong_chat in [false, true] {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let mut paths = RuntimePaths::new(root.path(), root.path()).unwrap();
        paths.remote = true;
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let source = root.path().join("image.png");
        let label = source.to_str().unwrap().to_owned();
        let bytes = png(24);
        fs::write(&source, &bytes).unwrap();
        let receipt = Attachment::image(label.clone(), bytes.clone())
            .unwrap()
            .item
            .source;
        let mut app = attached();
        let session = app.session.clone().unwrap();
        let id = session.id;
        app.attachments.reading = true;
        let paste = Paste::Drop {
            text: label.clone(),
            paths: vec![source.clone()],
        };
        let read = Read::start(id, paste, Some(paths), &app.editor, &mut app.attachments);
        app.attachments
            .queue(Event::Paste("later text".into()))
            .unwrap();
        app.attachments
            .queue(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )))
            .unwrap();

        let daemon = async {
            for retry in [false, true] {
                let mut socket = BufReader::new(listener.accept().await.unwrap().0);
                let bind = request(&mut socket).await;
                assert!(
                    matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id)
                );
                let mut session = session.clone();
                if retry && wrong_chat {
                    session.id = SessionId::new();
                }
                reply(
                    &mut socket,
                    &bind,
                    ServerResult::BoundSession {
                        session,
                        ephemeral: false,
                    },
                )
                .await;
                if retry && wrong_chat {
                    assert_eq!(socket.read_line(&mut String::new()).await.unwrap(), 0);
                    return;
                }
                let upload = request(&mut socket).await;
                let ClientAction::StoreImageBlob { base64 } = &upload.action else {
                    panic!()
                };
                assert_eq!(
                    base64::engine::general_purpose::STANDARD
                        .decode(base64)
                        .unwrap(),
                    bytes
                );
                if !retry {
                    // Lose the receipt and change the path before the next connection.
                    fs::write(&source, png(12)).unwrap();
                    continue;
                }
                reply(
                    &mut socket,
                    &upload,
                    ServerResult::StoredBlob(receipt.clone()),
                )
                .await;
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(read.future, daemon)
        })
        .await
        .unwrap();
        if wrong_chat {
            assert!(matches!(result, Err(message) if message.contains("verify the remote chat")));
            assert!(app.attachments.selected(id, &label).is_empty());
            continue;
        }
        assert!(app.finish_paste(id, result.unwrap()));
        assert_eq!(app.editor.text(), label);
        let files = app.attachments.selected(id, &label);
        assert_eq!(files.len(), 1);
        assert!(
            UserPrompt::new(label, files)
                .prepare()
                .unwrap()
                .1
                .is_empty()
        );
        assert_eq!(
            app.attachments.next_event(),
            Some(Event::Paste("later text".into()))
        );
        assert!(app.attachments.next_event().is_none());
    }
}
