use super::super::Transaction;
use super::*;
use std::time::Duration;

fn input(before: &str, added: &str, after: &str) -> Edit {
    let mut tx = Transaction::new(before, true);
    tx.feed(added).unwrap();
    tx.finish(after).unwrap()
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(120)
}

fn draft(text: &str) -> Draft {
    let mut editor = Editor::new();
    editor.set_text(text).unwrap();
    Draft::new(editor)
}

fn plain(text: &str) -> Edit {
    Edit {
        remove_before: 0,
        parts: vec![Part::Text(text.to_owned())],
    }
}

#[test]
fn decorations_follow_live_slots_only_and_never_change_the_labels() {
    let end = deadline();
    let mut d = draft("");
    d.apply(input("", "secret`first`secret```\nsecond\n```", ""), end)
        .unwrap();
    let labels = d.bindings.labels();
    let mut command = Transaction::new("", true);
    command.feed("/secret third").unwrap();
    command.enter().unwrap();
    d.editor.select(0, 0);
    d.apply(command.finish("").unwrap(), end).unwrap();
    let ordered = d.bindings.labels();
    assert_eq!(&ordered[1..], &labels);
    assert_eq!(d.editor.text(), ordered.concat());
    let marks = d.bindings.decorations(&d.editor);
    assert_eq!(
        marks.iter().map(|(_, kind)| *kind).collect::<Vec<_>>(),
        [Syntax::Command, Syntax::Inline, Syntax::Fence],
    );
    for ((range, _), label) in marks.iter().zip(&ordered) {
        assert_eq!(&d.editor.text()[range.clone()], label);
    }
    assert!(d.bindings.decorations(&d.editor.clone()).is_empty());
    d.editor.select(0, ordered[0].len());
    assert_eq!(d.bindings.decorations(&d.editor), marks);
    d.apply(plain(&ordered[0]), end).unwrap();
    assert_eq!(d.editor.text(), ordered.concat());
    assert_eq!(d.bindings.decorations(&d.editor), marks[1..]);
    d.expire(end);
    assert!(d.bindings.decorations(&d.editor).is_empty());
    assert_eq!(d.editor.text(), ordered.concat());
}

#[test]
fn transfer_uses_display_order_and_preserves_the_other_bindings_and_deadlines() {
    let early = deadline();
    let later = early + Duration::from_secs(60);
    let mut d = draft("");
    d.apply(input("", "secret`last` tail", ""), later).unwrap();
    d.editor.select(0, 0);
    d.apply(
        input("", "🌿 secret```\nfirst\nline\n``` and secret`middle` ", ""),
        early,
    )
    .unwrap();
    let end = d.editor.text().len();
    d.editor.select(end, end);
    let choices = d.bindings.choices(&d.editor);
    let [first, middle, last] = choices.as_slice() else {
        panic!("expected three choices")
    };
    assert!(choices == d.bindings.choices(&d.editor));
    assert_eq!(
        d.bindings.labels(),
        [first.label(), middle.label(), last.label()]
    );
    let mut destination = Slots::new();
    let moved = d
        .bindings
        .transfer(&mut d.editor, middle, &mut destination)
        .unwrap();
    assert!(destination.matches(&moved));
    assert_eq!(destination.next_expiry(), Some(early));
    assert_eq!(
        d.editor.text(),
        format!("🌿 {} and  {} tail", first.label(), last.label())
    );
    assert_eq!(d.editor.cursor(), end - middle.label().len());
    assert!(d.editor.selection().is_none());
    for old in &choices {
        assert!(
            d.bindings
                .transfer(&mut d.editor, old, &mut destination)
                .is_err()
        );
    }
    let remaining = d.bindings.choices(&d.editor);
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].label(), first.label());
    assert_eq!(remaining[1].label(), last.label());
    let marks = d.bindings.decorations(&d.editor);
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[0].1, Syntax::Fence);
    assert_eq!(marks[1].1, Syntax::Inline);
    let (mut slots, keys) = d.bindings.submit(&d.editor).unwrap();
    assert_eq!(keys.len(), 2);
    slots.expire(early);
    assert!(!slots.matches(&keys[0]) && slots.matches(&keys[1]));
    assert_eq!(slots.next_expiry(), Some(later));
    destination.expire(early);
    assert!(!destination.matches(&moved));
}

