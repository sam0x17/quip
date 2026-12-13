#![cfg(unix)]

use quip_store::{BlobStore, MAX_BLOB_RANGE_BYTES, StoreError};
use quip_types::BlobRef;
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    fs,
    io::{self, Cursor, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::{Arc, Barrier},
};
use tempfile::TempDir;

const MEDIA_TYPE: &str = "application/octet-stream";

fn private_tempdir() -> TempDir {
    let temporary = tempfile::tempdir().unwrap();
    fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o700)).unwrap();
    temporary
}

fn setup() -> (TempDir, PathBuf, BlobStore) {
    let temporary = private_tempdir();
    let path = temporary.path().join("blobs");
    let store = BlobStore::open(&path).unwrap();
    (temporary, path, store)
}

fn reference(bytes: &[u8]) -> BlobRef {
    BlobRef {
        sha256: Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        byte_length: bytes.len() as u64,
        media_type: MEDIA_TYPE.into(),
    }
}

fn entries(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn read_all(store: &BlobStore, reference: &BlobRef) -> Vec<u8> {
    let mut output = Vec::new();
    store
        .open_reader(reference)
        .unwrap()
        .read_to_end(&mut output)
        .unwrap();
    output
}

fn private_directory(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

#[test]
fn preserves_raw_bytes_and_exact_sha256() {
    let (_temporary, path, store) = setup();
    let bytes = b"\x00\xff\xfehello\r\n\x80";
    let saved = store.put(bytes.as_slice(), MEDIA_TYPE, 1024).unwrap();
    assert_eq!(
        saved.sha256,
        "afea7c3eac4565df0dcd414a2507479be7980b6c36d7fcf6e36769aff781b797"
    );
    assert_eq!(saved.byte_length, bytes.len() as u64);
    assert_eq!(saved.media_type, MEDIA_TYPE);
    let restored = read_all(&store, &saved);
    assert!(std::str::from_utf8(&restored).is_err());
    assert_eq!(restored, bytes);
    assert_eq!(entries(&path), std::slice::from_ref(&saved.sha256));
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
    let metadata = fs::metadata(path.join(&saved.sha256)).unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(metadata.uid(), rustix::process::geteuid().as_raw());
    assert_eq!(metadata.nlink(), 1);
}

#[test]
fn streams_across_buffer_boundaries_with_short_reads() {
    let (_temporary, _path, store) = setup();
    let bytes: Vec<_> = (0..200_003).map(|index| (index % 251) as u8).collect();
    struct ShortReads<'a>(&'a [u8]);
    impl Read for ShortReads<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = buffer.len().min(137);
            self.0.read(&mut buffer[..count])
        }
    }
    let saved = store.put(ShortReads(&bytes), MEDIA_TYPE, u64::MAX).unwrap();
    assert_eq!(saved, reference(&bytes));
    assert_eq!(read_all(&store, &saved), bytes);
}

#[test]
fn dedupe_preserves_inode_and_bytes_across_media_types() {
    let (_temporary, path, store) = setup();
    let bytes = b"identical content";
    let first = store.put(bytes.as_slice(), MEDIA_TYPE, 100).unwrap();
    let before = fs::metadata(path.join(&first.sha256)).unwrap();
    let second = store
        .put(bytes.as_slice(), "text/plain", bytes.len() as u64)
        .unwrap();
    let after = fs::metadata(path.join(&first.sha256)).unwrap();
    assert_eq!(first.sha256, second.sha256);
    assert_eq!(second.media_type, "text/plain");
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    assert_eq!(read_all(&store, &second), bytes);
    assert_eq!(entries(&path), [first.sha256]);
}

#[test]
fn corrupt_existing_blob_is_rejected_without_replacement() {
    let (_temporary, path, store) = setup();
    let saved = store.put(b"original".as_slice(), MEDIA_TYPE, 8).unwrap();
    let blob_path = path.join(&saved.sha256);
    fs::write(&blob_path, b"corrupt!").unwrap();
    let before = fs::metadata(&blob_path).unwrap();
    assert!(matches!(
        store.open_reader(&saved),
        Err(StoreError::Corrupt(_))
    ));
    assert!(matches!(
        store.put(b"original".as_slice(), MEDIA_TYPE, 8),
        Err(StoreError::Corrupt(_))
    ));
    let after = fs::metadata(&blob_path).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    assert_eq!(fs::read(&blob_path).unwrap(), b"corrupt!");
    assert_eq!(entries(&path), [saved.sha256]);
}

