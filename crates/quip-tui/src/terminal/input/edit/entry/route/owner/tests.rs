use super::*;
use crate::{
    editor::Editor,
    terminal::{input::edit::Part, readiness::reader::tests::pair},
};
use rustix::io::write;
use std::os::fd::OwnedFd;
use tokio::time::timeout;

fn fixture() -> io::Result<(OwnedFd, OwnedFd, Owner)> {
    let (writer, terminal) = pair()?;
    let owner = Owner::new(Reader::open(&terminal)?);
    Ok((writer, terminal, owner))
}

fn target(editor: &Editor) -> Target<'_> {
    Target {
        generation: 5,
        ..super::super::tests::target(editor)
    }
}

async fn next(owner: &mut Owner, editor: &Editor) -> io::Result<Delivery> {
    next_for(owner, target(editor)).await
}

async fn next_for(owner: &mut Owner, destination: Target<'_>) -> io::Result<Delivery> {
    timeout(Duration::from_secs(3), owner.next(destination))
        .await
        .unwrap()
}

#[tokio::test]
async fn closing_a_menu_with_escape_preserves_input_and_the_late_opener_guard() -> io::Result<()> {
    for late in [false, true] {
        let (tx, _tty, mut owner) = fixture()?;
        let menu = Editor::new();
        let modal = Target {
            available: false,
            generation: 4,
            ..target(&menu)
        };
        write(&tx, b"\x1b")?;
        assert!(matches!(
            next_for(&mut owner, modal).await?,
            Delivery::Event(Event::Key(KeyEvent {
                code: KeyCode::Esc,
                ..
            }))
        ));
        let composer = Editor::new();
        owner.displayed(target(&composer))?;
        assert!(!owner.router.blocked && owner.router.decoder.pending());
        if late {
            write(&tx, b"[200~fixture\r")?;
            assert!(matches!(
                next(&mut owner, &composer).await?,
                Delivery::Blocked
            ));
            owner.displayed(target(&composer))?;
            assert!(owner.dismissal.is_none());
        } else {
            write(&tx, b"x")?;
            assert!(matches!(
                next(&mut owner, &composer).await?,
                Delivery::Event(Event::Key(KeyEvent {
                    code: KeyCode::Char('x'),
                    ..
                }))
            ));
            assert!(!owner.router.busy());
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_delayed_opener_cannot_run_a_shortcut_across_interrupted_reads() -> io::Result<()> {
    use crate::keymap::{Action, Keymap};

    let keys = Keymap::test_bindings(&[(Action::TuiInputSubmit, "[ 2 0")]);
    for switch_again in [false, true] {
        let (tx, _tty, mut owner) = fixture()?;
        let menu = Editor::new();
        write(&tx, b"\x1b")?;
        assert!(matches!(
            next(&mut owner, &menu).await?,
            Delivery::Event(Event::Key(KeyEvent {
                code: KeyCode::Esc,
                ..
            }))
        ));
        let composer = Editor::new();
        let mut dst = Target {
            generation: 6,
            keys: &keys,
            ..target(&composer)
        };
        owner.displayed(dst)?;
        for byte in b"[200" {
            write(&tx, std::slice::from_ref(byte))?;
            timeout(Duration::from_secs(3), owner.reader.bytes())
                .await
                .unwrap()?;
            tokio::select! {
                biased;
                _ = owner.next(dst) => panic!("tentative opener reached dispatch"),
                () = std::future::ready(()) => {}
            }
            owner.displayed(dst)?;
            assert!(!owner.ready()? && owner.feedback().is_none());
        }
        if switch_again {
            // A real continuation pins the new target. Changing it a
            // second time must quarantine the remainder of the frame.
            dst.generation += 1;
            owner.displayed(dst)?;
            assert!(matches!(owner.feedback(), Some(Feedback::Blocked)));
        }
        write(&tx, b"~fixture\r")?;
        assert!(matches!(
            next_for(&mut owner, dst).await?,
            Delivery::Blocked
        ));
        owner.displayed(dst)?;
        assert!(owner.frames.depth == 1 && owner.dismissal.is_none());
        write(&tx, CLOSE)?;
        assert!(matches!(
            next_for(&mut owner, dst).await?,
            Delivery::Blocked
        ));
        owner.displayed(dst)?;
        write(&tx, &[DISMISS])?;
        assert!(matches!(next_for(&mut owner, dst).await?, Delivery::Redraw));
    }
    Ok(())
}

#[tokio::test]
async fn a_disproved_opener_releases_only_the_prefix_before_a_real_paste() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let editor = Editor::new();
    write(&tx, b"\x1b")?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Event(Event::Key(KeyEvent {
            code: KeyCode::Esc,
            ..
        }))
    ));
    // The second Escape disproves the previous prefix and belongs to
    // its own paste. Preserve it while the earlier keys are delivered.
    write(&tx, b"[200\x1b[200~secret`fixture`\x1b[201~")?;
    for expected in "[200".chars() {
        assert!(matches!(next(&mut owner, &editor).await?,
            Delivery::Event(Event::Key(KeyEvent { code: KeyCode::Char(c), .. })) if c == expected));
        assert!(owner.ready()?);
    }
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Edit(_)
    ));
    assert!(!owner.ready()? && owner.observed == 0 && owner.frames.depth == 0);
    Ok(())
}

