use super::*;
use crate::terminal::{
    input::Syntax,
    readiness::reader::{Reader, tests::pair},
};
use std::time::Duration;

pub(super) fn target(editor: &Editor) -> Target<'_> {
    static DEFAULTS: std::sync::LazyLock<Keymap> =
        std::sync::LazyLock::new(|| Keymap::defaults(Default::default()));
    Target {
        keys: &DEFAULTS,
        editor,
        generation: 1,
        available: true,
    }
}

/// Simulate immediate ordinary editing and fail if anything except the
/// public prefix reaches it. Secret bytes are never printed on failure.
fn read(
    router: &mut Router,
    editor: &mut Editor,
    mut raw: &mut [u8],
    allowed: &str,
) -> Option<Delivery> {
    let mut result = None;
    while !raw.is_empty() {
        let (n, item) = router.take(target(editor), raw);
        assert!(n > 0 && raw[..n].iter().all(|&b| b == 0));
        raw = &mut raw[n..];
        match item {
            Some(Delivery::Event(Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                ..
            }))) => {
                editor.type_character(c).unwrap();
                assert!(allowed.starts_with(editor.text()));
            }
            Some(Delivery::Event(Event::Paste(s))) => {
                editor.insert(&s).unwrap();
                assert!(allowed.starts_with(editor.text()));
            }
            Some(Delivery::Event(_)) => panic!("unexpected ordinary event"),
            Some(Delivery::Redraw) | None => {}
            other => {
                assert!(result.is_none());
                result = other;
            }
        }
    }
    result
}

#[test]
fn raw_keys_and_pastes_never_reveal_a_value_at_any_byte_cut() {
    for (case, (raw, prefix, expected, syntax)) in [
        ("x secret`🦀`", "x secret", "🦀", Syntax::Inline),
        ("/secret hi\x7fβ\r", "/secret", "hβ", Syntax::Command),
        (
            "/secret\r\x1b[97u\x1b[98;1:2u\x1b[98;1:3u\r",
            "/secret",
            "ab",
            Syntax::Command,
        ),
        ("secret```α\rβ```", "secret", "α\nβ", Syntax::Fence),
        (
            "sec\x1b[200~ret```\r\n🦀\n```\x1b[201~",
            "sec",
            "\r\n🦀\n",
            Syntax::Fence,
        ),
        ("\x1b[200~secret`ab\x1b[201~c`", "", "abc", Syntax::Inline),
    ]
    .into_iter()
    .enumerate()
    {
        for cut in 0..=raw.len() {
            let mut router = Router::new();
            let mut editor = Editor::new();
            let mut data = raw.as_bytes().to_vec();
            let front = read(&mut router, &mut editor, &mut data[..cut], prefix);
            let back = read(&mut router, &mut editor, &mut data[cut..], prefix);
            assert!(front.is_none() || back.is_none());
            let Some(Delivery::Edit(edit)) = front.or(back) else {
                panic!("missing sealed edit in fixture {case}, split {cut}")
            };
            assert!(
                matches!(&edit.parts[..], [Part::Value(s, held)] if *s == syntax && held.as_bytes() == expected.as_bytes())
            );
            assert!(editor.text() == prefix);
            assert!(!router.busy());
        }
    }
}

#[test]
fn blocked_or_cancelled_entries_never_replay_shortcuts_or_pasted_returns() {
    for start in ["\x1b[17~", "\x03", "\x1b[A", "\x1b[13;1:2u", "\x1b[1\x00"] {
        let mut router = Router::new();
        let mut editor = Editor::new();
        editor.set_text("secret").unwrap();
        assert!(read(&mut router, &mut editor, &mut b"`a".to_owned(), "secret").is_none());
        let mut bytes = [start.as_bytes(), b"more\r"].concat();
        assert!(matches!(
            read(&mut router, &mut editor, &mut bytes, "secret"),
            Some(Delivery::Blocked)
        ));
        assert!(router.busy() && router.active.is_none());
    }
    let mut editor = Editor::new();
    editor.set_text("/secret").unwrap();
    let mut router = Router::new();
    let mut input = *b"\rabc\r";
    let (_, result) = router.take(
        Target {
            available: false,
            ..target(&editor)
        },
        &mut input,
    );
    assert!(matches!(result, Some(Delivery::Blocked)));
    assert!(input.iter().all(|&b| b == 0));
}