#[test]
fn a_candidate_requires_the_same_editor_field_and_caret() {
    let mut d = draft("");
    d.apply(input("", "secret`first` secret`last` tail", ""), deadline())
        .unwrap();
    let choice = d.bindings.choices(&d.editor)[0].clone();
    let mut target = Slots::new();
    let mut copy = d.editor.clone();
    assert!(d.bindings.choices(&copy).is_empty());
    assert!(
        d.bindings
            .transfer(&mut copy, &choice, &mut target)
            .is_err()
    );
    let mut plain_copy = draft(d.editor.text());
    assert!(plain_copy.bindings.choices(&plain_copy.editor).is_empty());
    assert!(
        plain_copy
            .bindings
            .transfer(&mut plain_copy.editor, &choice, &mut target)
            .is_err()
    );
    let original = d.editor.cursor();
    d.editor.select(0, original);
    assert!(d.bindings.choices(&d.editor).is_empty());
    assert!(
        d.bindings
            .transfer(&mut d.editor, &choice, &mut target)
            .is_err()
    );
    d.editor.select(1, 1);
    assert!(d.bindings.choices(&d.editor).is_empty());
    d.editor.select(0, 0);
    assert!(
        d.bindings
            .transfer(&mut d.editor, &choice, &mut target)
            .is_err()
    );
    let current = d.bindings.choices(&d.editor)[1].clone();
    d.editor.queued = Some(crate::editor::QueuedText::Literal);
    assert!(d.bindings.choices(&d.editor).is_empty());
    assert!(
        d.bindings
            .transfer(&mut d.editor, &current, &mut target)
            .is_err()
    );
    assert!(target.next_expiry().is_none());
    d.editor.queued = None;
    d.bindings
        .transfer(&mut d.editor, &current, &mut target)
        .unwrap();
    assert_eq!(d.editor.cursor(), 0);
    assert_eq!(d.editor.text(), format!("{}  tail", choice.label()));
}

#[test]
fn a_candidate_does_not_survive_replacement_expiry_undo_or_copy() {
    for case in 0..5 {
        let mut d = draft("");
        let until = deadline();
        d.apply(input("", "secret`first`", ""), until).unwrap();
        d.apply(
            input("", " secret`second`", ""),
            until + Duration::from_secs(60),
        )
        .unwrap();
        let choice = d.bindings.choices(&d.editor)[1].clone();
        match case {
            0 => d.bindings.slots.expire(until),
            1 => d.expire(until),
            2 => {
                d.editor.insert("!").unwrap();
                d.editor.undo();
            }
            3 => {
                d.editor.select(choice.span.start, choice.span.end);
                d.apply(plain(choice.label()), until).unwrap();
                assert_eq!(d.bindings.choices(&d.editor).len(), 1);
            }
            _ => {
                d.editor.select(choice.span.start, choice.span.end);
                d.apply(input("", "secret`replacement`", ""), until)
                    .unwrap();
                assert_eq!(d.bindings.choices(&d.editor).len(), 2);
            }
        }
        if case < 3 {
            assert!(d.bindings.choices(&d.editor).is_empty());
        }
        let before = d.editor.text().to_owned();
        let mut target = Slots::new();
        assert!(
            d.bindings
                .transfer(&mut d.editor, &choice, &mut target)
                .is_err()
        );
        assert!(target.next_expiry().is_none());
        assert_eq!(d.editor.text(), before);
    }
}

#[test]
fn full_destination_cannot_consume_a_reference_or_authorize_a_copied_label() {
    let mut d = draft("");
    d.apply(input("", "secret`selected`", ""), deadline())
        .unwrap();
    let label = d.bindings.labels().pop().unwrap();
    d.apply(plain(&label), deadline()).unwrap();
    let choices = d.bindings.choices(&d.editor);
    assert_eq!(choices.len(), 1);
    let mut full = draft("");
    let values = "secret`other`".repeat(super::super::MAX_VALUES);
    full.apply(input("", &values, ""), deadline()).unwrap();
    let (mut target, keys) = full.bindings.submit(&full.editor).unwrap();
    assert!(
        d.bindings
            .transfer(&mut d.editor, &choices[0], &mut target)
            .is_err()
    );
    assert!(choices == d.bindings.choices(&d.editor));
    assert_eq!(d.editor.text(), label.repeat(2));
    assert!(target.revoke(&keys[0]));
    let key = d
        .bindings
        .transfer(&mut d.editor, &choices[0], &mut target)
        .unwrap();
    assert!(target.matches(&key));
    assert_eq!(d.editor.text(), label);
    assert!(d.bindings.choices(&d.editor).is_empty());
    assert!(
        d.bindings
            .transfer(&mut d.editor, &choices[0], &mut target)
            .is_err()
    );
    assert!(d.bindings.submit(&d.editor).is_err());
}

