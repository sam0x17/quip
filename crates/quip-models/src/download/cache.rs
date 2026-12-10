//! Private descriptor-relative storage for partial and verified files.

use super::{
    Artifact, ArtifactManifest, DownloadCancellation, DownloadError, check_cancelled, digest_hex,
    http::strong_etag, identity,
};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub(super) const STAGING_DIR: &str = ".quip-download";
const DIRECTORY_MODE: Mode = Mode::from_bits_retain(0o700);
const FILE_MODE: Mode = Mode::from_bits_retain(0o600);
const OPEN_FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);
const METADATA_LIMIT: usize = 8192;
const HASH_BUFFER_BYTES: usize = 256 * 1024;

pub(super) fn verify_existing(
    source: &Path,
    manifest: &ArtifactManifest,
    token: &DownloadCancellation,
    mut on_verified: impl FnMut(&Artifact),
) -> Result<PathBuf, DownloadError> {
    check_cancelled(token)?;
    let source = fs::canonicalize(source)?;
    let flags = OPEN_FLAGS | OFlags::RDONLY | OFlags::DIRECTORY;
    let root =
        File::from(rustix::fs::open(&source, flags, Mode::empty()).map_err(io::Error::from)?);
    let identity = stamp(&root.metadata()?);
    verify_source_directory(&root)?;
    for artifact in manifest.artifacts() {
        let result = (|| {
            check_cancelled(token)?;
            let mut parent = root.try_clone()?;
            let (path, name) = artifact
                .path
                .rsplit_once('/')
                .unwrap_or(("", &artifact.path));
            for component in path.split('/').filter(|component| !component.is_empty()) {
                parent = File::from(
                    rustix::fs::openat(&parent, component, flags, Mode::empty())
                        .map_err(io::Error::from)?,
                );
                verify_source_directory(&parent)?;
            }
            let mut file = open_file(&parent, name, OFlags::RDONLY)?
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            let actual = file.metadata()?.len();
            if actual != artifact.size {
                return Err(DownloadError::Length {
                    expected: artifact.size,
                    actual,
                });
            }
            if digest_hex(hash_prefix(&mut file, artifact.size, token)?) != artifact.sha256 {
                return Err(DownloadError::DigestMismatch);
            }
            verify_name(&parent, name, &file)
        })();
        match result {
            Ok(()) => on_verified(artifact),
            Err(DownloadError::Cancelled) => return Err(DownloadError::Cancelled),
            Err(error) => {
                return Err(DownloadError::Artifact {
                    path: artifact.path.clone(),
                    remote: None,
                    source: Box::new(error),
                });
            }
        }
    }
    check_cancelled(token)?;
    if identity != stamp(&fs::symlink_metadata(&source)?) {
        return Err(DownloadError::UnsafeDestination(
            "model source changed during verification",
        ));
    }
    Ok(source)
}

fn verify_source_directory(directory: &File) -> Result<(), DownloadError> {
    let meta = directory.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(DownloadError::UnsafeDestination(
            "model source directories must be owned and writable only by the current user",
        ));
    }
    Ok(())
}