#[tokio::test]
async fn a_path_paste_keeps_the_modal_paste_handler_and_guards_following_input() -> io::Result<()> {
    fn modal(editor: &Editor) -> Target<'_> {
        Target {
            available: false,
            ..target(editor)
        }
    }

    let (tx, _tty, mut owner) = fixture()?;
    let mut field = Editor::new();
    write(&tx, b"\x1b[200~folder/\x1b[201~\r")?;
    let input = modal(&field);
    assert!(matches!(
        next_for(&mut owner, input).await?,
        Delivery::Redraw
    ));
    let Delivery::Event(Event::Paste(text)) = next_for(&mut owner, input).await? else {
        panic!("expected an ordinary paste for the modal")
    };
    assert!(text == "folder/" && owner.router.awaiting_redraw);
    field.insert(&text).unwrap();
    let input = modal(&field);
    assert!(matches!(
        next_for(&mut owner, input).await?,
        Delivery::Redraw
    ));
    owner.displayed(input)?;
    assert!(!owner.router.awaiting_redraw && !owner.router.busy());
    write(&tx, b"\r")?;
    assert!(matches!(
        next_for(&mut owner, input).await?,
        Delivery::Event(Event::Key(KeyEvent {
            code: KeyCode::Enter,
            ..
        }))
    ));
    Ok(())
}

#[tokio::test]
async fn a_control_scalar_after_a_paste_is_never_inserted_as_typeahead() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let mut editor = Editor::new();
    write(&tx, b"\x1b[200~/\x1b[201~\x1b[10u")?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    let Delivery::Event(Event::Paste(text)) = next(&mut owner, &editor).await? else {
        panic!("missing paste")
    };
    assert!(text == "/");
    editor.insert(&text).unwrap();
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    Ok(())
}

#[tokio::test]
async fn a_split_command_after_a_public_paste_still_needs_a_fresh_return() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let mut editor = Editor::new();
    write(&tx, b"\x1b[200~/se\x1b[201~cret x\r")?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    let Delivery::Event(Event::Paste(text)) = next(&mut owner, &editor).await? else {
        panic!("missing command prefix")
    };
    assert!(text == "/se");
    editor.insert(&text).unwrap();
    for expected in ["c", "r", "e", "t"] {
        let Delivery::Insert(text) = next(&mut owner, &editor).await? else {
            panic!("missing command continuation")
        };
        assert!(text == expected);
        editor.insert(&text).unwrap();
    }
    for _ in b" x\r" {
        assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    }
    assert!(editor.text() == "/secret" && owner.router.awaiting_redraw);
    owner.displayed(target(&editor))?;
    write(&tx, b"\r")?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Edit(_)
    ));
    Ok(())
}

#[tokio::test]
async fn escape_expires_after_cancelled_wait_and_late_paste_stays_blocked() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let editor = Editor::new();
    write(&tx, b"\x1b")?;
    assert!(
        timeout(Duration::from_millis(5), owner.next(target(&editor)))
            .await
            .is_err()
    );
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Event(Event::Key(KeyEvent {
            code: KeyCode::Esc,
            ..
        }))
    ));
    write(&tx, b"[200~private")?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    owner.displayed(target(&editor))?;
    assert!(owner.dismissal.is_none());
    write(&tx, &[DISMISS])?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    write(&tx, CLOSE)?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    owner.displayed(target(&editor))?;
    assert!(matches!(
        owner.dismissal,
        Some(Dismissal { generation: 5, .. })
    ));
    write(&tx, &[DISMISS])?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    assert!(!owner.router.busy());
    write(&tx, b"q")?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Event(Event::Key(KeyEvent {
            code: KeyCode::Char('q'),
            ..
        }))
    ));
    Ok(())
}

