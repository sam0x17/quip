use super::super::torrent::{
    MAX_ENTRIES, MAX_PIECES, MAX_TORRENT_BYTES, Torrent, TorrentError, TrackerAllowlist,
    select_trackers, tracker_url,
};
use super::{B, Entry, KIB, Rng, TorrentBuilder, content, dict, encode, s, sha1_hex};

fn reason(result: Result<Torrent, TorrentError>) -> String {
    match result {
        Ok(_) => panic!("torrent accepted"),
        Err(error) => error.to_string(),
    }
}

fn three_files() -> TorrentBuilder {
    TorrentBuilder::new(16 * KIB)
        .file("weights/a.bin", &content(1, 20_000))
        .file("weights/b.bin", &content(2, 16_384))
        .file("README.md", &content(3, 700))
}

/// A torrent with `info` built from `entries` and the builder's other fields.
fn with_info(builder: &TorrentBuilder, info: Vec<(&str, B)>) -> Result<Torrent, TorrentError> {
    Torrent::parse(&builder.with_info(dict(info)))
}

/// The builder's info entries with one field replaced.
fn replaced(builder: &TorrentBuilder, key: &str, value: B) -> Vec<(&'static str, B)> {
    let mut info = builder.info_entries(&builder.entries());
    let slot = info
        .iter_mut()
        .find(|(name, _)| *name == key)
        .expect("info field");
    slot.1 = value;
    info
}

#[test]
fn an_aligned_torrent_lists_files_pads_and_offsets() {
    let builder = three_files();
    let torrent = Torrent::parse(&builder.build()).unwrap();
    assert_eq!(torrent.infohash(), builder.infohash());
    assert_eq!(torrent.piece_length(), 16 * KIB);
    let files = torrent.files();
    let summary: Vec<(&str, u64, u64, bool)> = files
        .iter()
        .map(|file| (file.path.as_str(), file.offset, file.length, file.pad))
        .collect();
    assert_eq!(
        summary,
        [
            ("weights/a.bin", 0, 20_000, false),
            (".pad/12768", 20_000, 12_768, true),
            ("weights/b.bin", 32_768, 16_384, false),
            ("README.md", 49_152, 700, false),
        ]
    );
    assert_eq!(torrent.total_length(), 49_852);
    for (path, size) in [
        ("weights/a.bin", 20_000),
        ("weights/b.bin", 16_384),
        ("README.md", 700),
    ] {
        let index = torrent.find(path).unwrap();
        assert_eq!(torrent.check_selected(index, size), Ok(()), "{path}");
    }
    assert_eq!(torrent.find(".pad/12768"), None, "pads are never selected");
    assert_eq!(
        torrent.check_selected(torrent.find("README.md").unwrap(), 701),
        Err("torrent file length differs from the pinned size")
    );
    assert_eq!(
        torrent.trackers(),
        ["udp://tracker.pirateface.co:6969/announce"]
    );
}

#[test]
fn single_file_and_hybrid_torrents_parse() {
    let single = TorrentBuilder::new(16 * KIB).single("model.gguf", &content(4, 40_000));
    let torrent = Torrent::parse(&single.build()).unwrap();
    assert_eq!(torrent.files().len(), 1);
    assert_eq!(torrent.find("model.gguf"), Some(0));
    assert_eq!(torrent.check_selected(0, 40_000), Ok(()));

    // v2 keys are read by the bounded reader and otherwise ignored.
    let hybrid = three_files().hybrid();
    let torrent = Torrent::parse(&hybrid.build()).unwrap();
    assert_eq!(torrent.infohash(), hybrid.infohash());
    assert_eq!(torrent.files().len(), 4);
}

#[test]
fn files_sharing_a_piece_with_a_neighbour_are_not_selectable() {
    let builder = three_files().unaligned();
    let torrent = Torrent::parse(&builder.build()).unwrap();
    assert_eq!(
        torrent.check_selected(torrent.find("weights/a.bin").unwrap(), 20_000),
        Err("torrent file does not end on a piece boundary")
    );
    assert_eq!(
        torrent.check_selected(torrent.find("weights/b.bin").unwrap(), 16_384),
        Err("torrent file does not start on a piece boundary")
    );
    // The last file may end mid-piece.
    let last = TorrentBuilder::new(16 * KIB)
        .file("a.bin", &content(1, 16_384))
        .file("b.bin", &content(2, 100))
        .unaligned();
    let torrent = Torrent::parse(&last.build()).unwrap();
    assert_eq!(torrent.check_selected(1, 100), Ok(()));
}

