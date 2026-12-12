//! Private runtime directories for daemon and CLI fixtures.
//!
//! Fixture state never lives in the developer's home directory or a live
//! installation's state or config directory. Roots live under `/tmp`, which
//! keeps Unix socket paths short on macOS.

use std::{
    env,
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

/// A private temporary root with `state`, `config` and a working directory
/// whose name contains spaces.
///
/// Every path is canonical (on macOS `/tmp` resolves to `/private/tmp`), and
/// every directory has mode 0700. Dropping the value removes the tree.
#[derive(Debug)]
pub struct RuntimeDirs {
    /// The temporary root; removed on drop.
    pub root: TempDir,
    /// `<root>/state`, for `--state-dir` or `QUIP_HOME`.
    pub state: PathBuf,
    /// `<root>/config`, for `--config-dir` or `QUIP_CONFIG_HOME`.
    pub config: PathBuf,
    /// `<root>/project with spaces`, the session working directory.
    pub cwd: PathBuf,
}

impl RuntimeDirs {
    /// Creates `/tmp/quip-<prefix>-XXXX`.
    pub fn new(prefix: &str) -> Self {
        Self::on(Path::new("/tmp"), prefix)
    }

    /// Creates `<volume>/quip-<prefix>-XXXX`, for example on a small volume.
    pub fn on(volume: &Path, prefix: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix(&format!("quip-{prefix}-"))
            .tempdir_in(volume)
            .unwrap_or_else(|error| panic!("cannot create a fixture root in {volume:?}: {error}"));
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))
            .expect("fixture root permissions");
        let base = fs::canonicalize(root.path()).expect("canonical fixture root");
        assert_outside_live_installation(&base);
        let make = |name: &str| {
            let path = base.join(name);
            DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap_or_else(|error| panic!("cannot create {path:?}: {error}"));
            path
        };
        Self {
            state: make("state"),
            config: make("config"),
            cwd: make("project with spaces"),
            root,
        }
    }

    /// The canonical root directory.
    pub fn path(&self) -> &Path {
        self.state.parent().expect("state has a parent")
    }
}

/// Panics if `path` is inside the developer's home directory or inside the
/// state or config directory that `quip` would resolve for a live
/// installation (`QUIP_HOME`, `QUIP_CONFIG_HOME`, their `STRAPON_*`
/// predecessors and the home defaults).
///
/// Both sides are compared through the symlinks above them, including for
/// a path that does not exist yet, so a home reached through a symlink
/// (`/tmp` is `/private/tmp` on macOS) is still refused.
pub fn assert_outside_live_installation(path: &Path) {
    let path = resolved(path);
    for protected in protected_roots() {
        assert!(
            !path.starts_with(&protected),
            "fixture path {path:?} is inside {protected:?}; fixtures must never use a live \
             installation or the home directory"
        );
    }
}

fn protected_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut add = |path: PathBuf| {
        if path.as_os_str().is_empty() || path == Path::new("/") {
            return;
        }
        roots.push(resolved(&path));
    };
    for name in [
        "QUIP_HOME",
        "QUIP_CONFIG_HOME",
        "STRAPON_HOME",
        "STRAPON_CONFIG_HOME",
    ] {
        if let Some(value) = env::var_os(name) {
            add(PathBuf::from(value));
        }
    }
    if let Some(home) = env::var_os("HOME").filter(|home| !home.is_empty()) {
        let home = PathBuf::from(home);
        for relative in [
            ".local/share/quip",
            ".quip",
            ".local/share/strapon",
            ".strapon",
        ] {
            add(home.join(relative));
        }
        add(home);
    }
    roots
}

/// `path` with its longest existing ancestor made canonical and the rest
/// appended, so a path that does not exist yet is spelled as its existing
/// parent is. A path with no existing ancestor, or whose missing part ends
/// in `..`, keeps its own spelling.
fn resolved(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(existing) {
            return rest
                .iter()
                .rev()
                .fold(canonical, |resolved, name| resolved.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_path_is_spelled_through_the_symlinks_above_it() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical = fs::canonicalize(&real).unwrap();
        assert_eq!(
            resolved(&link.join("missing/file")),
            canonical.join("missing/file")
        );
        assert_eq!(resolved(&link), canonical);
        assert_eq!(
            resolved(Path::new("relative/missing")),
            Path::new("relative/missing")
        );
    }
}
