//! Prepare a private, pinned Python environment for the managed oMLX adapter.
//! A verified generation can be used independently of the installer cache.

mod archive;
mod install;
mod pins;
mod process;

#[cfg(test)]
mod tests;

use crate::{
    capacity::host::{Eligibility, HostFacts, HostIneligible},
    settings::{
        SettingsError,
        filesystem::{Directory, Lock},
    },
};
use pins::Pins;
use quip_models::download::{
    DownloadCancellation, DownloadError, DownloadOptions, DownloadProgress, Downloader,
};
use quip_types::CommandId;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::ExitStatus,
};

const GIB: u64 = 1 << 30;
const WORKING_SPACE: u64 = 5 * GIB;
const LOCK: &str = "provision.lock";
const RECEIPT_VERSION: u32 = 1;
const MAX_RECEIPT: usize = 4096;

// Both official 0.8.5 environments have the same package pins. A change
// to the launcher's copyright line changed the digest in later receipts.
const PREVIOUS_IDENTITY: &str = "b879138a0709b77595eb086334d1999d0addf15447336484ea50a59bada604e1";
const INITIAL_IDENTITY: &str = "bae87a7e20ef88b70844f5701346db757711d4e840a6ab09281e15eee8146150";

/// Keep the receipt's exact identity for capacity checks. Multiple
/// generations can coexist under the same environment root.
fn previous_identity(python: &Path) -> Option<&'static str> {
    if !python.ends_with("venv/bin/python") {
        return None;
    }
    let directory = Directory::open(python.ancestors().nth(4)?).ok()??;
    [PREVIOUS_IDENTITY, INITIAL_IDENTITY]
        .into_iter()
        .find(|identity| {
            matches!(read_receipt(&directory, identity), Ok(Some(env)) if env.python() == python)
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Release {
    Previous,
    Current,
}

impl Release {
    pub(super) fn configured(python: &Path) -> Self {
        if previous_identity(python).is_some() {
            return Self::Previous;
        }
        Self::Current
    }

    pub(super) fn version(self) -> &'static str {
        match self {
            Self::Previous => "0.8.5",
            Self::Current => super::OMLX_VERSION,
        }
    }

    pub(super) fn launcher(self) -> &'static str {
        match self {
            Self::Previous => include_str!("../compat_085.py"),
            Self::Current => pins::COMPAT,
        }
    }

    pub(super) fn check_model(
        self,
        entry: &quip_models::catalog::CatalogEntry,
    ) -> Result<(), super::OmlxError> {
        use quip_models::catalog::{CASCADE_FAMILY, QWEN4_FAMILY};
        if self == Self::Previous && !matches!(entry.family, QWEN4_FAMILY | CASCADE_FAMILY) {
            return Err(super::OmlxError::UpgradeRequired { model: entry.id });
        }
        Ok(())
    }
}

