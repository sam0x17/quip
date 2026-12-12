//! Private descriptor-relative storage for partial and verified files.

use super::{
    Artifact, ArtifactManifest, DownloadCancellation, DownloadError, check_cancelled, digest_hex,
    http::strong_etag, identity,
};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(feature = "mirror")]
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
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

/// The name, without its extension, of an artifact path's partial slot and
/// sidecar in the staging directory.
pub(super) fn path_key(path: &str) -> String {
    identity(&[b"quip-artifact-path-v1", path.as_bytes()])
}

/// See [`ArtifactManifest::present_bytes`]. Reads metadata and the small
/// partial sidecars only, never following a symbolic link, and takes no
/// lock, so a download running now may already have moved on.
pub(super) fn present_bytes(destination: &Path, artifacts: &[Artifact]) -> io::Result<u64> {
    let metadata = |path: &Path| match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    };
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    let staging = destination.join(STAGING_DIR);
    let mut bytes = 0_u64;
    for artifact in artifacts {
        let present = match metadata(&destination.join(&artifact.path))? {
            Some(file) if file.len() == artifact.size => artifact.size,
            _ => {
                let key = path_key(&artifact.path);
                metadata(&staging.join(format!("{key}.part")))?.map_or(0, |part| {
                    // HTTP appends, so its part's length is its data. The
                    // swarm writes pieces at their offsets, so its part's
                    // length can run ahead of its data; its allocated
                    // blocks cannot. Some file systems report blocks late,
                    // so only a slot the swarm claimed is bounded by them.
                    let swarm = read_sidecar(&staging.join(format!("{key}.json")))
                        .is_some_and(|record| record.identity == swarm_identity(artifact));
                    let len = if swarm {
                        part.len().min(part.blocks().saturating_mul(512))
                    } else {
                        part.len()
                    };
                    len.min(artifact.size)
                })
            }
        };
        bytes = bytes.saturating_add(present);
    }
    Ok(bytes)
}

