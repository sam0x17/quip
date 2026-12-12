use super::*;
use std::{os::unix::fs::PermissionsExt, sync::mpsc, thread, time::Duration};
use tempfile::TempDir;

fn new_store() -> (TempDir, TrustStore) {
    let state = tempfile::tempdir().unwrap();
    let store = TrustStore::new(state.path());
    (state, store)
}

fn unknown(_: SessionId) -> ChatPresence {
    ChatPresence::Unknown
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A well-formed digest that differs by `seed`.
fn fake_digest(seed: usize) -> String {
    format!("sha256:{:064x}", seed)
}

/// An approved manifest of `count` MCP servers with summaries of
/// `summary_bytes` bytes.
fn manifest(count: usize, summary_bytes: usize) -> ApprovedManifest {
    ApprovedManifest {
        manifest_digest: fake_digest(count),
        entries: (0..count)
            .map(|index| {
                (
                    format!("mcp/server-{index:02}"),
                    ApprovedEntry {
                        entry_digest: fake_digest(index),
                        definition: fake_digest(index + 1),
                        executable: Some(fake_digest(index + 2)),
                        referenced: fake_digest(index + 3),
                        kind: ResourceKind::McpStdio,
                        summary: "s".repeat(summary_bytes),
                    },
                )
            })
            .collect(),
    }
}

fn record(trusted: bool, revision: u64, decided_by: DecidedBy) -> Record {
    Record {
        trusted,
        revision,
        decided_at_ms: 1,
        decided_by,
        approved: None,
    }
}

fn test_grant(root: &str, trusted: bool, revision: u64, last_used_ms: u64) -> Grant {
    Grant {
        root: root.into(),
        trusted,
        revision,
        decided_at_ms: 1,
        last_used_ms,
        approved: None,
    }
}

/// Writes `file` as `projects.json` without the store, privately.
fn plant(store: &TrustStore, file: &StoreFile) {
    plant_bytes(store, &serde_json::to_vec(file).unwrap());
}

fn plant_bytes(store: &TrustStore, bytes: &[u8]) {
    let path = store.path();
    let directory = path.parent().unwrap();
    fs::create_dir_all(directory).unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    // Replace rather than rewrite, so the status always changes.
    let temporary = directory.join("planted.tmp");
    fs::write(&temporary, bytes).unwrap();
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&temporary, &path).unwrap();
}

fn file_with(revision: u64) -> StoreFile {
    StoreFile {
        version: STORE_VERSION,
        revision,
        ..StoreFile::default()
    }
}

#[test]
fn decisions_round_trip_through_a_private_file() {
    let (state, store) = new_store();
    assert!(store.snapshot().file.records.is_empty());
    assert!(
        !state.path().join("trust").exists(),
        "reading creates nothing"
    );
    let session = SessionId::new();
    let revision = store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/work", true, DecidedBy::Tui, None);
            change.set_record(
                "/work/foo",
                true,
                DecidedBy::Parent("/work".into()),
                Some(manifest(2, 16)),
            );
            change.set_record(
                "/work/baz/qux",
                true,
                DecidedBy::Baseline("/work".into()),
                Some(manifest(1, 16)),
            );
            change.set_grant(session, "/work/bar", false, None);
            Ok(change.revision())
        })
        .unwrap();
    assert_eq!(mode(&state.path().join("trust")), 0o700);
    assert_eq!(mode(&store.path()), 0o600);
    assert!(state.path().join("trust/lock").exists());

    let fresh = TrustStore::new(state.path());
    let snapshot = fresh.snapshot();
    assert_eq!(snapshot.problem, None);
    let file = &snapshot.file;
    assert_eq!((file.version, file.revision), (1, revision));
    assert_eq!(file.records["/work"].decided_by, DecidedBy::Tui);
    assert_eq!(file.records["/work"].revision, revision);
    assert_eq!(file.sessions[&session].revision, revision);
    assert_eq!(
        file.records["/work/foo"]
            .approved
            .as_ref()
            .unwrap()
            .entries
            .len(),
        2
    );
    assert_eq!(file.sessions[&session].root, "/work/bar");
    assert!(!file.sessions[&session].trusted);
    assert_eq!(**file, *store.snapshot().file);

    // The JSON shape the design names.
    let json: serde_json::Value = serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["records"]["/work"]["decided_by"], "tui");
    assert_eq!(
        json["records"]["/work/foo"]["decided_by"],
        serde_json::json!({ "parent": "/work" })
    );
    assert_eq!(
        json["records"]["/work/baz/qux"]["decided_by"],
        serde_json::json!({ "baseline": "/work" })
    );
    let baseline = &file.records["/work/baz/qux"];
    assert!(baseline.is_baseline() && !baseline.is_explicit());
    assert_eq!(baseline.parent(), Some("/work"));
    assert!(!file.records["/work/foo"].is_baseline());
    let entry = &json["records"]["/work/foo"]["approved"]["entries"]["mcp/server-00"];
    assert_eq!(entry["kind"], "mcp_stdio");
    assert_eq!(entry["entry_digest"], fake_digest(0));
    assert_eq!(json["sessions"][session.to_string()]["root"], "/work/bar");
    assert!(
        json["sessions"][session.to_string()]
            .get("approved")
            .is_none()
    );
}