#[test]
fn selected_files_must_be_plain_files() {
    let mut builder = three_files();
    builder.files[2].attr = Some("x".into());
    let torrent = Torrent::parse(&builder.build()).unwrap();
    assert_eq!(
        torrent.check_selected(torrent.find("README.md").unwrap(), 700),
        Err("torrent file has attributes or is a symlink")
    );
    // Unselected files' attributes do not matter.
    assert_eq!(torrent.check_selected(0, 20_000), Ok(()));

    let mut builder = three_files();
    builder.files[2].attr = Some("l".into());
    builder.files[2].symlink = true;
    let torrent = Torrent::parse(&builder.build()).unwrap();
    assert!(
        torrent
            .check_selected(torrent.find("README.md").unwrap(), 700)
            .is_err()
    );
}

#[test]
fn piece_length_must_be_a_power_of_two_from_16_kib_to_64_mib() {
    let builder = three_files();
    for valid in [16 * KIB, 64 * KIB * KIB] {
        let sized = TorrentBuilder::new(valid).single("one.bin", &content(1, 1000));
        assert!(Torrent::parse(&sized.build()).is_ok(), "{valid}");
    }
    for invalid in [0, 1, 16 * KIB - 1, 48 * KIB, 128 * KIB * KIB] {
        let info = replaced(&builder, "piece length", B::I(invalid as i64));
        assert_eq!(
            reason(with_info(&builder, info)),
            "piece length is not a power of two from 16 KiB to 64 MiB",
            "{invalid}"
        );
    }
    let info = replaced(&builder, "piece length", B::I(-16_384));
    assert!(with_info(&builder, info).is_err());
}

fn files_with_lengths(lengths: &[i64]) -> B {
    B::L(
        lengths
            .iter()
            .enumerate()
            .map(|(index, length)| {
                dict(vec![
                    ("length", B::I(*length)),
                    ("path", B::L(vec![s(&format!("f{index}"))])),
                ])
            })
            .collect(),
    )
}

#[test]
fn lengths_are_summed_with_overflow_checks_and_capped_at_4_tib() {
    let builder = three_files();
    let info = replaced(
        &builder,
        "files",
        files_with_lengths(&[i64::MAX, i64::MAX, i64::MAX]),
    );
    assert_eq!(
        reason(with_info(&builder, info)),
        "torrent is larger than 4 TiB"
    );
    let info = replaced(&builder, "files", files_with_lengths(&[4 << 40, 1]));
    assert_eq!(
        reason(with_info(&builder, info)),
        "torrent is larger than 4 TiB"
    );
    let info = replaced(&builder, "files", files_with_lengths(&[0, 0]));
    assert_eq!(reason(with_info(&builder, info)), "torrent holds no data");
    let info = replaced(&builder, "files", files_with_lengths(&[-1]));
    assert_eq!(
        reason(with_info(&builder, info)),
        "file length is missing or negative"
    );
    let info = replaced(&builder, "files", B::L(vec![]));
    assert_eq!(reason(with_info(&builder, info)), "torrent has no files");
}

#[test]
fn the_piece_count_and_hash_list_are_checked_without_relying_on_the_size_cap() {
    let builder = three_files();
    // 2^22 + 1 pieces of 16 KiB, with a short hash list: refused for the count.
    let total = (MAX_PIECES + 1) as i64 * 16_384;
    let info = replaced(&builder, "files", files_with_lengths(&[total]));
    assert_eq!(
        reason(with_info(&builder, info)),
        "torrent has more than 4,194,304 pieces"
    );
    let pieces = builder.pieces(&builder.entries());
    for wrong in [pieces.len() - 1, pieces.len() + 1] {
        let mut changed = pieces.clone();
        changed.resize(wrong, 0);
        let info = replaced(&builder, "pieces", B::S(changed));
        assert_eq!(
            reason(with_info(&builder, info)),
            "piece hashes do not match the piece count"
        );
    }
}

#[test]
fn entry_counts_stop_at_ten_thousand() {
    let builder = TorrentBuilder::new(16 * KIB);
    let entries = |count: usize| {
        B::L(
            (0..count)
                .map(|index| {
                    dict(vec![
                        ("length", B::I(1)),
                        ("path", B::L(vec![s(&format!("f{index}"))])),
                    ])
                })
                .collect(),
        )
    };
    let info = |count: usize| {
        vec![
            ("files", entries(count)),
            ("name", s("many")),
            ("piece length", B::I(16_384)),
            ("pieces", B::S(vec![0; 20])),
        ]
    };
    assert!(with_info(&builder, info(MAX_ENTRIES)).is_ok());
    assert_eq!(
        reason(with_info(&builder, info(MAX_ENTRIES + 1))),
        "torrent has more than 10,000 entries"
    );
}