#[test]
fn byte_limit_accepts_exact_eof_and_rejects_one_extra_byte() {
    let (_temporary, path, store) = setup();
    for length in [0, 1, 65_535, 65_536, 65_537, 131_072] {
        let bytes = vec![b'a'; length];
        let saved = store
            .put(bytes.as_slice(), MEDIA_TYPE, length as u64)
            .unwrap();
        assert_eq!(saved, reference(&bytes));
        assert_eq!(read_all(&store, &saved), bytes);
        let before = entries(&path);
        let extra = vec![b'b'; length + 2];
        let mut reader = Cursor::new(extra);
        assert!(matches!(
            store.put(&mut reader, MEDIA_TYPE, length as u64),
            Err(StoreError::Invalid(_))
        ));
        assert_eq!(reader.position(), length as u64 + 1);
        assert_eq!(entries(&path), before);
    }
}

#[test]
fn reader_failure_removes_partial_and_publishes_nothing() {
    let (_temporary, path, store) = setup();
    struct FailingReader;
    impl Read for FailingReader {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("synthetic reader failure"))
        }
    }
    let reader = Cursor::new(vec![b'x'; 100_000]).chain(FailingReader);
    let error = store.put(reader, MEDIA_TYPE, u64::MAX).unwrap_err();
    assert!(matches!(error, StoreError::Io(error) if error.kind() == io::ErrorKind::Other));
    assert!(entries(&path).is_empty());
}

#[test]
fn interrupted_read_is_retried() {
    let (_temporary, path, store) = setup();
    struct InterruptedOnce {
        interrupted: bool,
        bytes: Cursor<Vec<u8>>,
    }
    impl Read for InterruptedOnce {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.bytes.read(buffer)
        }
    }
    let saved = store
        .put(
            InterruptedOnce {
                interrupted: false,
                bytes: Cursor::new(b"eventually available".to_vec()),
            },
            MEDIA_TYPE,
            100,
        )
        .unwrap();
    assert_eq!(read_all(&store, &saved), b"eventually available");
    assert_eq!(entries(&path), [saved.sha256]);
}

#[test]
fn cancellation_before_read_during_stream_and_after_eof_never_publishes() {
    let (_temporary, path, store) = setup();
    struct NeverRead;
    impl Read for NeverRead {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            panic!("cancelled input must not be read");
        }
    }
    let error = store
        .put_with_cancel(NeverRead, MEDIA_TYPE, 100, || true)
        .unwrap_err();
    assert!(matches!(error, StoreError::Io(error) if error.kind() == io::ErrorKind::Interrupted));
    assert!(entries(&path).is_empty());

    struct CancellingReader {
        bytes: Cursor<Vec<u8>>,
        cancelled: Rc<Cell<bool>>,
        cancel_at_eof: bool,
    }
    impl Read for CancellingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.bytes.read(buffer)?;
            if !self.cancel_at_eof || count == 0 {
                self.cancelled.set(true);
            }
            Ok(count)
        }
    }
    for cancel_at_eof in [false, true] {
        let cancelled = Rc::new(Cell::new(false));
        let reader = CancellingReader {
            bytes: Cursor::new(vec![b'c'; 100_000]),
            cancelled: Rc::clone(&cancelled),
            cancel_at_eof,
        };
        let error = store
            .put_with_cancel(reader, MEDIA_TYPE, u64::MAX, || cancelled.get())
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Io(error) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert!(entries(&path).is_empty());
    }
}

