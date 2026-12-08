//! Reuse content verification by checking the identity of each pinned file.

use super::OmlxError;
use crate::settings::{SettingsError, filesystem::Directory};
use quip_models::{
    catalog::{CatalogEntry, catalog_entry, mac_download_manifest},
    download::{Artifact, ArtifactManifest, DownloadCancellation, DownloadProgress},
};
use rustix::fs::{Dir, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const RECEIPT_VERSION: u32 = 1;
const MAX_RECEIPT_BYTES: usize = 64 * 1024;
const HASH_BUFFER_BYTES: usize = 1024 * 1024;
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW);

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    canonical_path: PathBuf,
    directory: Inode,
    model: String,
    repository: String,
    revision: String,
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
        // Older qwen-pi weights may be readable by other users. Quip can reuse
        // them when only their owner can change them.
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o022 != 0
            || metadata.len() != expected_size
        {
            return Err(invalid_weights(
                "pinned oMLX files must be owner-controlled regular files of the expected size",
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
    pin: &'a CatalogEntry,
    manifest: &'a ArtifactManifest,
}

/// Verify the pinned bytes and record the file identities in private config.
/// Run this blocking operation outside the daemon's async worker pool.
pub fn record_verified_model(config: &Path, model: &str, weights: &Path) -> Result<(), OmlxError> {
    verify_model_for_setup(config, model, weights, &DownloadCancellation::new(), |_| {})?;
    Ok(())
}

/// Fully verify the selected model and return its canonical, recorded location.
pub fn verify_model_for_setup(
    config: &Path,
    model: &str,
    weights: &Path,
    cancellation: &DownloadCancellation,
    mut progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, OmlxError> {
    let (pin, manifest) = model_manifest(model)?;
    let directory = ModelDirectory::open(weights, pin, &manifest)?;
    directory.record_with_progress(&config_directory(config)?, cancellation, &mut progress)?;
    Ok(directory.canonical)
}

/// Check that a previously verified directory still matches the current pin.
/// Startup checks file metadata without reading model tensors.
pub fn verified_model_path(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<PathBuf, OmlxError> {
    let (pin, manifest) = model_manifest(model)?;
    let source = ModelDirectory::open(weights, pin, &manifest)?;
    source.check_receipt(&config_directory(config)?)?;
    Ok(source.canonical)
}

fn model_manifest(model: &str) -> Result<(&'static CatalogEntry, ArtifactManifest), OmlxError> {
    let pin = catalog_entry(model).ok_or(OmlxError::Invalid("unknown pinned oMLX model"))?;
    let manifest = mac_download_manifest(pin)
        .map_err(|_| OmlxError::Invalid("the pinned oMLX model manifest is invalid"))?;
    Ok((pin, manifest))
}

fn config_directory(config: &Path) -> Result<Directory, OmlxError> {
    if !config.is_absolute() {
        return Err(OmlxError::Invalid(
            "the oMLX verification config directory must be absolute",
        ));
    }
    let path = fs::canonicalize(config)?;
    Directory::open(&path)
        .map_err(receipt_error)?
        .ok_or(OmlxError::Invalid("the oMLX config directory is missing"))
}

fn receipt_error(error: SettingsError) -> OmlxError {
    match error {
        SettingsError::Io(error) => OmlxError::Io(error),
        _ => OmlxError::Invalid("could not access the private oMLX verification receipt"),
    }
}

impl<'a> ModelDirectory<'a> {
    fn open(
        path: &'a Path,
        pin: &'a CatalogEntry,
        manifest: &'a ArtifactManifest,
    ) -> Result<Self, OmlxError> {
        if !path.is_absolute() {
            return Err(OmlxError::Invalid("the oMLX model path must be absolute"));
        }
        // Both pinned Mac snapshots are flat. Each file is opened relative to
        // the directory descriptor so there are no intermediate symlinks.
        if manifest
            .artifacts()
            .iter()
            .any(|file| file.path().contains('/'))
        {
            return Err(OmlxError::Invalid("the oMLX model manifest must be flat"));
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
                "the owner-controlled oMLX model directory changed",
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
                return Err(invalid_weights(
                    "the oMLX model directory contains an unpinned entry",
                ));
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
        };
        let mut buffer = if verify_contents {
            vec![0; HASH_BUFFER_BYTES]
        } else {
            Vec::new()
        };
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
                }
                if hex(&hash.finalize()) != artifact.sha256()
                    || FileStamp::checked(&file.metadata()?, artifact.size())? != identity
                {
                    return Err(invalid_weights(
                        "an oMLX file differs from its pinned content",
                    ));
                }
                sample.verified_files += 1;
                sample.verified_bytes += artifact.size();
                sample.available_bytes = sample.verified_bytes;
                progress(sample);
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
                "the oMLX model directory changed during verification",
            ));
        }
        Ok(Receipt {
            version: RECEIPT_VERSION,
            canonical_path: self.canonical.clone(),
            directory,
            model: self.pin.id.to_owned(),
            repository: self.pin.mac_artifact.repository.to_owned(),
            revision: self.pin.mac_artifact.revision.to_owned(),
            artifacts,
        })
    }

    fn receipt_name(&self) -> String {
        let path = hex(&Sha256::digest(self.canonical.as_os_str().as_bytes()));
        format!("verified-omlx-{}-{path}.json", self.pin.id)
    }

    fn check_receipt(&self, config: &Directory) -> Result<(), OmlxError> {
        let bytes = config
            .read(&self.receipt_name(), MAX_RECEIPT_BYTES)
            .map_err(receipt_error)?
            .ok_or(OmlxError::Invalid(
                "the oMLX model has no verification receipt; verify the model before starting it",
            ))?;
        let saved: Receipt = serde_json::from_slice(&bytes)
            .map_err(|_| OmlxError::Invalid("the oMLX model verification receipt is invalid"))?;
        if self.snapshot(false)? != saved {
            return Err(OmlxError::Invalid(
                "the oMLX verification receipt is stale; verify the model before starting it",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    fn record(&self, config: &Directory) -> Result<(), OmlxError> {
        self.record_with_progress(config, &DownloadCancellation::new(), &mut |_| {})
    }

    fn record_with_progress(
        &self,
        config: &Directory,
        cancel: &DownloadCancellation,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<(), OmlxError> {
        check_cancelled(cancel)?;
        if self.check_receipt(config).is_ok() {
            return Ok(());
        }
        // Hash the same descriptors whose identities are recorded. The
        // downloader's completion alone does not bind this later path lookup.
        let receipt = self.snapshot_with_progress(true, cancel, progress)?;
        check_cancelled(cancel)?;
        let bytes = serde_json::to_vec(&receipt)?;
        if bytes.len() > MAX_RECEIPT_BYTES {
            return Err(OmlxError::Invalid(
                "the oMLX verification receipt exceeds its size limit",
            ));
        }
        config
            .write(&self.receipt_name(), &bytes, || {
                if self.snapshot(false)? == receipt {
                    Ok(())
                } else {
                    Err(SettingsError::Io(invalid_weights(
                        "the oMLX model changed before its verification receipt was published",
                    )))
                }
            })
            .map_err(receipt_error)
    }
}

fn check_cancelled(cancel: &DownloadCancellation) -> io::Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "oMLX model verification cancelled",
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
        let first = ModelDirectory::open(&alias, &MODEL_CATALOG[0], &manifest).unwrap();
        assert!(first.check_receipt(&config).is_err());
        first.record(&config).unwrap();
        first.record(&config).unwrap();
        let receipt = config.path().join(first.receipt_name());
        assert_eq!(fs::metadata(receipt).unwrap().mode() & 0o777, 0o600);
        let canonical = ModelDirectory::open(&weights, &MODEL_CATALOG[0], &manifest).unwrap();
        canonical.check_receipt(&config).unwrap();
        assert_eq!(first.receipt_name(), canonical.receipt_name());

        let mut new_pin = MODEL_CATALOG[0];
        new_pin.mac_artifact.revision = "new-pin";
        let new = ModelDirectory::open(&weights, &new_pin, &manifest).unwrap();
        assert!(new.check_receipt(&config).is_err());
    }

    #[test]
    fn same_size_replacement_and_unpinned_content_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let config = config_directory(&config).unwrap();
        let source = ModelDirectory::open(&weights, &MODEL_CATALOG[0], &manifest).unwrap();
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

    #[test]
    fn verification_does_not_overwrite_a_receipt_directory() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights, manifest) = fixture(root.path());
        let config = config_directory(&config).unwrap();
        let source = ModelDirectory::open(&weights, &MODEL_CATALOG[0], &manifest).unwrap();
        let receipt = config.path().join(source.receipt_name());
        fs::create_dir(&receipt).unwrap();
        assert!(source.record(&config).is_err());
        assert!(receipt.is_dir());
        assert_eq!(fs::read_dir(config.path()).unwrap().count(), 1);
    }
}