#[tokio::test]
async fn only_a_fresh_dismissal_on_the_same_empty_editor_can_recover() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let mut editor = Editor::new();
    editor.set_text("secret").unwrap();
    write(&tx, b"`x\x03")?;
    for _ in 0..2 {
        assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    }
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    owner.displayed(target(&editor))?;
    assert!(owner.dismissal.is_none());
    editor.set_text("").unwrap();
    owner.displayed(target(&editor))?;
    write(&tx, &[DISMISS])?;
    let other = Target {
        generation: 6,
        ..target(&editor)
    };
    assert!(matches!(
        timeout(Duration::from_secs(3), owner.next(other))
            .await
            .unwrap()?,
        Delivery::Blocked
    ));
    owner.displayed(target(&editor))?;
    write(&tx, &[DISMISS, b'x', 13])?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    assert!(owner.router.blocked);
    owner.displayed(target(&editor))?;
    write(&tx, &[DISMISS])?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    assert!(!owner.router.busy());
    Ok(())
}

#[tokio::test]
async fn escape_cancel_allows_a_fresh_key_but_still_tracks_a_delayed_paste() -> io::Result<()> {
    for late in [false, true] {
        let (tx, _tty, mut owner) = fixture()?;
        let mut editor = Editor::new();
        editor.set_text("/secret").unwrap();
        write(&tx, b" \x1b")?;
        assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
        assert!(matches!(owner.feedback(), Some(Feedback::Capturing(_))));
        assert!(matches!(
            next(&mut owner, &editor).await?,
            Delivery::Blocked
        ));
        let empty = Editor::new();
        owner.displayed(target(&empty))?;
        assert!(owner.dismissal.is_some());
        if late {
            write(&tx, b"[200~")?;
            assert!(matches!(next(&mut owner, &empty).await?, Delivery::Blocked));
            owner.displayed(target(&empty))?;
            assert!(owner.dismissal.is_none() && owner.frames.depth == 1);
            write(&tx, b"\x1b[103;5u\x1b[201~")?;
            assert!(matches!(next(&mut owner, &empty).await?, Delivery::Blocked));
            owner.displayed(target(&empty))?;
        }
        write(&tx, &[DISMISS])?;
        assert!(matches!(next(&mut owner, &empty).await?, Delivery::Redraw));
        assert!(owner.feedback().is_none());
    }
    Ok(())
}

#[tokio::test]
async fn enhanced_dismissal_survives_cancelled_reads_and_unrelated_redraws() -> io::Result<()> {
    for key in [b"\x1b[103;5u".as_slice(), b"\x1b[103;5:1u"] {
        let (tx, _tty, mut owner) = fixture()?;
        let editor = Editor::new();
        owner.cancel();
        assert!(matches!(owner.feedback(), Some(Feedback::Blocked)));
        owner.displayed(target(&editor))?;
        let (last, prefix) = key.split_last().unwrap();
        for (i, byte) in prefix.iter().enumerate() {
            write(&tx, std::slice::from_ref(byte))?;
            // Wait for the byte, then let a ready sibling win the select
            // immediately after the owner consumes the partial sequence.
            timeout(Duration::from_secs(3), owner.reader.bytes())
                .await
                .unwrap()?;
            assert!(owner.ready()?);
            tokio::select! {
                biased;
                _ = owner.next(target(&editor)) => panic!("incomplete key escaped"),
                () = std::future::ready(()) => {}
            }
            owner.displayed(target(&editor))?;
            assert!(
                owner
                    .dismissal
                    .as_ref()
                    .is_some_and(|d| d.matched == &key[..=i])
            );
            assert!(owner.observed == 0 && !owner.ready()?);
        }
        write(&tx, std::slice::from_ref(last))?;
        assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
        assert!(owner.feedback().is_none() && !owner.router.busy());
    }
    Ok(())
}

