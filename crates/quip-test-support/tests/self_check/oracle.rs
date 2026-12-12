use quip_test_support::{
    dirs::RuntimeDirs,
    ledger::{EffectLedger, shell_quote},
    oracle::{DirSnapshot, EntryKind, assert_bytes_one_of, assert_no_visible_temporary},
};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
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

#[test]
fn bytes_must_equal_one_allowed_document_exactly() {
    let dirs = RuntimeDirs::new("oracle-bytes");
    let path = dirs.config.join("settings.toml");
    fs::write(&path, b"model = \"new\"\n").unwrap();

    assert_eq!(
        assert_bytes_one_of(&path, &[b"model = \"old\"\n", b"model = \"new\"\n"]),
        1
    );

    fs::write(&path, b"model = \"ne").unwrap();
    let message = refusal(|| {
        assert_bytes_one_of(&path, &[b"model = \"old\"\n", b"model = \"new\"\n"]);
    });
    assert!(message.contains("11 bytes"), "{message}");
    assert!(
        message.contains("#1: 14 bytes, first difference at byte 11"),
        "{message}"
    );
}

#[test]
fn only_hidden_temporaries_may_remain_beside_a_document() {
    let dirs = RuntimeDirs::new("oracle-temporaries");
    let dir = &dirs.config;
    fs::write(dir.join("settings.toml"), "a").unwrap();
    fs::write(dir.join(".settings.toml.41f3.tmp"), "partial").unwrap();
    fs::write(dir.join("sessions.toml"), "unrelated").unwrap();
    assert_no_visible_temporary(dir, "settings.toml");

    for visible in [
        "settings.toml.tmp",
        "settings.toml~",
        "other.tmp",
        ".settings.toml.bak",
    ] {
        fs::write(dir.join(visible), "partial").unwrap();
        let message = refusal(|| assert_no_visible_temporary(dir, "settings.toml"));
        assert!(message.contains(visible), "{visible}: {message}");
        fs::remove_file(dir.join(visible)).unwrap();
    }
    assert_no_visible_temporary(dir, "settings.toml");
}

#[test]
fn snapshots_record_bytes_modes_inodes_and_links() {
    let dirs = RuntimeDirs::new("oracle-snapshot");
    let root = &dirs.state;
    fs::create_dir(root.join("blobs")).unwrap();
    fs::set_permissions(root.join("blobs"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("journal.sqlite"), b"journal").unwrap();
    fs::write(root.join("blobs/one"), b"blob").unwrap();
    symlink("blobs/one", root.join("latest")).unwrap();

    let before = DirSnapshot::capture(root);
    assert_eq!(
        before.entries.keys().cloned().collect::<Vec<_>>(),
        ["", "blobs", "blobs/one", "journal.sqlite", "latest"].map(PathBuf::from)
    );
    assert_eq!(before.get("").unwrap().kind, EntryKind::Directory);
    assert_eq!(before.get("").unwrap().mode, 0o700);
    assert_eq!(
        before.get("latest").unwrap().kind,
        EntryKind::Symlink(PathBuf::from("blobs/one"))
    );
    let EntryKind::File { len, sha256 } = before.get("journal.sqlite").unwrap().kind else {
        panic!("journal.sqlite is not a file");
    };
    assert_eq!(len, 7);
    let hex: String = sha256.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        hex,
        "81dd6b775afcccb6dbb8a25a58ea844271bbefaeea7cb1d91c1687d7450f850c"
    );
    before.assert_unchanged(&DirSnapshot::capture(root));

    // Same bytes under a new inode (an atomic replace) is a change.
    fs::write(root.join("replacement"), b"journal").unwrap();
    fs::rename(root.join("replacement"), root.join("journal.sqlite")).unwrap();
    // So are a mode change, an edit in place, a removal and an addition.
    fs::set_permissions(root.join("blobs"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(root.join("latest")).unwrap();
    fs::write(root.join("blobs/one"), b"BLOB").unwrap();
    fs::write(root.join("daemon.lock"), b"").unwrap();

    let after = DirSnapshot::capture(root);
    let diff = before.diff(&after);
    assert_eq!(diff.added, [PathBuf::from("daemon.lock")]);
    assert_eq!(diff.removed, [PathBuf::from("latest")]);
    assert_eq!(
        diff.changed,
        ["blobs", "blobs/one", "journal.sqlite"].map(PathBuf::from)
    );
    assert!(
        diff.clone()
            .ignoring(&["blobs", "journal.sqlite", "daemon.lock", "latest"])
            .is_empty()
    );
    assert_eq!(
        diff.ignoring(&["blobs"]).changed,
        [PathBuf::from("journal.sqlite")]
    );
    let message = refusal(|| before.assert_unchanged(&after));
    assert!(message.contains("daemon.lock"), "{message}");
}

#[test]
fn the_ledger_counts_effects_from_shell_commands_and_the_test() {
    let dirs = RuntimeDirs::new("oracle-ledger");
    let ledger = EffectLedger::new(dirs.cwd.join("it's a ledger"));
    assert!(ledger.entries().is_empty());
    assert_eq!(ledger.count("write"), 0);

    for label in ["write", "Bob's $HOME `x`", "write"] {
        let status = Command::new("/bin/sh")
            .args(["-c", &ledger.shell_append(label)])
            .status()
            .unwrap();
        assert!(status.success());
    }
    ledger.record("in-process");

    assert_eq!(
        ledger.entries(),
        ["write", "Bob's $HOME `x`", "write", "in-process"]
    );
    assert_eq!(ledger.count("write"), 2);
    assert_eq!(ledger.count("Bob's $HOME `x`"), 1);
    assert_eq!(shell_quote("it's"), r"'it'\''s'");

    let message = refusal(|| {
        ledger.shell_append("two\nlines");
    });
    assert!(message.contains("single non-empty lines"), "{message}");
}
