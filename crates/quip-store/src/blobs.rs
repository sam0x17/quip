mod memory;

use crate::{Result, StoreError};
use memory::MemoryBlobs;
use quip_types::{BlobRef, MAX_SECTION_BLOB_BYTES, SECTION_MEDIA_TYPE};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, RenameFlags};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Component, Path},
    sync::Arc,
};

const BUFFER_BYTES: usize = 64 * 1024;
pub const MAX_BLOB_RANGE_BYTES: usize = 1024 * 1024;

/// Content-addressed bytes, separate from the journal's transactions.
///
/// On disk, methods use a pinned directory descriptor. Published files are immutable by
/// convention: verification detects existing corruption, but another process
/// running as the same user can still modify an already verified inode.
pub struct BlobStore {
    backend: Backend,
}

enum Backend {
    Directory(File, Option<std::path::PathBuf>),
    Memory(MemoryBlobs),
}

/// A read-only view of verified bytes starting at offset zero.
pub struct BlobReader(Reader);

enum Reader {
    File(File),
    Memory(Cursor<Arc<[u8]>>),
}

impl BlobReader {
    /// Read without changing the cursor. Compaction readers can share a verified
    /// blob across chunk previews while maintaining their own offsets.
    pub fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        match &self.0 {
            Reader::File(file) => file.read_exact_at(buffer, offset),
            Reader::Memory(reader) => {
                let mut view = Cursor::new(&**reader.get_ref());
                view.set_position(offset);
                view.read_exact(buffer)
            }
        }
    }
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.0 {
            Reader::File(reader) => reader.read(buf),
            Reader::Memory(reader) => reader.read(buf),
        }
    }
}

impl Seek for BlobReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match &mut self.0 {
            Reader::File(reader) => reader.seek(position),
            Reader::Memory(reader) => reader.seek(position),
        }
    }
}

impl BlobStore {
    /// Whether blobs are held entirely in process memory.
    pub fn is_ephemeral(&self) -> bool {
        matches!(&self.backend, Backend::Memory(_))
    }

