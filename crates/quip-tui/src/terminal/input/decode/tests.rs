use super::*;

fn event(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

#[test]
fn every_cut_in_an_opener_transfers_ownership_before_the_first_body_byte() {
    for a in 0..OPEN.len() {
        for b in a..OPEN.len() {
            let mut decoder = Decoder::new();
            let mut raw = [OPEN, b"value"].concat();
            for range in [0..a, a..b] {
                let bytes = &mut raw[range];
                let (n, item) = decoder.take(bytes).unwrap();
                assert!(item.is_none() && n == bytes.len());
            }
            let (n, item) = decoder.take(&mut raw[b..]).unwrap();
            assert!(matches!(item, Some(Decoded::Paste)));
            assert_eq!(n + b, OPEN.len());
            assert!(!decoder.pending());
            assert!(decoder.scratch.iter().all(|&x| x == 0));
            assert!(raw[..OPEN.len()].iter().all(|&x| x == 0));
            assert!(&raw[OPEN.len()..] == b"value");
        }
    }
}

#[test]
fn escape_timeout_cannot_turn_a_late_opener_into_plaintext() {
    let mut decoder = Decoder::new();
    assert!(decoder.take(&mut [ESC]).unwrap().1.is_none());
    assert!(decoder.escape_pending());
    assert!(
        matches!(decoder.expire_escape(), Some(Decoded::Event(Event::Key(k))) if k.code == KeyCode::Esc)
    );
    assert!(decoder.pending());
    assert!(decoder.can_retarget());
    for &b in &OPEN[1..OPEN.len() - 1] {
        assert!(decoder.take(&mut [b]).unwrap().1.is_none());
        assert!(!decoder.can_retarget());
    }
    let mut end = *b"~payload\r";
    assert!(decoder.take(&mut end).is_err());
    assert!(!decoder.can_retarget());
    assert!(end.iter().all(|&b| b == 0));
    assert!(decoder.take(&mut b"a".to_owned()).is_err());

    let mut decoder = Decoder::new();
    decoder.take(&mut [ESC, b'[']).unwrap();
    assert!(!decoder.can_retarget());
    assert!(decoder.expire_escape().is_none());
    assert!(matches!(
        decoder.take(&mut b"200~".to_owned()).unwrap().1,
        Some(Decoded::Paste)
    ));
}

#[test]
fn only_a_disproved_late_opener_can_produce_shortcuts() {
    for end in 1..OPEN.len() {
        let mut decoder = Decoder::new();
        decoder.take(&mut [ESC]).unwrap();
        decoder.expire_escape().unwrap();
        let mut data = [OPEN[1..end].to_vec(), b"x".to_vec()].concat();
        let mut used = 0;
        for &expected in OPEN[1..end].iter().chain(b"x") {
            let (count, item) = decoder.take(&mut data[used..]).unwrap();
            used += count;
            assert!(
                matches!(item,Some(Decoded::Event(Event::Key(event))) if event.code==KeyCode::Char(char::from(expected)))
            );
            if expected != b'x' {
                assert_eq!(data[used], b'x');
            }
        }
        assert_eq!(used, data.len());
        assert!(!decoder.pending() && data.iter().all(|b| *b == 0));
    }
}

#[test]
fn one_byte_at_a_time_keeps_keyboard_semantics_and_control_keys() {
    for (sample, expected) in [
        (
            "Ö".as_bytes(),
            event(KeyCode::Char('Ö'), KeyModifiers::SHIFT),
        ),
        (
            "🦀".as_bytes(),
            event(KeyCode::Char('🦀'), KeyModifiers::NONE),
        ),
        (
            "\x1bα".as_bytes(),
            event(KeyCode::Char('α'), KeyModifiers::ALT),
        ),
        (b"\x1b]", event(KeyCode::Char(']'), KeyModifiers::ALT)),
        (b"\x1b[A", event(KeyCode::Up, KeyModifiers::NONE)),
        (b"\x1bOP", event(KeyCode::F(1), KeyModifiers::NONE)),
        (b"\t", event(KeyCode::Tab, KeyModifiers::NONE)),
        (b"\r", event(KeyCode::Enter, KeyModifiers::NONE)),
        (b"\n", event(KeyCode::Char('j'), KeyModifiers::CONTROL)),
        (b"\0", event(KeyCode::Char(' '), KeyModifiers::CONTROL)),
        (b"\x7f", event(KeyCode::Backspace, KeyModifiers::NONE)),
    ] {
        let mut decoder = Decoder::new();
        for (i, &b) in sample.iter().enumerate() {
            let mut read = [b];
            let (n, item) = decoder.take(&mut read).unwrap();
            assert!(n == 1 && read == [0]);
            if i + 1 == sample.len() {
                assert!(matches!(item, Some(Decoded::Event(got)) if got == expected));
                assert!(!decoder.pending());
            } else {
                assert!(item.is_none() && decoder.pending());
            }
        }
    }
}

#[test]
fn malformed_or_oversized_frames_quarantine_typeahead_and_clear_scratch() {
    for prefix in [
        b"\xff".as_slice(),
        b"\xc2\r",
        b"\x1b[1\0",
        b"\x1b[201~",
        &[b"\x1b[".as_slice(), &[b'1'; MAX_SEQUENCE]].concat(),
    ] {
        let mut decoder = Decoder::new();
        let mut chunk = [prefix, b"suffix"].concat();
        assert!(decoder.take(&mut chunk).is_err());
        assert!(chunk.iter().all(|&b| b == 0));
        assert!(decoder.scratch.iter().all(|&b| b == 0));
        assert!(decoder.take(&mut b"x".to_owned()).is_err());
    }
}