#[test]
fn edit_targets_are_pinned_until_the_entire_frame_drains() {
    let mut editor = Editor::new();
    editor.set_text("secretOLD tail").unwrap();
    editor.select(6, 9);
    let mut router = Router::new();
    let mut first = *b"\x1b[200~`example";
    assert!(read(&mut router, &mut editor, &mut first, "").is_none());
    let mut rest = *b"`\x1b[201~\rmore";
    let (n, item) = router.take(
        Target {
            generation: 2,
            ..target(&editor)
        },
        &mut rest,
    );
    assert!(n == rest.len() && rest.iter().all(|&b| b == 0));
    assert!(matches!(item, Some(Delivery::Blocked)));
    assert!(editor.text() == "secretOLD tail");
}

#[test]
fn standalone_escape_is_a_key_only_outside_a_protected_entry() {
    let mut editor = Editor::new();
    let mut router = Router::new();
    assert!(router.take(target(&editor), &mut [27]).1.is_none());
    assert!(matches!(
        router.expire_escape(target(&editor)),
        Some(Delivery::Event(Event::Key(KeyEvent {
            code: KeyCode::Esc,
            ..
        })))
    ));
    let mut late = *b"[200~";
    for b in &mut late[..4] {
        assert!(
            router
                .take(target(&editor), std::slice::from_mut(b))
                .1
                .is_none()
        );
    }
    assert!(matches!(
        router.take(target(&editor), &mut late[4..]).1,
        Some(Delivery::Blocked)
    ));
    let mut router = Router::new();
    editor.set_text("secret").unwrap();
    assert!(
        read(
            &mut router,
            &mut editor,
            &mut b"`z\x1b".to_owned(),
            "secret"
        )
        .is_none()
    );
    assert!(matches!(
        router.expire_escape(target(&editor)),
        Some(Delivery::Blocked)
    ));
}

#[tokio::test]
async fn raw_terminal_through_paste_opener_to_two_private_fields() -> std::io::Result<()> {
    let (primary, source) = pair()?;
    let mut reader = Reader::open(&source)?;
    let mut editor = Editor::new();
    let mut router = Router::new();
    let mut held = None;
    for &byte in "sec\x1b[200~ret`a` + secret```β\r\n```\x1b[201~".as_bytes() {
        assert_eq!(rustix::io::write(&primary, &[byte])?, 1);
        let bytes = tokio::time::timeout(Duration::from_secs(3), reader.bytes())
            .await
            .unwrap()?;
        assert_eq!(bytes.len(), 1);
        if let Some(result) = read(&mut router, &mut editor, bytes, "sec") {
            assert!(held.is_none());
            held = Some(result);
        }
        reader.consume(1)?;
    }
    let Some(Delivery::Edit(edit)) = held else {
        panic!("missing edit")
    };
    assert_eq!(edit.remove_before, 3);
    assert!(
        matches!(&edit.parts[..], [Part::Value(Syntax::Inline,x), Part::Text(t), Part::Value(Syntax::Fence,y)]
        if x.as_bytes() == b"a" && t == " + " && y.as_bytes() == "β\r\n".as_bytes())
    );
    assert!(editor.text() == "sec" && !router.busy() && !reader.fill()?);
    Ok(())
}

