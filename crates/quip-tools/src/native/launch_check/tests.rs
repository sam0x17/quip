use super::*;
use std::{
    os::unix::fs::symlink,
    slice,
    thread::sleep,
    time::{Duration, SystemTime},
};

/// Verifies one file and counts how often it was read again.
fn counted(identity: &FileIdentity) -> (Result<(), LaunchCheckError>, usize) {
    let mut reads = 0;
    let result = verify_with(slice::from_ref(identity), |file, size| {
        reads += 1;
        hash(file, size)
    });
    (result, reads)
}

/// The identity of a file written just now, as if it had been hashed after
/// the racy window.
fn settled(path: &Path) -> FileIdentity {
    let mut identity = digest_file(path, 1024).unwrap();
    assert!(
        identity.racy,
        "a file written just now is in the racy window"
    );
    identity.racy = false;
    identity
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn set_modified(path: &Path, time: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[test]
fn an_identity_records_the_canonical_path_size_and_digest() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let identity = digest_file(&path, 1024).unwrap();
    assert_eq!(identity.path, fs::canonicalize(&path).unwrap());
    assert_eq!(identity.size, 17);
    assert_eq!(
        identity.sha256,
        <[u8; 32]>::from(Sha256::digest(b"#!/bin/sh\nexit 0\n"))
    );
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(
        (identity.dev, identity.ino),
        (metadata.dev(), metadata.ino())
    );
    assert!(identity.racy);

    // A symlink is resolved, so the identity names the file it leads to.
    let link = directory.path().join("link");
    symlink(&path, &link).unwrap();
    assert_eq!(digest_file(&link, 1024).unwrap(), identity);
}

#[test]
fn an_unchanged_file_passes_without_being_read_once_it_has_settled() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let mut identity = digest_file(&path, 1024).unwrap();
    // Inside the racy window the status proves nothing, so the file is read.
    assert_eq!(counted(&identity), (Ok(()), 1));
    identity.racy = false;
    assert_eq!(counted(&identity), (Ok(()), 0));
    assert_eq!(verify(&[identity.clone(), identity]), Ok(()));
}

#[test]
fn a_file_that_changed_long_before_it_was_hashed_is_checked_by_its_status() {
    let identity = digest_file(Path::new("/bin/sh"), 256 << 20).unwrap();
    assert!(!identity.racy);
    assert_eq!(counted(&identity), (Ok(()), 0));
}

#[test]
fn a_same_size_rewrite_that_keeps_the_modification_time_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let identity = settled(&path);
    let before = modified(&path);
    // Let a coarse filesystem clock move on, so the rewrite's status change
    // time differs from the one recorded.
    sleep(Duration::from_millis(50));
    fs::write(&path, b"#!/bin/sh\nexit 1\n").unwrap();
    set_modified(&path, before);
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(
        (metadata.ino(), metadata.len(), modified(&path)),
        (identity.ino, identity.size, before)
    );
    assert_eq!(
        counted(&identity),
        (Err(LaunchCheckError::ExecutableChanged), 1)
    );

    // The same bytes written back are the same identity again.
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    assert_eq!(counted(&identity), (Ok(()), 1));
}

#[test]
fn a_renamed_replacement_or_a_symlink_in_place_of_the_file_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server.sh");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    let identity = settled(&path);

    // Another file of the same size and modification time renamed over it.
    let other = directory.path().join("other");
    fs::write(&other, b"#!/bin/sh\nexit 1\n").unwrap();
    set_modified(&other, modified(&path));
    fs::rename(&other, &path).unwrap();
    assert_eq!(
        verify(slice::from_ref(&identity)),
        Err(LaunchCheckError::ExecutableChanged)
    );

    // A symlink to a file with the trusted content is not opened at all.
    let copy = directory.path().join("copy");
    fs::write(&copy, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::remove_file(&path).unwrap();
    symlink(&copy, &path).unwrap();
    assert_eq!(
        counted(&identity),
        (Err(LaunchCheckError::ExecutableChanged), 0)
    );
    let mut racy = identity.clone();
    racy.racy = true;
    assert_eq!(
        counted(&racy),
        (Err(LaunchCheckError::ExecutableChanged), 0)
    );

    // So is a missing file or a directory in its place.
    fs::remove_file(&path).unwrap();
    assert_eq!(
        verify(slice::from_ref(&identity)),
        Err(LaunchCheckError::ExecutableChanged)
    );
    fs::create_dir(&path).unwrap();
    assert_eq!(
        verify(slice::from_ref(&identity)),
        Err(LaunchCheckError::ExecutableChanged)
    );
}

#[test]
fn an_error_names_the_executable_or_the_referenced_file_that_changed() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("node");
    let script = directory.path().join("server.js");
    fs::write(&executable, b"interpreter").unwrap();
    fs::write(&script, b"console.log(1)").unwrap();
    let files = [settled(&executable), settled(&script)];
    assert_eq!(verify(&files), Ok(()));

    fs::write(&script, b"console.log(2)").unwrap();
    let error = verify(&files).unwrap_err();
    assert_eq!(
        error,
        LaunchCheckError::ReferencedChanged(files[1].path.clone())
    );
    assert_eq!(
        error.to_string(),
        format!(
            "referenced file {} changed since it was trusted",
            files[1].path.display()
        )
    );

    fs::write(&executable, b"interpreter 2").unwrap();
    let error = verify(&files).unwrap_err();
    assert_eq!(error, LaunchCheckError::ExecutableChanged);
    assert_eq!(error.to_string(), "executable changed since it was trusted");
}

#[test]
fn hashing_refuses_large_files_and_other_file_types() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server");
    fs::write(&path, [7; 4096]).unwrap();
    let canonical = fs::canonicalize(&path).unwrap();
    assert_eq!(
        digest_file(&path, 4095),
        Err(LaunchCheckError::TooLarge(canonical.clone()))
    );
    assert_eq!(digest_file(&path, 4096).unwrap().size, 4096);
    assert_eq!(
        digest_file(&path, 4095).unwrap_err().to_string(),
        format!("{} is too large to verify", canonical.display())
    );
    assert_eq!(
        digest_file(directory.path(), u64::MAX),
        Err(LaunchCheckError::NotRegular(
            fs::canonicalize(directory.path()).unwrap()
        ))
    );
    let missing = directory.path().join("missing");
    assert_eq!(
        digest_file(&missing, u64::MAX),
        Err(LaunchCheckError::Unreadable {
            path: missing,
            kind: io::ErrorKind::NotFound
        })
    );
}

#[test]
fn a_file_of_another_length_is_not_its_identity() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("server");
    fs::write(&path, b"abc").unwrap();
    let file = File::open(&path).unwrap();
    assert_eq!(hash(&file, 4).unwrap(), None);
    let file = File::open(&path).unwrap();
    assert_eq!(hash(&file, 2).unwrap(), None);
    let file = File::open(&path).unwrap();
    assert_eq!(hash(&file, 3).unwrap(), Some(Sha256::digest(b"abc").into()));
}
