use super::*;

fn splits(text: &str, mut check: impl FnMut([&str; 3])) {
    let cuts: Vec<_> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    for (i, &a) in cuts.iter().enumerate() {
        for &b in &cuts[i..] {
            check([&text[..a], &text[a..b], &text[b..]]);
        }
    }
}

fn text(part: &Part, expected: &str) {
    assert!(matches!(part, Part::Text(s) if s == expected));
}

fn value(part: &Part, kind: Syntax, expected: &str) {
    assert!(matches!(part, Part::Value(k, v) if *k == kind && v.as_bytes() == expected.as_bytes()));
}

fn discarded(mut tx: Transaction) {
    assert_eq!(tx.indicator(), Indicator::Rejected);
    assert!(tx.edit.parts.is_empty() && tx.ordinary.is_empty() && tx.capture.is_none());
    assert!(tx.feed("extra").is_err());
    assert!(tx.enter().is_err());
    assert!(tx.finish("").is_err());
}

#[test]
fn surrounding_text_and_two_typed_slots_survive_all_splits() {
    let source = "🌱ssecret`éa` and secret```\r\nB`x``y\n```!";
    splits(source, |chunks| {
        let mut tx = Transaction::new("", true);
        for chunk in chunks {
            tx.feed(chunk).unwrap();
        }
        assert_eq!(tx.indicator(), Indicator::Ordinary);
        let edit = tx.finish("").unwrap();
        assert_eq!(edit.remove_before, 0);
        assert_eq!(edit.parts.len(), 5);
        text(&edit.parts[0], "🌱s");
        value(&edit.parts[1], Syntax::Inline, "éa");
        text(&edit.parts[2], " and ");
        value(&edit.parts[3], Syntax::Fence, "\r\nB`x``y\n");
        text(&edit.parts[4], "!");
    });
}

#[test]
fn a_command_needs_a_separate_confirmation() {
    splits("  /secret  x🦀 ", |chunks| {
        let mut tx = Transaction::new("", true);
        for chunk in chunks {
            tx.feed(chunk).unwrap();
        }
        assert_eq!(tx.indicator(), Indicator::Secret);
        tx.enter().unwrap();
        let edit = tx.finish("").unwrap();
        assert_eq!(edit.parts.len(), 2);
        text(&edit.parts[0], "  ");
        value(&edit.parts[1], Syntax::Command, " x🦀 ");
    });
    let mut tx = Transaction::new("draft\r\n  /sec", true);
    tx.feed("ret").unwrap();
    tx.enter().unwrap();
    assert_eq!(tx.indicator(), Indicator::Secret);
    tx.feed("α").unwrap();
    tx.enter().unwrap();
    let edit = tx.finish(" tail").unwrap();
    assert_eq!(edit.remove_before, 4);
    value(&edit.parts[0], Syntax::Command, "α");
}

#[test]
fn command_newlines_and_an_ambiguous_opener_never_dispatch() {
    for paste in [
        "/secret\n",
        " /secret\rx",
        "/secret canary\r\n",
        "/secret`a`",
        "x\r\n\t/secret x\n",
    ] {
        splits(paste, |chunks| {
            let mut tx = Transaction::new("", true);
            assert!(
                chunks
                    .into_iter()
                    .try_for_each(|chunk| tx.feed(chunk))
                    .is_err()
            );
            discarded(tx);
        });
    }
    let mut tx = Transaction::new("", true);
    tx.feed("/secret value").unwrap();
    assert!(tx.finish("").is_err());
    let mut tx = Transaction::new("", true);
    tx.feed("/secret value").unwrap();
    tx.enter().unwrap();
    assert!(tx.feed(" more").is_err());
    discarded(tx);
}

#[test]
fn each_partial_literal_overlapping_the_caret_removes_only_the_marker() {
    for len in 0..=MARKER.len() {
        let mut tx = Transaction::new(&format!("prefixβ{}", &MARKER[..len]), true);
        tx.feed(&MARKER[len..]).unwrap();
        assert_eq!(tx.indicator(), Indicator::Ordinary);
        tx.feed("`").unwrap();
        assert_eq!(tx.indicator(), Indicator::Secret);
        tx.feed("``").unwrap();
        tx.enter().unwrap();
        tx.feed("a```").unwrap();
        let edit = tx.finish(" suffix").unwrap();
        assert_eq!(edit.remove_before, len);
        assert_eq!(edit.parts.len(), 1);
        value(&edit.parts[0], Syntax::Fence, "\na");
    }
}

#[test]
fn newly_assembled_marker_in_existing_text_rejects_the_entire_edit() {
    for (before, inserted, after) in [
        ("se", "cr", "et`canary`"),
        ("secret", "", "`x`"),
        ("", "sec", "ret`x`"),
        (" /", "s", "ecret\tx"),
        ("/se", "", "cret value"),
        ("", "\n", "               /secret x"),
    ] {
        let mut tx = Transaction::new(before, true);
        tx.feed(inserted).unwrap();
        assert!(tx.finish(after).is_err());
    }
    for ordinary in [
        "secrets",
        "/secrets x",
        "secret recipe",
        "x sss",
        "秘密🦀",
        "x\r\n y",
    ] {
        let mut tx = Transaction::new("", false);
        tx.feed(ordinary).unwrap();
        let edit = tx.finish("!").unwrap();
        assert_eq!(edit.parts.len(), 1);
        text(&edit.parts[0], ordinary);
    }
}

