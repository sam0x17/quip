use super::*;

#[test]
fn state_guard_releases_the_lock_while_a_duplicate_descriptor_is_open() {
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let inherited = guard._lock.file.try_clone().unwrap();
    assert!(StateGuard::acquire(&paths).is_err());

    drop(guard);
    let next = StateGuard::acquire(&paths).unwrap();

    drop(inherited);
    assert!(StateGuard::acquire(&paths).is_err());
    drop(next);
}

#[test]
fn complete_marker_still_requires_lock_and_directory_sync_before_binding() {
    let root = tempfile::tempdir().unwrap();
    let mut lock = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(root.path().join("daemon.lock"))
        .unwrap();
    // Simulate a process that wrote all bytes but stopped before either fsync.
    lock.write_all(LOCK_OWNER).unwrap();
    let mut synced_directory = Vec::new();
    persist_lock_owner(&mut lock, root.path(), LOCK_OWNER, &mut |file| {
        synced_directory.push(file.metadata()?.is_dir());
        Ok(())
    })
    .unwrap();
    assert_eq!(synced_directory, [false, true]);
}

#[test]
fn persists_each_ancestor_before_creating_the_next_directory() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = first.join("second");
    let leaf = second.join("state");
    let mut synchronized = Vec::new();

    create_private_directories(&leaf, &mut |directory| {
        synchronized.push(directory.to_owned());
        if directory == root.path().parent().unwrap() {
            assert!(!first.exists());
        } else if directory == root.path() {
            assert!(first.is_dir());
            assert!(!second.exists());
        } else if directory == first {
            assert!(second.is_dir());
            assert!(!leaf.exists());
        } else {
            assert_eq!(directory, second);
            assert!(leaf.is_dir());
        }
        Ok(())
    })
    .unwrap();

    assert_eq!(
        synchronized,
        [root.path().parent().unwrap(), root.path(), &first, &second]
    );
    for directory in [&first, &second, &leaf] {
        assert_eq!(
            fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn interrupted_parent_sync_is_retried_before_creating_descendants() {
    let root = tempfile::tempdir().unwrap();
    let ancestor = root.path().join("ancestor");
    let leaf = ancestor.join("state");
    let result = create_private_directories(&leaf, &mut |directory| {
        if directory == root.path() {
            return Err(io::Error::other("injected parent fsync failure"));
        }
        Ok(())
    });
    assert!(result.is_err());
    assert!(ancestor.is_dir());
    assert!(!leaf.exists());

    let mut synchronized = Vec::new();
    create_private_directories(&leaf, &mut |directory| {
        synchronized.push(directory.to_owned());
        if synchronized.len() == 1 {
            assert_eq!(directory, root.path());
            assert!(!leaf.exists());
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(synchronized, [root.path(), &ancestor]);
    assert!(leaf.is_dir());
}
