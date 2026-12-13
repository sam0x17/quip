use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE},
};
use quip_test_support::{
    canary::{Canary, Hit, SecretScan},
    dirs::RuntimeDirs,
};
use std::{
    fs,
    os::unix::fs::symlink,
    panic::{AssertUnwindSafe, catch_unwind},
    process::Command,
};

fn refusal(check: impl FnOnce()) -> String {
    let payload = catch_unwind(AssertUnwindSafe(check)).expect_err("the check passed");
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
        })
        .unwrap_or_default()
}

fn variant(canary: &Canary, label: &str) -> Vec<u8> {
    canary
        .labeled_variants()
        .into_iter()
        .find(|(name, _)| *name == label)
        .unwrap_or_else(|| panic!("no {label} variant"))
        .1
}

fn unhex(text: &[u8]) -> Vec<u8> {
    text.chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn unpercent(text: &[u8], form: bool) -> Vec<u8> {
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < text.len() {
        match text[index] {
            b'%' => {
                decoded.extend(unhex(&text[index + 1..index + 3]));
                index += 3;
            }
            b'+' if form => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                assert!(
                    byte.is_ascii_alphanumeric() || b"-._~*".contains(&byte),
                    "{} left {:?} unencoded",
                    if form {
                        "form encoding"
                    } else {
                        "percent encoding"
                    },
                    byte as char
                );
                decoded.push(byte);
                index += 1;
            }
        }
    }
    decoded
}

/// Fills `length` bytes with a deterministic mix of text, zeros and binary,
/// like a SQLite write-ahead log.
fn wal_like(length: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    (0..length)
        .map(|index| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            match index % 4096 {
                0..=23 => 0,
                24..=99 => b"SQLite format 3\0"[index % 16],
                _ => state.to_le_bytes()[0],
            }
        })
        .collect()
}