#[test]
fn unsafe_transfer_joins_leave_the_source_and_destination_unchanged() {
    for (before, after) in [("sec", "ret`"), ("/sec", "ret "), ("🇺", "🇸")] {
        let mut d = draft(before);
        d.apply(input(before, "secret`synthetic`", ""), deadline())
            .unwrap();
        d.apply(plain(after), deadline()).unwrap();
        let original = d.editor.text().to_owned();
        let choices = d.bindings.choices(&d.editor);
        let mut target = Slots::new();
        assert!(
            d.bindings
                .transfer(&mut d.editor, &choices[0], &mut target)
                .is_err()
        );
        assert!(target.next_expiry().is_none());
        assert!(d.bindings.choices(&d.editor) == choices);
        assert_eq!(d.editor.text(), original);
    }
}

#[test]
fn submit_preserves_earlier_slots_and_orders_only_the_remaining_draft_keys() {
    let early = deadline();
    let later = early + Duration::from_secs(120);
    let mut old = draft("");
    old.apply(input("", "secret`prior`", ""), later).unwrap();
    let (slots, prior) = old.bindings.single().unwrap();
    let mut bindings = Bindings::with_slots(slots);
    let mut editor = Editor::new();
    bindings
        .apply(&mut editor, input("", "secret`last`", ""), later)
        .unwrap();
    let last = editor.text().to_owned();
    editor.select(0, 0);
    bindings
        .apply(
            &mut editor,
            input("", "secret`first` secret`drop-A` secret`drop-B` ", ""),
            early,
        )
        .unwrap();
    let first = bindings.labels()[0].clone();
    let spans = bindings.spans();
    editor.select(spans[1].start, spans[3].start);
    assert!(bindings.erase_reference(&mut editor, true).unwrap());
    editor.select(0, 0);
    bindings.apply(&mut editor, plain("🌿 "), later).unwrap();
    assert_eq!(editor.text(), format!("🌿 {first} {last}"));
    assert_eq!(bindings.labels(), [first, last]);
    editor.left();
    let (mut slots, keys) = bindings.submit(&editor).unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().all(|key| slots.matches(key)));
    slots.expire(early);
    assert!(!slots.matches(&keys[0]));
    assert!(slots.matches(&keys[1]));
    assert!(slots.matches(&prior));
}

#[test]
fn exact_replacement_and_undo_cannot_submit_or_authorize_another_edit() {
    for case in 0..4 {
        let mut d = draft("");
        d.apply(input("", "secret`first` secret`last`", ""), deadline())
            .unwrap();
        let text = d.editor.text().to_owned();
        match case {
            0 => d.editor.set_text(&text).unwrap(),
            1 => {
                let a = d.bindings.spans()[0].clone();
                d.editor.select(a.start, a.end);
                d.editor.insert(&text[a]).unwrap();
            }
            2 => {
                d.editor.insert("!").unwrap();
                d.editor.undo();
            }
            _ => {
                d.editor.set_text(&text).unwrap();
                assert!(d.apply(plain("!"), deadline()).is_err());
            }
        }
        assert_eq!(d.editor.text(), text);
        assert!(d.bindings.submit(&d.editor).is_err());
    }
}

#[test]
fn submission_cannot_recover_keys_from_text_or_drop_a_missing_atom() {
    for case in 0..7 {
        let mut d = draft("");
        let early = deadline();
        d.apply(input("", "secret`first` ", ""), early).unwrap();
        d.apply(
            input("", "secret`last`", ""),
            early + Duration::from_secs(120),
        )
        .unwrap();
        match case {
            0 => d.bindings = Bindings::new(),
            1 => d.bindings.refs.swap(0, 1),
            2 => d.bindings.refs[0].span.start += 1,
            3 => {
                d.bindings.refs.remove(0);
            }
            4 => d.bindings.slots.expire(early),
            5 => d.expire(early),
            _ => assert!(d.bindings.slots.revoke(&d.bindings.refs[1].key)),
        }
        assert!(d.bindings.submit(&d.editor).is_err());
    }
}

