//! Reuse content verification by checking the identity of each pinned file.

pub(crate) mod removal;

use crate::settings::{SettingsError, filesystem::Directory};
use quip_models::download::{Artifact, ArtifactManifest, DownloadCancellation, DownloadProgress};
use rustix::fs::{Dir, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const RECEIPT_VERSION: u32 = 1;
const MAX_RECEIPT_BYTES: usize = 64 * 1024;
const HASH_BUFFER_BYTES: usize = 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW);

/// Downloading pinned files again cannot remove unrelated directory entries.
#[derive(Debug, thiserror::Error)]
#[error("the model directory contains an unpinned entry")]
struct UnpinnedEntry;

#[derive(Debug, thiserror::Error)]
#[error("a model file differs from its pinned content")]
struct DigestMismatch;

fn digest_mismatch(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<DigestMismatch>())
}

pub(crate) fn is_unpinned_entry(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<UnpinnedEntry>())
}

#[derive(Debug, thiserror::Error)]
pub enum ModelVerificationError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("the verification receipt is stale; verify the model before starting it")]
    Stale { model: &'static str },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("could not encode the model verification receipt")]
    Json(#[from] serde_json::Error),
    /// A verified file's content disagrees with a static fact of its pin,
    /// such as the GPU-resident bytes of a GGUF file.
    #[error("{0}")]
    Content(String),
}

/// A check of each verified file's content beyond its digest. It gets the
/// artifact and a descriptor opened relative to the verified directory.
pub(super) type ContentCheck<'a> =
    &'a dyn Fn(&Artifact, File) -> Result<(), ModelVerificationError>;

/// The check of a format without content facts.
pub(super) fn no_content_check(_: &Artifact, _: File) -> Result<(), ModelVerificationError> {
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct ModelPin {
    pub(super) model: &'static str,
    pub(super) repository: &'static str,
    pub(super) revision: &'static str,
    pub(super) format: ModelFormat,
}

#[derive(Clone, Copy)]
pub(super) enum ModelFormat {
    Omlx,
    Gguf {
        weights_quantization: &'static str,
        projector_quantization: &'static str,
    },
}

impl ModelFormat {
    fn receipt_name(self) -> &'static str {
        match self {
            Self::Omlx => "omlx",
            Self::Gguf { .. } => "llama-gguf",
        }
    }

    fn receipt_format(self) -> Option<ReceiptFormat> {
        match self {
            Self::Omlx => None,
            Self::Gguf {
                weights_quantization,
                projector_quantization,
            } => Some(ReceiptFormat::Gguf {
                weights_quantization: weights_quantization.to_owned(),
                projector_quantization: projector_quantization.to_owned(),
            }),
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ReceiptFormat {
    Gguf {
        weights_quantization: String,
        projector_quantization: String,
    },
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    canonical_path: PathBuf,
    directory: Inode,
    model: String,
    repository: String,
    revision: String,
    // Existing oMLX v1 receipts omit the format field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format: Option<ReceiptFormat>,
    artifacts: BTreeMap<String, VerifiedFile>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct VerifiedFile {
    sha256: String,
    identity: FileStamp,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileStamp {
    inode: Inode,
    size: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Inode {
    device: u64,
    inode: u64,
}

impl Inode {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

impl FileStamp {
    fn checked(metadata: &Metadata, expected_size: u64) -> io::Result<Self> {
        // Weights from the earlier install may be readable by other users. Quip can reuse
        // them when only their owner can change them.
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o022 != 0
            || metadata.len() != expected_size
        {
            return Err(invalid_weights(
                "pinned files must be owner-controlled regular files of the expected size",
            ));
        }
        Ok(Self {
            inode: Inode::of(metadata),
            size: metadata.len(),
            mode: metadata.mode(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

struct ModelDirectory<'a> {
    requested: &'a Path,
    canonical: PathBuf,
    directory: File,
    pin: ModelPin,
    manifest: &'a ArtifactManifest,
}

/// Verify every file's digest, run `check` on each verified file, and only
/// then record the receipt. A directory whose receipt already matches is
/// checked again without rehashing.
pub(super) fn verify_model_for_setup(
    config: &Path,
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
    check: ContentCheck<'_>,
    cancellation: &DownloadCancellation,
    mut progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, ModelVerificationError> {
    let directory = ModelDirectory::open(weights, pin, manifest)?;
    directory.record_with_progress(
        &config_directory(config)?,
        check,
        cancellation,
        &mut progress,
    )?;
    Ok(directory.canonical)
}

/// Verify retained optional files without restoring their registration.
/// A bulk check must respect a previous removal with --keep-files.
pub(super) fn verify_unregistered_model(
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
    check: ContentCheck<'_>,
    cancellation: &DownloadCancellation,
    mut progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, ModelVerificationError> {
    let directory = ModelDirectory::open(weights, pin, manifest)?;
    let snapshot = directory.hash_and_check(check, cancellation, &mut progress)?;
    check_cancelled(cancellation)?;
    if directory.snapshot(false)? != snapshot {
        return Err(invalid_weights("the model changed during verification").into());
    }
    Ok(directory.canonical)
}

/// Explicit verification always reads the bytes, even for a current receipt.
pub(super) fn reverify_model_for_setup(
    config: &Path,
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
    check: ContentCheck<'_>,
    cancellation: &DownloadCancellation,
    mut progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, ModelVerificationError> {
    let directory = ModelDirectory::open(weights, pin, manifest)?;
    let config = config_directory(config)?;
    let before = directory.snapshot(false)?;
    let result = directory.hash_and_record(&config, check, cancellation, &mut progress);
    if matches!(&result, Err(ModelVerificationError::Io(error)) if digest_mismatch(error))
        && directory.check_receipt(&config).is_ok()
    {
        // Silent corruption can leave every file stamp unchanged. Retire
        // only a receipt that would still authorize this exact snapshot.
        // A stale receipt, cancellation or read error needs no such action.
        let name = directory.receipt_name();
        config
            .remove(&name, || {
                if directory.snapshot(false)? != before || directory.check_receipt(&config).is_err()
                {
                    return Err(SettingsError::Conflict);
                }
                Ok(())
            })
            .map_err(receipt_error)?;
    }
    result?;
    Ok(directory.canonical)
}

/// A receipt at the configured location is evidence of a previously
/// installed model even if its directory has since disappeared.
pub(super) fn receipt_at_path(config: &Path, model: &str, weights: &Path, format: &str) -> bool {
    let path = fs::canonicalize(weights).unwrap_or_else(|_| weights.to_owned());
    let name = receipt_name(format, model, &path);
    config_directory(config)
        .is_ok_and(|config| matches!(config.read(&name, MAX_RECEIPT_BYTES), Ok(Some(_))))
}

/// Only an existing receipt for these pins may trigger automatic repair.
/// The metadata comparison decides whether to attempt a full hash. It
/// cannot authorize the files. Callers hold the model installation lock.
pub(super) fn refresh_after_copy(
    config: &Path,
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
    progress: &mut impl FnMut(DownloadProgress),
) -> Result<bool, ModelVerificationError> {
    let source = ModelDirectory::open(weights, pin, manifest)?;
    let config = config_directory(config)?;
    let Some(bytes) = config
        .read(&source.receipt_name(), MAX_RECEIPT_BYTES)
        .map_err(receipt_error)?
    else {
        return Ok(false);
    };
    let saved: Receipt = serde_json::from_slice(&bytes)?;
    let now = source.snapshot(false)?;
    if saved == now
        || saved.version != now.version
        || saved.canonical_path != now.canonical_path
        || saved.format != now.format
        || saved.model != now.model
        || saved.repository != now.repository
        || saved.revision != now.revision
        || saved.artifacts.len() != now.artifacts.len()
        || !now.artifacts.iter().all(|(name, file)| {
            saved
                .artifacts
                .get(name)
                .is_some_and(|old| old.sha256 == file.sha256)
        })
    {
        return Ok(false);
    }

    // launchd retries failed starts. Do not repeatedly hash a corrupt
    // snapshot on every retry. A changed file or explicit verification
    // always gets a fresh chance. This marker can only suppress a retry.
    let rejected = format!("{}.rejected", source.receipt_name());
    let digest = Sha256::digest(serde_json::to_vec(&now)?);
    const MARKER: &[u8] = b"Quip rejected model v1\n";
    let marker = [MARKER, &digest[..]].concat();
    let prior = config
        .read(&rejected, marker.len())
        .map_err(receipt_error)?;
    if prior.as_ref() == Some(&marker) {
        return Err(ModelVerificationError::Stale { model: pin.model });
    }
    match source.hash_and_record(
        &config,
        &no_content_check,
        &DownloadCancellation::new(),
        progress,
    ) {
        Ok(()) => {
            if prior
                .as_ref()
                .is_some_and(|bytes| bytes.len() == marker.len() && bytes.starts_with(MARKER))
            {
                let _ = config.remove(&rejected, || {
                    if config.read(&rejected, marker.len())? != prior {
                        return Err(SettingsError::Invalid("the model rejection marker changed"));
                    }
                    Ok(())
                });
            }
            Ok(true)
        }
        Err(ModelVerificationError::Io(error)) if digest_mismatch(&error) => {
            if source.snapshot(false).is_ok_and(|after| after == now) {
                let _ = config.write(&rejected, &marker, || {
                    if config.read(&rejected, marker.len())?.is_some_and(|bytes| {
                        bytes.len() != marker.len() || !bytes.starts_with(MARKER)
                    }) {
                        return Err(SettingsError::Invalid(
                            "unrecognized model rejection marker",
                        ));
                    }
                    Ok(())
                });
            }
            Err(ModelVerificationError::Stale { model: pin.model })
        }
        Err(error) => Err(error),
    }
}

/// Check a directory against its receipt without rehashing, then run
/// `check` on each file.
pub(super) fn check_verified_contents(
    config: &Path,
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
    check: ContentCheck<'_>,
) -> Result<PathBuf, ModelVerificationError> {
    let source = ModelDirectory::open(weights, pin, manifest)?;
    source.check_receipt(&config_directory(config)?)?;
    source.check_contents(check)?;
    Ok(source.canonical)
}

/// Record a receipt from the files' identities without hashing their
/// contents, for tests whose sparse files stand in for pinned weights.
#[cfg(any(test, feature = "test-fixtures"))]
pub(super) fn record_identities_for_test(
    config: &Path,
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
) -> Result<(), ModelVerificationError> {
    let source = ModelDirectory::open(weights, pin, manifest)?;
    let bytes = serde_json::to_vec(&source.snapshot(false)?)?;
    config_directory(config)?
        .write(&source.receipt_name(), &bytes, || Ok(()))
        .map_err(receipt_error)
}

pub(super) fn verified_model_path(
    config: &Path,
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
) -> Result<PathBuf, ModelVerificationError> {
    let source = ModelDirectory::open(weights, pin, manifest)?;
    source.check_receipt(&config_directory(config)?)?;
    Ok(source.canonical)
}

/// Whether `config` holds a receipt for the model directory at `weights`,
/// current or stale: the model was verified there once.
pub(super) fn has_receipt(
    config: &Path,
    weights: &Path,
    pin: ModelPin,
    manifest: &ArtifactManifest,
) -> bool {
    let Ok(source) = ModelDirectory::open(weights, pin, manifest) else {
        return false;
    };
    config_directory(config).is_ok_and(|config| {
        matches!(
            config.read(&source.receipt_name(), MAX_RECEIPT_BYTES),
            Ok(Some(_))
        )
    })
}

fn receipt_name(format: &str, model: &str, canonical: &Path) -> String {
    let path = hex(&Sha256::digest(canonical.as_os_str().as_bytes()));
    format!("verified-{format}-{model}-{path}.json")
}

fn config_directory(config: &Path) -> Result<Directory, ModelVerificationError> {
    if !config.is_absolute() {
        return Err(ModelVerificationError::Invalid(
            "the verification config directory must be absolute",
        ));
    }
    let path = fs::canonicalize(config)?;
    Directory::open(&path)
        .map_err(receipt_error)?
        .ok_or(ModelVerificationError::Invalid(
            "the config directory is missing",
        ))
}

fn receipt_error(error: SettingsError) -> ModelVerificationError {
    match error {
        SettingsError::Io(error) => ModelVerificationError::Io(error),
        _ => ModelVerificationError::Invalid("could not access the private verification receipt"),
    }
}

impl<'a> ModelDirectory<'a> {
    fn open(
        path: &'a Path,
        pin: ModelPin,
        manifest: &'a ArtifactManifest,
    ) -> Result<Self, ModelVerificationError> {
        if !path.is_absolute() {
            return Err(ModelVerificationError::Invalid(
                "the model path must be absolute",
            ));
        }
        // Each pinned snapshot is flat. Each file is opened relative to
        // the directory descriptor so there are no intermediate symlinks.
        if manifest
            .artifacts()
            .iter()
            .any(|file| file.path().contains('/'))
        {
            return Err(ModelVerificationError::Invalid(
                "the model manifest must be flat",
            ));
        }
        let canonical = fs::canonicalize(path)?;
        let directory = File::from(
            rustix::fs::open(&canonical, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?,
        );
        let source = Self {
            requested: path,
            canonical,
            directory,
            pin,
            manifest,
        };
        source.check_directory()?;
        Ok(source)
    }

    fn check_directory(&self) -> io::Result<Inode> {
        let opened = self.directory.metadata()?;
        let named = fs::symlink_metadata(&self.canonical)?;
        let identity = Inode::of(&opened);
        if !opened.is_dir()
            || opened.uid() != rustix::process::geteuid().as_raw()
            || opened.mode() & 0o022 != 0
            || Inode::of(&named) != identity
            || fs::canonicalize(self.requested)? != self.canonical
        {
            return Err(invalid_weights(
                "the owner-controlled model directory changed",
            ));
        }
        Ok(identity)
    }

    fn check_inventory(&self) -> io::Result<()> {
        // A model runtime may discover weights or code by examining the whole
        // directory. Only the downloader's own metadata stays out of the pin.
        for entry in Dir::read_from(&self.directory).map_err(io::Error::from)? {
            let entry = entry.map_err(io::Error::from)?;
            let name = entry.file_name().to_bytes();
            if !matches!(
                name,
                b"." | b".." | b".cache" | b".quip-download" | b".DS_Store"
            ) && !self
                .manifest
                .artifacts()
                .iter()
                .any(|file| file.path().as_bytes() == name)
            {
                return Err(io::Error::new(io::ErrorKind::InvalidData, UnpinnedEntry));
            }
        }
        Ok(())
    }

    fn open_artifact(&self, artifact: &Artifact) -> io::Result<(File, FileStamp)> {
        let file = File::from(
            rustix::fs::openat(&self.directory, artifact.path(), READ_FLAGS, Mode::empty())
                .map_err(io::Error::from)?,
        );
        let stamp = FileStamp::checked(&file.metadata()?, artifact.size())?;
        Ok((file, stamp))
    }

    fn snapshot(&self, verify_contents: bool) -> io::Result<Receipt> {
        self.snapshot_with_progress(verify_contents, &DownloadCancellation::new(), &mut |_| {})
    }

    fn snapshot_with_progress(
        &self,
        verify_contents: bool,
        cancel: &DownloadCancellation,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> io::Result<Receipt> {
        let directory = self.check_directory()?;
        self.check_inventory()?;
        let mut artifacts = BTreeMap::new();
        let mut sample = DownloadProgress {
            total_bytes: self.manifest.total_bytes(),
            available_bytes: 0,
            verified_bytes: 0,
            transferred_bytes: 0,
            total_files: self.manifest.artifacts().len(),
            verified_files: 0,
            bytes_per_second: 0.0,
            eta: None,
            swarm: None,
        };
        let mut buffer = if verify_contents {
            vec![0; HASH_BUFFER_BYTES]
        } else {
            Vec::new()
        };
        let started = Instant::now();
        let mut last_report = started;
        for artifact in self.manifest.artifacts() {
            check_cancelled(cancel)?;
            let (mut file, identity) = self.open_artifact(artifact)?;
            if verify_contents {
                let mut hash = Sha256::new();
                let mut remaining = artifact.size();
                while remaining > 0 {
                    check_cancelled(cancel)?;
                    let take = remaining.min(buffer.len() as u64) as usize;
                    file.read_exact(&mut buffer[..take])?;
                    hash.update(&buffer[..take]);
                    remaining -= take as u64;
                    sample.available_bytes += take as u64;
                    let now = Instant::now();
                    if now.duration_since(last_report) >= PROGRESS_INTERVAL {
                        report_progress(sample, now.duration_since(started), progress);
                        last_report = now;
                    }
                }
                if FileStamp::checked(&file.metadata()?, artifact.size())? != identity {
                    return Err(invalid_weights(
                        "a model file changed while it was being verified",
                    ));
                }
                if hex(&hash.finalize()) != artifact.sha256() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, DigestMismatch));
                }
                sample.verified_files += 1;
                sample.verified_bytes += artifact.size();
                report_progress(sample, started.elapsed(), progress);
                last_report = Instant::now();
            }
            artifacts.insert(
                artifact.path().to_owned(),
                VerifiedFile {
                    sha256: artifact.sha256().to_owned(),
                    identity,
                },
            );
        }
        if self.check_directory()? != directory {
            return Err(invalid_weights(
                "the model directory changed during verification",
            ));
        }
        Ok(Receipt {
            version: RECEIPT_VERSION,
            canonical_path: self.canonical.clone(),
            directory,
            model: self.pin.model.to_owned(),
            repository: self.pin.repository.to_owned(),
            revision: self.pin.revision.to_owned(),
            format: self.pin.format.receipt_format(),
            artifacts,
        })
    }

    fn receipt_name(&self) -> String {
        receipt_name(
            self.pin.format.receipt_name(),
            self.pin.model,
            &self.canonical,
        )
    }

    fn check_receipt(&self, config: &Directory) -> Result<(), ModelVerificationError> {
        let bytes = config
            .read(&self.receipt_name(), MAX_RECEIPT_BYTES)
            .map_err(receipt_error)?
            .ok_or(ModelVerificationError::Invalid(
                "the model has no verification receipt; verify the model before starting it",
            ))?;
        let saved: Receipt = serde_json::from_slice(&bytes).map_err(|_| {
            ModelVerificationError::Invalid("the model verification receipt is invalid")
        })?;
        if self.snapshot(false)? != saved {
            return Err(ModelVerificationError::Stale {
                model: self.pin.model,
            });
        }
        Ok(())
    }

    #[cfg(test)]
    fn record(&self, config: &Directory) -> Result<(), ModelVerificationError> {
        self.record_with_progress(
            config,
            &no_content_check,
            &DownloadCancellation::new(),
            &mut |_| {},
        )
    }

    /// Run `check` on each pinned file through a descriptor opened relative
    /// to the directory.
    fn check_contents(&self, check: ContentCheck<'_>) -> Result<(), ModelVerificationError> {
        for artifact in self.manifest.artifacts() {
            let (file, _) = self.open_artifact(artifact)?;
            check(artifact, file)?;
        }
        Ok(())
    }

    fn record_with_progress(
        &self,
        config: &Directory,
        check: ContentCheck<'_>,
        cancel: &DownloadCancellation,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<(), ModelVerificationError> {
        check_cancelled(cancel)?;
        if self.check_receipt(config).is_ok() {
            return self.check_contents(check);
        }
        self.hash_and_record(config, check, cancel, progress)
    }

    fn hash_and_check(
        &self,
        check: ContentCheck<'_>,
        cancel: &DownloadCancellation,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<Receipt, ModelVerificationError> {
        check_cancelled(cancel)?;
        // Hash the same descriptors whose identities are recorded. The
        // downloader's completion alone does not bind this later path lookup.
        let receipt = self.snapshot_with_progress(true, cancel, progress)?;
        check_cancelled(cancel)?;
        // The content facts are checked on verified bytes, and a file that
        // fails them gets no receipt. Callers check the snapshot again.
        self.check_contents(check)?;
        Ok(receipt)
    }

    fn hash_and_record(
        &self,
        config: &Directory,
        check: ContentCheck<'_>,
        cancel: &DownloadCancellation,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<(), ModelVerificationError> {
        let receipt = self.hash_and_check(check, cancel, progress)?;
        let bytes = serde_json::to_vec(&receipt)?;
        if bytes.len() > MAX_RECEIPT_BYTES {
            return Err(ModelVerificationError::Invalid(
                "the verification receipt exceeds its size limit",
            ));
        }
        config
            .write(&self.receipt_name(), &bytes, || {
                check_cancelled(cancel)?;
                if self.snapshot(false)? == receipt {
                    Ok(())
                } else {
                    Err(SettingsError::Io(invalid_weights(
                        "the model changed before its verification receipt was published",
                    )))
                }
            })
            .map_err(receipt_error)
    }
}

fn report_progress(
    mut sample: DownloadProgress,
    elapsed: Duration,
    progress: &mut impl FnMut(DownloadProgress),
) {
    if sample.available_bytes != 0 && !elapsed.is_zero() {
        sample.bytes_per_second = sample.available_bytes as f64 / elapsed.as_secs_f64();
        sample.eta = Duration::try_from_secs_f64(
            (sample.total_bytes - sample.available_bytes) as f64 / sample.bytes_per_second,
        )
        .ok();
    }
    progress(sample);
}

fn check_cancelled(cancel: &DownloadCancellation) -> io::Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "model verification cancelled",
        ))
    } else {
        Ok(())
    }
}

fn invalid_weights(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_models::catalog::MODEL_CATALOG;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    fn mac_pin() -> ModelPin {
        let entry = MODEL_CATALOG[0];
        ModelPin {
            model: entry.id,
            repository: entry.mac_artifact.repository,
            revision: entry.mac_artifact.revision,
            format: ModelFormat::Omlx,
        }
    }

    fn gguf_pin() -> ModelPin {
        ModelPin {
            format: ModelFormat::Gguf {
                weights_quantization: "Q3_K_M",
                projector_quantization: "F16",
            },
            ..mac_pin()
        }
    }

    fn fixture(root: &Path) -> (PathBuf, PathBuf, ArtifactManifest) {
        let config = root.join("config");
        let weights = root.join("weights");
        fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
        fs::DirBuilder::new().mode(0o755).create(&weights).unwrap();
        let payload = b"pinned bytes";
        fs::write(weights.join("config.json"), payload).unwrap();
        let artifact = Artifact::new(
            "config.json",
            "https://example.invalid/model/config.json",
            payload.len() as u64,
            &hex(&Sha256::digest(payload)),
        )
        .unwrap();
        let manifest =
            ArtifactManifest::new(MODEL_CATALOG[0].mac_artifact.revision, vec![artifact]).unwrap();
        (config, weights, manifest)
    }

    #[test]
    fn migrated_files_require_fresh_hashes_before_the_receipt_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let config = config_directory(&config).unwrap();
        let model = mac_pin();
        let original = ModelDirectory::open(&weights, model, &manifest).unwrap();
        original.record(&config).unwrap();
        let prior = root.path().join("prior");
        fs::rename(&weights, &prior).unwrap();
        fs::create_dir(&weights).unwrap();
        let migrated = weights.join("config.json");
        fs::copy(prior.join("config.json"), &migrated).unwrap();
        let copied = ModelDirectory::open(&weights, model, &manifest).unwrap();
        let stale = copied.check_receipt(&config).unwrap_err();
        assert!(matches!(stale, ModelVerificationError::Stale { .. }));
        let repair = crate::engine::omlx::OmlxError::from(stale);
        assert!(
            repair
                .to_string()
                .contains(&format!("quip model download {}", model.model))
        );
        let saved = || {
            config
                .read(&copied.receipt_name(), MAX_RECEIPT_BYTES)
                .unwrap()
                .unwrap()
        };
        let before = saved();
        fs::write(&migrated, b"pinned bytez").unwrap();
        let recover = |progress: &mut dyn FnMut(DownloadProgress)| {
            refresh_after_copy(config.path(), &weights, model, &manifest, &mut |sample| {
                progress(sample)
            })
        };
        assert!(recover(&mut |_| {}).is_err());
        let marker = format!("{}.rejected", copied.receipt_name());
        assert!(config.read(&marker, 128).unwrap().is_some());
        assert!(recover(&mut |_| panic!("retry rehashed the same rejected snapshot")).is_err());
        assert_eq!(before, saved());
        fs::copy(prior.join("config.json"), &migrated).unwrap();
        let mut verified = 0;
        assert!(recover(&mut |sample| verified = sample.verified_bytes).unwrap());
        assert_eq!(verified, manifest.total_bytes());
        assert_ne!(before, saved());
        assert!(config.read(&marker, 128).unwrap().is_none());
        copied.check_receipt(&config).unwrap();
        assert!(!recover(&mut |_| panic!("rehashed a current receipt")).unwrap());
    }

    #[test]
    fn automatic_verification_requires_a_prior_receipt_for_the_same_pins() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let model = mac_pin();
        let refresh = |pin| {
            refresh_after_copy(&config, &weights, pin, &manifest, &mut |_| {
                panic!("unrecognized snapshot must not be adopted")
            })
        };
        assert!(!refresh(model).unwrap());
        let dir = config_directory(&config).unwrap();
        let source = ModelDirectory::open(&weights, model, &manifest).unwrap();
        source.record(&dir).unwrap();
        let original = dir
            .read(&source.receipt_name(), MAX_RECEIPT_BYTES)
            .unwrap()
            .unwrap();
        let mut wrong: Receipt = serde_json::from_slice(&original).unwrap();
        wrong.revision.push('a');
        dir.write(
            &source.receipt_name(),
            &serde_json::to_vec(&wrong).unwrap(),
            || Ok(()),
        )
        .unwrap();
        assert!(!refresh(model).unwrap());
        dir.write(&source.receipt_name(), b"invalid", || Ok(()))
            .unwrap();
        assert!(refresh(model).is_err());
        assert_eq!(
            dir.read(&source.receipt_name(), MAX_RECEIPT_BYTES)
                .unwrap()
                .unwrap(),
            b"invalid"
        );
    }

    #[test]
    fn checking_retained_files_does_not_undo_removal() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let directory = config_directory(&config).unwrap();
        let model = if cfg!(target_os = "linux") {
            gguf_pin()
        } else {
            mac_pin()
        };
        let weights = weights.canonicalize().unwrap();
        let registered = || removal::registered(&directory, model.model, &weights).unwrap();
        let verify = || {
            verify_unregistered_model(
                &weights,
                model,
                &manifest,
                &no_content_check,
                &DownloadCancellation::new(),
                |_| {},
            )
        };
        let register = || {
            reverify_model_for_setup(
                &config,
                &weights,
                model,
                &manifest,
                &no_content_check,
                &DownloadCancellation::new(),
                |_| {},
            )
        };
        register().unwrap();
        assert!(registered());
        assert!(removal::forget(&directory, model.model, &weights).unwrap());
        assert_eq!(verify().unwrap(), weights);
        assert!(!registered());
        let file = weights.join("config.json");
        fs::write(&file, b"pinned bytez").unwrap();
        assert!(verify().is_err());
        assert!(!registered());
        fs::write(file, b"pinned bytes").unwrap();
        register().unwrap();
        assert!(registered());
    }

    #[test]
    fn explicit_verification_reads_bytes_even_when_the_receipt_is_current() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let model = mac_pin();
        fs::write(weights.join("config.json"), b"pinned bytez").unwrap();
        record_identities_for_test(&config, &weights, model, &manifest).unwrap();
        verified_model_path(&config, &weights, model, &manifest).unwrap();
        let verify = || {
            reverify_model_for_setup(
                &config,
                &weights,
                model,
                &manifest,
                &no_content_check,
                &DownloadCancellation::new(),
                |_| {},
            )
        };
        let cancel = DownloadCancellation::new();
        cancel.cancel();
        assert!(
            reverify_model_for_setup(
                &config,
                &weights,
                model,
                &manifest,
                &no_content_check,
                &cancel,
                |_| {}
            )
            .is_err()
        );
        verified_model_path(&config, &weights, model, &manifest).unwrap();
        assert!(verify().is_err());
        assert!(verified_model_path(&config, &weights, model, &manifest).is_err());
        fs::write(weights.join("config.json"), b"pinned bytes").unwrap();
        verify().unwrap();
        verified_model_path(&config, &weights, model, &manifest).unwrap();
    }

    #[test]
    fn old_weight_paths_can_be_reused_by_canonical_alias() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let config = config_directory(&config).unwrap();
        fs::create_dir(weights.join(".cache")).unwrap();
        fs::set_permissions(
            weights.join("config.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let alias = root.path().join("alias");
        symlink(&weights, &alias).unwrap();
        let first = ModelDirectory::open(&alias, mac_pin(), &manifest).unwrap();
        assert!(first.check_receipt(&config).is_err());
        first.record(&config).unwrap();
        first.record(&config).unwrap();
        let receipt = config.path().join(first.receipt_name());
        assert!(
            first
                .receipt_name()
                .starts_with("verified-omlx-qwen4-abliterated-")
        );
        assert_eq!(fs::metadata(&receipt).unwrap().mode() & 0o777, 0o600);
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
        assert_eq!(saved["version"], 1);
        assert!(saved.get("format").is_none());
        let canonical = ModelDirectory::open(&weights, mac_pin(), &manifest).unwrap();
        canonical.check_receipt(&config).unwrap();
        assert_eq!(first.receipt_name(), canonical.receipt_name());

        let mut new_pin = mac_pin();
        new_pin.revision = "new-pin";
        let new = ModelDirectory::open(&weights, new_pin, &manifest).unwrap();
        assert!(new.check_receipt(&config).is_err());
    }

    #[test]
    fn receipts_are_bound_to_format_quantizations_model_revision_and_directory() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let config = config_directory(&config).unwrap();
        // Set up the same artifact bytes under both formats to isolate the
        // receipt format checks from file and revision differences.
        let mac = ModelDirectory::open(&weights, mac_pin(), &manifest).unwrap();
        let gguf = ModelDirectory::open(&weights, gguf_pin(), &manifest).unwrap();
        mac.record(&config).unwrap();
        gguf.record(&config).unwrap();
        assert_ne!(mac.receipt_name(), gguf.receipt_name());
        let mac_receipt = config
            .read(&mac.receipt_name(), MAX_RECEIPT_BYTES)
            .unwrap()
            .unwrap();
        let gguf_receipt = config
            .read(&gguf.receipt_name(), MAX_RECEIPT_BYTES)
            .unwrap()
            .unwrap();
        config
            .write(&mac.receipt_name(), &gguf_receipt, || Ok(()))
            .unwrap();
        config
            .write(&gguf.receipt_name(), &mac_receipt, || Ok(()))
            .unwrap();
        assert!(mac.check_receipt(&config).is_err());
        assert!(gguf.check_receipt(&config).is_err());
        gguf.record(&config).unwrap();
        gguf.check_receipt(&config).unwrap();

        for pin in [
            ModelPin {
                model: "qwen4-standard",
                ..gguf_pin()
            },
            ModelPin {
                revision: "a different revision",
                ..gguf_pin()
            },
            ModelPin {
                format: ModelFormat::Gguf {
                    weights_quantization: "Q4_K_M",
                    projector_quantization: "F16",
                },
                ..gguf_pin()
            },
        ] {
            let other = ModelDirectory::open(&weights, pin, &manifest).unwrap();
            config
                .write(&other.receipt_name(), &gguf_receipt, || Ok(()))
                .unwrap();
            assert!(other.check_receipt(&config).is_err());
        }

        let other_path = root.path().join("copy");
        fs::create_dir(&other_path).unwrap();
        fs::copy(weights.join("config.json"), other_path.join("config.json")).unwrap();
        let copy = ModelDirectory::open(&other_path, gguf_pin(), &manifest).unwrap();
        config
            .write(&copy.receipt_name(), &gguf_receipt, || Ok(()))
            .unwrap();
        assert!(copy.check_receipt(&config).is_err());
    }

    #[test]
    fn cancelled_gguf_verification_publishes_no_receipt() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let cancel = DownloadCancellation::new();
        let error = verify_model_for_setup(
            &config,
            &weights,
            gguf_pin(),
            &manifest,
            &no_content_check,
            &cancel,
            |sample| {
                assert_eq!(sample.verified_bytes, manifest.total_bytes());
                cancel.cancel();
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, ModelVerificationError::Io(error) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0);
    }

    #[test]
    fn same_size_replacement_and_unpinned_content_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let config = config_directory(&config).unwrap();
        let source = ModelDirectory::open(&weights, mac_pin(), &manifest).unwrap();
        source.record(&config).unwrap();
        let artifact = weights.join("config.json");
        let modified = fs::metadata(&artifact).unwrap().modified().unwrap();
        fs::write(&artifact, b"unsafe bytes").unwrap();
        File::open(&artifact)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(source.check_receipt(&config).is_err());
        assert!(source.record(&config).is_err());

        fs::write(&artifact, b"pinned bytes").unwrap();
        fs::write(weights.join("foreign.safetensors"), b"unpinned").unwrap();
        assert!(source.record(&config).is_err());
        fs::remove_file(weights.join("foreign.safetensors")).unwrap();
        source.record(&config).unwrap();
        source.check_receipt(&config).unwrap();

        fs::remove_file(&artifact).unwrap();
        let target = root.path().join("unchanged copy");
        fs::write(&target, b"pinned bytes").unwrap();
        symlink(target, &artifact).unwrap();
        assert!(source.check_receipt(&config).is_err());
        assert!(source.record(&config).is_err());
    }

    /// A receipt that went stale still shows the model was verified in that
    /// directory; a directory never verified, or another one, has none.
    #[test]
    fn a_stale_receipt_still_shows_the_model_was_verified_there() {
        let root = tempfile::tempdir().unwrap();
        let (config_path, weights, manifest) = fixture(root.path());
        let recorded = || has_receipt(&config_path, &weights, mac_pin(), &manifest);
        assert!(!recorded());
        let config = config_directory(&config_path).unwrap();
        let source = ModelDirectory::open(&weights, mac_pin(), &manifest).unwrap();
        source.record(&config).unwrap();
        assert!(recorded());

        fs::write(weights.join("config.json"), b"pinned bytez").unwrap();
        assert!(source.check_receipt(&config).is_err());
        assert!(recorded());

        let elsewhere = root.path().join("elsewhere");
        fs::DirBuilder::new()
            .mode(0o755)
            .create(&elsewhere)
            .unwrap();
        assert!(!has_receipt(&config_path, &elsewhere, mac_pin(), &manifest));
        assert!(!has_receipt(
            &config_path,
            &root.path().join("missing"),
            mac_pin(),
            &manifest
        ));
    }

    #[test]
    fn verification_does_not_overwrite_a_receipt_directory() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let config = config_directory(&config).unwrap();
        let source = ModelDirectory::open(&weights, mac_pin(), &manifest).unwrap();
        let receipt = config.path().join(source.receipt_name());
        fs::create_dir(&receipt).unwrap();
        assert!(source.record(&config).is_err());
        assert!(receipt.is_dir());
        assert_eq!(fs::read_dir(config.path()).unwrap().count(), 1);
    }
}
