use super::*;
use crate::terminal::input::{Syntax, edit::Part};

const CLOSE: &[u8] = b"\x1b[201~";

fn frame(entry: &mut Entry, bytes: &[u8]) {
    let mut input = bytes.to_vec();
    assert!(entry.pasted(&mut input).is_empty());
    assert!(input.iter().all(|&n| n == 0));
}

fn key(entry: &mut Entry, bytes: &[u8]) {
    let mut input = bytes.to_vec();
    entry.typed(&mut input);
    assert!(input.iter().all(|&n| n == 0));
}

#[test]
fn open_field_keeps_its_mask_and_syntax_through_each_paste_byte() {
    for (prefix, body, syntax) in [
        ("/secret ", "β🦀", Syntax::Command),
        ("secret`", "🌱", Syntax::Inline),
        ("secret```", "\nβ\r\n``🦀\n", Syntax::Fence),
    ] {
        let mut entry = Entry::new("", true);
        for byte in prefix.as_bytes() {
            key(&mut entry, std::slice::from_ref(byte));
        }
        let cue = Some(Feedback::Capturing(syntax));
        assert_eq!(entry.feedback(), cue);
        entry.begin(body.len());
        assert_eq!(entry.feedback(), cue);
        for byte in body.as_bytes().iter().chain(CLOSE) {
            frame(&mut entry, std::slice::from_ref(byte));
            assert_eq!(entry.feedback(), cue);
        }
        assert_eq!(entry.state(), State::Editing(Indicator::Secret));
    }
}

#[test]
fn an_unclassified_paste_stays_masked_until_the_frame_closes() {
    for (before, body, after) in [
        ("", "ordinary", None),
        ("", "secret`🌱`", None),
        ("", "/secret 🦀", Some(Syntax::Command)),
        ("sec", "ret`β", Some(Syntax::Inline)),
        ("", "prefix secret```\r\n🦀", Some(Syntax::Fence)),
    ] {
        let mut entry = Entry::new(before, true);
        entry.begin(body.len());
        for byte in body.as_bytes().iter().chain(CLOSE) {
            assert_eq!(entry.feedback(), Some(Feedback::Paste));
            frame(&mut entry, std::slice::from_ref(byte));
        }
        assert_eq!(entry.feedback(), after.map(Feedback::Capturing));
    }
}

#[test]
fn split_paste_from_a_partial_typed_opener_keeps_only_ordinary_text_and_one_slot() {
    let bytes = "ret```\nβ🦀\r\n```!\x1b[201~".as_bytes();
    for i in 0..bytes.len() {
        for j in i..bytes.len() {
            let mut entry = Entry::new("draft s", true);
            key(&mut entry, b"e");
            key(&mut entry, b"c");
            entry.begin(bytes.len());
            for chunk in [&bytes[..i], &bytes[i..j]] {
                frame(&mut entry, chunk);
                assert_eq!(entry.state(), State::Pasting);
            }
            frame(&mut entry, &bytes[j..]);
            assert_eq!(entry.state(), State::Editing(Indicator::Ordinary));
            let edit = entry.finish("").unwrap();
            assert_eq!(edit.remove_before, 1);
            assert!(matches!(&edit.parts[..],
                [Part::Value(Syntax::Fence, held), Part::Text(suffix)]
                if held.as_bytes() == "\nβ🦀\r\n".as_bytes() && suffix == "!"));
        }
    }
}

#[test]
fn typeahead_goes_back_to_the_router_without_confirming_or_repeating_a_pasted_value() {
    let mut entry = Entry::new("", true);
    entry.begin(128);
    let mut raw = *b"/secret abc\x1b[201~\r";
    assert!(entry.pasted(&mut raw) == b"\r");
    assert!(raw[..raw.len() - 1].iter().all(|&byte| byte == 0));
    assert_eq!(entry.state(), State::Editing(Indicator::Secret));
    assert!(entry.backspace());
    key(&mut entry, "ß".as_bytes());
    assert_eq!(entry.enter().unwrap(), ReturnKey::SealField);
    assert!(matches!(&entry.finish("").unwrap().parts[..],
        [Part::Value(Syntax::Command, held)] if held.as_bytes() == "abß".as_bytes()));
    let mut entry = Entry::new("", true);
    entry.begin(128);
    frame(&mut entry, b"secret`demo`\x1b[201~");
    frame(&mut entry, b"more");
    assert_eq!(entry.state(), State::Blocked);
    assert!(entry.finish("").is_err());
}

