#![cfg(feature = "server")]

use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use strapon_runtime::{RuntimePaths, StateGuard};
use strapon_types::CommandId;
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    paths: RuntimePaths,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let config = root.path().join("config");
        for directory in [&state, &config] {
            fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
        }
        let paths = RuntimePaths::new(state, config).unwrap();
        Self { root, paths }
    }

    fn interrupted_binding() -> Self {
        let fixture = Self::new();
        drop(StateGuard::acquire(&fixture.paths).unwrap());
        fs::remove_file(fixture.binding()).unwrap();
        fixture
    }

    fn binding(&self) -> PathBuf {
        self.paths.state.join("binding.json")
    }

    fn lock(&self) -> PathBuf {
        self.paths.state.join("daemon.lock")
    }

    fn temporary(&self) -> PathBuf {
        self.paths
            .state
            .join(format!("binding.{}.tmp", CommandId::new()))
    }

    fn assert_rejected_preserving(&self, files: &[&Path]) {
        let before: Vec<_> = files.iter().map(|path| fs::read(path).unwrap()).collect();
        let lock_before = fs::read(self.lock()).unwrap();
        assert!(StateGuard::acquire(&self.paths).is_err());
        assert!(!self.binding().exists());
        assert_eq!(fs::read(self.lock()).unwrap(), lock_before);
        for (path, bytes) in files.iter().zip(before) {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }
}

fn private_file(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn recovers_owned_binding_temporaries_after_interrupted_creation() {
    let fixture = Fixture::interrupted_binding();
    let first = fixture.temporary();
    let second = fixture.temporary();
    private_file(&first, b"{\"application\":");
    private_file(&second, b"");

    let guard = StateGuard::acquire(&fixture.paths).unwrap();
    assert!(!first.exists());
    assert!(!second.exists());
    let binding: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.binding()).unwrap()).unwrap();
    assert_eq!(binding["application"], "strapon");
    assert_eq!(binding["version"], 1);
    assert_eq!(binding["state"], fixture.paths.state.to_str().unwrap());
    assert_eq!(binding["config"], fixture.paths.config.to_str().unwrap());
    assert_eq!(guard.paths.state, fixture.paths.state);
    drop(guard);
    drop(StateGuard::acquire(&fixture.paths).unwrap());
}

#[test]
fn unrelated_file_prevents_all_temporary_cleanup() {
    let fixture = Fixture::interrupted_binding();
    let temporary = fixture.temporary();
    let unrelated = fixture.paths.state.join("personal-notes.txt");
    private_file(&temporary, b"partial binding");
    private_file(&unrelated, b"must survive");

    fixture.assert_rejected_preserving(&[&temporary, &unrelated]);
}

#[test]
fn unmarked_lock_does_not_authorize_temporary_cleanup() {
    let fixture = Fixture::new();
    let temporary = fixture.temporary();
    private_file(&fixture.lock(), b"");
    private_file(&temporary, b"unowned data despite canonical filename");

    fixture.assert_rejected_preserving(&[&temporary]);
}

#[test]
fn interrupted_ownership_marker_recovers_before_any_binding_files_exist() {
    let fixture = Fixture::interrupted_binding();
    let marker = fs::read(fixture.lock()).unwrap();
    for length in 0..marker.len() {
        fs::write(fixture.lock(), &marker[..length]).unwrap();
        drop(StateGuard::acquire(&fixture.paths).unwrap());
        assert_eq!(fs::read(fixture.lock()).unwrap(), marker);
        assert!(fixture.binding().is_file());
        fs::remove_file(fixture.binding()).unwrap();
    }
}

#[test]
fn partial_ownership_marker_does_not_authorize_temporary_cleanup() {
    let fixture = Fixture::interrupted_binding();
    let marker = fs::read(fixture.lock()).unwrap();
    fs::write(fixture.lock(), &marker[..marker.len() / 2]).unwrap();
    let temporary = fixture.temporary();
    private_file(&temporary, b"unowned data");

    fixture.assert_rejected_preserving(&[&temporary]);
}

#[test]
fn unknown_lock_marker_is_preserved() {
    let fixture = Fixture::new();
    private_file(&fixture.lock(), b"a different application's lock");

    fixture.assert_rejected_preserving(&[]);
}

#[test]
fn malformed_temporary_name_prevents_all_cleanup() {
    for name in [
        "binding.not-a-uuid.tmp",
        "binding.01937CD0-6280-7000-8000-000000000001.tmp",
        "binding.01937cd0628070008000000000000001.tmp",
    ] {
        let fixture = Fixture::interrupted_binding();
        let temporary = fixture.temporary();
        let malformed = fixture.paths.state.join(name);
        private_file(&temporary, b"partial binding");
        private_file(&malformed, b"unrecognized filename");

        fixture.assert_rejected_preserving(&[&temporary, &malformed]);
    }
}

#[test]
fn symlink_temporary_is_rejected_without_removing_link_or_target() {
    let fixture = Fixture::interrupted_binding();
    let temporary = fixture.temporary();
    let link = fixture.temporary();
    let target = fixture.root.path().join("unrelated-target");
    private_file(&temporary, b"partial binding");
    private_file(&target, b"must survive");
    symlink(&target, &link).unwrap();

    fixture.assert_rejected_preserving(&[&temporary, &target]);
    assert_eq!(fs::read_link(&link).unwrap(), target);
}

#[test]
fn nonprivate_temporary_prevents_all_cleanup() {
    let fixture = Fixture::interrupted_binding();
    let temporary = fixture.temporary();
    let nonprivate = fixture.temporary();
    private_file(&temporary, b"partial binding");
    private_file(&nonprivate, b"public data");
    fs::set_permissions(&nonprivate, fs::Permissions::from_mode(0o644)).unwrap();

    fixture.assert_rejected_preserving(&[&temporary, &nonprivate]);
    assert_eq!(
        fs::metadata(&nonprivate).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn directory_named_as_temporary_prevents_all_cleanup() {
    let fixture = Fixture::interrupted_binding();
    let temporary = fixture.temporary();
    let directory = fixture.temporary();
    private_file(&temporary, b"partial binding");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let child = directory.join("keep.txt");
    private_file(&child, b"must survive");

    fixture.assert_rejected_preserving(&[&temporary, &child]);
    assert!(directory.is_dir());
}

#[test]
fn competing_acquire_cannot_cleanup_while_owner_holds_lock() {
    let fixture = Fixture::new();
    let owner = StateGuard::acquire(&fixture.paths).unwrap();
    fs::remove_file(fixture.binding()).unwrap();
    let temporary = fixture.temporary();
    private_file(&temporary, b"owner is still writing");

    fixture.assert_rejected_preserving(&[&temporary]);
    drop(owner);
    let recovered = StateGuard::acquire(&fixture.paths).unwrap();
    assert!(!temporary.exists());
    assert!(fixture.binding().is_file());
    drop(recovered);
}