#[test]
fn every_write_takes_a_higher_revision_and_an_unchanged_one_writes_nothing() {
    let (_state, store) = new_store();
    let mut revisions = Vec::new();
    for index in 1..=3 {
        let earliest = now_us();
        let revision = store
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record(&format!("/p{index}"), true, DecidedBy::Cli, None);
                Ok(change.revision())
            })
            .unwrap();
        assert!(revision >= earliest, "at least the time of the write");
        assert!(revisions.last().is_none_or(|last| revision > *last));
        revisions.push(revision);
    }
    let before = fs::read(store.path()).unwrap();
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            assert!(change.remove_record("/missing").is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(fs::read(store.path()).unwrap(), before);
    assert_eq!(store.snapshot().file.revision, revisions[2]);
    // Each record keeps the revision of the write that set it.
    let file = store.snapshot().file.clone();
    assert_eq!(
        file.records
            .values()
            .map(|r| r.revision)
            .collect::<Vec<_>>(),
        revisions
    );

    // A file whose revision is ahead of the clock still rises by one.
    let ahead = u64::MAX - 1;
    plant(&store, &file_with(ahead));
    let revision = store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/q", true, DecidedBy::Cli, None);
            Ok(change.revision())
        })
        .unwrap();
    assert_eq!(revision, u64::MAX);
    assert_eq!(
        store
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record("/r", true, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap_err(),
        TrustError::Io("the store revision is exhausted".into())
    );
}

#[test]
fn a_write_after_the_file_was_moved_aside_or_restored_is_newer_than_every_earlier_revision() {
    let (state, store) = new_store();
    let write = |store: &TrustStore, path: &str| {
        store
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record(path, false, DecidedBy::Cli, None);
                Ok(change.revision())
            })
            .unwrap()
    };
    write(&store, "/a");
    let backup = fs::read(store.path()).unwrap();
    let mut latest = 0;
    for path in ["/b", "/c", "/d"] {
        latest = write(&store, path);
    }

    // Moved aside: this process and a fresh one both write past it.
    fs::rename(store.path(), state.path().join("projects.json.aside")).unwrap();
    let moved = write(&store, "/e");
    assert!(moved > latest);
    fs::rename(store.path(), state.path().join("projects.json.aside-2")).unwrap();
    let fresh = write(&TrustStore::new(state.path()), "/f");
    assert!(fresh > moved, "{fresh} > {moved}");

    // Replaced by an older copy, as a backup restore does.
    plant_bytes(&store, &backup);
    let restored = write(&TrustStore::new(state.path()), "/g");
    assert!(restored > fresh);
    plant_bytes(&store, &backup);
    assert!(write(&store, "/h") > restored);

    // A revision this process read ahead of the clock still bounds its
    // writes once the file is gone.
    let ahead = now_us() + 3_600_000_000;
    plant(&store, &file_with(ahead));
    assert_eq!(store.snapshot().file.revision, ahead);
    fs::remove_file(store.path()).unwrap();
    assert!(write(&store, "/i") > ahead);
}

#[test]
fn a_write_applies_on_top_of_another_writers_change() {
    let (state, first) = new_store();
    let second = TrustStore::new(state.path());
    first
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/a", true, DecidedBy::Tui, None);
            Ok(())
        })
        .unwrap();
    assert_eq!(second.snapshot().file.records.len(), 1);
    second
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/b", false, DecidedBy::Cli, None);
            Ok(())
        })
        .unwrap();
    // `first` cached the first revision but reads the file again under the
    // lock.
    let second_revision = second.snapshot().file.revision;
    let third_revision = first
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            assert_eq!(change.file().revision, second_revision);
            assert!(change.file().records.contains_key("/b"));
            change.set_record("/c", true, DecidedBy::Tui, None);
            Ok(change.revision())
        })
        .unwrap();
    let file = second.snapshot().file.clone();
    assert!(third_revision > second_revision);
    assert_eq!(file.revision, third_revision);
    assert_eq!(
        file.records.keys().map(String::as_str).collect::<Vec<_>>(),
        ["/a", "/b", "/c"]
    );
}

#[test]
fn a_write_waits_for_the_store_lock() {
    let (state, store) = new_store();
    store
        .update(&unknown, Eviction::UntrustedGrants, |_| Ok(()))
        .unwrap();
    let directory = Directory::create(&state.path().join("trust")).unwrap();
    let held = directory.lock(LOCK).unwrap();
    let (sender, receiver) = mpsc::channel();
    let path = state.path().to_path_buf();
    let writer = thread::spawn(move || {
        TrustStore::new(&path)
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record("/x", true, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap();
        sender.send(()).unwrap();
    });
    assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(!store.path().exists(), "nothing was written while locked");
    // Dropping the lock releases it.
    drop(held);
    receiver.recv_timeout(Duration::from_secs(10)).unwrap();
    writer.join().unwrap();
    assert!(store.snapshot().file.records.contains_key("/x"));
}

#[test]
fn an_invalid_store_is_reported_never_overwritten_and_refuses_writes() {
    let cases: [(&str, &[u8], &str); 4] = [
        ("malformed", b"{\"version\": 1, \"revision\": ", "not a valid trust store"),
        (
            "unknown version",
            b"{\"version\": 2, \"revision\": 0}",
            "unknown trust store version 2",
        ),
        (
            "unknown field",
            b"{\"version\": 1, \"revision\": 0, \"extra\": true}",
            "not a valid trust store",
        ),
        (
            "untrusted approval",
            br#"{"version": 1, "revision": 1, "records": {"/p": {"trusted": false, "revision": 1, "decided_at_ms": 0, "decided_by": "tui", "approved": {"manifest_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000", "entries": {}}}}}"#,
            "an untrusted decision approves resources",
        ),
    ];
    for (name, bytes, reason) in cases {
        let (_state, store) = new_store();
        plant_bytes(&store, bytes);
        let snapshot = store.snapshot();
        let problem = snapshot
            .problem
            .as_deref()
            .unwrap_or_else(|| panic!("{name}"));
        assert!(problem.contains(reason), "{name}: {problem}");
        assert!(
            problem.starts_with(&store.path().display().to_string()),
            "{name}"
        );
        assert!(snapshot.unreadable, "{name}: no good parse in this process");
        assert!(snapshot.file.records.is_empty());
        let error = store
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record("/x", true, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "trust store is invalid; move it aside: {}",
                store.path().display()
            ),
            "{name}"
        );
        assert_eq!(fs::read(store.path()).unwrap(), bytes, "{name}");
    }
}