/// A partial slot's sidecar, or `None` when it is absent, unreadable, a
/// link or not a record.
fn read_sidecar(path: &Path) -> Option<PartialRecord> {
    let flags = OPEN_FLAGS | OFlags::RDONLY;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(METADATA_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > METADATA_LIMIT {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// The staging directory of one destination, held under its exclusive lock.
pub(crate) struct Cache {
    /// The destination as opened, for the few consumers that need a path.
    #[cfg_attr(not(feature = "mirror"), allow(dead_code))]
    path: PathBuf,
    root: File,
    staging: File,
    // A blocking writer retains the cache Arc, including this lock, even if
    // its asynchronous caller has been dropped.
    lock: File,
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
        let cache = Self {
            path,
            root,
            staging,
            lock,
        };
        verify_name(&cache.staging, "lock", &cache.lock)?;
        Ok(cache)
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
        not(any(test, feature = "mirror")),
        expect(dead_code, reason = "only the Pirate Face fetch calls it")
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
        let path_key = path_key(&artifact.path);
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

impl Drop for Cache {
    fn drop(&mut self) {
        // Unlock before closing. A process another thread is starting holds a
        // copy of this descriptor until its exec, close-on-exec or not, so a
        // close alone could leave the destination busy for a moment.
        let _ = fs2::FileExt::unlock(&self.lock);
    }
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

/// The record of torrents whose files failed Quip's pins.
#[cfg(feature = "mirror")]
const REJECT_LIST: &str = "mirror-rejected.json";
/// A full list of the longest entries still fits.
#[cfg(feature = "mirror")]
const REJECT_LIST_LIMIT: usize = 2 * 1024 * 1024;
/// Entries kept in the reject list; the oldest are dropped first.
#[cfg(feature = "mirror")]
pub(crate) const MAX_REJECTED: usize = 256;

/// A torrent that delivered a file failing its pin, or that wrote outside its
/// pinned files. Its infohash is never planned again for this destination.
#[cfg(feature = "mirror")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RejectedTorrent {
    pub infohash: String,
    pub repository: String,
    /// The pinned file it was fetched for.
    pub path: String,
    pub sha256: String,
}

#[cfg(feature = "mirror")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectList {
    version: u32,
    rejected: Vec<RejectedTorrent>,
}

#[cfg(feature = "mirror")]
impl Cache {
    /// The staging directory as an absolute path, for a consumer that can
    /// only open files by name. Fails if the path no longer leads to the
    /// directory this cache holds.
    pub(crate) fn staging_path(&self) -> Result<PathBuf, DownloadError> {
        let staging = fs::canonicalize(&self.path)?.join(STAGING_DIR);
        let named = fs::symlink_metadata(&staging)?;
        let held = self.staging.metadata()?;
        if !named.is_dir() || (named.dev(), named.ino()) != (held.dev(), held.ino()) {
            return Err(DownloadError::UnsafeDestination(
                "staging directory moved during the download",
            ));
        }
        Ok(staging)
    }

    /// Write a private file into the staging directory atomically and return
    /// its absolute path.
    pub(crate) fn write_staging_file(
        &self,
        name: &str,
        contents: &[u8],
    ) -> Result<PathBuf, DownloadError> {
        write_atomic(&self.staging, name, contents)?;
        Ok(self.staging_path()?.join(name))
    }

    /// The torrents in the reject list, oldest first. A list that cannot be
    /// read counts as empty, like a partial's sidecar.
    pub(crate) fn rejected(&self) -> Result<Vec<RejectedTorrent>, DownloadError> {
        Ok(
            read_json::<RejectList>(&self.staging, REJECT_LIST, REJECT_LIST_LIMIT)?
                .filter(|list| list.version == 1)
                .map(|list| list.rejected)
                .unwrap_or_default(),
        )
    }

    /// Add a torrent to the reject list as its newest entry, keeping at most
    /// [`MAX_REJECTED`].
    pub(crate) fn reject(&self, entry: RejectedTorrent) -> Result<(), DownloadError> {
        let mut rejected = self.rejected()?;
        rejected.retain(|known| known.infohash != entry.infohash);
        rejected.push(entry);
        let excess = rejected.len().saturating_sub(MAX_REJECTED);
        rejected.drain(..excess);
        loop {
            let list = RejectList {
                version: 1,
                rejected,
            };
            let encoded = serde_json::to_vec(&list).map_err(|_| DownloadError::WorkerStopped)?;
            if encoded.len() <= REJECT_LIST_LIMIT || list.rejected.len() <= 1 {
                return write_atomic(&self.staging, REJECT_LIST, &encoded);
            }
            rejected = list.rejected;
            rejected.remove(0);
        }
    }

    /// Remove a file from the staging directory, if it is there.
    pub(crate) fn remove_staging_file(&self, name: &str) -> Result<(), DownloadError> {
        remove(&self.staging, name)
    }

    /// Open the partial slot of `artifact` for a swarm transfer: the same
    /// `<path_key>.part` the HTTP path uses, bound to the pin's content
    /// (path, size and SHA-256) instead of a revision and URL. Bytes already
    /// in the part file stay, whatever wrote them: the torrent's piece check
    /// keeps only pieces whose hash matches. The caller has already found the
    /// final file missing or wrong.
    ///
    /// Opening changes nothing on disk except creating an empty part file
    /// where none exists. The sidecar keeps whatever the HTTP path left until
    /// the swarm first writes into the part ([`SwarmSlot::claim`]), so a
    /// transfer that fetches nothing leaves an HTTP prefix resumable.
    pub(crate) fn swarm_slot(
        self: &Arc<Self>,
        artifact: &Artifact,
    ) -> Result<SwarmSlot, DownloadError> {
        let mut parent = self.root.try_clone()?;
        let (directories, final_name) = artifact
            .path
            .rsplit_once('/')
            .unwrap_or(("", &artifact.path));
        for component in directories.split('/').filter(|part| !part.is_empty()) {
            parent = directory(&parent, component)?;
        }
        let path_key = path_key(&artifact.path);
        let identity = swarm_identity(artifact);
        let part_name = format!("{path_key}.part");
        let record_name = format!("{path_key}.json");
        let claimed = read_record(&self.staging, &record_name)?
            .is_some_and(|record| record.identity == identity);
        let file = open_file(&self.staging, &part_name, OFlags::RDWR | OFlags::CREATE)?
            .expect("create a partial file");
        Ok(SwarmSlot {
            cache: Arc::clone(self),
            parent,
            final_name: final_name.into(),
            part_name,
            record_name,
            identity,
            claimed: AtomicBool::new(claimed),
            claiming: Mutex::new(()),
            file: Arc::new(file),
        })
    }
}

/// The sidecar identity of a slot the swarm claimed. Without the `mirror`
/// feature only [`present_bytes`] reads it, since another build's swarm may
/// have left the slot.
pub(super) fn swarm_identity(artifact: &Artifact) -> String {
    identity(&[
        b"quip-artifact-swarm-v1",
        artifact.path.as_bytes(),
        &artifact.size.to_be_bytes(),
        artifact.sha256.as_bytes(),
    ])
}

/// One pinned file's partial slot during a swarm transfer. Pieces arrive out
/// of order and are written at their offsets, so the file is checked by
/// re-hashing it from disk before it is published.
#[cfg(feature = "mirror")]
pub(crate) struct SwarmSlot {
    cache: Arc<Cache>,
    parent: File,
    final_name: String,
    part_name: String,
    record_name: String,
    /// The swarm identity of the pin, `["quip-artifact-swarm-v1", path, size,
    /// sha256]`.
    identity: String,
    /// Whether the sidecar holds the swarm identity.
    claimed: AtomicBool,
    /// Serializes the first writers while one of them rewrites the sidecar.
    claiming: Mutex<()>,
    file: Arc<File>,
}

#[cfg(feature = "mirror")]
impl SwarmSlot {
    /// The open part file, for positional reads and writes.
    pub(crate) fn file(&self) -> &Arc<File> {
        &self.file
    }

    /// Bind the part file to the swarm before the first swarm write. Until
    /// then the sidecar keeps the HTTP path's identity and validator, and
    /// the part its length, so a later HTTP run can still resume. Once the
    /// swarm writes at piece offsets, an HTTP resume would append after
    /// holes, so the sidecar must already say the bytes are the swarm's.
    /// The rewrite is synced before this returns.
    pub(crate) fn claim(&self) -> Result<(), DownloadError> {
        if self.claimed.load(Ordering::Acquire) {
            return Ok(());
        }
        let _claiming = self
            .claiming
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !self.claimed.load(Ordering::Acquire) {
            write_record(
                &self.cache.staging,
                &self.record_name,
                &PartialRecord {
                    identity: self.identity.clone(),
                    etag: None,
                },
            )?;
            self.claimed.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub(crate) fn sync(&self) -> Result<(), DownloadError> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Re-hash the part file from disk and, when it matches the pin, move it
    /// to its final name as [`Partial::publish`] does. On a SHA-256 mismatch
    /// the part file and its sidecar are removed. The caller must stop every
    /// writer first: a change during hashing fails the stamp check.
    pub(crate) fn publish(
        &self,
        artifact: &Artifact,
        token: &DownloadCancellation,
    ) -> Result<(), DownloadError> {
        let staging = &self.cache.staging;
        self.file.sync_all()?;
        check_cancelled(token)?;
        let actual = self.file.metadata()?.len();
        if actual != artifact.size {
            return Err(DownloadError::Length {
                expected: artifact.size,
                actual,
            });
        }
        let Some(mut reader) = open_file(staging, &self.part_name, OFlags::RDONLY)? else {
            return Err(DownloadError::UnsafeDestination(
                "download file disappeared",
            ));
        };
        if stamp(&reader.metadata()?) != stamp(&self.file.metadata()?) {
            return Err(DownloadError::UnsafeDestination(
                "download file changed identity",
            ));
        }
        let digest = digest_hex(hash_prefix(&mut reader, artifact.size, token)?);
        verify_name(staging, &self.part_name, &reader)?;
        if digest != artifact.sha256 {
            remove(staging, &self.part_name)?;
            remove(staging, &self.record_name)?;
            staging.sync_all()?;
            return Err(DownloadError::DigestMismatch);
        }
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
    read_json(parent, name, METADATA_LIMIT)
}

/// A JSON file read with the safe-open rules. A file that is too large or
/// does not parse counts as absent.
fn read_json<T: serde::de::DeserializeOwned>(
    parent: &File,
    name: &str,
    limit: usize,
) -> Result<Option<T>, DownloadError> {
    let Some(file) = open_file(parent, name, OFlags::RDONLY)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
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
    write_atomic(parent, name, &encoded)
}

/// Replace `name` with `encoded` through a synced temporary file and a rename.
fn write_atomic(parent: &File, name: &str, encoded: &[u8]) -> Result<(), DownloadError> {
    let temporary = format!("{}.tmp", quip_types::CommandId::new());
    let mut file = open_file(
        parent,
        &temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
    )?
    .expect("create an exclusive metadata file");
    let result = (|| {
        file.write_all(encoded)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A process that another thread starts while the cache is open shares
    /// its lock's open file description until the process execs. A duplicate
    /// descriptor stands in for that child's copy: dropping the cache frees
    /// the destination anyway.
    #[test]
    fn a_dropped_cache_frees_its_destination_while_a_starting_process_shares_the_lock() {
        use std::os::unix::fs::PermissionsExt;
        let destination = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let cache = Cache::open(destination.path()).unwrap();
        assert!(matches!(
            Cache::open(destination.path()),
            Err(DownloadError::Busy)
        ));
        let shared = cache.lock.try_clone().unwrap();
        drop(cache);
        assert!(Cache::open(destination.path()).is_ok());
        drop(shared);
    }
}