fn with_paths(paths: Vec<B>) -> Result<Torrent, TorrentError> {
    let builder = TorrentBuilder::new(16 * KIB);
    let count = paths.len();
    let files = B::L(
        paths
            .into_iter()
            .map(|path| dict(vec![("length", B::I(10)), ("path", path)]))
            .collect(),
    );
    with_info(
        &builder,
        vec![
            ("files", files),
            ("name", s("paths")),
            ("piece length", B::I(16_384)),
            ("pieces", B::S(vec![0; 20 * (count * 10).div_ceil(16_384)])),
        ],
    )
}

#[test]
fn paths_are_bounded_and_never_escape() {
    let path = |parts: &[&str]| B::L(parts.iter().map(|part| s(part)).collect());
    assert!(with_paths(vec![path(&["a", "b.bin"])]).is_ok());
    for unsafe_path in [
        path(&[]),
        path(&[".."]),
        path(&["a", "."]),
        path(&[""]),
        path(&["a/b"]),
        path(&["a\\b"]),
        path(&["nul\0"]),
        B::L(vec![B::S(vec![0xff, 0xfe])]),
        B::L(vec![B::I(1)]),
        s("not-a-list"),
        path(&[&"x".repeat(256)]),
        path(&vec!["d"; 65]),
        path(&vec![&*"y".repeat(255); 17]),
    ] {
        assert!(
            with_paths(vec![unsafe_path.clone()]).is_err(),
            "{unsafe_path:?}"
        );
    }
    assert!(with_paths(vec![path(&vec!["d"; 64])]).is_ok());
    assert_eq!(
        reason(with_paths(vec![path(&["same"]), path(&["same"])])),
        "torrent repeats a file path"
    );
    // The torrent name is a component too.
    let builder = three_files();
    let info = replaced(&builder, "name", s(".."));
    assert_eq!(
        reason(with_info(&builder, info)),
        "torrent name is not a safe path component"
    );
}

#[test]
fn pad_entries_are_exactly_p_and_shorter_than_a_piece() {
    let pad = |attr: &str, length: i64| {
        dict(vec![
            ("attr", s(attr)),
            ("length", B::I(length)),
            ("path", B::L(vec![s(".pad"), s(&length.to_string())])),
        ])
    };
    let file = |name: &str, length: i64| {
        dict(vec![
            ("length", B::I(length)),
            ("path", B::L(vec![s(name)])),
        ])
    };
    let parse = |files: Vec<B>, total: usize| {
        let builder = TorrentBuilder::new(16 * KIB);
        with_info(
            &builder,
            vec![
                ("files", B::L(files)),
                ("name", s("pads")),
                ("piece length", B::I(16_384)),
                ("pieces", B::S(vec![0; 20 * total.div_ceil(16_384)])),
            ],
        )
    };
    assert!(parse(vec![file("a", 100), pad("p", 16_284), file("b", 1)], 16_385).is_ok());
    assert_eq!(
        reason(parse(
            vec![file("a", 100), pad("px", 16_284), file("b", 1)],
            16_385
        )),
        "pad entry has other attributes"
    );
    assert_eq!(
        reason(parse(
            vec![file("a", 100), pad("p", 16_384), file("b", 1)],
            32_869
        )),
        "pad entry is empty or not shorter than a piece"
    );
    assert_eq!(
        reason(parse(vec![file("a", 100), pad("p", 0), file("b", 1)], 101)),
        "pad entry is empty or not shorter than a piece"
    );
    // Pads may repeat a path; files may not.
    assert!(
        parse(
            vec![
                file("a", 100),
                pad("p", 16_284),
                file("b", 100),
                pad("p", 16_284),
                file("c", 1)
            ],
            32_769
        )
        .is_ok()
    );
}

#[test]
fn the_outer_structure_is_checked() {
    for invalid in [
        encode(&B::L(vec![])),
        encode(&dict(vec![("announce", s("x"))])),
        encode(&dict(vec![("info", B::L(vec![]))])),
    ] {
        assert!(Torrent::parse(&invalid).is_err());
    }
    let builder = three_files();
    let mut info = builder.info_entries(&builder.entries());
    info.push(("length", B::I(5)));
    assert_eq!(
        reason(with_info(&builder, info)),
        "torrent has both a length and a file list"
    );
    let info: Vec<_> = builder
        .info_entries(&builder.entries())
        .into_iter()
        .filter(|(key, _)| *key != "files")
        .collect();
    assert_eq!(
        reason(with_info(&builder, info)),
        "torrent has no v1 file list"
    );
    let oversized = vec![b'd'; MAX_TORRENT_BYTES + 1];
    assert_eq!(
        reason(Torrent::parse(&oversized)),
        "torrent exceeds 4,000,000 bytes"
    );
}