#[test]
fn a_paste_cannot_confirm_even_after_a_later_read_or_a_typed_closer() {
    for input in [
        "\x1b[200~secret`abc`\x1b[201~\r",
        "\x1b[200~secret`a\x1b[201~bc`\r",
        "\x1b[200~secret```a\x1b[201~bc```\r",
    ] {
        for cut in 0..=input.len() {
            let mut router = Router::new();
            let mut editor = Editor::new();
            let mut raw = input.as_bytes().to_vec();
            let first = read(&mut router, &mut editor, &mut raw[..cut], "");
            let last = read(&mut router, &mut editor, &mut raw[cut..], "");
            assert!(first.is_none() || last.is_none());
            let Some(Delivery::Edit(edit)) = first.or(last) else {
                panic!("missing edit at split {cut}")
            };
            assert!(matches!(&edit.parts[..], [Part::Value(_, value)] if value.as_bytes()==b"abc"));
            assert!(router.awaiting_redraw && editor.text().is_empty());
            router.redrawn_and_drained();
            assert!(matches!(
                router.take(target(&editor), &mut [13]).1,
                Some(Delivery::Event(Event::Key(KeyEvent {
                    code: KeyCode::Enter,
                    ..
                })))
            ));
        }
    }
}

#[test]
fn a_separate_command_field_requires_fresh_confirmation() {
    for input in [
        "\x1b[200~/secret abc\x1b[201~\r",
        "\x1b[200~/secret\x1b[201~\rabc\r",
    ] {
        for cut in 0..=input.len() {
            let mut router = Router::new();
            let mut editor = Editor::new();
            let mut raw = input.as_bytes().to_vec();
            let (first, second) = raw.split_at_mut(cut);
            for chunk in [first, second] {
                assert!(read(&mut router, &mut editor, chunk, "/secret").is_none());
            }
            assert!(router.busy() && router.awaiting_redraw);
            router.redrawn_and_drained();
            let Some(Delivery::Edit(edit)) = router.take(target(&editor), &mut [13]).1 else {
                panic!("missing command at split {cut}")
            };
            assert!(
                matches!(&edit.parts[..], [Part::Value(Syntax::Command, value)] if value.as_bytes() == b"abc")
            );
        }
    }
}

#[test]
fn never_drop_a_partial_second_marker_after_a_protected_paste() {
    let input = b"\x1b[200~secret`abc`\x1b[201~secret`def`\r";
    for cut in 0..=input.len() {
        let mut router = Router::new();
        let mut editor = Editor::new();
        let mut raw = *input;
        let mut values = 0;
        let (first, second) = raw.split_at_mut(cut);
        for mut chunk in [first, second] {
            while !chunk.is_empty() {
                let (n, item) = router.take(target(&editor), chunk);
                assert!(n > 0 && chunk[..n].iter().all(|&b| b == 0));
                chunk = &mut chunk[n..];
                match item {
                    Some(Delivery::Event(Event::Key(KeyEvent {
                        code: KeyCode::Char(c),
                        ..
                    }))) => {
                        editor.type_character(c).unwrap();
                        assert!("secret".starts_with(editor.text()));
                    }
                    Some(Delivery::Edit(edit)) => {
                        let expected = [b"abc", b"def"][values];
                        assert!(
                            matches!(&edit.parts[..], [Part::Value(_, held)] if held.as_bytes() == expected)
                        );
                        values += 1;
                    }
                    None | Some(Delivery::Redraw) => {}
                    _ => panic!("unexpected delivery at split {cut}"),
                }
            }
        }
        assert_eq!(values, 2);
    }
}

#[test]
fn deferred_and_swallowed_input_cannot_expose_a_split_marker() {
    for (marker, separator) in [("secret", "`"), ("/secret", " ")] {
        for cut in 1..=marker.len() {
            for (paste_before, paste_after) in
                [(true, false), (false, true), (true, true), (false, false)]
            {
                let mut router = Router::new();
                let mut editor = Editor::new();
                let encode = |s: &str, pasted| {
                    if pasted {
                        format!("\x1b[200~{s}\x1b[201~")
                    } else {
                        s.to_owned()
                    }
                };
                let mut before = encode(&marker[..cut], paste_before).into_bytes();
                assert!(read(&mut router, &mut editor, &mut before, marker).is_none());
                // A palette or deferred operation moved focus to an empty editor.
                let mut editor = Editor::new();
                let mut rest = encode(&format!("{}{separator}value", &marker[cut..]), paste_after)
                    .into_bytes();
                assert!(matches!(
                    read(&mut router, &mut editor, &mut rest, &marker[cut..]),
                    Some(Delivery::Blocked)
                ));
                assert!(router.busy() && router.active.is_none());
            }
        }
    }
}