#[test]
fn borrowed_editor_keeps_reference_order_through_plain_and_protected_edits() {
    let mut bindings = Bindings::new();
    let mut editor = Editor::new();
    bindings
        .apply(&mut editor, input("", "secret`faux-B`", ""), deadline())
        .unwrap();
    let second = editor.text().to_owned();
    editor.select(0, 0);
    bindings
        .apply(&mut editor, input("", "secret`faux-A`", ""), deadline())
        .unwrap();
    let a = bindings.spans()[0].clone();
    let first = editor.text()[a.clone()].to_owned();
    assert_ne!(first, second);
    assert_eq!(a.start, 0);
    assert_eq!(editor.cursor(), a.end);
    bindings
        .apply(&mut editor, plain("🌿\r\n"), deadline())
        .unwrap();
    editor.select(0, 0);
    bindings
        .apply(&mut editor, plain("begin "), deadline())
        .unwrap();
    let end = editor.text().len();
    editor.select(end, end);
    bindings
        .apply(&mut editor, plain(" tail"), deadline())
        .unwrap();
    assert_eq!(editor.text(), format!("begin {first}🌿\n{second} tail"));
    let spans = bindings.spans();
    assert_eq!(spans.len(), 2);
    assert_eq!(&editor.text()[spans[0].clone()], first);
    assert_eq!(&editor.text()[spans[1].clone()], second);
    editor.select(spans[0].end, spans[0].end);
    assert!(bindings.erase_reference(&mut editor, false).unwrap());
    assert_eq!(editor.text(), format!("begin {first}\n{second} tail"));
    assert_eq!(bindings.spans()[1].start, spans[1].start - "🌿".len());
    assert!(bindings.erase_reference(&mut editor, true).unwrap());
    assert_eq!(editor.text(), format!("begin \n{second} tail"));
    let remaining = bindings.spans();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0], 7..7 + second.len());
}

#[test]
fn arrows_jump_over_whole_labels_and_drag_preserves_the_moving_end() {
    let mut d = draft("");
    d.apply(
        input("", "a secret`faux-A` + secret`faux-B` z", ""),
        deadline(),
    )
    .unwrap();
    let spans = d.bindings.spans();
    let (a, b) = (&spans[0], &spans[1]);
    d.editor.select(a.start, a.start);
    d.editor.right();
    d.bindings.snap(&mut d.editor, a.start);
    assert_eq!(d.editor.cursor(), a.end);
    assert!(d.editor.selection().is_none());
    d.editor.left();
    d.bindings.snap(&mut d.editor, a.end);
    assert_eq!(d.editor.cursor(), a.start);
    for backwards in [false, true] {
        let (anchor, cursor) = if backwards {
            (b.end - 1, a.start + 1)
        } else {
            (a.start + 1, b.end - 1)
        };
        d.editor.select(anchor, cursor);
        assert!(d.erase_reference(backwards).is_err());
        d.bindings.snap(&mut d.editor, anchor);
        assert_eq!(d.editor.selection(), Some(a.start..b.end));
        assert_eq!(d.editor.cursor(), if backwards { a.start } else { b.end });
    }
    assert!(d.erase_reference(false).unwrap());
    assert_eq!(d.editor.text(), "a  z");
    assert!(!d.bindings.has_references());
    assert!(d.bindings.slots.next_expiry().is_none());
    d.editor.undo();
    assert!(!d.bindings.has_references());
    assert_eq!(d.editor.text().matches("{{SECRET_ID=").count(), 2);
}

#[test]
fn plain_replacement_retires_only_fully_selected_slots() {
    let mut d = draft("");
    d.apply(input("", "secret`faux-A` secret`faux-B`", ""), deadline())
        .unwrap();
    let spans = d.bindings.spans();
    let second = d.editor.text()[spans[1].clone()].to_owned();
    d.editor.select(0, spans[0].end + 1);
    d.apply(plain("public "), deadline()).unwrap();
    assert_eq!(d.editor.text(), format!("public {second}"));
    let remaining = d.bindings.spans();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0], 7..7 + second.len());
    d.editor.set_text("unrelated").unwrap();
    assert!(d.erase_reference(true).is_err());
    assert_eq!(d.editor.text(), "unrelated");
    assert!(!d.bindings.has_references());
    assert!(d.bindings.slots.next_expiry().is_none());
}

#[test]
fn public_edits_cannot_create_an_opener_at_a_join() {
    let mut d = draft("sec");
    d.apply(input("sec", "secret`faux-A`", ""), deadline())
        .unwrap();
    d.apply(plain("ret`"), deadline()).unwrap();
    let before = d.editor.text().to_owned();
    let span = d.bindings.spans()[0].clone();
    d.editor.select(span.start, span.end);
    assert!(d.erase_reference(true).is_err());
    assert!(d.apply(plain("ret`"), deadline()).is_err());
    assert_eq!(d.editor.text(), before);
    assert_eq!(d.editor.selection(), Some(span));
    assert!(d.bindings.slots.matches(&d.bindings.refs[0].key));
}