#[test]
fn canaries_are_unique_and_named_by_tag() {
    let first = Canary::new("mcp bearer");
    let second = Canary::new("mcp bearer");
    assert_eq!(first.name, "QUIP_CANARY_MCP_BEARER");
    assert_ne!(first.value, second.value);
    let id = first.value.strip_prefix("QUIP_CANARY_").unwrap();
    assert_eq!(id.len(), 32);
    assert!(
        id.bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    assert_eq!(&id[12..13], "7", "a version 7 UUID");

    let special = Canary::with_suffix("sensitive", "+/= &\"\\é");
    assert!(special.value.ends_with("+/= &\"\\é"));
    assert_eq!(special.name, "QUIP_CANARY_SENSITIVE");
}

#[test]
fn every_variant_decodes_to_the_value() {
    let plain = Canary::new("plain");
    // Encodings that leave a plain value unchanged appear once. (Whether the
    // URL-safe base64 forms differ from the standard ones depends on the UUID.)
    let labels: Vec<&str> = plain
        .labeled_variants()
        .iter()
        .map(|(label, _)| *label)
        .filter(|label| !label.contains("base64"))
        .collect();
    assert_eq!(
        labels,
        [
            "raw",
            "hex, lower case",
            "hex, upper case",
            "environment entry"
        ]
    );

    let special = Canary::with_suffix("sensitive", "+/= &\"\\é");
    let value = special.value.as_bytes();
    let variants = special.labeled_variants();
    assert_eq!(
        variants
            .iter()
            .filter(|(label, _)| !label.contains("base64"))
            .count(),
        9,
        "{variants:?}"
    );
    for (label, bytes) in variants
        .iter()
        .filter(|(label, _)| !label.contains("base64"))
    {
        let decoded = match *label {
            "raw" => bytes.clone(),
            "JSON string" | "JSON string, escaped /" => {
                let text = format!("\"{}\"", std::str::from_utf8(bytes).unwrap());
                serde_json::from_str::<String>(&text).unwrap().into_bytes()
            }
            "percent-encoded, upper case" | "percent-encoded, lower case" => {
                unpercent(bytes, false)
            }
            "form-encoded" => unpercent(bytes, true),
            "hex, lower case" | "hex, upper case" => unhex(bytes),
            "environment entry" => {
                let entry = bytes.strip_suffix(b"\0").unwrap();
                let prefix = format!("{}=", special.name);
                entry.strip_prefix(prefix.as_bytes()).unwrap().to_vec()
            }
            other => panic!("untested variant {other}"),
        };
        assert_eq!(decoded, value, "{label}");
    }
    assert_eq!(variants.len(), special.variants().len());
    assert!(
        String::from_utf8(variant(&special, "JSON string, escaped /"))
            .unwrap()
            .contains(r"\/")
    );
    assert!(
        String::from_utf8(variant(&special, "percent-encoded, lower case"))
            .unwrap()
            .contains("%c3%a9")
    );
    assert!(
        String::from_utf8(variant(&special, "form-encoded"))
            .unwrap()
            .contains("%3D+%26")
    );
}

#[test]
fn base64_variants_match_the_value_at_every_alignment_of_a_larger_document() {
    for canary in [
        Canary::new("plain"),
        Canary::with_suffix("sensitive", "+/= &\"\\é?>~"),
    ] {
        let variants = canary.labeled_variants();
        let labels: Vec<&str> = variants.iter().map(|(label, _)| *label).collect();
        for (label, bytes) in variants
            .iter()
            .filter(|(label, _)| label.contains("base64"))
        {
            // Only the characters that share bits with neighbouring bytes are
            // left out, at most one byte's worth.
            assert!(
                6 * bytes.len() >= 8 * (canary.value.len() - 1),
                "{label}: {} characters",
                bytes.len()
            );
        }
        for prefix in 0..7 {
            for suffix in 0..3 {
                let mut document = b"{\"token\":\"".repeat(prefix)[..prefix].to_vec();
                document.extend(canary.value.as_bytes());
                document.extend(&b"\"}\n"[..suffix]);
                let standard = format!("base64, offset {}", prefix % 3);
                let url_safe = format!("URL-safe base64, offset {}", prefix % 3);
                // A URL-safe form identical to the standard one is listed once,
                // under the standard label.
                let url_safe = if labels.contains(&url_safe.as_str()) {
                    url_safe
                } else {
                    standard.clone()
                };
                for (encoded, expected) in [
                    (STANDARD.encode(&document), standard),
                    (URL_SAFE.encode(&document), url_safe),
                ] {
                    let hits = SecretScan::new()
                        .bytes("encoded", encoded.clone())
                        .hits(std::slice::from_ref(&canary));
                    let encodings: Vec<&str> = hits.iter().map(|hit| hit.encoding).collect();
                    assert_eq!(
                        encodings,
                        [expected.as_str()],
                        "prefix {prefix}, suffix {suffix}: {encoded}"
                    );
                }
            }
        }
    }
}

#[test]
fn scans_find_planted_variants_in_nested_directories_and_report_locations() {
    let dirs = RuntimeDirs::new("canary-tree");
    let secret = Canary::with_suffix("api key", "/x y");
    let other = Canary::new("other");
    let state = &dirs.state;
    let deep = state.join("sessions/2026/blobs");
    fs::create_dir_all(&deep).unwrap();
    fs::write(state.join("clean.log"), "nothing to see\n").unwrap();

    let json = variant(&secret, "JSON string, escaped /");
    let mut record = br#"{"note":""#.to_vec();
    record.extend(&json);
    record.extend(br#""}"#);
    fs::write(deep.join("record.json"), &record).unwrap();

    let mut dump = b"PATH=/usr/bin\0".to_vec();
    dump.extend(variant(&secret, "environment entry"));
    fs::write(state.join("sessions/env.dump"), &dump).unwrap();

    // Links and FIFOs are not followed or opened.
    let outside = dirs.cwd.join("outside.txt");
    fs::write(&outside, &secret.value).unwrap();
    symlink(&outside, state.join("link-to-outside")).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(state.join("pipe"))
            .status()
            .unwrap()
            .success()
    );

    let hits = SecretScan::new()
        .dir(state)
        .hits(&[secret.clone(), other.clone()]);
    let env_dump = state.join("sessions/env.dump").display().to_string();
    let expected = vec![
        Hit {
            canary: secret.name.clone(),
            encoding: "JSON string, escaped /",
            source: deep.join("record.json").display().to_string(),
            offset: 9,
        },
        Hit {
            canary: secret.name.clone(),
            encoding: "environment entry",
            source: env_dump.clone(),
            offset: 14,
        },
        Hit {
            canary: secret.name.clone(),
            encoding: "raw",
            source: env_dump,
            offset: 14 + secret.name.len() as u64 + 1,
        },
    ];
    assert_eq!(hits, expected);

    let message = refusal(|| {
        SecretScan::new()
            .dir(state)
            .assert_absent(std::slice::from_ref(&secret))
    });
    assert!(message.contains("3 canary occurrence(s)"), "{message}");
    assert!(message.contains("record.json at byte 9"), "{message}");
    SecretScan::new()
        .dir(state)
        .assert_absent(std::slice::from_ref(&other));
    SecretScan::new().dir(state).assert_present(
        std::slice::from_ref(&secret),
        &state.join("sessions").display().to_string(),
    );
    let message = refusal(|| {
        SecretScan::new().dir(state).assert_present(
            &[secret.clone(), other.clone()],
            &state.display().to_string(),
        );
    });
    assert!(
        message.contains("[\"QUIP_CANARY_OTHER\"] not found"),
        "{message}"
    );
}

#[test]
fn scans_find_needles_split_across_chunks_of_binary_files() {
    let dirs = RuntimeDirs::new("canary-chunks");
    let canary = Canary::new("wal");
    let hex = variant(&canary, "hex, upper case");
    let mut wal = wal_like(200_000);
    let offsets = [65_536 - 7, 131_072 - hex.len() + 1, 199_000];
    wal[offsets[0]..offsets[0] + canary.value.len()].copy_from_slice(canary.value.as_bytes());
    wal[offsets[1]..offsets[1] + hex.len()].copy_from_slice(&hex);
    wal[offsets[2]..offsets[2] + canary.value.len()].copy_from_slice(canary.value.as_bytes());
    let path = dirs.state.join("journal.sqlite-wal");
    fs::write(&path, &wal).unwrap();

    for scan in [
        SecretScan::new().file(&path),
        SecretScan::new().bytes("wal bytes", wal.clone()),
    ] {
        let hits = scan.hits(std::slice::from_ref(&canary));
        let found: Vec<(u64, &str)> = hits.iter().map(|hit| (hit.offset, hit.encoding)).collect();
        assert_eq!(
            found,
            [
                (offsets[0] as u64, "raw"),
                (offsets[1] as u64, "hex, upper case"),
                (offsets[2] as u64, "raw"),
            ]
        );
    }
    SecretScan::new()
        .bytes("wal bytes", wal)
        .assert_present(&[canary], "wal bytes");
}

#[test]
fn exclusions_and_missing_sources() {
    let dirs = RuntimeDirs::new("canary-exclude");
    let canary = Canary::new("stored");
    let store = dirs.state.join("environment");
    fs::create_dir(&store).unwrap();
    fs::write(store.join("snapshot.bin"), &canary.value).unwrap();
    fs::write(dirs.state.join("journal.sqlite"), "clean").unwrap();

    SecretScan::new()
        .dir(&dirs.state)
        .exclude(&store)
        .bytes("daemon stderr", "started\n")
        .assert_absent(std::slice::from_ref(&canary));
    SecretScan::new()
        .dir(&store)
        .assert_present(std::slice::from_ref(&canary), &store.display().to_string());

    let missing = dirs.state.join("missing");
    for scan in [
        SecretScan::new().dir(&missing),
        SecretScan::new().file(&missing),
    ] {
        let message = refusal(|| scan.assert_absent(std::slice::from_ref(&canary)));
        assert!(message.contains("missing"), "{message}");
    }
    let message = refusal(|| {
        SecretScan::new()
            .dir(dirs.state.join("journal.sqlite"))
            .assert_absent(std::slice::from_ref(&canary));
    });
    assert!(message.contains("is not a directory"), "{message}");
}

#[test]
fn absence_is_not_claimed_for_sqlite_files_that_can_split_a_value() {
    let dirs = RuntimeDirs::new("canary-sqlite");
    let state = &dirs.state;
    let canary = Canary::new("journal");
    let value = canary.value.as_bytes();
    // A long value continues on an overflow page whose first four bytes
    // point to the next one, so the stored canary is not one run of bytes.
    let mut database = b"SQLite format 3\0".to_vec();
    database.resize(4096, 0);
    database.extend(&value[..20]);
    database.resize(8192, 0);
    database.extend([0, 0, 0, 4]);
    database.extend(&value[20..]);
    let journal = state.join("journal.sqlite3");
    fs::write(&journal, &database).unwrap();
    let mut wal = vec![0x37, 0x7f, 0x06, 0x82];
    wal.resize(32 + 24 + 4096, 0);
    fs::write(state.join("journal.sqlite3-wal"), &wal).unwrap();
    // SQLite writes a rollback journal's header only when it syncs it.
    fs::write(state.join("journal.sqlite3-journal"), [0; 512]).unwrap();
    // An empty log holds nothing, and other files are scanned as before.
    fs::write(state.join("other.sqlite3-wal"), "").unwrap();
    fs::write(state.join("notes.txt"), "clean\n").unwrap();

    let scan = SecretScan::new().dir(state);
    assert_eq!(scan.hits(std::slice::from_ref(&canary)), []);
    let message = refusal(|| scan.assert_absent(std::slice::from_ref(&canary)));
    assert!(message.contains("3 SQLite file(s)"), "{message}");
    for listed in [
        "journal.sqlite3 (SQLite database)",
        "journal.sqlite3-wal (SQLite write-ahead log)",
        "journal.sqlite3-journal (SQLite rollback journal)",
    ] {
        assert!(message.contains(listed), "{listed}: {message}");
    }
    assert!(!message.contains("other.sqlite3-wal"), "{message}");
    assert!(!message.contains("notes.txt"), "{message}");

    // Files and captured bytes are recognized by their headers, whatever
    // their names.
    let mut checksummed_wal = vec![0x37, 0x7f, 0x06, 0x83];
    checksummed_wal.resize(32, 0);
    let mut hot_journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    hot_journal.resize(512, 0);
    let copy = dirs.cwd.join("copy.bin");
    fs::write(&copy, &database).unwrap();
    for (scan, expected) in [
        (SecretScan::new().file(&copy), "copy.bin (SQLite database)"),
        (
            SecretScan::new().bytes("log", checksummed_wal),
            "log (SQLite write-ahead log)",
        ),
        (
            SecretScan::new().bytes("hot", hot_journal),
            "hot (SQLite rollback journal)",
        ),
    ] {
        let message = refusal(|| scan.assert_absent(std::slice::from_ref(&canary)));
        assert!(message.contains(expected), "{expected}: {message}");
    }

    // Excluding the SQLite files leaves a scan that can pass, and one that
    // finds the canary whole reports it as a leak first.
    let without_sqlite = || {
        SecretScan::new()
            .dir(state)
            .exclude(&journal)
            .exclude(state.join("journal.sqlite3-wal"))
            .exclude(state.join("journal.sqlite3-journal"))
    };
    without_sqlite().assert_absent(std::slice::from_ref(&canary));
    database.extend(value);
    fs::write(&journal, &database).unwrap();
    let message = refusal(|| scan.assert_absent(std::slice::from_ref(&canary)));
    assert!(message.contains("1 canary occurrence(s)"), "{message}");
    assert!(message.contains("journal.sqlite3 at byte"), "{message}");
}

#[test]
fn labels_and_exclusions_match_the_canonical_paths_that_scans_report() {
    let dirs = RuntimeDirs::new("canary-paths");
    let canary = Canary::new("paths");
    // A link to the state directory stands in for macOS's /tmp, which is a
    // link to /private/tmp.
    let link = dirs.cwd.join("state link");
    symlink(&dirs.state, &link).unwrap();
    let sessions = dirs.state.join("sessions");
    fs::create_dir(&sessions).unwrap();
    fs::write(sessions.join("leak.txt"), &canary.value).unwrap();

    let found = SecretScan::new()
        .dir(&link)
        .hits(std::slice::from_ref(&canary));
    assert_eq!(
        found
            .iter()
            .map(|hit| hit.source.as_str())
            .collect::<Vec<_>>(),
        [sessions.join("leak.txt").to_str().unwrap()]
    );
    // Labels may name the tree through the link, as a file or a directory.
    for label in [link.join("sessions"), link.join("sessions/leak.txt")] {
        SecretScan::new()
            .dir(&link)
            .assert_present(std::slice::from_ref(&canary), label.to_str().unwrap());
    }
    // A file source reports its canonical path too.
    let found = SecretScan::new()
        .file(link.join("sessions/leak.txt"))
        .hits(std::slice::from_ref(&canary));
    assert_eq!(found[0].source, sessions.join("leak.txt").to_str().unwrap());

    // An exclusion named through the link, for a directory that does not
    // exist yet, applies once a test creates it.
    let scan = SecretScan::new()
        .dir(&dirs.state)
        .exclude(link.join("sessions"))
        .exclude(link.join("later/blobs"));
    let later = dirs.state.join("later/blobs");
    fs::create_dir_all(&later).unwrap();
    fs::write(later.join("leak.txt"), &canary.value).unwrap();
    scan.assert_absent(std::slice::from_ref(&canary));
    let message = refusal(|| {
        SecretScan::new()
            .dir(&dirs.state)
            .exclude(link.join("sessions"))
            .assert_absent(std::slice::from_ref(&canary))
    });
    assert!(message.contains("later/blobs/leak.txt"), "{message}");
}