/// The staging directory of one destination, held under its exclusive lock.
pub(crate) struct Cache {
    root: File,
    staging: File,
    // A blocking writer retains the cache Arc, including this lock, even if
    // its asynchronous caller has been dropped.
    _lock: File,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialRecord {
    identity: String,
    etag: Option<String>,
}

pub(super) struct Partial {
    cache: Arc<Cache>,
    parent: File,
    final_name: String,
    part_name: String,
    record_name: String,
    identity: String,
    file: Option<File>,
    etag: Option<String>,
    bytes: u64,
    hasher: Sha256,
    complete: bool,
}

impl Cache {
    pub(crate) fn open(path: &Path) -> Result<Self, DownloadError> {
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(DownloadError::UnsafeDestination(
                "download destination contains a parent directory component",
            ));
        }
        // Normalize a trailing slash or '/.' so it cannot cause open to
        // follow a symlink at the destination itself.
        let path: PathBuf = path.components().collect();
        let descriptor = rustix::fs::open(
            &path,
            OPEN_FLAGS | OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let root = File::from(descriptor);
        ensure_directory(&root)?;
        let staging = directory(&root, STAGING_DIR)?;
        let lock = open_file(&staging, "lock", OFlags::RDWR | OFlags::CREATE)?
            .expect("create an advisory lock file");
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                DownloadError::Busy
            } else {
                error.into()
            }
        })?;
        verify_name(&staging, "lock", &lock)?;
        Ok(Self {
            root,
            staging,
            _lock: lock,
        })
    }

    pub(super) fn prepare(
        self: Arc<Self>,
        artifact: &Artifact,
        revision: &str,
        token: &DownloadCancellation,
    ) -> Result<Option<Partial>, DownloadError> {
        check_cancelled(token)?;
        let mut parent = self.root.try_clone()?;
        let mut components = artifact.path.split('/').peekable();
        while components.peek().is_some() {
            let component = components.next().expect("nonempty validated artifact path");
            if components.peek().is_none() {
                return self.prepare_file(parent, component, artifact, revision, token);
            }
            parent = directory(&parent, component)?;
        }
        unreachable!("validated artifact path has a filename")
    }

    /// Whether the artifact's final file is in place and matches its pinned
    /// length and SHA-256, as the HTTP path checks it before each transfer.
    /// Creates no directory or partial and touches no network.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the Pirate Face fetch is the first caller")
    )]
    pub(crate) fn verify_final(
        &self,
        artifact: &Artifact,
        token: &DownloadCancellation,
    ) -> Result<bool, DownloadError> {
        check_cancelled(token)?;
        let mut parent = self.root.try_clone()?;
        let (directories, name) = artifact
            .path
            .rsplit_once('/')
            .unwrap_or(("", &artifact.path));
        for component in directories.split('/').filter(|part| !part.is_empty()) {
            parent = match rustix::fs::openat(
                &parent,
                component,
                OPEN_FLAGS | OFlags::RDONLY | OFlags::DIRECTORY,
                Mode::empty(),
            ) {
                Ok(descriptor) => File::from(descriptor),
                Err(rustix::io::Errno::NOENT) => return Ok(false),
                Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
                    return Err(DownloadError::UnsafeDestination(
                        "artifact directory is not a directory",
                    ));
                }
                Err(error) => return Err(io::Error::from(error).into()),
            };
            ensure_directory(&parent)?;
        }
        verify_final_in(&parent, name, artifact, token)
    }

    fn prepare_file(
        self: Arc<Self>,
        parent: File,
        final_name: &str,
        artifact: &Artifact,
        revision: &str,
        token: &DownloadCancellation,
    ) -> Result<Option<Partial>, DownloadError> {
        if verify_final_in(&parent, final_name, artifact, token)? {
            return Ok(None);
        }
        // Reuse one partial slot per destination, but bind its bytes to the
        // reviewed revision, exact URL, and pin. URLs never enter the sidecar.
        let path_key = identity(&[b"quip-artifact-path-v1", artifact.path.as_bytes()]);
        let expected_identity = identity(&[
            b"quip-artifact-partial-v1",
            revision.as_bytes(),
            artifact.path.as_bytes(),
            artifact.url.as_str().as_bytes(),
            &artifact.size.to_be_bytes(),
            artifact.sha256.as_bytes(),
        ]);
        let mut partial = Partial {
            cache: self,
            parent,
            final_name: final_name.into(),
            part_name: format!("{path_key}.part"),
            record_name: format!("{path_key}.json"),
            identity: expected_identity,
            file: None,
            etag: None,
            bytes: 0,
            hasher: Sha256::new(),
            complete: false,
        };
        partial.recover(artifact, token)?;
        Ok(Some(partial))
    }
}

/// Check a final file in place: its length, then its SHA-256 re-hashed from
/// disk, then that the name still refers to the hashed file.
fn verify_final_in(
    parent: &File,
    name: &str,
    artifact: &Artifact,
    token: &DownloadCancellation,
) -> Result<bool, DownloadError> {
    let Some(mut file) = open_file(parent, name, OFlags::RDONLY)? else {
        return Ok(false);
    };
    if file.metadata()?.len() != artifact.size
        || digest_hex(hash_prefix(&mut file, artifact.size, token)?) != artifact.sha256
    {
        return Ok(false);
    }
    check_cancelled(token)?;
    verify_name(parent, name, &file)?;
    file.sync_all()?;
    parent.sync_all()?;
    Ok(true)
}