/// Bind a capacity measurement to the interpreter that actually serves it.
pub(crate) fn configured_identity(python: &Path) -> (&'static str, String) {
    match previous_identity(python) {
        Some(identity) => (Release::Previous.version(), identity.to_owned()),
        None => (Release::Current.version(), environment_identity()),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProvisionError {
    #[error(transparent)]
    Ineligible(#[from] HostIneligible),
    #[error("oMLX provisioning needs {required} free bytes, found {available}")]
    InsufficientDisk { required: u64, available: u64 },
    #[error("another oMLX install owns this environment directory")]
    Busy,
    #[error("oMLX provisioning was cancelled")]
    Cancelled,
    #[error("{0}")]
    Invalid(&'static str),
    #[error("timed out while {0}")]
    Timeout(&'static str),
    #[error("oMLX installer output exceeded its limit while {0}")]
    OutputLimit(&'static str),
    #[error("failed while {step} ({status}): {diagnostic}")]
    Installer {
        step: &'static str,
        status: ExitStatus,
        diagnostic: String,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    State(#[from] SettingsError),
    #[error(transparent)]
    Download(#[from] DownloadError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacOmlxHost {
    pub macos_major: u16,
    pub memory_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum ProvisionProgress {
    Download(DownloadProgress),
    Step(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmlxEnvironment {
    directory: PathBuf,
    python: PathBuf,
}

impl OmlxEnvironment {
    pub fn python(&self) -> &Path {
        &self.python
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    identity: String,
    generation: CommandId,
}

/// Check the Mac profile's requirements before downloading: native Apple
/// Silicon, macOS 15 or newer and 96 GiB of unified memory. The error lists
/// every unmet requirement.
pub fn probe_host() -> Result<MacOmlxHost, ProvisionError> {
    let facts = HostFacts::detect();
    Eligibility::omlx(&facts).into_result()?;
    facts
        .mac()
        .and_then(|mac| {
            Some(MacOmlxHost {
                macos_major: mac.macos_major()?,
                memory_bytes: mac.memory_bytes?,
            })
        })
        .ok_or(ProvisionError::Invalid(
            "could not read this Mac's oMLX prerequisites",
        ))
}

/// Digest of the pinned packages and managed launcher in this build's
/// managed environment.
pub fn environment_identity() -> String {
    Pins::identity()
}

/// Locate this build's completed environment without changing anything.
pub fn installed(root: &Path) -> Result<Option<OmlxEnvironment>, ProvisionError> {
    validate_root(root)?;
    Directory::open(root)?.map_or(Ok(None), |root| read_receipt(&root, &Pins::identity()))
}

/// Whether the interpreter selected in settings can serve this companion.
/// Only a generation Quip provisioned in this installation can be upgraded
/// automatically. A custom Python must never be replaced on a model switch.
pub fn supports_model(
    root: &Path,
    python: &Path,
    entry: &quip_models::catalog::CatalogEntry,
) -> Result<bool, ProvisionError> {
    validate_root(root)?;
    let root = Directory::open(root)?.ok_or(ProvisionError::Invalid("missing oMLX store"))?;
    if python.ancestors().nth(4) == Some(root.path()) && previous_identity(python).is_some() {
        return Ok(Release::Previous.check_model(entry).is_ok());
    }
    if read_receipt(&root, &Pins::identity())?.is_some_and(|env| env.python() == python) {
        return Ok(Release::Current.check_model(entry).is_ok());
    }
    Err(ProvisionError::Invalid("unrecognized oMLX interpreter"))
}

/// Create or reuse a standalone oMLX environment below an existing private
/// runtime's directory. Runtime activation is the caller's responsibility.
pub async fn provision(
    root: &Path,
    cancellation: &DownloadCancellation,
    mut progress: impl FnMut(ProvisionProgress),
) -> Result<OmlxEnvironment, ProvisionError> {
    probe_host()?;
    check_cancelled(cancellation)?;
    let identity = Pins::identity();
    let root = open_root(root)?;
    let _operation = operation_lock(&root)?;
    if let Some(environment) = read_receipt(&root, &identity)? {
        return Ok(environment);
    }

    let pins = Pins::load()?;
    let manifest = pins.manifest(&identity)?;
    let assets = root.path().join(format!("assets-{identity}"));
    let required = WORKING_SPACE.saturating_add(manifest.total_bytes());
    let available = fs2::available_space(root.path())?;
    if available < required {
        return Err(ProvisionError::InsufficientDisk {
            required,
            available,
        });
    }
    let assets = open_root(&assets)?;
    Downloader::new(DownloadOptions::default())?
        .download(&manifest, assets.path(), cancellation, |sample| {
            progress(ProvisionProgress::Download(sample));
        })
        .await
        .map_err(|error| {
            if cancellation.is_cancelled() {
                ProvisionError::Cancelled
            } else {
                error.into()
            }
        })?;
    check_cancelled(cancellation)?;

    // Build the venv at a stable absolute path. Entry points and pyvenv.cfg
    // can store paths to both interpreters, so do not rename this directory.
    let generation_id = CommandId::new();
    let generation = generation_path(&root, generation_id);
    DirBuilder::new().mode(0o700).create(&generation)?;
    let result = async {
        install::install(
            &pins,
            assets.path(),
            &generation,
            cancellation,
            &mut progress,
        )
        .await?;
        sync_generation(&generation, cancellation).await?;
        check_cancelled(cancellation)?;
        verify_generation(&root, generation_id)
    }
    .await;
    let environment = match result {
        Ok(environment) => environment,
        Err(error) => {
            let _ = fs::remove_dir_all(&generation);
            return Err(error);
        }
    };

    // A directory sync failure after publication is ambiguous. Preserve the
    // completed generation so a visible receipt can still be revalidated.
    publish(&root, &identity, generation_id)?;
    Ok(environment)
}

fn validate_root(path: &Path) -> Result<(), ProvisionError> {
    if !path.is_absolute()
        || path.file_name().is_none()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(ProvisionError::Invalid(
            "oMLX environment root must be an absolute directory without parent traversal",
        ));
    }
    Ok(())
}

fn open_root(path: &Path) -> Result<Directory, ProvisionError> {
    validate_root(path)?;
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            File::open(path.parent().expect("checked private directory parent"))?.sync_all()?
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    Directory::open(path)?.ok_or(ProvisionError::Invalid(
        "private oMLX environment directory disappeared",
    ))
}

/// Take the provisioning operation's lock, released when dropped.
fn operation_lock(root: &Directory) -> Result<Lock, ProvisionError> {
    root.try_lock(LOCK).map_err(|error| match error {
        SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
            ProvisionError::Busy
        }
        other => other.into(),
    })
}

fn generation_path(root: &Directory, generation: CommandId) -> PathBuf {
    root.path().join(format!("generation-{generation}"))
}

fn verify_generation(
    root: &Directory,
    generation: CommandId,
) -> Result<OmlxEnvironment, ProvisionError> {
    let directory = generation_path(root, generation);
    let owned = Directory::open(&directory)?.ok_or(ProvisionError::Invalid(
        "the completed oMLX generation directory is missing",
    ))?;
    let venv = directory.join("venv");
    let python = venv.join("bin/python");
    let canonical_python = fs::canonicalize(&python)?;
    let metadata = fs::metadata(&canonical_python)?;
    if owned.path() != directory
        || fs::canonicalize(&venv)? != venv
        || canonical_python != directory.join("python/bin/python3.13")
        || !metadata.is_file()
        || metadata.permissions().mode() & 0o111 == 0
    {
        return Err(ProvisionError::Invalid(
            "the oMLX interpreter escapes its pinned generation",
        ));
    }
    Ok(OmlxEnvironment { directory, python })
}

fn receipt_name(identity: &str) -> String {
    format!("ready-{identity}.json")
}

fn read_receipt(
    root: &Directory,
    identity: &str,
) -> Result<Option<OmlxEnvironment>, ProvisionError> {
    let Some(bytes) = root.read(&receipt_name(identity), MAX_RECEIPT)? else {
        return Ok(None);
    };
    let receipt: Receipt = serde_json::from_slice(&bytes)
        .map_err(|_| ProvisionError::Invalid("oMLX installation receipt is invalid"))?;
    if receipt.version != RECEIPT_VERSION || receipt.identity != identity {
        return Err(ProvisionError::Invalid(
            "oMLX installation receipt differs from this build",
        ));
    }
    verify_generation(root, receipt.generation).map(Some)
}

fn publish(root: &Directory, identity: &str, generation: CommandId) -> Result<(), ProvisionError> {
    let name = receipt_name(identity);
    let bytes = serde_json::to_vec(&Receipt {
        version: RECEIPT_VERSION,
        identity: identity.to_owned(),
        generation,
    })
    .map_err(|_| ProvisionError::Invalid("could not encode the oMLX installation receipt"))?;
    root.write(&name, &bytes, || {
        if root.read(&name, MAX_RECEIPT)?.is_some() {
            return Err(SettingsError::Conflict);
        }
        Ok(())
    })?;
    Ok(())
}

fn check_cancelled(cancellation: &DownloadCancellation) -> Result<(), ProvisionError> {
    if cancellation.is_cancelled() {
        Err(ProvisionError::Cancelled)
    } else {
        Ok(())
    }
}

async fn sync_generation(
    generation: &Path,
    cancel: &DownloadCancellation,
) -> Result<(), ProvisionError> {
    let path = generation.to_path_buf();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || sync_tree(&path, &cancel))
        .await
        .map_err(|_| ProvisionError::Invalid("oMLX filesystem verification stopped unexpectedly"))?
}

fn sync_tree(path: &Path, cancel: &DownloadCancellation) -> Result<(), ProvisionError> {
    check_cancelled(cancel)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            sync_tree(&entry?.path(), cancel)?;
        }
    } else if metadata.file_type().is_symlink() {
        return Ok(());
    } else if !metadata.is_file() {
        return Err(ProvisionError::Invalid(
            "unexpected file type in the oMLX environment",
        ));
    }
    File::open(path)?.sync_all()?;
    Ok(())
}