#[test]
fn a_store_readable_by_others_is_refused() {
    let (_state, store) = new_store();
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/x", true, DecidedBy::Cli, None);
            Ok(())
        })
        .unwrap();
    let before = fs::read(store.path()).unwrap();
    fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
    let fresh = TrustStore::new(store.path().parent().unwrap().parent().unwrap());
    let snapshot = fresh.snapshot();
    assert!(snapshot.problem.as_deref().unwrap().contains("private"));
    assert!(snapshot.unreadable);
    assert!(matches!(
        fresh.update(&unknown, Eviction::UntrustedGrants, |_| Ok(())),
        Err(TrustError::StoreInvalid(_))
    ));
    assert_eq!(fs::read(store.path()).unwrap(), before);
    assert_eq!(mode(&store.path()), 0o644, "the mode is not repaired");
}

#[test]
fn a_trust_directory_or_lock_readable_by_others_is_refused_with_its_path() {
    for (name, relative, refused) in [("directory", "", 0o755), ("lock", "lock", 0o644)] {
        let (state, store) = new_store();
        store
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record("/x", true, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap();
        let before = fs::read(store.path()).unwrap();
        let directory = state.path().join("trust");
        let path = directory.join(relative);
        fs::set_permissions(&path, fs::Permissions::from_mode(refused)).unwrap();
        let fresh = TrustStore::new(state.path());
        let error = fresh
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record("/y", false, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error,
            TrustError::StoreInvalid(directory.display().to_string()),
            "{name}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "trust store is invalid; move it aside: {}",
                directory.display()
            ),
            "{name}"
        );
        assert_eq!(fs::read(store.path()).unwrap(), before, "{name}");
        assert_eq!(mode(&path), refused, "{name}: the mode is not repaired");
        if relative.is_empty() {
            let snapshot = fresh.snapshot();
            assert!(snapshot.problem.as_deref().unwrap().contains("private"));
            assert!(snapshot.unreadable);
        }
    }
}

#[test]
fn a_change_to_the_trust_directorys_mode_shows_at_the_next_read() {
    let (state, store) = new_store();
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/x", true, DecidedBy::Cli, None);
            Ok(())
        })
        .unwrap();
    assert_eq!(store.snapshot().problem, None);
    let directory = state.path().join("trust");
    let file = fs::metadata(store.path()).unwrap();

    // The file is unchanged, and the same reader, as a running daemon's, sees
    // the directory readable by others at once and keeps the decisions it
    // read.
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    let snapshot = store.snapshot();
    let problem = snapshot.problem.as_deref().unwrap();
    assert!(problem.contains("private"), "{problem}");
    assert!(!snapshot.unreadable);
    assert!(snapshot.file.records["/x"].trusted);
    let unchanged = fs::metadata(store.path()).unwrap();
    assert_eq!(
        (unchanged.ino(), unchanged.mtime(), unchanged.mtime_nsec()),
        (file.ino(), file.mtime(), file.mtime_nsec())
    );

    // Private again, the store is usable at the next read.
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let snapshot = store.snapshot();
    assert_eq!(snapshot.problem, None);
    assert!(snapshot.file.records["/x"].trusted);
}

#[test]
fn readers_keep_the_last_good_decisions_when_the_file_turns_invalid() {
    let (_state, store) = new_store();
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/x", false, DecidedBy::Tui, None);
            Ok(())
        })
        .unwrap();
    assert_eq!(store.snapshot().file.records.len(), 1);
    plant_bytes(&store, b"not json");
    let snapshot = store.snapshot();
    assert!(snapshot.problem.is_some());
    assert!(!snapshot.unreadable);
    assert!(
        !snapshot.file.records["/x"].trusted,
        "the untrusted record still applies"
    );
    // A good file again clears the problem.
    let mut file = file_with(5);
    file.records
        .insert("/y".into(), record(true, 5, DecidedBy::Cli));
    plant(&store, &file);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.problem, None);
    assert_eq!(*snapshot.file, file);
    // A missing file means no decisions.
    fs::remove_file(store.path()).unwrap();
    let snapshot = store.snapshot();
    assert_eq!(snapshot.problem, None);
    assert!(snapshot.file.records.is_empty());
}

#[test]
fn an_unchanged_file_is_parsed_once() {
    let (_state, store) = new_store();
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/x", true, DecidedBy::Tui, None);
            Ok(())
        })
        .unwrap();
    let first = store.snapshot();
    let second = store.snapshot();
    assert!(Arc::ptr_eq(&first, &second));
    let mut file = (*first.file).clone();
    file.revision += 1;
    file.records
        .insert("/z".into(), record(true, file.revision, DecidedBy::Cli));
    plant(&store, &file);
    let third = store.snapshot();
    assert!(!Arc::ptr_eq(&second, &third));
    assert!(third.file.records.contains_key("/z"));
}

