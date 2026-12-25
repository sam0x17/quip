use super::*;

fn boundaries(s: &str) -> Vec<usize> {
    s.char_indices().map(|(n, _)| n).chain([s.len()]).collect()
}

#[test]
fn literal_closes_at_the_same_place_across_key_and_paste_splits() {
    // First opening tick has already been consumed by the input gate.
    for (source, expected) in [
        ("alpha界` suffix", "alpha界"),
        ("``\nβ`a``b\r\n``` suffix", "\nβ`a``b\r\n"),
        ("``\n\n``` suffix", "\n\n"),
    ] {
        let cuts = boundaries(source);
        for (i, &left) in cuts.iter().enumerate() {
            for &right in &cuts[i..] {
                let mut capture = Capture::literal();
                let mut visible = String::new();
                for chunk in [&source[..left], &source[left..right], &source[right..]] {
                    if capture.mode == Mode::Closed {
                        visible.push_str(chunk);
                    } else if let Some(tail) = capture.feed(chunk).unwrap() {
                        visible.push_str(tail);
                    }
                }
                assert!(visible == " suffix");
                capture.submit().unwrap();
                assert!(capture.value.as_bytes() == expected.as_bytes());
            }
        }
    }
}

#[test]
fn incomplete_or_empty_input_stays_rejected_until_dismissed() {
    for unfinished in [
        "", "`", "``", "`````", "`bad", "alpha\n", "alpha", "``a`", "``a``",
    ] {
        let mut capture = Capture::literal();
        for ch in unfinished.chars() {
            assert!(matches!(
                capture.feed(&ch.to_string()),
                Ok(None) | Err(Rejected)
            ));
        }
        assert!(capture.submit().is_err());
        assert!(capture.value.is_empty());
        capture.backspace();
        assert!(capture.feed("any tail").is_err());
        assert!(capture.value.is_empty());
    }
}

#[test]
fn editing_delimiters_cannot_move_the_cursor_into_ordinary_text() {
    let mut capture = Capture::literal();
    capture.feed(&TICK.to_string()).unwrap();
    capture.backspace();
    assert_eq!(capture.mode, Mode::Opening);
    capture.backspace();
    capture
        .feed(&format!("{TICK}{TICK}A界{TICK}{TICK}"))
        .unwrap();
    capture.backspace();
    capture.backspace();
    capture.backspace();
    capture.feed(&format!("{TICK}{TICK}{TICK}")).unwrap();
    assert_eq!(capture.mode, Mode::Closed);
    assert!(capture.value.as_bytes() == b"A");
}

#[test]
fn overlong_input_wipes_even_pending_fence_ticks() {
    let mut capture = Capture::literal();
    capture.feed(&format!("{TICK}{TICK}")).unwrap();
    capture.feed(&"x".repeat(buffer::CAPACITY - 1)).unwrap();
    capture.feed(&format!("{TICK}{TICK}")).unwrap();
    assert!(capture.feed("y").is_err());
    assert!(capture.value.is_empty());
    assert_eq!(capture.mode, Mode::Rejected);
}

#[test]
fn command_data_waits_for_explicit_submit_and_preserves_spaces() {
    let mut capture = Capture::field();
    assert!(capture.feed(" a ").unwrap().is_none());
    assert_eq!(capture.mode, Mode::Field);
    capture.submit().unwrap();
    assert!(capture.value.as_bytes() == b" a ");
    assert_eq!(capture.mode, Mode::Closed);
    for paste in ["value\n", "a\r\nb", "x\u{1b}", "a\0"] {
        let mut field = Capture::field();
        assert!(field.feed(paste).is_err());
        assert!(field.value.is_empty());
        assert!(field.submit().is_err());
    }
}

#[test]
fn erasing_the_last_scalar_restores_delimiter_state() {
    let mut capture = Capture::literal();
    capture.feed("x").unwrap();
    capture.backspace();
    assert_eq!(capture.mode, Mode::Opening);
    capture.feed("``A``x").unwrap();
    capture.backspace();
    assert_eq!(capture.mode, Mode::Fence(2));
    assert!(capture.feed("`").unwrap() == Some(""));
    assert!(capture.value.as_bytes() == b"A");
}