#[tokio::test]
async fn only_a_fresh_unmodified_control_g_press_can_dismiss() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let editor = Editor::new();
    owner.cancel();
    write(&tx, b"\x1b[103;5u")?;
    timeout(Duration::from_secs(3), owner.reader.bytes())
        .await
        .unwrap()?;
    owner.displayed(target(&editor))?;
    assert!(owner.dismissal.is_none());
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    for input in [
        b"\x1b[103;5:2u".as_slice(),
        b"\x1b[103;5:3u",
        b"\x1b[103;6u",
        b"\x1b[103;7u",
        b"\x1b[103u",
        b"\x1b[103;5ux",
        b"\x1b[103;5:1u\r",
        b"\x1b[200~\x1b[103;5u\x1b[201~",
    ] {
        owner.displayed(target(&editor))?;
        assert!(owner.dismissal.is_some());
        write(&tx, input)?;
        assert!(matches!(
            next(&mut owner, &editor).await?,
            Delivery::Blocked
        ));
        assert!(matches!(owner.feedback(), Some(Feedback::Blocked)));
        assert!(owner.dismissal.is_none());
    }
    owner.displayed(target(&editor))?;
    write(&tx, b"\x1b[103;5u")?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    assert!(owner.feedback().is_none());
    Ok(())
}

#[tokio::test]
async fn losing_focus_wipes_capture_and_requires_a_fresh_focused_draw() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let mut editor = Editor::new();
    editor.set_text("/secret").unwrap();
    write(&tx, b" x\x1b[O\x07")?;
    for _ in 0..2 {
        assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    }
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Event(Event::FocusLost)
    ));
    assert!(owner.router.active.is_none() && owner.router.blocked && owner.unfocused);
    let empty = Editor::new();
    assert!(matches!(next(&mut owner, &empty).await?, Delivery::Blocked));
    owner.displayed(target(&empty))?;
    assert!(owner.dismissal.is_none());
    write(&tx, b"\x1b[103;5u")?;
    assert!(matches!(next(&mut owner, &empty).await?, Delivery::Blocked));
    // Neither a shortcut before the focus report nor a queued key after
    // it should escape the discard path.
    write(&tx, b"\x1b[17~\x1b[I\x07")?;
    assert!(matches!(
        next(&mut owner, &empty).await?,
        Delivery::Event(Event::FocusGained)
    ));
    assert!(!owner.unfocused && owner.dismissal.is_none());
    owner.displayed(target(&empty))?;
    assert!(matches!(next(&mut owner, &empty).await?, Delivery::Blocked));
    write(&tx, &[DISMISS])?;
    assert!(matches!(next(&mut owner, &empty).await?, Delivery::Blocked));
    owner.displayed(target(&empty))?;
    write(&tx, &[DISMISS])?;
    assert!(matches!(next(&mut owner, &empty).await?, Delivery::Redraw));
    Ok(())
}

#[tokio::test]
async fn split_focus_reports_interrupt_recovery_but_pasted_reports_do_not() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let editor = Editor::new();
    owner.cancel();
    owner.displayed(target(&editor))?;
    write(&tx, b"\x1b[")?;
    timeout(Duration::from_secs(3), owner.reader.bytes())
        .await
        .unwrap()?;
    tokio::select! {
        biased;
        _ = owner.next(target(&editor)) => panic!("incomplete report escaped"),
        () = std::future::ready(()) => {}
    }
    owner.displayed(target(&editor))?;
    write(&tx, b"O")?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Event(Event::FocusLost)
    ));
    for chunk in [
        b"\x1b[20".as_slice(),
        b"0~\x1b[",
        b"I\x07\x1b[201~",
        b"\x1b[",
    ] {
        write(&tx, chunk)?;
        assert!(matches!(
            next(&mut owner, &editor).await?,
            Delivery::Blocked
        ));
        owner.displayed(target(&editor))?;
        assert!(owner.unfocused && owner.dismissal.is_none());
    }
    write(&tx, b"I")?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Event(Event::FocusGained)
    ));
    assert!(owner.dismissal.is_none());
    owner.displayed(target(&editor))?;
    write(&tx, b"\x1b[103;5u")?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    Ok(())
}

#[tokio::test]
async fn a_partial_dismissal_cannot_transfer_to_a_different_view() -> io::Result<()> {
    for change in 0..3 {
        let (tx, _tty, mut owner) = fixture()?;
        let editor = Editor::new();
        owner.cancel();
        owner.displayed(target(&editor))?;
        write(&tx, b"\x1b[103;")?;
        assert!(
            timeout(Duration::from_millis(20), owner.next(target(&editor)))
                .await
                .is_err()
        );
        let mut moved = target(&editor);
        match change {
            0 => moved.generation += 1,
            1 => moved.available = false,
            _ => owner.cancel(),
        }
        write(&tx, b"5u")?;
        assert!(matches!(
            next_for(&mut owner, moved).await?,
            Delivery::Blocked
        ));
        assert!(owner.dismissal.is_none() && owner.router.blocked);
        owner.displayed(moved)?;
        write(&tx, &[DISMISS])?;
        assert!(matches!(
            next_for(&mut owner, moved).await?,
            Delivery::Redraw
        ));
    }
    Ok(())
}