#[test]
fn malformed_contents_are_named_without_quoting_the_file() {
    let good = |change: fn(&mut StoreFile)| {
        let mut file = file_with(4);
        file.records
            .insert("/p".into(), record(true, 2, DecidedBy::Tui));
        let mut derived = record(true, 3, DecidedBy::Parent("/p".into()));
        derived.approved = Some(manifest(1, 8));
        file.records.insert("/p/q".into(), derived);
        file.sessions
            .insert(SessionId::new(), test_grant("/p/q", true, 4, 1));
        change(&mut file);
        serde_json::to_vec(&file).unwrap()
    };
    assert_eq!(parse(&good(|_| {})).map(|_| ()), Ok(()));
    type Edit = fn(&mut StoreFile);
    let cases: [(Edit, &str); 10] = [
        (
            |file| {
                let record = file.records.remove("/p").unwrap();
                file.records.insert("/p/".into(), record);
            },
            "not a canonical absolute path",
        ),
        (
            |file| {
                let record = file.records.remove("/p").unwrap();
                file.records.insert("relative".into(), record);
            },
            "not a canonical absolute path",
        ),
        (
            |file| file.records.get_mut("/p").unwrap().revision = 9,
            "is newer than the store",
        ),
        (
            |file| {
                file.records.get_mut("/p/q").unwrap().decided_by =
                    DecidedBy::Parent("/other".into())
            },
            "follows a folder that is not above it",
        ),
        (
            |file| file.records.get_mut("/p/q").unwrap().approved = None,
            "follows a parent folder but approves nothing",
        ),
        (
            |file| file.records.get_mut("/p/q").unwrap().approved = Some(manifest(65, 1)),
            "approves more than 64 resources",
        ),
        (
            |file| {
                let approved = file
                    .records
                    .get_mut("/p/q")
                    .unwrap()
                    .approved
                    .as_mut()
                    .unwrap();
                approved
                    .entries
                    .get_mut("mcp/server-00")
                    .unwrap()
                    .entry_digest = "sha256:XYZ".into();
            },
            "a digest is malformed",
        ),
        (
            |file| {
                let approved = file
                    .records
                    .get_mut("/p/q")
                    .unwrap()
                    .approved
                    .as_mut()
                    .unwrap();
                approved.entries.get_mut("mcp/server-00").unwrap().kind = ResourceKind::Extension;
            },
            "invalid id",
        ),
        (
            |file| {
                let approved = file
                    .records
                    .get_mut("/p/q")
                    .unwrap()
                    .approved
                    .as_mut()
                    .unwrap();
                approved.entries.get_mut("mcp/server-00").unwrap().summary = "x".repeat(129);
            },
            "summary is too long",
        ),
        (
            |file| {
                let approved = file
                    .records
                    .get_mut("/p/q")
                    .unwrap()
                    .approved
                    .as_mut()
                    .unwrap();
                approved.entries.get_mut("mcp/server-00").unwrap().summary = "a\u{1b}b".into();
            },
            "not displayable",
        ),
    ];
    for (change, reason) in cases {
        let error = parse(&good(change)).unwrap_err();
        assert!(error.contains(reason), "{error} lacks {reason}");
    }
    // The largest valid entry, a summary of 128 quotes, fits 640 bytes.
    let mut quoted = manifest(1, 0);
    quoted.entries.get_mut("mcp/server-00").unwrap().summary = "\"".repeat(128);
    let size = serde_json::to_vec(&quoted.entries["mcp/server-00"])
        .unwrap()
        .len();
    assert!(size <= MAX_ENTRY_BYTES, "{size}");
    assert_eq!(check_approved(true, Some(&quoted)), Ok(()));
    // A parse error names a position, not content.
    let error = parse(br#"{"version": 1, "revision": "secret-value"}"#).unwrap_err();
    assert!(!error.contains("secret"), "{error}");
}

#[test]
fn a_change_that_readers_would_refuse_is_not_written() {
    let (_state, store) = new_store();
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/p", true, DecidedBy::Tui, None);
            Ok(())
        })
        .unwrap();
    let before = fs::read(store.path()).unwrap();
    for path in ["relative", "/p/../q", "/p/"] {
        let error = store
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record(path, true, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error,
            TrustError::Unsavable("a saved folder is not a canonical absolute path".into())
        );
    }
    let error = store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record(
                "/p/q",
                true,
                DecidedBy::Parent("/elsewhere".into()),
                Some(manifest(0, 0)),
            );
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(error, TrustError::Unsavable(_)), "{error}");
    assert_eq!(fs::read(store.path()).unwrap(), before);
}