impl Partial {
    fn recover(
        &mut self,
        artifact: &Artifact,
        token: &DownloadCancellation,
    ) -> Result<(), DownloadError> {
        let staging = &self.cache.staging;
        let Some(mut file) = open_file(staging, &self.part_name, OFlags::RDWR)? else {
            return Ok(());
        };
        let Some(record) = read_record(staging, &self.record_name)? else {
            return Ok(());
        };
        if record.identity != self.identity {
            return Ok(());
        }
        let size = file.metadata()?.len();
        let etag = record.etag.filter(|etag| strong_etag(etag));
        if size > artifact.size || (size != artifact.size && (size == 0 || etag.is_none())) {
            return Ok(());
        }
        let hasher = hash_prefix(&mut file, size, token)?;
        let complete = size == artifact.size;
        if complete && digest_hex(hasher.clone()) != artifact.sha256 {
            return Ok(());
        }
        self.file = Some(file);
        self.etag = etag;
        self.bytes = size;
        self.hasher = hasher;
        self.complete = complete;
        Ok(())
    }

    pub(super) fn offset(&self) -> u64 {
        self.bytes
    }

    pub(super) fn allocated_bytes(&self) -> Result<u64, DownloadError> {
        let Some(file) = open_file(&self.cache.staging, &self.part_name, OFlags::RDONLY)? else {
            return Ok(0);
        };
        Ok(file.metadata()?.blocks().saturating_mul(512))
    }
    pub(super) fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }
    pub(super) fn was_complete(&self) -> bool {
        self.complete
    }

    pub(super) fn restart(mut self, etag: Option<String>) -> Result<Self, DownloadError> {
        let staging = &self.cache.staging;
        let mut file = open_file(staging, &self.part_name, OFlags::RDWR | OFlags::CREATE)?
            .expect("create a partial file");
        // Sync the truncation before persisting new validator metadata. A
        // crash between these steps cannot bind any old prefix to the new tag.
        file.set_len(0)?;
        file.seek(io::SeekFrom::Start(0))?;
        file.sync_all()?;
        let record = PartialRecord {
            identity: self.identity.clone(),
            etag,
        };
        write_record(staging, &self.record_name, &record)?;
        self.file = Some(file);
        self.etag = record.etag;
        self.bytes = 0;
        self.hasher = Sha256::new();
        self.complete = false;
        Ok(self)
    }

    pub(super) fn append(mut self, bytes: &[u8]) -> Result<Self, DownloadError> {
        let file = self.file.as_mut().expect("prepared partial");
        file.write_all(bytes)?;
        self.hasher.update(bytes);
        self.bytes += bytes.len() as u64;
        Ok(self)
    }

    pub(super) fn flush(self) -> Result<(), DownloadError> {
        if let Some(file) = &self.file {
            file.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn publish(
        self,
        artifact: &Artifact,
        token: &DownloadCancellation,
    ) -> Result<(), DownloadError> {
        let staging = &self.cache.staging;
        let file = self.file.as_ref().expect("prepared partial");
        file.sync_all()?;
        check_cancelled(token)?;
        if self.bytes != artifact.size {
            return Err(DownloadError::Length {
                expected: artifact.size,
                actual: self.bytes,
            });
        }
        if digest_hex(self.hasher) != artifact.sha256 {
            // Retain the old installed file, but discard a fully received bad
            // payload. Appending a different representation could not fix it.
            verify_name(staging, &self.part_name, file)?;
            remove(staging, &self.part_name)?;
            remove(staging, &self.record_name)?;
            staging.sync_all()?;
            return Err(DownloadError::DigestMismatch);
        }
        verify_name(staging, &self.part_name, file)?;
        if file.metadata()?.len() != artifact.size {
            return Err(DownloadError::UnsafeDestination(
                "partial changed during verification",
            ));
        }
        // Validate the old destination again. Renaming never follows a symlink,
        // and replacing a verified staged file is atomic on the same filesystem.
        let _ = open_file(&self.parent, &self.final_name, OFlags::RDONLY)?;
        check_cancelled(token)?;
        rustix::fs::renameat(
            staging,
            self.part_name.as_str(),
            &self.parent,
            self.final_name.as_str(),
        )
        .map_err(io::Error::from)?;
        self.parent.sync_all()?;
        remove(staging, &self.record_name)?;
        staging.sync_all()?;
        Ok(())
    }
}

fn ensure_directory(directory: &File) -> Result<(), DownloadError> {
    let metadata = directory.metadata()?;
    if metadata.is_dir()
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.mode() & 0o077 == 0
    {
        Ok(())
    } else {
        Err(DownloadError::UnsafeDestination(
            "artifact directories must be private and owned by the current user",
        ))
    }
}

fn directory(parent: &File, name: &str) -> Result<File, DownloadError> {
    match rustix::fs::mkdirat(parent, name, DIRECTORY_MODE) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(io::Error::from(error).into()),
    }
    let descriptor = rustix::fs::openat(
        parent,
        name,
        OPEN_FLAGS | OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let directory = File::from(descriptor);
    ensure_directory(&directory)?;
    parent.sync_all()?;
    Ok(directory)
}

fn open_file(parent: &File, name: &str, flags: OFlags) -> Result<Option<File>, DownloadError> {
    match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(metadata) if FileType::from_raw_mode(metadata.st_mode) == FileType::RegularFile => {}
        Ok(_) => {
            return Err(DownloadError::UnsafeDestination(
                "artifact path must be a regular file",
            ));
        }
        Err(rustix::io::Errno::NOENT) if !flags.contains(OFlags::CREATE) => return Ok(None),
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(io::Error::from(error).into()),
    }
    let file = match rustix::fs::openat(parent, OsStr::new(name), OPEN_FLAGS | flags, FILE_MODE) {
        Ok(descriptor) => File::from(descriptor),
        Err(rustix::io::Errno::NOENT) if !flags.contains(OFlags::CREATE) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err(DownloadError::UnsafeDestination(
                "artifact file is a symlink",
            ));
        }
        Err(error) => return Err(io::Error::from(error).into()),
    };
    let metadata = file.metadata()?;
    if metadata.is_file()
        && metadata.nlink() == 1
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.mode() & 0o022 == 0
    {
        Ok(Some(file))
    } else {
        Err(DownloadError::UnsafeDestination(
            "artifact file must be a regular file with one link, owned and writable only by the current user",
        ))
    }
}

