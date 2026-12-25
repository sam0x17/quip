use super::*;

fn values(list: &[&str]) -> Active<&'static str> {
    let mut active = Active::default();
    for (key, value) in ["one", "two", "three", "four"].into_iter().zip(list) {
        active
            .insert(key, Zeroizing::new(value.as_bytes().to_vec()))
            .unwrap();
    }
    active
}

#[test]
fn active_values_cover_short_paths_multiline_and_independent_scopes() {
    let mut a = values(&["/a", "~#", "1", "💡\n!"]);
    let b = values(&["unrelated"]);
    let mut text = "/a:~# 1 💡\n!".to_owned();
    assert!(!b.scrub(&mut text));
    assert!(a.scrub(&mut text));
    assert_eq!(text, "<redacted>:<redacted> <redacted> <redacted>");
    assert!(!a.contains(&"unknown"));
    assert!(a.clear(&"one"));
    assert!(!a.clear(&"one"));
    assert_eq!(a.redact("/a:~#"), "/a:<redacted>");
    assert!(!a.scrub(&mut text));
}

#[test]
fn overlapping_values_and_every_byte_split_match_the_same_union() {
    for (values_to_hide, text, want) in [
        (&["abc", "abcd", "cdef"][..], "xabcdefg", "x<redacted>g"),
        (&["abc", "b"][..], "abz", "a<redacted>z"),
        (&["aba", "b"][..], "zabababax", "z<redacted>x"),
        (&["💡\n!", "!x"][..], "a💡\n!xyz", "a<redacted>yz"),
        (&["aa", "aaa"][..], "aaaaaaa", "<redacted>"),
        (&["abc", "cd"][..], "zzabcabc", "zz<redacted><redacted>"),
        (&["~prefix", "~suffix"][..], "~pre", "~pre"),
    ] {
        let a = values(values_to_hide);
        assert_eq!(a.redact(text), want);
        for first in 0..=text.len() {
            for second in first..=text.len() {
                let mut stream = a.stream();
                let mut out = Vec::new();
                for part in [
                    &text.as_bytes()[..first],
                    &text.as_bytes()[first..second],
                    &text.as_bytes()[second..],
                ] {
                    stream.push(part, &mut out);
                    assert!(want.as_bytes().starts_with(&out));
                }
                stream.finish(&mut out);
                assert_eq!(out, want.as_bytes());
            }
        }
    }
}

#[test]
fn active_secret_filter_agrees_with_one_shot_output_across_long_byte_streams() {
    let a = values(&["north💡", "💡\nsouth", "southbound"]);
    let text = "before north💡\nsouthbound after\n".repeat(512);
    let want = a.redact(&text);
    assert_eq!(want, "before <redacted> after\n".repeat(512));
    let mut stream = a.stream();
    let mut out = Vec::new();
    for part in text.as_bytes().chunks(1) {
        let before = out.len();
        stream.push(part, &mut out);
        assert_eq!(want.as_bytes().get(before..out.len()), Some(&out[before..]));
    }
    stream.finish(&mut out);
    assert_eq!(out, want.as_bytes());
}

#[test]
fn an_interrupted_stream_never_releases_a_possible_suffix() {
    let a = values(&["embedded\nvalue"]);
    let mut out = Vec::new();
    {
        let mut stream = a.stream();
        stream.push(b"safe\nembedded\nva", &mut out);
    }
    assert_eq!(out, b"safe\n");
}

#[test]
fn input_is_one_pass_reusable_and_clear_is_immediate() {
    let mut a = values(&["two", "text\n' $()"]);
    let text = "one two one";
    let pieces = [(0..3, "one"), (4..7, "two"), (8..11, "one")];
    for _ in 0..2 {
        let mut bytes = Zeroizing::new(Vec::new());
        a.write_checked(text, &pieces, &mut *bytes).unwrap();
        assert_eq!(&*bytes, b"two text\n' $() two");
    }
    assert!(a.clear(&"two"));
    let mut out = Vec::new();
    assert_eq!(a.write_checked(text, &pieces, &mut out), Err(Unavailable));
    assert!(out.is_empty());
    assert_eq!(a.redact("two"), "<redacted>");
}

#[test]
fn invalid_or_ambiguous_plans_publish_nothing() {
    let mut a = values(&["first"]);
    assert!(
        a.insert("one", Zeroizing::new(b"different".to_vec()))
            .is_err()
    );
    for invalid in [Vec::new(), vec![0xff], vec![b'x'; MAX_BYTES + 1]] {
        assert!(a.insert("two", Zeroizing::new(invalid)).is_err());
    }
    for plan in [
        vec![],
        vec![(0..3, "one"), (1..2, "one")],
        vec![(0..3, "one"), (4..8, "one")],
        vec![(0..3, "one"), (4..7, "absent")],
        vec![(4..4, "one")],
    ] {
        let mut out = Vec::new();
        assert_eq!(
            a.write_checked("one one", &plan, &mut out),
            Err(Unavailable)
        );
        assert!(out.is_empty());
    }
}

#[test]
fn retired_entries_scrub_in_flight_results_without_permitting_expansion() {
    let vault = Vault::default();
    let filter = vault.filter();
    vault.insert_bytes("root", b"parent-value").unwrap();
    vault.insert_bytes("work", b"child-value").unwrap();
    let before = filter.revision();
    assert!(vault.expand("work", &[(0..4, "work")]).is_ok());
    assert!(vault.retire(&"work"));
    assert_eq!(filter.revision(), before);
    assert_ne!(filter.redact("child-value"), "child-value");
    assert!(vault.expand("work", &[(0..4, "work")]).is_err());
    assert!(
        vault
            .expand("root work", &[(0..4, "root"), (5..9, "work")])
            .is_err()
    );
    assert!(vault.insert_bytes("work", b"other").is_err());
    assert!(vault.expand("root", &[(0..4, "root")]).is_ok());
    vault.clear_retired();
    assert_eq!(filter.revision(), Some((1, 1)));
    assert_eq!(filter.redact("child-value"), "child-value");
    assert_ne!(filter.redact("parent-value"), "parent-value");
    vault.clear_retired();
    assert_eq!(filter.revision(), Some((1, 1)));
    assert!(vault.clear(&"root"));
}

#[test]
fn retired_entries_respect_capacity_and_do_not_keep_a_dropped_owner_alive() {
    let vault = Vault::default();
    let filter = vault.filter();
    for i in 0..super::CAPACITY {
        let id = i.to_string();
        vault.insert_bytes(id.clone(), b"secret").unwrap();
        assert!(vault.retire(&id));
    }
    assert!(!vault.has_room());
    vault.clear_retired();
    assert!(vault.has_room());
    vault.insert_bytes("last".to_owned(), b"last").unwrap();
    assert!(vault.retire(&"last".to_owned()));
    drop(vault);
    assert!(filter.revision().is_none());
}
