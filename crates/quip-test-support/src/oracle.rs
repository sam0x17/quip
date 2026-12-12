//! Oracles over files and directories: what a crash may and may not leave.

use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// Asserts that `path` holds exactly one of the `allowed` documents and
/// returns the index of the one it holds.
pub fn assert_bytes_one_of(path: &Path, allowed: &[&[u8]]) -> usize {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("cannot read {path:?}: {error}"));
    if let Some(index) = allowed.iter().position(|document| *document == bytes) {
        return index;
    }
    let summary: Vec<String> = allowed
        .iter()
        .enumerate()
        .map(|(index, document)| {
            let common = document
                .iter()
                .zip(&bytes)
                .take_while(|(left, right)| left == right)
                .count();
            format!(
                "#{index}: {} bytes, first difference at byte {common}",
                document.len()
            )
        })
        .collect();
    panic!(
        "{path:?} holds {} bytes that match none of the allowed documents ({}): {:?}",
        bytes.len(),
        summary.join("; "),
        String::from_utf8_lossy(&bytes[..bytes.len().min(256)])
    );
}

/// Asserts that `dir` holds no visible temporary of `final_name`.
///
/// Atomic writers create `.<final_name>.<id>.tmp` and rename it over
/// `final_name`; an interrupted writer may leave that hidden file behind. Any
/// other entry whose name contains `final_name`, or that ends in `.tmp`, is a
/// temporary a reader could mistake for the document and fails the check.
pub fn assert_no_visible_temporary(dir: &Path, final_name: &str) {
    let hidden = format!(".{final_name}.");
    let mut visible = Vec::new();
    for entry in fs::read_dir(dir).unwrap_or_else(|error| panic!("cannot list {dir:?}: {error}")) {
        let name = entry.expect("directory entry").file_name();
        let name = name.to_string_lossy();
        if name == final_name || (name.starts_with(&hidden) && name.ends_with(".tmp")) {
            continue;
        }
        if name.contains(final_name) || name.ends_with(".tmp") {
            visible.push(name.into_owned());
        }
    }
    visible.sort();
    assert!(
        visible.is_empty(),
        "{dir:?} holds visible temporaries of {final_name}: {visible:?}"
    );
}

/// What a snapshot records about a file system entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A regular file's length and SHA-256.
    File {
        /// Length in bytes.
        len: u64,
        /// SHA-256 of the contents.
        sha256: [u8; 32],
    },
    /// A directory; its contents are separate entries.
    Directory,
    /// A symbolic link and its target, which is not followed.
    Symlink(PathBuf),
    /// A socket, FIFO or device.
    Other,
}

/// One entry of a [`DirSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The kind and contents.
    pub kind: EntryKind,
    /// Permission bits, including setuid, setgid and sticky.
    pub mode: u32,
    /// The inode number: a replaced file has a new one.
    pub inode: u64,
}

/// The bytes, modes and inodes of a directory tree, keyed by path relative to
/// its root (the root itself is the empty path).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirSnapshot {
    /// Entries by relative path.
    pub entries: BTreeMap<PathBuf, Entry>,
}

impl DirSnapshot {
    /// Records `root` and everything below it, without following symbolic
    /// links. Panics if an entry disappears between being listed and being
    /// read. It does not detect other concurrent changes: a file modified
    /// while it is read is hashed as read, so capture a tree only when nothing
    /// is writing to it.
    pub fn capture(root: &Path) -> Self {
        let mut snapshot = Self::default();
        snapshot.visit(root, PathBuf::new());
        snapshot
    }

    fn visit(&mut self, path: &Path, relative: PathBuf) {
        let metadata = fs::symlink_metadata(path)
            .unwrap_or_else(|error| panic!("cannot inspect {path:?}: {error}"));
        let kind = if metadata.is_dir() {
            let mut children: Vec<_> = fs::read_dir(path)
                .unwrap_or_else(|error| panic!("cannot list {path:?}: {error}"))
                .map(|entry| entry.expect("directory entry").file_name())
                .collect();
            children.sort();
            for child in children {
                self.visit(&path.join(&child), relative.join(&child));
            }
            EntryKind::Directory
        } else if metadata.is_symlink() {
            EntryKind::Symlink(fs::read_link(path).expect("symbolic link target"))
        } else if metadata.is_file() {
            let mut file =
                File::open(path).unwrap_or_else(|error| panic!("cannot open {path:?}: {error}"));
            let mut hasher = Sha256::new();
            let mut buffer = vec![0; 64 * 1024];
            let mut len = 0;
            loop {
                let read = file
                    .read(&mut buffer)
                    .unwrap_or_else(|error| panic!("cannot read {path:?}: {error}"));
                if read == 0 {
                    break;
                }
                len += read as u64;
                hasher.update(&buffer[..read]);
            }
            EntryKind::File {
                len,
                sha256: hasher.finalize().into(),
            }
        } else {
            EntryKind::Other
        };
        self.entries.insert(
            relative,
            Entry {
                kind,
                mode: metadata.permissions().mode() & 0o7777,
                inode: metadata.ino(),
            },
        );
    }

    /// The entry at `relative`, if any.
    pub fn get(&self, relative: impl AsRef<Path>) -> Option<&Entry> {
        self.entries.get(relative.as_ref())
    }

    /// What changed between this snapshot and a later one.
    pub fn diff(&self, later: &Self) -> SnapshotDiff {
        let mut diff = SnapshotDiff::default();
        for (path, entry) in &self.entries {
            match later.entries.get(path) {
                None => diff.removed.push(path.clone()),
                Some(other) if other != entry => diff.changed.push(path.clone()),
                Some(_) => {}
            }
        }
        diff.added = later
            .entries
            .keys()
            .filter(|path| !self.entries.contains_key(*path))
            .cloned()
            .collect();
        diff
    }

    /// Panics, listing the differences, unless `later` equals this snapshot.
    pub fn assert_unchanged(&self, later: &Self) {
        let diff = self.diff(later);
        assert!(diff.is_empty(), "directory tree changed: {diff:?}");
    }
}

/// Relative paths that differ between two snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotDiff {
    /// Present only in the later snapshot.
    pub added: Vec<PathBuf>,
    /// Present only in the earlier snapshot.
    pub removed: Vec<PathBuf>,
    /// Present in both with different contents, kind, mode or inode.
    pub changed: Vec<PathBuf>,
}

impl SnapshotDiff {
    /// Whether nothing differs.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// Drops differences at or below each of `paths`, for files a test
    /// expects to change.
    pub fn ignoring(mut self, paths: &[&str]) -> Self {
        let keep = |path: &PathBuf| !paths.iter().any(|ignored| path.starts_with(ignored));
        self.added.retain(keep);
        self.removed.retain(keep);
        self.changed.retain(keep);
        self
    }
}