#[test]
fn ranges_clamp_at_eof_and_enforce_bounds() {
    let (_temporary, _path, store) = setup();
    let saved = store.put(b"0123456789".as_slice(), MEDIA_TYPE, 10).unwrap();
    assert_eq!(store.read_range(&saved, 2, 4).unwrap(), b"2345");
    assert_eq!(store.read_range(&saved, 8, 100).unwrap(), b"89");
    assert!(store.read_range(&saved, 10, 100).unwrap().is_empty());
    assert!(store.read_range(&saved, 0, 0).unwrap().is_empty());
    assert_eq!(
        store.read_range(&saved, 0, MAX_BLOB_RANGE_BYTES).unwrap(),
        b"0123456789"
    );
    for (offset, length) in [(11, 0), (u64::MAX, 1), (0, MAX_BLOB_RANGE_BYTES + 1)] {
        assert!(matches!(
            store.read_range(&saved, offset, length),
            Err(StoreError::Invalid(_))
        ));
    }
    let empty = store.put(io::empty(), MEDIA_TYPE, 0).unwrap();
    assert!(store.read_range(&empty, 0, 1).unwrap().is_empty());
}

#[test]
fn range_reads_verify_bytes_outside_the_requested_range() {
    let (_temporary, path, store) = setup();
    let saved = store.put(b"abcdef".as_slice(), MEDIA_TYPE, 6).unwrap();
    fs::write(path.join(&saved.sha256), b"abcde!").unwrap();
    assert!(matches!(
        store.read_range(&saved, 0, 2),
        Err(StoreError::Corrupt(_))
    ));
    assert!(matches!(
        store.read_range(&saved, 6, 0),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn invalid_references_and_media_types_do_not_access_blob_paths() {
    let (_temporary, path, store) = setup();
    let saved = store.put(b"abc".as_slice(), MEDIA_TYPE, 3).unwrap();
    for hash in [
        String::new(),
        "../outside".into(),
        "/tmp/outside".into(),
        ".partial-unfinished".into(),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
        format!("{}\0", "a".repeat(63)),
    ] {
        let mut invalid = saved.clone();
        invalid.sha256 = hash;
        assert!(matches!(
            store.open_reader(&invalid),
            Err(StoreError::Invalid(_))
        ));
    }
    for media_type in [String::new(), "text/plain\n".into(), "x".repeat(256)] {
        assert!(matches!(
            store.put(b"abc".as_slice(), &media_type, 3),
            Err(StoreError::Invalid(_))
        ));
        let mut invalid = saved.clone();
        invalid.media_type = media_type;
        assert!(matches!(
            store.open_reader(&invalid),
            Err(StoreError::Invalid(_))
        ));
    }
    let mut wrong_length = saved.clone();
    wrong_length.byte_length += 1;
    assert!(matches!(
        store.open_reader(&wrong_length),
        Err(StoreError::Corrupt(_))
    ));
    let absent = reference(b"absent");
    assert!(matches!(
        store.open_reader(&absent),
        Err(StoreError::NotFound { kind: "blob", .. })
    ));
    assert_eq!(entries(&path), [saved.sha256]);
}

#[test]
fn rejects_root_and_immediate_parent_symlinks() {
    let temporary = private_tempdir();
    let target = temporary.path().join("target");
    private_directory(&target);
    let alias = temporary.path().join("alias");
    symlink(&target, &alias).unwrap();
    assert!(BlobStore::open(&alias).is_err());
    assert!(BlobStore::open(alias.join("blobs")).is_err());
    assert!(entries(&target).is_empty());
    assert!(
        fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn rejects_nonprivate_parents_roots_and_non_directory_roots() {
    let temporary = private_tempdir();
    let parent = temporary.path().join("parent");
    private_directory(&parent);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        BlobStore::open(parent.join("blobs")),
        Err(StoreError::Invalid(_))
    ));
    assert!(!parent.join("blobs").exists());
    let root = temporary.path().join("blobs");
    private_directory(&root);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(matches!(
        BlobStore::open(&root),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o750);
    let file = temporary.path().join("file");
    fs::write(&file, b"keep").unwrap();
    assert!(BlobStore::open(&file).is_err());
    assert_eq!(fs::read(file).unwrap(), b"keep");
    assert!(matches!(
        BlobStore::open(temporary.path().join("blobs/../other")),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn rejects_blob_symlinks_without_touching_their_targets() {
    let (temporary, path, store) = setup();
    let bytes = b"symlink target";
    let expected = reference(bytes);
    let target = temporary.path().join("outside");
    fs::write(&target, bytes).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let blob = path.join(&expected.sha256);
    symlink(&target, &blob).unwrap();
    assert!(store.open_reader(&expected).is_err());
    assert!(store.put(bytes.as_slice(), MEDIA_TYPE, 100).is_err());
    assert_eq!(fs::read_link(&blob).unwrap(), target);
    assert_eq!(fs::read(&target).unwrap(), bytes);
    assert_eq!(entries(&path), [expected.sha256]);
}

#[test]
fn rejects_hardlinked_and_nonprivate_blobs_without_repairing_them() {
    let (temporary, path, store) = setup();
    let bytes = b"private blob";
    let saved = store.put(bytes.as_slice(), MEDIA_TYPE, 100).unwrap();
    let blob = path.join(&saved.sha256);
    let alias = temporary.path().join("hardlink");
    fs::hard_link(&blob, &alias).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            store.open_reader(&saved),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            store.put(bytes.as_slice(), MEDIA_TYPE, 100),
            Err(StoreError::Invalid(_))
        ));
        assert_eq!(fs::read(&blob).unwrap(), bytes);
        assert_eq!(entries(&path), std::slice::from_ref(&saved.sha256));
        if alias.exists() {
            assert_eq!(fs::metadata(&blob).unwrap().nlink(), 2);
            fs::remove_file(&alias).unwrap();
            fs::set_permissions(&blob, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
    assert_eq!(fs::metadata(&blob).unwrap().mode() & 0o777, 0o644);
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read_all(&store, &saved), bytes);
}

#[test]
fn pinned_directory_survives_root_path_replacement() {
    let (temporary, path, store) = setup();
    let first = store.put(b"before".as_slice(), MEDIA_TYPE, 100).unwrap();
    let moved = temporary.path().join("moved-blobs");
    fs::rename(&path, &moved).unwrap();
    private_directory(&path);
    let second = store.put(b"after".as_slice(), MEDIA_TYPE, 100).unwrap();
    assert_eq!(read_all(&store, &first), b"before");
    assert_eq!(read_all(&store, &second), b"after");
    assert!(entries(&path).is_empty());
    let mut expected = vec![first.sha256.clone(), second.sha256.clone()];
    expected.sort();
    assert_eq!(entries(&moved), expected);
    let replacement = BlobStore::open(&path).unwrap();
    assert!(matches!(
        replacement.open_reader(&first),
        Err(StoreError::NotFound { .. })
    ));
    let reopened = BlobStore::open(&moved).unwrap();
    assert_eq!(read_all(&reopened, &second), b"after");
}

#[test]
fn directory_blob_paths_are_rejected_without_replacement() {
    let (_temporary, path, store) = setup();
    let expected = reference(b"not a regular file");
    let blob = path.join(&expected.sha256);
    private_directory(&blob);
    assert!(matches!(
        store.open_reader(&expected),
        Err(StoreError::Invalid(_))
    ));
    assert!(
        store
            .put(b"not a regular file".as_slice(), MEDIA_TYPE, 100)
            .is_err()
    );
    assert!(blob.is_dir());
    assert!(entries(&blob).is_empty());
    assert_eq!(entries(&path), [expected.sha256]);
}

#[test]
fn concurrent_same_hash_puts_publish_one_complete_file() {
    let (_temporary, path, store) = setup();
    let bytes = Arc::new(vec![b'z'; 300_003]);
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            let bytes = Arc::clone(&bytes);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let store = BlobStore::open(path).unwrap();
                barrier.wait();
                store
                    .put(bytes.as_slice(), MEDIA_TYPE, bytes.len() as u64)
                    .unwrap()
            })
        })
        .collect();
    let expected = reference(&bytes);
    for handle in handles {
        assert_eq!(handle.join().unwrap(), expected);
    }
    assert_eq!(entries(&path), std::slice::from_ref(&expected.sha256));
    assert_eq!(read_all(&store, &expected), *bytes);
    assert_eq!(fs::metadata(path.join(expected.sha256)).unwrap().nlink(), 1);
}

#[test]
fn abrupt_process_exit_leaves_only_an_unpublished_partial() {
    let (_temporary, path, store) = setup();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "abrupt_writer_process_helper"])
        .env("STRAPON_BLOB_CRASH_TEST_DIRECTORY", &path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(73),
        "child failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let before = entries(&path);
    assert_eq!(before.len(), 1);
    assert!(before[0].starts_with(".partial-"));
    assert_eq!(
        fs::read(path.join(&before[0])).unwrap(),
        b"interrupted write"
    );
    let expected = reference(b"interrupted write");
    assert!(matches!(
        store.open_reader(&expected),
        Err(StoreError::NotFound { .. })
    ));
    let reopened = BlobStore::open(&path).unwrap();
    assert_eq!(entries(&path), before);
    let saved = reopened
        .put(b"interrupted write".as_slice(), MEDIA_TYPE, 100)
        .unwrap();
    assert_eq!(saved, expected);
    assert_eq!(read_all(&reopened, &saved), b"interrupted write");
    let mut after = before;
    after.push(saved.sha256);
    after.sort();
    assert_eq!(entries(&path), after);
}

#[test]
#[ignore = "subprocess helper for abrupt_process_exit_leaves_only_an_unpublished_partial"]
fn abrupt_writer_process_helper() {
    let Some(path) = std::env::var_os("STRAPON_BLOB_CRASH_TEST_DIRECTORY") else {
        return;
    };
    let store = BlobStore::open(path).unwrap();
    struct ExitBeforeEof(bool);
    impl Read for ExitBeforeEof {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.0 {
                // Exit bypasses destructors, as a killed writer would. It avoids
                // creating a core dump or depending on signal timing.
                std::process::exit(73);
            }
            self.0 = true;
            let bytes = b"interrupted write";
            buffer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }
    store.put(ExitBeforeEof(false), MEDIA_TYPE, 100).unwrap();
    panic!("writer unexpectedly reached EOF");
}

#[test]
fn section_repair_replaces_only_the_damaged_private_inode() {
    let (root, path, store) = setup();
    let text = "trusted instructions";
    let saved = store.put_section(text).unwrap();
    let file = path.join(&saved.sha256);
    let first = fs::metadata(&file).unwrap().ino();
    assert_eq!(store.put_section(text).unwrap(), saved);
    assert_eq!(fs::metadata(&file).unwrap().ino(), first);
    fs::write(&file, b"bad").unwrap();
    let mut reader = fs::File::open(&file).unwrap();
    // Giving the ordinary uploader a section media type grants no repair.
    assert!(matches!(
        store.put(text.as_bytes(), &saved.media_type, 100),
        Err(StoreError::Corrupt(_))
    ));
    let different = store.put_section("new instructions").unwrap();
    assert_ne!(different.sha256, saved.sha256);
    assert_eq!(fs::read(&file).unwrap(), b"bad");
    assert_eq!(store.put_section(text).unwrap(), saved);
    assert_ne!(fs::metadata(&file).unwrap().ino(), first);
    assert_eq!(read_all(&store, &saved), text.as_bytes());
    let mut old = String::new();
    reader.read_to_string(&mut old).unwrap();
    assert_eq!(old, "bad");

    let target = root.path().join("outside");
    fs::rename(&file, &target).unwrap();
    fs::write(&target, "untouched").unwrap();
    symlink(&target, &file).unwrap();
    assert!(store.put_section(text).is_err());
    assert_eq!(fs::read_link(&file).unwrap(), target);
    fs::remove_file(&file).unwrap();
    fs::hard_link(&target, &file).unwrap();
    assert!(store.put_section(text).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"untouched");
    assert_eq!(entries(&path).len(), 2);
}

#[test]
fn concurrent_section_repairs_publish_one_complete_copy() {
    let (_root, path, store) = setup();
    let text = "restore this text".repeat(5000);
    let saved = store.put_section(&text).unwrap();
    fs::write(path.join(&saved.sha256), "damaged").unwrap();
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                barrier.wait();
                assert_eq!(store.put_section(&text).unwrap(), saved);
                assert_eq!(read_all(&store, &saved), text.as_bytes());
            });
        }
    });
    assert_eq!(entries(&path), [saved.sha256]);
}
