use super::super::bencode::{MAX_DEPTH, MAX_INPUT_BYTES, parse};
use super::Rng;

#[test]
fn reads_canonical_values_in_place() {
    let input = b"d3:agei-42e4:listli1e3:twoe4:name5:quip!e";
    let root = parse(input).unwrap();
    assert!(root.is_dict());
    assert_eq!(root.get(b"age").and_then(|value| value.as_int()), Some(-42));
    assert_eq!(
        root.get(b"name").and_then(|value| value.as_str()),
        Some("quip!")
    );
    let items: Vec<_> = root.get(b"list").unwrap().list().unwrap().collect();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].as_int(), Some(1));
    assert_eq!(items[1].as_bytes(), Some(b"two".as_slice()));
    let keys: Vec<&[u8]> = root.dict().unwrap().map(|(key, _)| key).collect();
    assert_eq!(keys, [b"age".as_slice(), b"list", b"name"]);
    let name = root.get(b"name").unwrap();
    assert_eq!(&input[name.span()], b"5:quip!");
    assert_eq!(name.raw(), b"5:quip!");
    assert!(root.get(b"missing").is_none());
    assert!(root.get(b"age").unwrap().list().is_none());
}

#[test]
fn integers_must_be_canonical_and_fit_in_64_bits() {
    for valid in [
        "i0e",
        "i7e",
        "i-7e",
        "i9223372036854775807e",
        "i-9223372036854775808e",
    ] {
        assert!(parse(valid.as_bytes()).is_ok(), "{valid}");
    }
    assert_eq!(
        parse(b"i-9223372036854775808e").unwrap().as_int(),
        Some(i64::MIN)
    );
    for invalid in [
        "i01e",
        "i-0e",
        "i00e",
        "ie",
        "i-e",
        "i1",
        "i1.5e",
        "i+1e",
        "i9223372036854775808e",
        "i-9223372036854775809e",
    ] {
        assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
    }
}

#[test]
fn byte_strings_must_fit_in_the_input() {
    assert!(parse(b"0:").is_ok());
    for invalid in [
        "01:a",
        "5:abc",
        "4294967296:a",
        "99999999999999999999999:a",
        ":a",
        "3",
    ] {
        assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
    }
}

#[test]
fn dictionary_keys_must_be_strictly_increasing_byte_strings() {
    assert!(parse(b"d1:ai1e1:bi2ee").is_ok());
    for invalid in [
        "d1:bi1e1:ai2ee",
        "d1:ai1e1:ai2ee",
        "di1ei2ee",
        "d1:ae",
        "d1:ai1e",
    ] {
        assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
    }
    // A shorter key sorts before a longer key it prefixes.
    assert!(parse(b"d1:ai1e2:aai2ee").is_ok());
    assert!(parse(b"d2:aai1e1:ai2ee").is_err());
}

#[test]
fn trailing_bytes_and_unknown_types_are_refused() {
    for invalid in ["i1ei2e", "le ", "x", "", "l", "d"] {
        assert!(parse(invalid.as_bytes()).is_err(), "{invalid:?}");
    }
}

#[test]
fn nesting_stops_at_depth_sixteen() {
    let nested = |depth: usize| format!("{}{}", "l".repeat(depth), "e".repeat(depth));
    assert!(parse(nested(MAX_DEPTH).as_bytes()).is_ok());
    let error = parse(nested(MAX_DEPTH + 1).as_bytes()).unwrap_err();
    assert_eq!(error.reason, "nesting is deeper than 16");
    let dicts = format!(
        "{}i1e{}",
        "d1:a".repeat(MAX_DEPTH + 1),
        "e".repeat(MAX_DEPTH + 1)
    );
    assert!(parse(dicts.as_bytes()).is_err());
}

#[test]
fn documents_over_the_cap_are_refused_before_reading() {
    let mut big = format!("{}:", MAX_INPUT_BYTES - 8).into_bytes();
    big.resize(MAX_INPUT_BYTES + 1, b'x');
    assert_eq!(
        parse(&big).unwrap_err().reason,
        "document exceeds 4,000,000 bytes"
    );
}

#[test]
fn random_input_never_panics() {
    let mut rng = Rng::new(1);
    let alphabet = b"ilde0123456789:-x";
    for _ in 0..20_000 {
        let length = rng.below(64);
        let input: Vec<u8> = (0..length)
            .map(|_| alphabet[rng.below(alphabet.len())])
            .collect();
        if let Ok(value) = parse(&input) {
            // Every accessor works on whatever validated.
            let _ = (value.as_int(), value.as_bytes(), value.raw());
            for (_, entry) in value.dict().into_iter().flatten() {
                let _ = entry.list().map(Iterator::count);
            }
            for item in value.list().into_iter().flatten() {
                let _ = item.dict().map(Iterator::count);
            }
        }
    }
}