#[test]
fn rejection_of_a_later_slot_discards_the_whole_edit() {
    for tail in [
        "secret`\n",
        "secret``oops",
        "secret``````",
        "\0",
        "sec\u{1b}ret",
    ] {
        let mut tx = Transaction::new("", true);
        tx.feed("start secret`a` ").unwrap();
        assert!(tx.feed(tail).is_err());
        discarded(tx);
    }
    for tail in ["secret`", "secret``", "secret```x``", "/secret x"] {
        let mut tx = Transaction::new("", true);
        tx.feed("start secret`a`\n").unwrap();
        tx.feed(tail).unwrap();
        assert!(tx.finish("").is_err());
    }
}

#[test]
fn disabled_input_and_cancelled_prefixes_cannot_leak_a_suffix() {
    for source in ["secret`value`", "secret```\nx\n```", "/secret x"] {
        let mut unavailable = Transaction::new("", false);
        assert!(unavailable.feed(source).is_err());
        discarded(unavailable);
        for cut in 0..=source.len() {
            let mut tx = Transaction::new("", true);
            tx.feed(&source[..cut]).unwrap();
            tx.cancel();
            assert!(tx.feed(&source[cut..]).is_err());
            discarded(tx);
        }
    }
}

#[test]
fn bounds_span_all_parts_and_chunks() {
    let mut tx = Transaction::new("", true);
    tx.feed(&"secret`a`".repeat(MAX_VALUES)).unwrap();
    assert_eq!(tx.edit.parts.len(), MAX_VALUES);
    assert!(tx.feed("secret`b`").is_err());
    discarded(tx);

    let mut tx = Transaction::new("", true);
    tx.feed("abc secret`x`").unwrap();
    tx.feed(&"x".repeat(MAX_TEXT_BYTES - 4)).unwrap();
    assert!(tx.feed("🦀").is_err());
    discarded(tx);
}

#[test]
fn pasted_command_in_a_restored_draft_never_becomes_ordinary_text() {
    for preceding in ["draft ", "draft", "x\n   ", "🦀"] {
        for len in 0..=COMMAND.len() {
            let before = format!("{preceding}{}", &COMMAND[..len]);
            splits(&format!("{} demo", &COMMAND[len..]), |chunks| {
                for available in [false, true] {
                    let mut tx = Transaction::new(&before, available);
                    let result = chunks.into_iter().try_for_each(|chunk| tx.feed(chunk));
                    if available {
                        result.unwrap();
                        assert_eq!(tx.indicator(), Indicator::Secret);
                        tx.enter().unwrap();
                        let edit = tx.finish("!").unwrap();
                        assert_eq!(edit.remove_before, len);
                        assert_eq!(edit.parts.len(), 1);
                        value(&edit.parts[0], Syntax::Command, "demo");
                    } else {
                        assert!(result.is_err());
                        discarded(tx);
                    }
                }
            });
        }
    }
}

#[test]
fn missing_closer_cannot_expose_a_second_value() {
    for input in [
        "secret`first and secret`demo`",
        "secret`first secret```demo```",
        "secret```first\nsecret```demo```",
    ] {
        splits(input, |chunks| {
            let mut tx = Transaction::new("", true);
            assert!(
                chunks
                    .into_iter()
                    .try_for_each(|chunk| tx.feed(chunk))
                    .is_err()
            );
            discarded(tx);
        });
    }
}

#[test]
fn enter_and_edit_actions_only_consume_protected_events() {
    let mut tx = Transaction::new("/secret", true);
    assert_eq!(tx.enter().unwrap(), ReturnKey::OpenField);
    tx.feed("xx").unwrap();
    assert!(tx.backspace());
    assert_eq!(tx.enter().unwrap(), ReturnKey::SealField);
    value(&tx.finish("").unwrap().parts[0], Syntax::Command, "x");

    let mut tx = Transaction::new("", true);
    assert!(!tx.backspace());
    tx.feed("secret```abc").unwrap();
    assert_eq!(tx.enter().unwrap(), ReturnKey::Newline);
    tx.feed("```").unwrap();
    assert_eq!(tx.enter().unwrap(), ReturnKey::Ordinary);
    value(&tx.finish("").unwrap().parts[0], Syntax::Fence, "abc\n");

    let mut tx = Transaction::new("", true);
    tx.feed("secret`a").unwrap();
    assert!(tx.enter().is_err());
    assert!(tx.backspace());
    discarded(tx);
}

#[test]
fn field_accepts_a_reserved_suffix_when_the_literal_would_be_ambiguous() {
    let mut tx = Transaction::new("", true);
    tx.feed("/secret demo-secret").unwrap();
    tx.enter().unwrap();
    value(
        &tx.finish("").unwrap().parts[0],
        Syntax::Command,
        "demo-secret",
    );
}
