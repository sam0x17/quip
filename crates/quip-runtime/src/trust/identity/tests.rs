use super::*;
use std::{cell::Cell, io::Write as _};

/// Hashes with [`digest_file`] and counts the reads, marking the identity as
/// settled so the cache can reuse it although the file was just written.
fn settled(
    reads: &Cell<usize>,
) -> impl FnOnce(&Path, u64) -> Result<FileIdentity, LaunchCheckError> + '_ {
    move |path, max| {
        reads.set(reads.get() + 1);
        let mut identity = digest_file(path, max)?;
        identity.racy = false;
        Ok(identity)
    }
}

#[test]
fn an_unchanged_file_is_not_hashed_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, "#!/bin/sh\n").unwrap();
    let cache = IdentityCache::new();
    let reads = Cell::new(0);
    let first = cache.file_with(&path, 1024, settled(&reads)).unwrap();
    let second = cache.file_with(&path, 1024, settled(&reads)).unwrap();
    assert_eq!(reads.get(), 1);
    assert_eq!(first, second);
    assert_eq!(second.path, path);
    assert_eq!(cache.len(), 1);

    // Another path to the same file finds it too, and keeps its own path.
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let linked = cache.file_with(&link, 1024, settled(&reads)).unwrap();
    assert_eq!(reads.get(), 1);
    assert_eq!(linked.path, link);
    assert_eq!(linked.identity, first.identity);

    // A smaller limit than the cached file's size refuses it without a read.
    assert_eq!(
        cache.file_with(&path, 4, settled(&reads)),
        Err(LaunchCheckError::TooLarge(first.identity.path.clone()))
    );
    assert_eq!(reads.get(), 1);
}

#[test]
fn a_changed_file_is_hashed_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, "#!/bin/sh\n").unwrap();
    let cache = IdentityCache::new();
    let reads = Cell::new(0);
    let before = cache.file_with(&path, 1024, settled(&reads)).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"exit 0\n")
        .unwrap();
    let after = cache.file_with(&path, 1024, settled(&reads)).unwrap();
    assert_eq!(reads.get(), 2);
    assert_ne!(before.identity.sha256, after.identity.sha256);
}

#[test]
fn an_identity_taken_right_after_a_change_is_hashed_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, "#!/bin/sh\n").unwrap();
    let cache = IdentityCache::new();
    let reads = Cell::new(0);
    let counted = |path: &Path, max| {
        reads.set(reads.get() + 1);
        digest_file(path, max)
    };
    let racy = cache.file_with(&path, 1024, counted).unwrap();
    assert!(racy.identity.racy, "a file written just now is racy");
    cache.file_with(&path, 1024, counted).unwrap();
    assert_eq!(reads.get(), 2, "a racy identity proves nothing");
    // Once a hash is settled, the cache keeps it.
    cache.file_with(&path, 1024, settled(&reads)).unwrap();
    cache.file_with(&path, 1024, settled(&reads)).unwrap();
    assert_eq!(reads.get(), 3);
}

#[test]
fn the_least_recently_used_identity_leaves_a_full_cache() {
    let directory = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..3)
        .map(|index| {
            let path = directory.path().join(format!("file{index}"));
            fs::write(&path, format!("{index}")).unwrap();
            path
        })
        .collect();
    let cache = IdentityCache::with_capacity(2);
    let reads = Cell::new(0);
    cache.file_with(&paths[0], 16, settled(&reads)).unwrap();
    cache.file_with(&paths[1], 16, settled(&reads)).unwrap();
    // Using the first file again makes the second the least recent.
    cache.file_with(&paths[0], 16, settled(&reads)).unwrap();
    cache.file_with(&paths[2], 16, settled(&reads)).unwrap();
    assert_eq!((reads.get(), cache.len()), (3, 2));
    cache.file_with(&paths[0], 16, settled(&reads)).unwrap();
    assert_eq!(reads.get(), 3, "the first file stayed");
    cache.file_with(&paths[1], 16, settled(&reads)).unwrap();
    assert_eq!(reads.get(), 4, "the second file was evicted");
}

#[test]
fn a_failed_hash_is_not_cached() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("missing");
    let cache = IdentityCache::new();
    assert!(matches!(
        cache.file(&path, 16),
        Err(LaunchCheckError::Unreadable { .. })
    ));
    assert!(cache.is_empty());
}

fn file_ref(launch: &str, path: &str) -> FileRef {
    FileRef {
        launch: PathRef::Project(launch.into()),
        path: PathRef::Project(path.into()),
        sha256: "ab".repeat(32),
        size: 17,
    }
}

#[test]
fn digests_hash_one_canonical_json_form() {
    let env = BTreeMap::from([
        ("B".to_owned(), "${TOKEN}".to_owned()),
        ("A".to_owned(), "1".to_owned()),
    ]);
    let args = ["./server.sh".to_owned(), "--stdio".to_owned()];
    let definition = Definition {
        kind: ResourceKind::McpStdio,
        name: "notes",
        source: ".quip/mcp.json",
        command: Some("sh"),
        args: &args,
        cwd: None,
        env: &env,
        url: None,
    };
    let json = r#"{"args":["./server.sh","--stdio"],"command":"sh","cwd":null,"env":[["A","1"],["B","${TOKEN}"]],"kind":"mcp_stdio","name":"notes","source":".quip/mcp.json","url":null}"#;
    assert_eq!(
        definition_digest(&definition),
        format!("sha256:{}", hex(&Sha256::digest(json)))
    );
    // Fixed across runs, platforms and releases: a stored decision compares
    // against it.
    assert_eq!(
        definition_digest(&definition),
        "sha256:76aa64f6e82f24d8a4707a331da53c33765a51d64b6ffee5bf2b2c1046466da2"
    );

    let executable = file_ref("sh", "sh");
    let referenced = [file_ref("server.sh", "server.sh")];
    let parts = EntryParts {
        kind: ResourceKind::McpStdio,
        id: "mcp/notes",
        source: ".quip/mcp.json",
        definition_digest: "sha256:d",
        executable: Some(&executable),
        referenced: &referenced,
    };
    let file = |name: &str| {
        format!(
            r#"{{"launch":{{"project":"{name}"}},"path":{{"project":"{name}"}},"sha256":"{}","size":17}}"#,
            "ab".repeat(32)
        )
    };
    let json = format!(
        r#"{{"definition_digest":"sha256:d","executable":{},"id":"mcp/notes","kind":"mcp_stdio","referenced":[{}],"source":".quip/mcp.json"}}"#,
        file("sh"),
        file("server.sh")
    );
    assert_eq!(
        entry_digest(&parts),
        format!("sha256:{}", hex(&Sha256::digest(json)))
    );

    let json = r#"[["extension/lint","sha256:b"],["mcp/notes","sha256:a"]]"#;
    assert_eq!(
        manifest_digest([("extension/lint", "sha256:b"), ("mcp/notes", "sha256:a")].into_iter()),
        format!("sha256:{}", hex(&Sha256::digest(json)))
    );
}