fn verify_name(parent: &File, name: &str, file: &File) -> Result<(), DownloadError> {
    let Some(named) = open_file(parent, name, OFlags::RDONLY)? else {
        return Err(DownloadError::UnsafeDestination(
            "download file disappeared",
        ));
    };
    if stamp(&file.metadata()?) == stamp(&named.metadata()?) {
        Ok(())
    } else {
        Err(DownloadError::UnsafeDestination(
            "download file changed identity",
        ))
    }
}

fn stamp(meta: &Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

fn hash_prefix(
    file: &mut File,
    size: u64,
    token: &DownloadCancellation,
) -> Result<Sha256, DownloadError> {
    let before = stamp(&file.metadata()?);
    file.seek(io::SeekFrom::Start(0))?;
    let mut buffer = vec![0; HASH_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut remaining = size;
    while remaining > 0 {
        check_cancelled(token)?;
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count])?;
        hasher.update(&buffer[..count]);
        remaining -= count as u64;
    }
    if before != stamp(&file.metadata()?) {
        return Err(DownloadError::UnsafeDestination(
            "artifact changed while being verified",
        ));
    }
    Ok(hasher)
}

fn read_record(parent: &File, name: &str) -> Result<Option<PartialRecord>, DownloadError> {
    let Some(file) = open_file(parent, name, OFlags::RDONLY)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take((METADATA_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > METADATA_LIMIT {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

fn write_record(parent: &File, name: &str, record: &PartialRecord) -> Result<(), DownloadError> {
    let encoded = serde_json::to_vec(record).map_err(|_| DownloadError::WorkerStopped)?;
    if encoded.len() > METADATA_LIMIT {
        return Err(DownloadError::Protocol(
            "partial validator exceeds storage limit",
        ));
    }
    let temporary = format!("{}.tmp", quip_types::CommandId::new());
    let mut file = open_file(
        parent,
        &temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
    )?
    .expect("create an exclusive metadata file");
    let result = (|| {
        file.write_all(&encoded)?;
        file.sync_all()?;
        let _ = open_file(parent, name, OFlags::RDONLY)?;
        rustix::fs::renameat(parent, temporary.as_str(), parent, name).map_err(io::Error::from)?;
        parent.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = remove(parent, &temporary);
    }
    result
}

fn remove(parent: &File, name: &str) -> Result<(), DownloadError> {
    match rustix::fs::unlinkat(parent, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(io::Error::from(error).into()),
    }
}