#[test]
fn grants_of_missing_chats_and_moved_folders_are_collected() {
    let (_state, store) = new_store();
    let [live, archived, missing, moved, unknown_chat] = std::array::from_fn(|_| SessionId::new());
    let mut file = file_with(1);
    for id in [live, archived, missing, moved, unknown_chat] {
        file.sessions.insert(id, test_grant("/p", false, 1, 1));
    }
    plant(&store, &file);
    let chats = move |id: SessionId| {
        if id == live {
            ChatPresence::Present {
                archived: false,
                root: Some("/p".into()),
            }
        } else if id == archived {
            ChatPresence::Present {
                archived: true,
                root: None,
            }
        } else if id == missing {
            ChatPresence::Missing
        } else if id == moved {
            ChatPresence::Present {
                archived: false,
                root: Some("/elsewhere".into()),
            }
        } else {
            ChatPresence::Unknown
        }
    };
    assert_eq!(store.collect_garbage(&chats).unwrap(), 2);
    let file = store.snapshot().file.clone();
    assert!(file.revision > 1);
    assert_eq!(
        file.sessions.keys().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([live, archived, unknown_chat])
    );
    let before = fs::read(store.path()).unwrap();
    assert_eq!(store.collect_garbage(&chats).unwrap(), 0);
    assert_eq!(
        fs::read(store.path()).unwrap(),
        before,
        "nothing to collect writes nothing"
    );

    // Any write collects, but never the grant it sets.
    store
        .update(
            &|_| ChatPresence::Missing,
            Eviction::UntrustedGrants,
            |change| {
                change.set_grant(missing, "/p", true, None);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        store
            .snapshot()
            .file
            .sessions
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [missing]
    );
}

#[test]
fn a_full_store_evicts_the_oldest_grants_that_admit_nothing_and_never_trusted_ones() {
    let (_state, store) = new_store();
    let mut file = file_with(10);
    // `/held` was trusted before its chat's grant, `/late` after it.
    file.records
        .insert("/held".into(), record(true, 1, DecidedBy::Tui));
    file.records
        .insert("/late".into(), record(true, 9, DecidedBy::Tui));
    let mut archived = BTreeSet::new();
    let mut ids = Vec::new();
    for index in 0..MAX_GRANTS {
        let id = SessionId::new();
        ids.push(id);
        // The lower the index, the older. Grants 0 to 2 are trusted, 0 of an
        // archived chat. Grant 3 keeps `/held`'s trusted decision off in its
        // chat; grant 4 was made before `/late`'s decision, which replaced
        // it. The rest admit nothing in a folder without a decision.
        let (root, trusted) = match index {
            0..=2 => ("/p", true),
            3 => ("/held", false),
            4 => ("/late", false),
            _ => ("/p", false),
        };
        if index == 0 {
            archived.insert(id);
        }
        file.sessions
            .insert(id, test_grant(root, trusted, 5, 1 + index as u64));
    }
    plant(&store, &file);
    let presence = move |id: SessionId| ChatPresence::Present {
        archived: archived.contains(&id),
        root: None,
    };
    let add = |store: &TrustStore, trusted: bool| {
        store.update(&presence, Eviction::UntrustedGrants, |change| {
            change.set_grant(SessionId::new(), "/p", trusted, None);
            Ok(())
        })
    };
    // The oldest grant that admits nothing goes first, whatever the new
    // grant is: 4, whose folder's decision already replaced it, then 5 and
    // 6. The older trusted grants and grant 3 stay.
    for (victim, trusted) in [(4, false), (5, true), (6, false)] {
        add(&store, trusted).unwrap();
        let sessions = store.snapshot().file.sessions.clone();
        assert_eq!(sessions.len(), MAX_GRANTS);
        assert!(!sessions.contains_key(&ids[victim]), "{victim}");
        assert!(
            ids[..4].iter().all(|id| sessions.contains_key(id)),
            "{victim}"
        );
    }

    // A store full of trusted grants and grants that keep a trusted folder
    // off refuses another grant and is left as it is.
    let (_state, store) = new_store();
    let mut file = file_with(10);
    file.records
        .insert("/held".into(), record(true, 1, DecidedBy::Tui));
    for index in 0..MAX_GRANTS {
        let grant = if index % 2 == 0 {
            test_grant("/p", true, 5, index as u64)
        } else {
            test_grant("/held", false, 5, index as u64)
        };
        file.sessions.insert(SessionId::new(), grant);
    }
    plant(&store, &file);
    let before = fs::read(store.path()).unwrap();
    for trusted in [false, true] {
        assert_eq!(add(&store, trusted).unwrap_err(), TrustError::StoreFull);
    }
    assert_eq!(
        TrustError::StoreFull.to_string(),
        "trust store is full; remove decisions with quip trust revoke (see quip trust list)"
    );
    assert_eq!(fs::read(store.path()).unwrap(), before);
}

#[test]
fn a_full_store_under_always_refuses_a_grant_rather_than_evict_an_untrusted_one() {
    let (_state, store) = new_store();
    let mut file = file_with(MAX_DERIVED_RECORDS as u64 + 10);
    file.records
        .insert("/p".into(), record(true, 1, DecidedBy::Tui));
    for index in 0..MAX_DERIVED_RECORDS {
        let mut derived = record(true, 2 + index as u64, DecidedBy::Parent("/p".into()));
        derived.approved = Some(manifest(0, 0));
        file.records.insert(format!("/p/{index:04}"), derived);
    }
    // Untrusted grants in a folder with no decision, which admit nothing:
    // the lower the index, the older.
    let ids: Vec<SessionId> = (0..MAX_GRANTS).map(|_| SessionId::new()).collect();
    for (index, id) in ids.iter().enumerate() {
        file.sessions
            .insert(*id, test_grant("/q", false, 5, 1 + index as u64));
    }
    plant(&store, &file);
    let add_grant = |store: &TrustStore, eviction, trusted| {
        store.update(&unknown, eviction, |change| {
            change.set_grant(SessionId::new(), "/q", trusted, None);
            Ok(())
        })
    };

    // Under "always" a chat whose untrusted grant went would start its
    // pending resources, so no grant makes room for another.
    let always = Eviction::under(DefaultProjectTrust::Always);
    assert_eq!(always, Eviction::KeepGrants);
    let before = fs::read(store.path()).unwrap();
    for trusted in [false, true] {
        assert_eq!(
            add_grant(&store, always, trusted).unwrap_err(),
            TrustError::StoreFull
        );
    }
    assert_eq!(fs::read(store.path()).unwrap(), before);
    // Derived records still go, the oldest first, and every grant stays.
    store
        .update(&unknown, always, |change| {
            change.set_record(
                "/p/new",
                true,
                DecidedBy::Parent("/p".into()),
                Some(manifest(0, 0)),
            );
            Ok(())
        })
        .unwrap();
    let file = store.snapshot().file.clone();
    assert!(!file.records.contains_key("/p/0000"), "the oldest went");
    assert!(file.records.contains_key("/p/0001") && file.records.contains_key("/p/new"));
    assert_eq!(file.sessions.len(), MAX_GRANTS);
    assert!(ids.iter().all(|id| file.sessions.contains_key(id)));

    // Under "ask" and "never" the oldest untrusted grant makes room.
    for (victim, policy) in [DefaultProjectTrust::Ask, DefaultProjectTrust::Never]
        .into_iter()
        .enumerate()
    {
        assert_eq!(Eviction::under(policy), Eviction::UntrustedGrants);
        add_grant(&store, Eviction::under(policy), false).unwrap();
        let sessions = &store.snapshot().file.sessions;
        assert_eq!(sessions.len(), MAX_GRANTS, "{policy:?}");
        assert!(!sessions.contains_key(&ids[victim]), "{policy:?}");
        assert!(sessions.contains_key(&ids[victim + 1]), "{policy:?}");
    }
}

#[test]
fn derived_records_are_evicted_oldest_first_and_explicit_ones_never() {
    let (_state, store) = new_store();
    let mut file = file_with(MAX_DERIVED_RECORDS as u64 + 10);
    file.records
        .insert("/p".into(), record(true, 1, DecidedBy::Tui));
    for index in 0..MAX_DERIVED_RECORDS {
        let mut derived = record(true, 2 + index as u64, DecidedBy::Parent("/p".into()));
        derived.approved = Some(manifest(0, 0));
        file.records.insert(format!("/p/{index:04}"), derived);
    }
    plant(&store, &file);
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record(
                "/p/new",
                true,
                DecidedBy::Parent("/p".into()),
                Some(manifest(0, 0)),
            );
            Ok(())
        })
        .unwrap();
    let records = &store.snapshot().file.records;
    assert!(!records.contains_key("/p/0000"), "the oldest went");
    assert!(records.contains_key("/p/0001") && records.contains_key("/p/new"));

    let (_state, store) = new_store();
    let mut file = file_with(1);
    for index in 0..MAX_EXPLICIT_RECORDS {
        file.records
            .insert(format!("/e/{index:04}"), record(false, 1, DecidedBy::Cli));
    }
    plant(&store, &file);
    let before = fs::read(store.path()).unwrap();
    let error = store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/e/more", false, DecidedBy::Cli, None);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error, TrustError::StoreFull);
    assert_eq!(fs::read(store.path()).unwrap(), before);
}