#[test]
fn inserts_multiple_references_over_a_selection_and_removes_each_as_one() {
    let mut d = draft("draft secOLD tail");
    d.editor.select(9, 12);
    let expiry = deadline();
    let edit = input(
        "draft sec",
        "ret`faux-A`\r\n🌿 secret```\nfaux-B\n```",
        " tail",
    );
    d.apply(edit, expiry).unwrap();
    assert_eq!(d.bindings.refs.len(), 2);
    let a = d.bindings.refs[0].span.clone();
    let b = d.bindings.refs[1].span.clone();
    assert!(d.editor().text().starts_with("draft {{SECRET_ID="));
    assert!(d.editor().text()[a.end..b.start] == "\n🌿 "[..]);
    assert!(d.editor().text()[b.end..] == " tail"[..]);
    assert!(d.editor().cursor() == b.end);
    assert!(!format!("{:?}", d.editor()).contains("faux-"));
    d.editor.select(a.start, a.start);
    assert!(d.erase_reference(false).unwrap());
    assert_eq!(d.bindings.refs.len(), 1);
    assert!(d.editor().text().starts_with("draft \n🌿 {{SECRET_ID="));
    let end = d.bindings.refs[0].span.end;
    d.editor.select(end, end);
    assert!(d.erase_reference(true).unwrap());
    assert!(d.editor.text() == "draft \n🌿  tail");
    assert!(d.bindings.slots.next_expiry().is_none() && d.bindings.refs.is_empty());

    for _ in 0..4 {
        d.editor.undo();
        assert!(!format!("{:?}", d.editor()).contains("faux-"));
        assert!(d.bindings.refs.is_empty() && d.bindings.slots.next_expiry().is_none());
    }
}

#[test]
fn stale_overlap_and_partial_replacement_leave_the_old_reference_untouched() {
    let mut d = draft("see");
    assert!(
        d.apply(input("sec", "ret`faux-A`", ""), deadline())
            .is_err()
    );
    assert!(d.bindings.slots.next_expiry().is_none() && d.editor().text() == "see");
    d.apply(input("see", " secret`faux-B`", ""), deadline())
        .unwrap();
    let reference = d.bindings.refs[0].span.clone();
    let prior = d.editor.text().to_owned();
    d.editor.select(reference.start + 2, reference.end);
    assert!(
        d.apply(input("", "secret`faux-C`", ""), deadline())
            .is_err()
    );
    assert!(d.bindings.slots.matches(&d.bindings.refs[0].key) && d.editor.text() == prior);
    d.editor.select(reference.start, reference.end);
    d.apply(input("", "secret`faux-D`", ""), deadline())
        .unwrap();
    assert!(d.bindings.refs.len() == 1 && d.editor.text() != prior);
    assert!(d.editor.text().starts_with("see {{SECRET_ID="));
    let copied = d.editor.text()[d.bindings.refs[0].span.clone()].to_owned();
    d.editor.select(0, 0);
    d.apply(input("", &copied, ""), deadline()).unwrap();
    assert_eq!(d.bindings.refs.len(), 1);
    assert_eq!(d.bindings.refs[0].span.start, copied.len() + 4);
    d.invalidate();
    assert!(d.bindings.slots.next_expiry().is_none());
}

#[test]
fn size_limit_and_grapheme_joins_are_atomic() {
    let mut d = draft(&"x".repeat(MAX_INPUT_BYTES - 10));
    let cursor = d.editor.cursor();
    assert!(d.apply(input("", "secret`demo`", ""), deadline()).is_err());
    assert!(d.editor.cursor() == cursor && d.editor.text().len() == cursor);
    assert!(d.bindings.refs.is_empty() && d.bindings.slots.next_expiry().is_none());
    let mut d = draft("");
    assert!(
        d.apply(input("", "secret`demo`\u{301}", ""), deadline())
            .is_err()
    );
    assert!(d.editor.is_empty() && d.bindings.slots.next_expiry().is_none());
    let until = deadline();
    d.apply(input("", "secret`demo`", ""), until).unwrap();
    let original = d.editor.text().to_owned();
    assert!(d.apply(input("", "\u{301}", ""), deadline()).is_err());
    assert!(d.editor.text() == original && d.bindings.refs.len() == 1);
    d.expire(until);
    assert!(d.bindings.refs.is_empty() && d.bindings.slots.next_expiry().is_none());
    assert!(!d.erase_reference(true).unwrap());
}
