use super::Press;

#[test]
fn challenge_accepts_only_one_complete_press_at_every_pair_of_cuts() {
    for expected in *b"0123456789abcdef\r" {
        for suffix in ["u", ";1u", ";1:1u"] {
            let frame = format!("\x1b[{expected}{suffix}");
            let bytes = frame.as_bytes();
            for a in 0..bytes.len() {
                for b in a..bytes.len() {
                    let mut press = Press::default();
                    assert_eq!(press.take(expected, &bytes[..a]), Ok(false));
                    assert_eq!(press.take(expected, &bytes[a..b]), Ok(false));
                    assert_eq!(press.take(expected, &bytes[b..]), Ok(true));
                    assert!(press.take(expected, bytes).is_err());
                }
            }
        }
    }
}

#[test]
fn bytewise_input_keeps_the_original_challenge_until_the_last_byte() {
    let mut press = Press::default();
    for byte in b"\x1b[102;1:1" {
        assert_eq!(press.take(b'f', std::slice::from_ref(byte)), Ok(false));
    }
    assert_eq!(press.take(b'f', b"u"), Ok(true));

    let mut press = Press::default();
    assert_eq!(press.take(b'a', b"\x1b[9"), Ok(false));
    assert!(press.take(b'b', b"8u").is_err());
    assert!(press.take(b'a', b"7u").is_err());
    for invalid in [0, b'\n', b' ', b'/', b':', b'A', b'g', 127, 255] {
        assert!(Press::default().take(invalid, b"\x1b[").is_err());
    }
}

#[test]
fn malformed_reports_never_confirm_or_resynchronize() {
    for bytes in [
        b"a".as_slice(),
        b"\r",
        b"\x9b97u",
        b"\x1b[097u",
        b"\x1b[+97u",
        b"\x1b[98u",
        b"\x1b[65u",
        b"\x1b[97;u",
        b"\x1b[97;0u",
        b"\x1b[97;01u",
        b"\x1b[97;:1u",
        b"\x1b[97;1:u",
        b"\x1b[97;1:0u",
        b"\x1b[97;1:2u",
        b"\x1b[97;1:3u",
        b"\x1b[97;1:1:1u",
        b"\x1b[97;2u",
        b"\x1b[97;5u",
        b"\x1b[97;65u",
        b"\x1b[97;257u",
        b"\x1b[97;1;97u",
        b"\x1b[97:65u",
        b"\x1b[97;1\xffu",
        b"\x1b[200~\x1b[97u\x1b[201~",
        b"\x1b[201~",
        b"\x1b[I",
        b"\x1b[O",
        b"\x1b[<0;1;1M",
        b"\x1bOP",
        b"\x1b[13u",
    ] {
        for split in 0..=bytes.len() {
            let mut press = Press::default();
            assert_ne!(press.take(b'a', &bytes[..split]), Ok(true));
            assert!(press.take(b'a', &bytes[split..]).is_err());
            assert!(press.take(b'a', b"\x1b[97u").is_err());
        }
    }
}

#[test]
fn buffered_suffixes_invalidate_the_entire_press_including_enter() {
    for (expected, frame) in [(b'a', b"\x1b[97u".as_slice()), (b'\r', b"\x1b[13;1:1u")] {
        for suffix in [
            b"\x00".as_slice(),
            b"x",
            b"\r",
            b"\x1b",
            b"\x1b[97u",
            b"\x1b[97;1:3u",
            b"\x1b[13u",
            b"\x1b[13;1:3u",
            b"\x1b[O",
        ] {
            let buffered = [frame, suffix].concat();
            for split in 0..frame.len() {
                let mut press = Press::default();
                assert_eq!(press.take(expected, &buffered[..split]), Ok(false));
                assert!(press.take(expected, &buffered[split..]).is_err());
                assert!(press.take(expected, frame).is_err());
            }
        }
    }
}