#[test]
fn ordinary_typeahead_is_left_for_the_next_decoder_operation() {
    let mut entry = Entry::new("", true);
    entry.begin(3);
    let mut bytes = *b"abc\x1b[201~tail";
    assert!(entry.pasted(&mut bytes) == b"tail");
    assert!(bytes[..9].iter().all(|&x| x == 0));
    assert!(matches!(&entry.finish("").unwrap().parts[..], [Part::Text(t)] if t == "abc"));
}

#[test]
fn failures_quarantine_the_original_frame_and_typeahead() {
    for (sample, limit, available) in [
        (b"secret`a`secret``oops".as_slice(), 100, true),
        (b"secret`a`", 100, false),
        (b"secret`a`", 5, true),
        (b"secret`a\xff`", 100, true),
        (b"secret`a`\x1b[200~demo\x1b[201~", 100, true),
    ] {
        let mut entry = Entry::new("", available);
        entry.begin(limit);
        frame(&mut entry, sample);
        frame(&mut entry, b"\x1b[201~\rmore");
        assert_eq!(entry.state(), State::Blocked);
        key(&mut entry, b"X");
        assert!(entry.enter().is_err());
        assert!(entry.finish("").is_err());
    }
}

#[test]
fn interrupted_input_drains_paste_and_wipes_later_keys() {
    for cause in 0..4 {
        let mut entry = Entry::new("", true);
        entry.begin(128);
        frame(&mut entry, b"secret`a");
        match cause {
            0 => entry.cancel(),
            1 => assert!(entry.enter().is_err()),
            2 => assert!(entry.backspace()),
            _ => key(&mut entry, b"a"),
        }
        assert_eq!(entry.state(), State::Pasting);
        assert_eq!(entry.feedback(), Some(Feedback::Blocked));
        frame(&mut entry, CLOSE);
        assert_eq!(entry.state(), State::Blocked);
        assert!(entry.finish("").is_err());
    }
    for invalid in [b"".as_slice(), b"\n", b"ab", b"\xff"] {
        let mut entry = Entry::new("", true);
        key(&mut entry, invalid);
        assert_eq!(entry.state(), State::Blocked);
    }
}

#[tokio::test]
async fn paste_from_an_isolated_raw_terminal_is_wiped_before_editing() -> std::io::Result<()> {
    use crate::terminal::readiness::reader::{Reader, tests::pair};
    use rustix::io::write;
    use std::time::Duration;
    use tokio::time::timeout;

    let (primary, source) = pair()?;
    let mut reader = Reader::open(&source)?;
    // The decoder has recognized a paste opener immediately after a
    // partially typed introducer. Include UTF-8 and a split closing marker.
    let mut entry = Entry::new("hello sec", true);
    entry.begin(96);
    for chunk in [
        b"ret```\n\xf0\x9f".as_slice(),
        b"\xa6\x80\r\n``` done\x1b[20",
        b"1~",
    ] {
        assert!(write(&primary, chunk)? == chunk.len());
        let mut remaining = chunk.len();
        while remaining > 0 {
            let bytes = timeout(Duration::from_secs(2), reader.bytes())
                .await
                .unwrap()?;
            let n = bytes.len();
            assert!(n > 0 && n <= remaining);
            assert!(entry.pasted(bytes).is_empty());
            assert!(bytes.iter().all(|&byte| byte == 0));
            reader.consume(n)?;
            remaining -= n;
        }
    }
    assert!(!reader.fill()?);
    let edit = entry.finish("").unwrap();
    assert_eq!(edit.remove_before, 3);
    assert!(matches!(&edit.parts[..],
        [Part::Value(Syntax::Fence, v), Part::Text(t)]
        if v.as_bytes() == "\n🦀\r\n".as_bytes() && t == " done"));
    Ok(())
}
