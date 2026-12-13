use quip_test_support::dirs::{RuntimeDirs, assert_outside_live_installation};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    panic,
    path::{Path, PathBuf},
};

#[test]
fn runtime_dirs_are_private_canonical_and_removed_on_drop() {
    let dirs = RuntimeDirs::new("self-check");
    let root = dirs.path().to_owned();
    assert_eq!(root, fs::canonicalize(dirs.root.path()).unwrap());
    assert!(root.starts_with(fs::canonicalize("/tmp").unwrap()));
    let name = root.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("quip-self-check-"), "{name}");
    assert_eq!(dirs.state, root.join("state"));
    assert_eq!(dirs.config, root.join("config"));
    assert_eq!(dirs.cwd, root.join("project with spaces"));
    for path in [&root, &dirs.state, &dirs.config, &dirs.cwd] {
        let metadata = fs::metadata(path).unwrap();
        assert!(metadata.is_dir(), "{path:?}");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700, "{path:?}");
    }
    drop(dirs);
    assert!(!root.exists());
}

#[test]
fn runtime_dirs_can_live_on_another_volume() {
    let volume = tempfile::Builder::new()
        .prefix("quip-volume-")
        .tempdir_in("/tmp")
        .unwrap();
    let dirs = RuntimeDirs::on(volume.path(), "elsewhere");
    assert!(
        dirs.state
            .starts_with(fs::canonicalize(volume.path()).unwrap())
    );
}

#[test]
fn paths_in_the_home_directory_or_a_live_installation_are_refused() {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    if home == Path::new("/") {
        return;
    }
    for path in [
        home.join(".local/share/quip/journal.sqlite3"),
        home.join(".quip"),
        home.join("anything"),
    ] {
        let result = panic::catch_unwind(|| assert_outside_live_installation(&path));
        assert!(result.is_err(), "{path:?} must be refused");
    }
    assert_outside_live_installation(Path::new("/tmp/quip-not-a-live-installation"));
}