#[test]
fn the_byte_budget_evicts_grants_that_admit_nothing_then_derived_records() {
    let big = || Some(manifest(8, 64));
    let mut file = file_with(100);
    let [trusted_old, trusted_new, untrusted_old, untrusted_new, held] =
        std::array::from_fn(|_| SessionId::new());
    for (id, root, trusted, used) in [
        (trusted_old, "/q", true, 1),
        (trusted_new, "/q", true, 2),
        (untrusted_old, "/q", false, 3),
        (untrusted_new, "/q", false, 4),
        // Made after `/p`'s trusted decision, which it keeps off.
        (held, "/p", false, 0),
    ] {
        let mut grant = test_grant(root, trusted, 5, used);
        grant.approved = big().filter(|_| trusted);
        file.sessions.insert(id, grant);
    }
    file.records
        .insert("/p".into(), record(true, 1, DecidedBy::Tui));
    for (path, revision) in [("/p/old", 2), ("/p/new", 3)] {
        let mut derived = record(true, revision, DecidedBy::Parent("/p".into()));
        derived.approved = big();
        file.records.insert(path.into(), derived);
    }
    let mut kept = BTreeSet::new();
    kept.insert(Key::Record("/p/new".into()));
    let full = encode(&file).len();
    let item = serde_json::to_vec(&manifest(8, 64)).unwrap().len();

    // One byte too many: the oldest grant that admits nothing goes.
    let mut trimmed = file.clone();
    fit(&mut trimmed, &kept, Eviction::UntrustedGrants, full - 1).unwrap();
    assert!(!trimmed.sessions.contains_key(&untrusted_old));
    assert_eq!(trimmed.sessions.len(), 4);
    assert_eq!(trimmed.records.len(), 3);

    // Room for all but about half an item: both such grants, then the
    // oldest derived record, never the one this write set.
    let mut trimmed = file.clone();
    let bytes = fit(
        &mut trimmed,
        &kept,
        Eviction::UntrustedGrants,
        full - item / 2,
    )
    .unwrap();
    assert_eq!(
        trimmed.sessions.keys().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([trusted_old, trusted_new, held])
    );
    assert!(!trimmed.records.contains_key("/p/old"));
    assert!(trimmed.records.contains_key("/p/new"));
    assert_eq!(bytes, encode(&trimmed));

    // Explicit records, trusted grants, a grant that keeps a trusted
    // folder off and what this write set stay.
    let mut trimmed = file.clone();
    assert_eq!(
        fit(&mut trimmed, &kept, Eviction::UntrustedGrants, 100),
        Err(TrustError::StoreFull)
    );
}

