//! Identity checks for an executable and the files its arguments name.
//!
//! A caller records a [`LaunchFile`] for each file when the user approves a
//! launch: the path the launch names and the [`FileIdentity`] of the file that
//! path leads to. It gives the list to the MCP or extension host, which calls
//! [`verify`] immediately before each spawn and refuses to start the process
//! when any path leads elsewhere or any file differs. A file whose status is
//! unchanged costs resolving its path, one `open` and one `fstat`; any other
//! file is read again and compared by content.

use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File, Metadata, OpenOptions},
    hash::{Hash, Hasher},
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
/// name the same canonical path with the same bytes and status; equality and
/// hashing leave out `racy`, which only tells [`verify`] how to check.
#[derive(Clone, Debug)]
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

impl FileIdentity {
    /// Every field but `racy`, so two hashes of an unchanged file are equal
    /// whether or not the first one fell inside the racy window.
    fn key(&self) -> (&Path, u64, &[u8; 32], u64, u64, i128, i128) {
        (
            &self.path,
            self.size,
            &self.sha256,
            self.dev,
            self.ino,
            self.mtime_ns,
            self.ctime_ns,
        )
    }
}

impl PartialEq for FileIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for FileIdentity {}

impl Hash for FileIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

/// One file a launch opens: the path the launch gives the process, and the
/// identity of the file that path led to when the user approved the launch.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LaunchFile {
    /// Absolute path as the launch names it: the executable, or an argument
    /// joined to the working directory. It may pass through symlinks, such as
    /// a virtual environment's `bin/python`, but [`verify`] requires it to
    /// lead to `identity.path` still.
    pub path: PathBuf,
    pub identity: FileIdentity,
}

impl LaunchFile {
    /// Hashes the file `path` leads to with [`digest_file`] and keeps `path`
    /// as the launch names it.
    pub fn digest(path: &Path, max: u64) -> Result<Self, LaunchCheckError> {
        Ok(Self {
            path: path.to_path_buf(),
            identity: digest_file(path, max)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LaunchCheckError {
    /// The first file given to [`verify`] no longer matches.
    #[error("executable changed since it was trusted")]
    ExecutableChanged,
    /// A later file given to [`verify`] no longer matches. The path is the
    /// one the launch names.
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

/// Checks that each path still leads to its identity's canonical path and
/// that the file there still matches the identity. The first file is the
/// executable and the others are files its arguments name; the order only
/// decides which error a mismatch returns. A path whose symlinks now lead
/// elsewhere, a missing file, a symlink in place of the file, another file
/// type or other content fails as a change. A path that cannot be resolved,
/// opened or read for another reason fails as
/// [`LaunchCheckError::Unreadable`].
pub fn verify(files: &[LaunchFile]) -> Result<(), LaunchCheckError> {
    verify_with(files, hash)
}

/// Checks that `files` can describe a launch of `executable` with `args` in
/// `cwd`: empty, or the executable's own path first and then arguments joined
/// to `cwd`, with every path absolute. The hosts refuse a launch whose list
/// fails this, because [`verify`] would otherwise check a file the process is
/// never given.
pub(crate) fn check_launch(
    files: &[LaunchFile],
    executable: &Path,
    args: &[OsString],
    cwd: &Path,
) -> Result<(), &'static str> {
    if files
        .iter()
        .any(|file| !file.path.is_absolute() || !file.identity.path.is_absolute())
    {
        return Err("verified files must have absolute paths");
    }
    let Some((first, referenced)) = files.split_first() else {
        return Ok(());
    };
    if first.path != executable {
        return Err("the first verified file must be the executable");
    }
    if !referenced
        .iter()
        .all(|file| args.iter().any(|arg| cwd.join(arg) == file.path))
    {
        return Err("each later verified file must be an argument joined to the working directory");
    }
    Ok(())
}

fn verify_with(
    files: &[LaunchFile],
    mut rehash: impl FnMut(&File, u64) -> io::Result<Option<[u8; 32]>>,
) -> Result<(), LaunchCheckError> {
    for (index, file) in files.iter().enumerate() {
        if !matches(file, &mut rehash)? {
            return Err(if index == 0 {
                LaunchCheckError::ExecutableChanged
            } else {
                LaunchCheckError::ReferencedChanged(file.path.components().collect())
            });
        }
    }
    Ok(())
}

/// Whether the launch file still leads to the file its identity describes.
/// A failure that says nothing about the file, such as a denied permission,
/// too many open files or an I/O error, is `Unreadable` rather than a change.
fn matches(
    launch: &LaunchFile,
    rehash: &mut impl FnMut(&File, u64) -> io::Result<Option<[u8; 32]>>,
) -> Result<bool, LaunchCheckError> {
    let identity = &launch.identity;
    let unreadable = |path: &Path, error: io::Error| LaunchCheckError::Unreadable {
        path: path.to_path_buf(),
        kind: error.kind(),
    };
    // A symlink on the way, or the path itself, can be pointed at another
    // file after the approval, so the path must still lead to the file that
    // was hashed. The open below then refuses a symlink put in its place.
    match fs::canonicalize(&launch.path) {
        Ok(path) if path == identity.path => {}
        Ok(_) => return Ok(false),
        Err(error) if gone(&error) => return Ok(false),
        Err(error) => return Err(unreadable(&launch.path, error)),
    }
    let file = match open(&identity.path) {
        Ok(file) => file,
        Err(error) if gone(&error) => return Ok(false),
        Err(error) => return Err(unreadable(&identity.path, error)),
    };
    let metadata = file
        .metadata()
        .map_err(|error| unreadable(&identity.path, error))?;
    if !metadata.is_file() || metadata.len() != identity.size {
        return Ok(false);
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
        return Ok(true);
    }
    rehash(&file, identity.size)
        .map(|sha256| sha256 == Some(identity.sha256))
        .map_err(|error| unreadable(&identity.path, error))
}

/// Whether resolving or opening a path failed because the file is no longer
/// there as a regular file: it is missing, a directory on the way is not one,
/// a symlink stands in its place, or it is now a socket or a device.
fn gone(error: &io::Error) -> bool {
    use rustix::io::Errno;
    matches!(
        Errno::from_io_error(error),
        Some(Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::NXIO | Errno::OPNOTSUPP)
    )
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