#[test]
fn duplicate_or_unsorted_keys_and_trailing_bytes_are_refused() {
    let builder = three_files();
    let built = builder.build();
    let mut trailing = built.clone();
    trailing.push(b'e');
    assert!(Torrent::parse(&trailing).is_err());
    let info = builder.info();
    let B::D(mut entries) = info else {
        unreachable!()
    };
    entries.swap(0, 1);
    assert!(Torrent::parse(&builder.with_info(B::D(entries.clone()))).is_err());
    entries.swap(0, 1);
    let first = entries[0].clone();
    entries.insert(1, first);
    assert!(Torrent::parse(&builder.with_info(B::D(entries))).is_err());
}

#[test]
fn random_mutations_never_panic() {
    let valid = [
        three_files().build(),
        three_files().hybrid().build(),
        TorrentBuilder::new(16 * KIB)
            .single("one.bin", &content(9, 5000))
            .build(),
    ];
    let mut rng = Rng::new(7);
    let mut accepted = 0;
    for round in 0..6_000 {
        let mut bytes = valid[round % valid.len()].clone();
        for _ in 0..=rng.below(4) {
            let at = rng.below(bytes.len());
            match rng.below(5) {
                0 => bytes[at] = rng.next() as u8,
                1 => bytes[at] = b"0123456789ilde:-"[rng.below(16)],
                2 => {
                    bytes.remove(at);
                }
                3 => bytes.insert(at, b"0123456789ilde:"[rng.below(15)]),
                _ => bytes.truncate(at),
            }
            if bytes.is_empty() {
                break;
            }
        }
        if let Ok(torrent) = Torrent::parse(&bytes) {
            accepted += 1;
            // Whatever parsed stays inside the limits.
            assert!(torrent.files().len() <= MAX_ENTRIES);
            assert!(torrent.total_length() > 0);
            for index in 0..torrent.files().len() {
                let _ = torrent.check_selected(index, torrent.files()[index].length);
            }
            let rebuilt = torrent.rebuild(&[]);
            assert_eq!(
                Torrent::parse(&rebuilt).unwrap().infohash(),
                torrent.infohash()
            );
        }
    }
    assert!(accepted > 0, "some mutations keep the torrent valid");
}

#[test]
fn rebuilding_keeps_the_info_bytes_and_drops_every_other_outer_key() {
    let builder = three_files().hybrid().trackers(&[
        "http://127.0.0.1:8080/announce",
        "udp://tracker.pirateface.co:6969/announce",
    ]);
    let torrent = Torrent::parse(&builder.build()).unwrap();
    let trackers = vec![
        "udp://tracker.pirateface.co:6969/announce".to_owned(),
        "https://tracker.pirateface.co/announce".to_owned(),
    ];
    let rebuilt = torrent.rebuild(&trackers);
    let reparsed = Torrent::parse(&rebuilt).unwrap();
    assert_eq!(reparsed.infohash(), builder.infohash());
    assert_eq!(reparsed.trackers(), trackers.as_slice());
    let root = super::super::bencode::parse(&rebuilt).unwrap();
    let keys: Vec<&[u8]> = root.dict().unwrap().map(|(key, _)| key).collect();
    assert_eq!(keys, [b"announce".as_slice(), b"announce-list", b"info"]);
    assert_eq!(
        sha1_hex(root.get(b"info").unwrap().raw()),
        builder.infohash()
    );

    let bare = torrent.rebuild(&[]);
    let root = super::super::bencode::parse(&bare).unwrap();
    let keys: Vec<&[u8]> = root.dict().unwrap().map(|(key, _)| key).collect();
    assert_eq!(keys, [b"info".as_slice()]);
}