    /// Keep up to 128 MiB of distinct content in this process. An upload that
    /// would exceed the store's byte or entry limit fails without publication.
    pub fn in_memory() -> Self {
        Self {
            backend: Backend::Memory(MemoryBlobs::new(128 * 1024 * 1024, 16_384)),
        }
    }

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
        Ok(Self {
            backend: Backend::Directory(
                directory,
                quip_types::fault::ENABLED.then(|| path.to_owned()),
            ),
        })
    }

    /// Stream bytes and publish them only after EOF.
    /// The limit applies to raw bytes; text decoding is never performed.
    pub fn put(&self, reader: impl Read, media_type: &str, max_bytes: u64) -> Result<BlobRef> {
        self.put_with_cancel(reader, media_type, max_bytes, || false)
    }

    /// Check cancellation between bounded reads and immediately before commit.
    /// A blocking reader must provide its own interruption mechanism. Cancellation
    /// is reported as `StoreError::Io` with `ErrorKind::Interrupted`.
    pub fn put_with_cancel(
        &self,
        reader: impl Read,
        media_type: &str,
        max_bytes: u64,
        cancelled: impl FnMut() -> bool,
    ) -> Result<BlobRef> {
        self.publish(reader, media_type, max_bytes, cancelled, false)
    }

    /// Store a system section from its complete text. Only this path can
    /// repair a damaged file. Its name comes from hashing the supplied
    /// bytes, never from a journal reference or a client-supplied digest.
    pub fn put_section(&self, text: &str) -> Result<BlobRef> {
        self.publish(
            text.as_bytes(),
            SECTION_MEDIA_TYPE,
            MAX_SECTION_BLOB_BYTES as u64,
            || false,
            true,
        )
    }

    fn publish(
        &self,
        reader: impl Read,
        media_type: &str,
        max_bytes: u64,
        mut cancelled: impl FnMut() -> bool,
        repair_section: bool,
    ) -> Result<BlobRef> {
        validate_media_type(media_type)?;
        check_cancelled(&mut cancelled)?;
        let (directory, scope) = match &self.backend {
            Backend::Directory(directory, scope) => (directory, scope.as_deref()),
            Backend::Memory(memory) => {
                return memory.put(reader, media_type, max_bytes, &mut cancelled);
            }
        };
        let mut temporary = Temporary::create(directory)?;
        let reference = copy_blob(
            reader,
            &mut temporary.file,
            media_type,
            max_bytes,
            &mut cancelled,
            scope,
        )?;
        temporary.file.sync_all()?;
        check_cancelled(&mut cancelled)?;
        if let Some(error) = quip_types::fault::io("blob.write.before_publish", None, scope) {
            return Err(error.into());
        }
        match rustix::fs::renameat_with(
            directory,
            temporary.name.as_ref().expect("unpublished temporary"),
            directory,
            reference.sha256.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => temporary.name = None,
            Err(rustix::io::Errno::EXIST) => {
                // A second writer may already have published identical
                // bytes. Only a section writer may replace a damaged copy.
                if repair_section {
                    temporary.reuse_or_repair(&reference)?;
                } else {
                    Self::verified_file(directory, &reference, &mut cancelled)?.sync_all()?;
                    check_cancelled(&mut cancelled)?;
                    temporary.remove()?;
                }
            }
            Err(error) => return Err(io::Error::from(error).into()),
        }
        directory.sync_all()?;
        Ok(reference)
    }

    /// Open the verified contents. Disk reads recheck the complete file
    /// before returning. Memory reads share immutable bytes with the store.
    pub fn open_reader(&self, reference: &BlobRef) -> Result<BlobReader> {
        self.open_reader_with_cancel(reference, &mut || false)
    }

    /// Check before opening the source and between digest verification reads.
    pub(super) fn open_reader_with_cancel(
        &self,
        reference: &BlobRef,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<BlobReader> {
        check_cancelled(cancelled)?;
        validate_reference(reference)?;
        let reader = match &self.backend {
            Backend::Directory(directory, _) => {
                Reader::File(Self::verified_file(directory, reference, cancelled)?)
            }
            Backend::Memory(memory) => Reader::Memory(Cursor::new(memory.get(reference)?)),
        };
        Ok(BlobReader(reader))
    }

    fn verified_file(
        directory: &File,
        reference: &BlobRef,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<File> {
        let mut file = Self::open_data_file(directory, &reference.sha256)?;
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
        let current = Self::open_data_file(directory, &reference.sha256)?.metadata()?;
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

    fn open_data_file(directory: &File, digest: &str) -> Result<File> {
        let descriptor = rustix::fs::openat(
            directory,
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

fn copy_blob(
    mut reader: impl Read,
    mut writer: impl Write,
    media_type: &str,
    max_bytes: u64,
    cancelled: &mut impl FnMut() -> bool,
    disk: Option<&Path>,
) -> Result<BlobRef> {
    let mut buffer = [0u8; BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut byte_length = 0u64;
    loop {
        check_cancelled(cancelled)?;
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
        if disk.is_some()
            && let Some(error) = quip_types::fault::io("blob.write.data", None, disk)
        {
            return Err(error.into());
        }
        writer.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
        byte_length += count as u64;
    }
    Ok(BlobRef {
        sha256: digest_hex(hasher.finalize().as_ref()),
        byte_length,
        media_type: media_type.to_owned(),
    })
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

pub(super) fn check_cancelled(cancelled: &mut impl FnMut() -> bool) -> Result<()> {
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "blob operation cancelled").into());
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

    fn reuse_or_repair(&mut self, reference: &BlobRef) -> Result<()> {
        // Serialize competing repairs, including threads sharing the same
        // BlobStore. Each lock needs an independent open file description.
        let lock = File::from(
            rustix::fs::openat(self.directory, ".", directory_flags(), Mode::empty())
                .map_err(io::Error::from)?,
        );
        lock.lock()?;
        let digest = reference.sha256.as_str();
        let prior = BlobStore::open_data_file(&lock, digest)?;
        let before = prior.metadata()?;
        check_private(&before, false)?;
        match BlobStore::verified_file(&lock, reference, &mut || false) {
            Ok(file) => {
                file.sync_all()?;
                return self.remove();
            }
            Err(StoreError::Corrupt(_)) => {}
            Err(error) => return Err(error),
        }
        // A metadata race is also reported as corruption. Refuse to
        // replace a changed entry, a link or a non-private file.
        let current = BlobStore::open_data_file(&lock, digest)?.metadata()?;
        check_private(&current, false)?;
        if before.dev() != current.dev()
            || before.ino() != current.ino()
            || before.len() != current.len()
            || before.ctime() != current.ctime()
            || before.ctime_nsec() != current.ctime_nsec()
            || before.mtime() != current.mtime()
            || before.mtime_nsec() != current.mtime_nsec()
        {
            return Err(StoreError::Corrupt("blob changed during repair".into()));
        }
        // Never truncate a published inode. Existing readers keep their
        // descriptor and a new reader sees the entire synced replacement.
        rustix::fs::renameat(
            &lock,
            self.name.as_ref().expect("unpublished temporary"),
            &lock,
            digest,
        )
        .map_err(io::Error::from)?;
        self.name = None;
        Ok(())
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