#[tokio::test]
async fn closing_with_escape_waits_for_a_fresh_key_and_tracks_the_paste_prefix() -> io::Result<()> {
    for late in [false, true] {
        let (tx, _tty, mut owner) = fixture()?;
        let editor = Editor::new();
        owner.cancel();
        write(&tx, b"\x1b")?;
        assert!(matches!(
            next(&mut owner, &editor).await?,
            Delivery::Blocked
        ));
        assert!(!owner.discard_drained()?);
        assert!(
            !timeout(Duration::from_secs(2), owner.wait_discard())
                .await
                .unwrap()?
        );
        assert!(owner.discard_drained()?);
        owner.displayed(target(&editor))?;
        if late {
            write(&tx, b"[200~synthetic\x07")?;
            assert!(matches!(
                next(&mut owner, &editor).await?,
                Delivery::Blocked
            ));
            assert!(!owner.discard_drained()?);
            write(&tx, b"-value\x1b[201~")?;
            assert!(matches!(
                next(&mut owner, &editor).await?,
                Delivery::Blocked
            ));
            assert!(owner.discard_drained()?);
            owner.displayed(target(&editor))?;
        }
        write(&tx, &[DISMISS])?;
        assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
        assert!(owner.idle()?);
    }
    Ok(())
}

#[tokio::test]
async fn ignored_releases_yield_before_delivering_the_next_key() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let editor = Editor::new();
    let mut input = b"\x1b[97;1:3u".repeat(READ_BUDGET * 2);
    input.push(b'q');
    assert_eq!(write(&tx, &input)?, input.len());
    timeout(Duration::from_secs(3), owner.reader.bytes())
        .await
        .unwrap()?;
    tokio::select! {
        biased;
        _ = owner.next(target(&editor)) => panic!("input loop did not yield"),
        () = std::future::ready(()) => {}
    }
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Event(Event::Key(KeyEvent {
            code: KeyCode::Char('q'),
            ..
        }))
    ));
    assert!(!owner.ready()? && owner.observed == 0);
    Ok(())
}

#[tokio::test]
async fn paste_followed_by_text_and_shortcut_never_dispatches_before_redraw() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let mut editor = Editor::new();
    write(&tx, b"\x1b[200~secret`abc`\x1b[201~x\r\x1b[17~")?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    let Delivery::Edit(edit) = next(&mut owner, &editor).await? else {
        panic!("missing slot")
    };
    assert!(matches!(&edit.parts[..], [Part::Value(_,buffer)] if buffer.as_bytes()==b"abc"));
    owner.displayed(target(&editor))?;
    assert!(owner.router.awaiting_redraw);
    let Delivery::Insert(text) = next(&mut owner, &editor).await? else {
        panic!("unexpected shortcut")
    };
    assert!(text == "x");
    editor.insert(&text).unwrap();
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    assert!(editor.text() == "x");
    Ok(())
}

#[tokio::test]
async fn new_input_during_a_cancelled_paste_must_drain_all_closers() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let editor = Editor::new();
    write(&tx, b"\x1b[200~secret`value")?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    assert!(matches!(owner.feedback(), Some(Feedback::Paste)));
    owner.cancel();
    assert!(matches!(owner.feedback(), Some(Feedback::Blocked)));
    write(&tx, b"\x1b[200~\x07\x1b[201~")?;
    assert!(
        timeout(Duration::from_millis(20), owner.next(target(&editor)))
            .await
            .is_err()
    );
    owner.displayed(target(&editor))?;
    assert!(owner.dismissal.is_none());
    write(&tx, CLOSE)?;
    assert!(matches!(
        next(&mut owner, &editor).await?,
        Delivery::Blocked
    ));
    owner.displayed(target(&editor))?;
    assert!(matches!(
        owner.dismissal,
        Some(Dismissal { generation: 5, .. })
    ));
    Ok(())
}

#[tokio::test]
async fn losing_the_terminal_revokes_any_pending_field_permanently() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let mut editor = Editor::new();
    editor.set_text("/secret").unwrap();
    write(&tx, b" abc")?;
    assert!(matches!(next(&mut owner, &editor).await?, Delivery::Redraw));
    assert!(owner.router.active.is_some());
    drop(tx);
    assert!(next(&mut owner, &editor).await.is_err());
    assert!(owner.router.active.is_none() && owner.router.blocked);
    assert!(owner.displayed(target(&editor)).is_err());
    assert!(owner.ready().is_err());
    assert!(next(&mut owner, &editor).await.is_err());
    Ok(())
}