#[test]
fn the_byte_budget_under_always_evicts_derived_records_and_never_a_grant() {
    let big = || Some(manifest(8, 64));
    let mut file = file_with(100);
    let [trusted, untrusted_old, untrusted_new] = std::array::from_fn(|_| SessionId::new());
    for (id, is_trusted, used) in [
        (trusted, true, 1),
        (untrusted_old, false, 2),
        (untrusted_new, false, 3),
    ] {
        let mut grant = test_grant("/q", is_trusted, 5, used);
        grant.approved = big().filter(|_| is_trusted);
        file.sessions.insert(id, grant);
    }
    file.records
        .insert("/p".into(), record(true, 1, DecidedBy::Tui));
    for (path, revision) in [("/p/old", 2), ("/p/new", 3)] {
        let mut derived = record(true, revision, DecidedBy::Parent("/p".into()));
        derived.approved = big();
        file.records.insert(path.into(), derived);
    }
    let mut kept = BTreeSet::new();
    kept.insert(Key::Record("/p/new".into()));
    let full = encode(&file).len();
    let always = Eviction::under(DefaultProjectTrust::Always);
    let ask = Eviction::under(DefaultProjectTrust::Ask);

    // One byte too many: the oldest derived record goes, where under "ask"
    // the oldest untrusted grant does.
    let mut trimmed = file.clone();
    let bytes = fit(&mut trimmed, &kept, always, full - 1).unwrap();
    assert_eq!(trimmed.sessions, file.sessions);
    assert!(!trimmed.records.contains_key("/p/old"));
    assert!(trimmed.records.contains_key("/p/new"));
    assert_eq!(bytes, encode(&trimmed));
    let mut asked = file.clone();
    fit(&mut asked, &kept, ask, full - 1).unwrap();
    assert!(!asked.sessions.contains_key(&untrusted_old));
    assert!(asked.records.contains_key("/p/old"));

    // Just more than the derived record that may go frees: "always" refuses
    // the write, while "ask" also evicts both untrusted grants.
    let old = serde_json::to_vec(&("/p/old", &file.records["/p/old"]))
        .unwrap()
        .len();
    let mut trimmed = file.clone();
    assert_eq!(
        fit(&mut trimmed, &kept, always, full - old - 16),
        Err(TrustError::StoreFull)
    );
    let mut asked = file.clone();
    fit(&mut asked, &kept, ask, full - old - 16).unwrap();
    assert_eq!(
        asked.sessions.keys().copied().collect::<Vec<_>>(),
        [trusted]
    );
    assert!(!asked.records.contains_key("/p/old"));
}

#[test]
fn under_always_derived_records_at_or_above_an_untrusted_grants_folder_stay() {
    let mut file = file_with(100);
    file.records
        .insert("/p".into(), record(true, 1, DecidedBy::Tui));
    for (path, revision, parent) in [("/p/a", 2, "/p"), ("/p/a/b", 3, "/p/a"), ("/p/c", 4, "/p")] {
        let mut derived = record(true, revision, DecidedBy::Parent(parent.into()));
        derived.approved = Some(manifest(1, 8));
        file.records.insert(path.into(), derived);
    }
    // `/p/a/b`'s record, and `/p/a`'s, which it follows, keep the newer
    // untrusted grant in force; a trusted grant keeps nothing.
    file.sessions
        .insert(SessionId::new(), test_grant("/p/a/b", false, 5, 1));
    file.sessions
        .insert(SessionId::new(), test_grant("/p/c", true, 6, 2));
    let kept = BTreeSet::new();
    let full = encode(&file).len();
    let always = Eviction::under(DefaultProjectTrust::Always);

    let mut trimmed = file.clone();
    fit(&mut trimmed, &kept, always, full - 1).unwrap();
    assert_eq!(
        trimmed.records.keys().collect::<Vec<_>>(),
        ["/p", "/p/a", "/p/a/b"]
    );
    assert_eq!(trimmed.sessions, file.sessions);
    let c = serde_json::to_vec(&("/p/c", &file.records["/p/c"]))
        .unwrap()
        .len();
    let mut trimmed = file.clone();
    assert_eq!(
        fit(&mut trimmed, &kept, always, full - c - 16),
        Err(TrustError::StoreFull)
    );

    // Under "ask" the oldest derived record goes.
    let mut asked = file.clone();
    fit(&mut asked, &kept, Eviction::UntrustedGrants, full - 1).unwrap();
    assert!(!asked.records.contains_key("/p/a"));
    assert!(asked.records.contains_key("/p/c"));
}

#[test]
fn a_write_past_eight_mebibytes_of_explicit_records_is_refused() {
    let (_state, store) = new_store();
    let mut file = file_with(1);
    let mut explicit = record(true, 1, DecidedBy::Cli);
    explicit.approved = Some(manifest(64, 128));
    let each = serde_json::to_vec(&("/e/0000", &explicit)).unwrap().len();
    for index in 0..(MAX_STORE_BYTES - 16 * 1024) / each {
        file.records
            .insert(format!("/e/{index:04}"), explicit.clone());
    }
    assert!(encode(&file).len() <= MAX_STORE_BYTES - 16 * 1024 + 64);
    plant(&store, &file);
    let before = fs::read(store.path()).unwrap();
    let error = store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/e/more", true, DecidedBy::Cli, Some(manifest(64, 128)));
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error, TrustError::StoreFull);
    assert_eq!(fs::read(store.path()).unwrap(), before);
    // A small decision still fits.
    store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_record("/e/small", false, DecidedBy::Cli, None);
            Ok(())
        })
        .unwrap();
}

#[test]
fn derived_records_apply_only_while_their_parent_is_explicitly_trusted() {
    let mut file = file_with(5);
    let mut derived = record(true, 3, DecidedBy::Parent("/p".into()));
    derived.approved = Some(manifest(0, 0));
    file.records.insert("/p/q".into(), derived.clone());
    assert!(!file.applies("/p/q", &derived), "no record for /p");
    file.records
        .insert("/p".into(), record(false, 4, DecidedBy::Tui));
    assert!(!file.applies("/p/q", &derived), "/p is untrusted");
    let before = file.clone();
    file.records
        .insert("/p".into(), record(true, 5, DecidedBy::Tui));
    assert!(file.applies("/p/q", &derived));
    assert_eq!(file.derived_stopped(&before), 1);
    assert_eq!(before.derived_stopped(&file), 0);
    assert!(
        !file.applies("/elsewhere/q", &derived),
        "a record that follows a folder not above it"
    );
    assert_eq!(
        file.nearest_explicit_ancestor("/p/q/r")
            .map(|(path, _)| path),
        Some("/p"),
        "a derived record is not a decision for deeper folders"
    );
    assert_eq!(
        file.nearest_explicit_ancestor("/p").map(|(path, _)| path),
        None
    );
}

