use crate::{Result, StoreError};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, RenameFlags};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};
use strapon_types::BlobRef;

const BUFFER_BYTES: usize = 64 * 1024;
pub const MAX_BLOB_RANGE_BYTES: usize = 1024 * 1024;

/// Content-addressed bytes, separate from the journal's transactions.
///
/// Methods use a pinned directory descriptor. Published files are immutable by
/// convention: verification detects existing corruption, but another process
/// running as the same user can still modify an already verified inode.
pub struct BlobStore {
    directory: File,
}

impl BlobStore {
    /// Open the exact blob directory, creating it if absent. Its parent must
    /// already exist, belong to the current user, and have owner-only access.
    /// The parent and blob directory themselves must not be symlinks. System
    /// aliases earlier in the path (such as macOS `/var`) remain supported.
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        let path = directory.as_ref();
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(StoreError::Invalid("blob path contains '..'".into()));
        }
        let name = path
            .file_name()
            .ok_or_else(|| StoreError::Invalid("blob directory needs a name".into()))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = File::from(
            rustix::fs::openat(CWD, parent, directory_flags(), Mode::empty())
                .map_err(io::Error::from)?,
        );
        check_private(&parent.metadata()?, true)?;
        match rustix::fs::mkdirat(&parent, name, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        let directory = File::from(
            rustix::fs::openat(&parent, name, directory_flags(), Mode::empty())
                .map_err(io::Error::from)?,
        );
        check_private(&directory.metadata()?, true)?;
        // Persist both the directory and the parent entry before a blob can be
        // acknowledged. The caller owns creation/durability of older ancestors.
        directory.sync_all()?;
        parent.sync_all()?;
        Ok(Self { directory })
    }

    /// Stream bytes into a private temporary file, then activate only after EOF.
    /// The limit applies to raw bytes; text decoding is never performed.
    pub fn put(&self, reader: impl Read, media_type: &str, max_bytes: u64) -> Result<BlobRef> {
        self.put_with_cancel(reader, media_type, max_bytes, || false)
    }

    /// Check cancellation between bounded reads and immediately before commit.
    /// A blocking reader must provide its own interruption mechanism. Cancellation
    /// is reported as `StoreError::Io` with `ErrorKind::Interrupted`.
    pub fn put_with_cancel(
        &self,
        mut reader: impl Read,
        media_type: &str,
        max_bytes: u64,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<BlobRef> {
        validate_media_type(media_type)?;
        check_cancelled(&mut cancelled)?;
        let mut temporary = Temporary::create(&self.directory)?;
        let mut buffer = [0u8; BUFFER_BYTES];
        let mut hasher = Sha256::new();
        let mut byte_length = 0u64;
        loop {
            check_cancelled(&mut cancelled)?;
            // One-byte lookahead distinguishes exact-limit EOF from overflow.
            let available = (max_bytes - byte_length)
                .saturating_add(1)
                .min(BUFFER_BYTES as u64) as usize;
            let count = match reader.read(&mut buffer[..available]) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            if count == 0 {
                break;
            }
            if count as u64 > max_bytes - byte_length {
                return Err(StoreError::Invalid(format!(
                    "blob exceeds byte limit {max_bytes}"
                )));
            }
            temporary.file.write_all(&buffer[..count])?;
            hasher.update(&buffer[..count]);
            byte_length += count as u64;
        }
        let reference = BlobRef {
            sha256: digest_hex(hasher.finalize().as_ref()),
            byte_length,
            media_type: media_type.to_owned(),
        };
        temporary.file.sync_all()?;
        check_cancelled(&mut cancelled)?;
        match rustix::fs::renameat_with(
            &self.directory,
            temporary.name.as_ref().expect("unpublished temporary"),
            &self.directory,
            reference.sha256.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => temporary.name = None,
            Err(rustix::io::Errno::EXIST) => {
                // A competing writer may have installed this hash. Never trust
                // its filename or length alone, and never overwrite corruption.
                self.verified_reader(&reference, &mut cancelled)?
                    .sync_all()?;
                check_cancelled(&mut cancelled)?;
                temporary.remove()?;
            }
            Err(error) => return Err(io::Error::from(error).into()),
        }
        self.directory.sync_all()?;
        Ok(reference)
    }

    /// Verify the complete length and SHA256 with bounded memory, then return a
    /// read-only file at offset zero. Verification is O(blob size), including for
    /// range reads. Callers doing many ranges should retain this reader and seek.
    pub fn open_reader(&self, reference: &BlobRef) -> Result<File> {
        self.verified_reader(reference, &mut || false)
    }

    fn verified_reader(
        &self,
        reference: &BlobRef,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<File> {
        validate_reference(reference)?;
        let mut file = self.open_data_file(&reference.sha256)?;
        let before = file.metadata()?;
        check_private(&before, false)?;
        if before.len() != reference.byte_length {
            return Err(StoreError::Corrupt(
                "blob length does not match reference".into(),
            ));
        }
        let mut hasher = Sha256::new();
        let mut bytes = 0u64;
        let mut buffer = [0u8; BUFFER_BYTES];
        loop {
            check_cancelled(cancelled)?;
            let count = match file.read(&mut buffer) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            if count == 0 {
                break;
            }
            bytes = bytes
                .checked_add(count as u64)
                .ok_or_else(|| StoreError::Corrupt("blob length overflow".into()))?;
            if bytes > reference.byte_length {
                return Err(StoreError::Corrupt("blob grew during verification".into()));
            }
            hasher.update(&buffer[..count]);
        }
        let after = file.metadata()?;
        check_private(&after, false)?;
        let current = self.open_data_file(&reference.sha256)?.metadata()?;
        check_private(&current, false)?;
        if bytes != reference.byte_length
            || after.len() != before.len()
            || after.mtime() != before.mtime()
            || after.mtime_nsec() != before.mtime_nsec()
            || after.ctime() != before.ctime()
            || after.ctime_nsec() != before.ctime_nsec()
            || current.dev() != after.dev()
            || current.ino() != after.ino()
            || digest_hex(hasher.finalize().as_ref()) != reference.sha256
        {
            return Err(StoreError::Corrupt(
                "blob digest or metadata changed".into(),
            ));
        }
        file.rewind()?;
        Ok(file)
    }

    fn open_data_file(&self, digest: &str) -> Result<File> {
        let descriptor = rustix::fs::openat(
            &self.directory,
            digest,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|error| {
            if error == rustix::io::Errno::NOENT {
                StoreError::NotFound {
                    kind: "blob",
                    id: digest.to_owned(),
                }
            } else {
                StoreError::Io(io::Error::from(error))
            }
        })?;
        Ok(File::from(descriptor))
    }

    /// Read up to `length` bytes, clamped at EOF. Offsets beyond EOF and requests
    /// above `MAX_BLOB_RANGE_BYTES` are rejected before opening the file.
    pub fn read_range(&self, reference: &BlobRef, offset: u64, length: usize) -> Result<Vec<u8>> {
        if length > MAX_BLOB_RANGE_BYTES || offset > reference.byte_length {
            return Err(StoreError::Invalid("blob range exceeds its bounds".into()));
        }
        let count = (reference.byte_length - offset).min(length as u64) as usize;
        let mut file = self.open_reader(reference)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut output = vec![0; count];
        file.read_exact(&mut output)?;
        Ok(output)
    }
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW
}

fn digest_hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn check_private(metadata: &Metadata, directory: bool) -> Result<()> {
    let expected_type = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !expected_type
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || (!directory && metadata.nlink() != 1)
    {
        return Err(StoreError::Invalid(
            "blob storage requires private files and directories owned by the current user".into(),
        ));
    }
    Ok(())
}

fn validate_media_type(media_type: &str) -> Result<()> {
    if media_type.is_empty() || media_type.len() > 255 || media_type.chars().any(char::is_control) {
        return Err(StoreError::Invalid("invalid blob media type".into()));
    }
    Ok(())
}

fn validate_reference(reference: &BlobRef) -> Result<()> {
    if reference.sha256.len() != 64
        || !reference
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(StoreError::Invalid(
            "blob digest must be 64 lowercase hexadecimal characters".into(),
        ));
    }
    validate_media_type(&reference.media_type)
}

fn check_cancelled(cancelled: &mut impl FnMut() -> bool) -> Result<()> {
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "blob write cancelled").into());
    }
    Ok(())
}

struct Temporary<'a> {
    directory: &'a File,
    name: Option<String>,
    file: File,
}

impl<'a> Temporary<'a> {
    fn create(directory: &'a File) -> Result<Self> {
        let name = format!(".partial-{}", uuid::Uuid::now_v7());
        let file = File::from(
            rustix::fs::openat(
                directory,
                name.as_str(),
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::from_raw_mode(0o600),
            )
            .map_err(io::Error::from)?,
        );
        Ok(Self {
            directory,
            name: Some(name),
            file,
        })
    }

    fn remove(&mut self) -> Result<()> {
        if let Some(name) = &self.name {
            rustix::fs::unlinkat(self.directory, name.as_str(), AtFlags::empty())
                .map_err(io::Error::from)?;
            self.name = None;
        }
        Ok(())
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        // Abrupt process death may leave a partial file. Partial names are never
        // accepted as BlobRefs, and startup does not perform unrequested GC.
        let _ = self.remove();
    }
}
