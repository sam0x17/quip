//! Identity checks for an executable and the files its arguments name.
//!
//! A caller records a [`FileIdentity`] for each file when the user approves a
//! launch and gives the list to the MCP or extension host. The host calls
//! [`verify`] immediately before each spawn and refuses to start the process
//! when any file differs. A file whose status is unchanged costs one `open` and
//! `fstat`; any other file is read again and compared by content.

use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Filesystems with one- or two-second timestamps, and kernels that stamp
/// files from a coarse clock, can leave a file's status unchanged across a
/// rewrite this soon after its last change.
const RACY_WINDOW_NS: i128 = 2_000_000_000;
const READ_BUFFER_BYTES: usize = 64 * 1024;

/// The content and status of one file when it was hashed. Equal identities
/// name the same canonical path with the same bytes and status.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    /// Canonical path. [`verify`] opens it without following a final symlink.
    pub path: PathBuf,
    pub size: u64,
    pub sha256: [u8; 32],
    pub dev: u64,
    pub ino: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    /// The file's status changed less than two seconds before it was hashed,
    /// so a later write could leave the same status behind. [`verify`] reads
    /// such a file again every time instead of trusting its status.
    pub racy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LaunchCheckError {
    /// The first identity given to [`verify`] no longer matches its file.
    #[error("executable changed since it was trusted")]
    ExecutableChanged,
    /// A later identity given to [`verify`] no longer matches its file.
    #[error("referenced file {} changed since it was trusted", .0.display())]
    ReferencedChanged(PathBuf),
    #[error("{} is not a regular file", .0.display())]
    NotRegular(PathBuf),
    #[error("{} is too large to verify", .0.display())]
    TooLarge(PathBuf),
    #[error("{} changed while it was read", .0.display())]
    Unstable(PathBuf),
    #[error("cannot read {}: {kind}", path.display())]
    Unreadable { path: PathBuf, kind: io::ErrorKind },
}

/// Hashes the regular file at `path`, which may be at most `max` bytes, and
/// records its canonical path and status. A symlink is resolved first; the
/// identity names its target.
pub fn digest_file(path: &Path, max: u64) -> Result<FileIdentity, LaunchCheckError> {
    let unreadable = |path: &Path, error: io::Error| LaunchCheckError::Unreadable {
        path: path.to_path_buf(),
        kind: error.kind(),
    };
    let path = fs::canonicalize(path).map_err(|error| unreadable(path, error))?;
    let file = open(&path).map_err(|error| unreadable(&path, error))?;
    let before = file.metadata().map_err(|error| unreadable(&path, error))?;
    if !before.is_file() {
        return Err(LaunchCheckError::NotRegular(path));
    }
    if before.len() > max {
        return Err(LaunchCheckError::TooLarge(path));
    }
    let hashed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as i128);
    let sha256 = hash(&file, before.len()).map_err(|error| unreadable(&path, error))?;
    let after = file.metadata().map_err(|error| unreadable(&path, error))?;
    let Some(sha256) = sha256.filter(|_| status(&before) == status(&after)) else {
        return Err(LaunchCheckError::Unstable(path));
    };
    let (dev, ino, size, mtime_ns, ctime_ns) = status(&before);
    Ok(FileIdentity {
        path,
        size,
        sha256,
        dev,
        ino,
        mtime_ns,
        ctime_ns,
        racy: mtime_ns.max(ctime_ns) > hashed_at - RACY_WINDOW_NS,
    })
}

/// Checks that each file still matches its identity. The first identity is
/// the executable's and the others are files its arguments name; the order
/// only decides which error a mismatch returns. A missing file, a symlink in
/// place of the file, another file type or other content fails the check.
pub fn verify(files: &[FileIdentity]) -> Result<(), LaunchCheckError> {
    verify_with(files, hash)
}

fn verify_with(
    files: &[FileIdentity],
    mut rehash: impl FnMut(&File, u64) -> io::Result<Option<[u8; 32]>>,
) -> Result<(), LaunchCheckError> {
    for (index, identity) in files.iter().enumerate() {
        if !matches(identity, &mut rehash) {
            return Err(if index == 0 {
                LaunchCheckError::ExecutableChanged
            } else {
                LaunchCheckError::ReferencedChanged(identity.path.clone())
            });
        }
    }
    Ok(())
}

fn matches(
    identity: &FileIdentity,
    rehash: &mut impl FnMut(&File, u64) -> io::Result<Option<[u8; 32]>>,
) -> bool {
    let Ok(file) = open(&identity.path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if !metadata.is_file() || metadata.len() != identity.size {
        return false;
    }
    let recorded = (
        identity.dev,
        identity.ino,
        identity.size,
        identity.mtime_ns,
        identity.ctime_ns,
    );
    // Any write changes the status change time, so an unchanged status proves
    // unchanged content unless the identity was taken inside the racy window.
    if !identity.racy && status(&metadata) == recorded {
        return true;
    }
    matches!(rehash(&file, identity.size), Ok(Some(sha256)) if sha256 == identity.sha256)
}

/// Opens without following a final symlink and without waiting on a FIFO.
fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
}

/// The SHA-256 of the file's first `size` bytes, or `None` when the file does
/// not hold exactly `size` bytes.
fn hash(file: &File, size: u64) -> io::Result<Option<[u8; 32]>> {
    let mut hasher = Sha256::new();
    let mut reader = file.take(size.saturating_add(1));
    let mut buffer = vec![0; READ_BUFFER_BYTES];
    let mut total = 0_u64;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        total += count as u64;
        hasher.update(&buffer[..count]);
    }
    Ok((total == size).then(|| hasher.finalize().into()))
}

fn status(metadata: &Metadata) -> (u64, u64, u64, i128, i128) {
    let nanoseconds = |seconds: i64, nanoseconds: i64| {
        i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
    };
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        nanoseconds(metadata.mtime(), metadata.mtime_nsec()),
        nanoseconds(metadata.ctime(), metadata.ctime_nsec()),
    )
}

#[cfg(test)]
mod tests;
