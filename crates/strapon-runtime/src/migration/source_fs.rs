use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Read},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
};

use super::SourceProblem;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

pub(super) fn open_root(path: &Path) -> io::Result<OwnedFd> {
    Ok(open(path, DIRECTORY, Mode::empty())?)
}

pub(super) fn open_directory(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    Ok(openat(parent, name, DIRECTORY, Mode::empty())?)
}

pub(super) fn file_kind(directory: &OwnedFd, name: &OsStr) -> io::Result<Option<FileType>> {
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A shared budget counts every encountered name, including names we later skip.
pub(super) fn names(
    directory: &OwnedFd,
    remaining: &mut usize,
) -> io::Result<Vec<(OsString, FileType)>> {
    let mut rows = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        *remaining = remaining.checked_sub(1).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "migration directory entry limit exceeded",
            )
        })?;
        let kind = match entry.file_type() {
            FileType::Unknown => match file_kind(directory, OsStr::from_bytes(name.to_bytes()))? {
                Some(kind) => kind,
                None => continue,
            },
            kind => kind,
        };
        rows.push((OsStr::from_bytes(name.to_bytes()).to_owned(), kind));
    }
    rows.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    Ok(rows)
}

/// Read a single immutable snapshot and make sure its name still refers to the
/// same file. A growing file is never read past the original size.
/// Charge at least the original size even if reading, decoding, or parsing fails.
pub(super) fn snapshot(
    directory: &OwnedFd,
    name: &OsStr,
    max_bytes: usize,
    remaining: &mut usize,
) -> Result<Vec<u8>, SourceProblem> {
    let open_file = || {
        match file_kind(directory, name).map_err(|_| SourceProblem::Unreadable)? {
            Some(FileType::RegularFile) => {}
            Some(_) => return Err(SourceProblem::NotRegular),
            None => return Err(SourceProblem::Changed),
        }
        openat(
            directory,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|error| match error {
            rustix::io::Errno::NOENT => SourceProblem::Changed,
            rustix::io::Errno::LOOP => SourceProblem::NotRegular,
            _ => SourceProblem::Unreadable,
        })
    };
    let file = open_file()?;
    let before = file.metadata().map_err(|_| SourceProblem::Unreadable)?;
    if !before.is_file() {
        return Err(SourceProblem::NotRegular);
    }
    let length = usize::try_from(before.len()).map_err(|_| SourceProblem::ByteLimit)?;
    if length > max_bytes {
        return Err(SourceProblem::ByteLimit);
    }
    *remaining = remaining
        .checked_sub(length)
        .ok_or(SourceProblem::TotalByteLimit)?;

    let mut bytes = Vec::new();
    (&file)
        .take(before.len())
        .read_to_end(&mut bytes)
        .map_err(|_| SourceProblem::Unreadable)?;
    let after = file.metadata().map_err(|_| SourceProblem::Unreadable)?;
    let named = open_file()?
        .metadata()
        .map_err(|_| SourceProblem::Unreadable)?;
    if bytes.len() != length || stamp(&before) != stamp(&after) || stamp(&before) != stamp(&named) {
        return Err(SourceProblem::Changed);
    }
    Ok(bytes)
}

fn stamp(metadata: &Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}