#[test]
fn only_allowlisted_udp_and_https_trackers_survive() {
    let torrent = [
        "http://127.0.0.1:8080/announce",
        "udp://10.0.0.1:6969/announce",
        "https://192.168.1.1/announce",
        "https://[::1]/announce",
        "udp://2130706433:6969/announce",
        "udp://tracker.example.org:6969/announce",
        "http://tracker.pirateface.co:6969/announce",
        "udp://tracker.pirateface.co:6969/announce",
        "udp://TRACKER.pirateface.co:6969/announce",
        "https://user:pass@tracker.pirateface.co/announce",
        "wss://tracker.pirateface.co/announce",
    ]
    .map(str::to_owned);
    let site = [
        "udp://tracker.opentrackr.org:1337/announce",
        "https://tracker.pirateface.co/announce",
        "http://open.tracker.example/announce",
        "udp://localhost:6969/announce",
        "udp://printer.local:6969/announce",
        "udp://10.1.2.3:6969/announce",
    ]
    .map(str::to_owned);
    let mut allow = TrackerAllowlist::default();
    assert!(allow.allows("udp://tracker.pirateface.co:6969/announce"));
    assert!(!allow.allows("udp://tracker.opentrackr.org:1337/announce"));
    allow.extend_from_site(&site);
    assert!(allow.allows("udp://tracker.opentrackr.org:1337/announce"));
    assert!(!allow.allows("udp://localhost:6969/announce"));
    assert!(!allow.allows("udp://tracker.example.org:6969/announce"));
    let kept = select_trackers(&torrent, &site, &allow);
    assert_eq!(
        kept,
        [
            "udp://tracker.pirateface.co:6969/announce",
            "udp://tracker.opentrackr.org:1337/announce",
            "https://tracker.pirateface.co/announce",
        ]
    );
    let many: Vec<String> = (0..20)
        .map(|port| format!("udp://tracker.pirateface.co:{}/announce", 7000 + port))
        .collect();
    assert_eq!(select_trackers(&many, &[], &allow).len(), 8);
    for refused in [
        "udp://tracker.pirateface.co:0/announce",
        "udp://.pirateface.co/announce",
        "udp://-bad.pirateface.co/announce",
        "udp://tracker.pirateface.co:6969/announce#x",
        "udp://single/announce",
        "udp://tracker.home.arpa/announce",
        "not a url",
    ] {
        assert!(tracker_url(refused).is_none(), "{refused}");
    }
}

#[test]
fn the_builder_pads_files_in_the_reference_layout() {
    // `.pad/<length>` with `attr` p after each file but the last.
    let entries: Vec<Entry> = three_files().entries();
    let pads: Vec<_> = entries
        .iter()
        .filter(|entry| entry.attr.as_deref() == Some("p"))
        .map(|entry| entry.path.join("/"))
        .collect();
    assert_eq!(pads, [".pad/12768"]);
}

/// The manual layout check in `docs/development.md`: reads `.torrent` files
/// already saved in `QUIP_MIRROR_TORRENTS` (no network), checks that every
/// file can be fetched on its own, and reports which catalog pins each holds.
#[test]
#[ignore = "reads .torrent files fetched by hand"]
fn manual_torrent_layout_check() {
    use crate::catalog::{MODEL_CATALOG, linux_download_manifest, mac_download_manifest};

    let directory = std::env::var_os("QUIP_MIRROR_TORRENTS")
        .expect("set QUIP_MIRROR_TORRENTS to a directory of .torrent files");
    let mut pins = Vec::new();
    for entry in &MODEL_CATALOG {
        for manifest in [
            mac_download_manifest(entry).unwrap(),
            linux_download_manifest(entry).unwrap(),
        ] {
            pins.extend(
                manifest
                    .artifacts()
                    .iter()
                    .map(|artifact| (entry.id, artifact.path().to_owned(), artifact.size())),
            );
        }
    }
    let mut checked = 0;
    for file in std::fs::read_dir(&directory).unwrap() {
        let path = file.unwrap().path();
        if path
            .extension()
            .is_none_or(|extension| extension != "torrent")
        {
            continue;
        }
        let torrent = Torrent::parse(&std::fs::read(&path).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let files: Vec<usize> = (0..torrent.files().len())
            .filter(|index| !torrent.files()[*index].pad)
            .collect();
        for index in &files {
            let file = &torrent.files()[*index];
            torrent
                .check_selected(*index, file.length)
                .unwrap_or_else(|reason| panic!("{}: {}: {reason}", path.display(), file.path));
        }
        let matched: Vec<String> = pins
            .iter()
            .filter(|(_, pin, size)| {
                torrent
                    .find(pin)
                    .is_some_and(|index| torrent.check_selected(index, *size).is_ok())
            })
            .map(|(model, pin, _)| format!("{model}:{pin}"))
            .collect();
        println!(
            "{}: infohash {}, piece length {}, {} files, {} pads, every file aligned; {} catalog pins by path and size",
            path.display(),
            torrent.infohash(),
            torrent.piece_length(),
            files.len(),
            torrent.files().len() - files.len(),
            matched.len()
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "no .torrent files in {}",
        directory.to_string_lossy()
    );
}