#[test]
fn only_static_frame_prefixes_survive_all_splits() {
    let data = b"a\x1b\x1b[200~\x1b[200~\x1b[201~\x1b[201~";
    for i in 0..=data.len() {
        for j in i..=data.len() {
            let mut frames = Frames::default();
            for slice in [&data[..i], &data[i..j], &data[j..]] {
                frames.observe(slice);
            }
            assert!(frames.depth == 0 && frames.matched.is_empty());
        }
    }
}

#[tokio::test]
async fn terminal_to_editor_stores_only_inert_references_in_the_draft_and_undo() -> io::Result<()> {
    use crate::terminal::input::edit::draft::Draft;

    let (tx, _tty, mut owner) = fixture()?;
    let mut editor = Editor::new();
    editor.set_text("please sec").unwrap();
    let mut draft = Draft::new(editor);
    let body = b"\x1b[200~ret`fixture-1` and secret```\nfixture-2\n``` done\x1b[201~\r";
    write(&tx, body)?;
    assert!(matches!(
        next(&mut owner, draft.editor()).await?,
        Delivery::Redraw
    ));
    let Delivery::Edit(edit) = next(&mut owner, draft.editor()).await? else {
        panic!("missing edit")
    };
    draft
        .apply(edit, std::time::Instant::now() + Duration::from_secs(120))
        .unwrap();
    let text = draft.editor().text();
    let references = quip_types::secret_use::Reference::occurrences(text).unwrap();
    let [(_, first), (_, second)] = references.as_slice() else {
        panic!("expected two references");
    };
    assert_ne!(first, second);
    assert!(text.starts_with("please {{SECRET_ID=") && text.ends_with("}} done"));
    assert!(text == format!("please {} and {} done", first.label(), second.label()));
    assert!(!format!("{:?}", draft.editor()).contains("fixture-"));
    assert!(matches!(
        next(&mut owner, draft.editor()).await?,
        Delivery::Redraw
    ));
    let mut public = draft.editor().clone();
    draft.invalidate();
    public.undo();
    assert!(public.text() == "please sec");
    assert!(!format!("{public:?}").contains("fixture-"));
    Ok(())
}

#[tokio::test]
async fn buffered_keys_and_interrupted_decoder_input_cannot_follow_a_focus_change() -> io::Result<()>
{
    for (head, tail) in [
        (b"aqueued".as_slice(), b"".as_slice()),
        (b"\xf0\x9f", b"\xa6\x80"),
        (b"\x1b[20", b"0~abc\x1b[201~"),
    ] {
        let (tx, _tty, mut owner) = fixture()?;
        let editor = Editor::new();
        write(&tx, head)?;
        if tail.is_empty() {
            assert!(matches!(
                next(&mut owner, &editor).await?,
                Delivery::Event(_)
            ));
        } else {
            assert!(
                timeout(Duration::from_millis(25), owner.next(target(&editor)))
                    .await
                    .is_err()
            );
            write(&tx, tail)?;
        }
        let switched = Target {
            generation: 6,
            ..target(&editor)
        };
        assert!(matches!(
            timeout(Duration::from_secs(3), owner.next(switched))
                .await
                .unwrap()?,
            Delivery::Blocked
        ));
        assert!(matches!(
            timeout(Duration::from_secs(3), owner.next(switched))
                .await
                .unwrap()?,
            Delivery::Blocked
        ));
        assert!(owner.router.blocked && owner.observed == 0);
    }
    Ok(())
}

#[tokio::test]
async fn display_prefetch_cannot_move_data_to_a_reconnected_editor() -> io::Result<()> {
    let (tx, _tty, mut owner) = fixture()?;
    let editor = Editor::new();
    owner.displayed(target(&editor))?;
    write(&tx, b"queued")?;
    timeout(Duration::from_secs(3), owner.reader.bytes())
        .await
        .unwrap()?;
    owner.displayed(target(&editor))?;
    let reconnected = Target {
        available: false,
        ..target(&editor)
    };
    assert!(matches!(
        timeout(Duration::from_secs(3), owner.next(reconnected))
            .await
            .unwrap()?,
        Delivery::Blocked
    ));
    assert!(owner.router.blocked);
    Ok(())
}