#[test]
fn a_derived_record_stops_applying_under_a_nearer_untrusted_folder() {
    let mut file = file_with(9);
    file.records
        .insert("/p".into(), record(true, 1, DecidedBy::Tui));
    let mut derived = record(true, 2, DecidedBy::Parent("/p".into()));
    derived.approved = Some(manifest(0, 0));
    file.records.insert("/p/q/r/s".into(), derived.clone());
    assert!(file.applies("/p/q/r/s", &derived));
    // Derived and trusted folders between them leave it applying.
    let mut between = derived.clone();
    between.decided_by = DecidedBy::Parent("/p".into());
    file.records.insert("/p/q/r".into(), between);
    file.records
        .insert("/p/q".into(), record(true, 3, DecidedBy::Cli));
    assert!(file.applies("/p/q/r/s", &derived));
    // An explicit untrusted folder between them is the closest decision.
    let before = file.clone();
    file.records
        .insert("/p/q".into(), record(false, 4, DecidedBy::Cli));
    assert!(!file.applies("/p/q/r/s", &derived));
    assert_eq!(before.derived_stopped(&file), 2, "/p/q/r and /p/q/r/s");
    // Folders beside or below it do not count.
    let mut file = before.clone();
    for path in ["/p/x", "/p/q/r/s/t"] {
        file.records
            .insert(path.into(), record(false, 5, DecidedBy::Cli));
    }
    assert!(file.applies("/p/q/r/s", &derived));
    assert_eq!(before.derived_stopped(&file), 0);
}

#[test]
fn a_derived_record_applies_while_its_parents_derived_record_does() {
    let mut file = file_with(9);
    let follows = |parent: &str, revision| {
        let mut derived = record(true, revision, DecidedBy::Parent(parent.into()));
        derived.approved = Some(manifest(0, 0));
        derived
    };
    file.records
        .insert("/p".into(), record(true, 1, DecidedBy::Tui));
    file.records.insert("/p/q".into(), follows("/p", 2));
    let leaf = follows("/p/q", 3);
    file.records.insert("/p/q/r".into(), leaf.clone());
    assert!(file.applies("/p/q/r", &leaf));
    // Each link must apply: an untrusted record in the middle, or no record
    // at the top, stops the chain.
    let mut denied = file.clone();
    denied
        .records
        .insert("/p/q".into(), record(false, 4, DecidedBy::Cli));
    assert!(!denied.applies("/p/q/r", &leaf));
    let mut revoked = file.clone();
    revoked.records.remove("/p");
    assert!(!revoked.applies("/p/q/r", &leaf));
    assert_eq!(file.derived_stopped(&revoked), 2);
}

#[test]
fn a_baseline_carries_the_revision_of_the_decision_it_follows() {
    let mut file = file_with(9);
    let derived = |decided_by, revision| {
        let mut derived = record(true, revision, decided_by);
        derived.approved = Some(manifest(0, 0));
        derived
    };
    file.records
        .insert("/p".into(), record(true, 2, DecidedBy::Tui));
    let parent = derived(DecidedBy::Parent("/p".into()), 4);
    file.records.insert("/p/q".into(), parent.clone());
    let upper = derived(DecidedBy::Baseline("/p".into()), 6);
    file.records.insert("/p/r".into(), upper.clone());
    let lower = derived(DecidedBy::Baseline("/p/r".into()), 8);
    let under_choice = derived(DecidedBy::Baseline("/p/q".into()), 9);
    assert_eq!(file.decision_revision("/p", &file.records["/p"]), 2);
    assert_eq!(file.decision_revision("/p/q", &parent), 4, "a choice");
    assert_eq!(file.decision_revision("/p/r", &upper), 2);
    assert_eq!(file.decision_revision("/p/r/s", &lower), 2);
    assert_eq!(file.decision_revision("/p/q/s", &under_choice), 4);
    let orphan = derived(DecidedBy::Baseline("/x".into()), 7);
    assert_eq!(file.decision_revision("/x/y", &orphan), 0);
}

#[test]
fn errors_map_to_protocol_codes() {
    use quip_types::{ErrorCode, ProtocolError};
    let code = |error: TrustError| ProtocolError::from(error).code;
    assert_eq!(code(TrustError::Conflict), ErrorCode::Conflict);
    assert_eq!(code(TrustError::Child), ErrorCode::InvalidRequest);
    assert_eq!(code(TrustError::TooMany), ErrorCode::InvalidRequest);
    assert_eq!(code(TrustError::StoreFull), ErrorCode::Internal);
    assert_eq!(
        code(TrustError::NoDecision("/p".into())),
        ErrorCode::NotFound
    );
    assert_eq!(
        TrustError::NoDecision("a folder above /p".into()).to_string(),
        "no trust decision is saved for a folder above /p"
    );
    assert_eq!(
        ProtocolError::from(TrustError::Conflict).message,
        "project resources changed; review them again"
    );
    assert_eq!(
        ProtocolError::from(TrustError::Child).message,
        "Child agents use the root chat's project trust."
    );
}