#[test]
fn typing_cannot_reclassify_visible_text_on_the_other_side_of_a_selection() {
    for (before, ch, after) in [
        ("se", 'c', "ret`demo`"),
        ("/sec", 'r', "et demo"),
        ("", '/', "secret demo"),
    ] {
        let mut editor = Editor::new();
        editor.set_text(&format!("{before}xxx{after}")).unwrap();
        editor.select(before.len(), before.len() + 3);
        let mut router = Router::new();
        let mut data = [ch as u8];
        assert!(matches!(
            router.take(target(&editor), &mut data).1,
            Some(Delivery::Blocked)
        ));
        assert!(data == [0]);
    }
}

#[test]
fn a_partial_pasted_command_keeps_the_barrier_until_a_real_redraw() {
    let command = "/secret";
    for cut in 1..=command.len() {
        let mut router = Router::new();
        let mut editor = Editor::new();
        let mut data = format!(
            "\x1b[200~{}\x1b[201~{} demo\r",
            &command[..cut],
            &command[cut..]
        )
        .into_bytes();
        assert!(read(&mut router, &mut editor, &mut data, command).is_none());
        assert!(router.busy() && router.awaiting_redraw);
        router.redrawn_and_drained();
        assert!(matches!(
            router.take(target(&editor), &mut [13]).1,
            Some(Delivery::Edit(_))
        ));
    }
}

#[test]
fn raw_lf_and_rebound_submit_keys_cannot_separate_a_command_from_its_value() {
    let editor = {
        let mut e = Editor::new();
        e.set_text("/secret").unwrap();
        e
    };
    for action in [
        Action::TuiInputNewLine,
        Action::TuiInputSubmit,
        Action::TuiInputTab,
        Action::TuiSelectConfirm,
        Action::AppMessageFollowUp,
    ] {
        let bindings = Keymap::test_bindings(&[(action, "x")]);
        let dest = Target {
            keys: &bindings,
            ..target(&editor)
        };
        for key in ["\n", "\x1b[106;5u", "x", "\x1b[13;2u"] {
            for cut in 0..=key.len() {
                let mut router = Router::new();
                let mut data = format!("{key}sample").into_bytes();
                let (a, b) = data.split_at_mut(cut);
                for bytes in [a, b] {
                    if bytes.is_empty() {
                        continue;
                    }
                    let (n, item) = router.take(dest, bytes);
                    assert!(n == bytes.len() && matches!(item, None | Some(Delivery::Blocked)));
                }
                assert!(router.blocked && data.iter().all(|&b| b == 0));
            }
        }
    }
}

#[test]
fn swallowed_slash_never_turns_an_ambiguous_command_into_a_literal() {
    for available in [false, true] {
        for cut in 0..="secret".len() + 1 {
            let mut router = Router::new();
            let mut editor = Editor::new();
            let dst = Target {
                available,
                ..target(&editor)
            };
            // First input was consumed by a menu, before editor insertion.
            let mut slash = *b"/";
            assert!(matches!(
                router.take(dst, &mut slash).1,
                Some(Delivery::Event(_))
            ));
            let input = "secret`one`TAIL";
            let mut text = input.as_bytes()[..cut].to_vec();
            let mut paste = format!("\x1b[200~{}\x1b[201~", &input[cut..]).into_bytes();
            for mut raw in [&mut text[..], &mut paste[..]] {
                while !raw.is_empty() {
                    let (used, event) = router.take(
                        Target {
                            available,
                            ..target(&editor)
                        },
                        raw,
                    );
                    assert!(used > 0);
                    match event {
                        Some(Delivery::Event(Event::Key(KeyEvent {
                            code: KeyCode::Char(c),
                            ..
                        }))) => {
                            editor.type_character(c).unwrap();
                            assert!("secret".starts_with(editor.text()));
                        }
                        Some(Delivery::Blocked | Delivery::Redraw) | None => {}
                        _ => panic!("ambiguous input released at split {cut}"),
                    }
                    raw = &mut raw[used..];
                }
            }
            assert!(router.blocked);
        }
    }
}
