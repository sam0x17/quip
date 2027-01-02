//! Where a curated model's files go and how they are checked, shared by
//! `quip model download`, `quip setup`, `/settings` staging and the
//! daemon's install jobs, so every path chooses, locks and verifies the same
//! directory the same way. The lock is [`SettingsStore::lock_model_download`]
//! (`model-<id>.lock` in the config directory), and the receipt is the one
//! [`platform_weights`] writes.

use crate::settings::{Settings, SettingsError, SettingsStore};
use quip_models::{
    catalog::{CatalogEntry, MODEL_CATALOG, ModelVariant},
    download::{ArtifactManifest, DownloadError},
};
use std::{
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Component, Path, PathBuf},
};

/// The pinned files a curated model downloads on this operating system.
#[cfg(target_os = "linux")]
pub use quip_models::catalog::linux_download_manifest as platform_manifest;
/// The pinned files a curated model downloads on this operating system.
#[cfg(not(target_os = "linux"))]
pub use quip_models::catalog::mac_download_manifest as platform_manifest;

/// The receipts of this operating system's model files.
#[cfg(target_os = "linux")]
pub use crate::engine::llama_weights as platform_weights;
/// The receipts of this operating system's model files.
#[cfg(not(target_os = "linux"))]
pub use crate::engine::omlx as platform_weights;

/// Why a model directory cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Download(#[from] DownloadError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("model destination overlaps the location for {0}")]
    Overlap(&'static str),
    #[error(
        "this directory belongs to another GGUF tier or model. Use a separate directory for the default download"
    )]
    DifferentWeights,
    #[error("the download location changed or is unavailable")]
    Changed,
}

/// The name of `entry` on this operating system.
pub fn model_name(entry: &CatalogEntry) -> &'static str {
    if cfg!(target_os = "linux") {
        linux_model_name(entry)
    } else {
        mac_model_name(entry)
    }
}

/// The oMLX picker describes support even when the companion is still
/// downloading or the engine has fallen back to ordinary decoding.
pub fn mac_model_name(entry: &CatalogEntry) -> &'static str {
    if quip_models::catalog::mac_dflash(entry).is_none() {
        return entry.name;
    }
    match entry.variant {
        ModelVariant::Abliterated => "Meta Muse Glimmer 1.5 30B Abliterated QAD (DFlash-2 support)",
        ModelVariant::Standard => "Meta Muse Glimmer 1.5 30B Standard (DFlash-2 support)",
    }
}

/// The name of `entry`'s default GGUF files, which Linux downloads.
pub fn linux_model_name(entry: &CatalogEntry) -> &'static str {
    linux_tier_name(entry, quip_models::catalog::linux_setup_tier(entry).id)
}

/// The name for a verified catalog tier in the picker and service history.
pub fn linux_tier_name(entry: &CatalogEntry, quantization: &str) -> &'static str {
    if entry.family == quip_models::catalog::CASCADE_FAMILY {
        return match quantization {
            "Q3_K_M" => "NVIDIA Nemotron Labs Cascade 3 30B A3B (Q3_K_M)",
            "Q4_K_M" => "NVIDIA Nemotron Labs Cascade 3 30B A3B (Q4_K_M)",
            _ => entry.name,
        };
    }
    if entry.family != quip_models::catalog::QWEN4_FAMILY {
        return entry.name;
    }
    match (entry.variant, quantization) {
        (ModelVariant::Abliterated, "Q4_K_M") => "Qwen4 35B A3B Uncensored (Q4_K_M)",
        (ModelVariant::Standard, "Q4_K_M") => "Qwen4 35B A3B Standard (Q4_K_M)",
        (ModelVariant::Abliterated, "Q3_K_M") => "Qwen4 35B A3B Uncensored (Q3_K_M)",
        (ModelVariant::Standard, "Q3_K_M") => "Qwen4 35B A3B Standard (Q3_K_M)",
        _ => entry.name,
    }
}

/// A verified installation and the exact files named by its receipt.
pub(crate) struct Installation {
    pub location: PathBuf,
    pub manifest: ArtifactManifest,
    pub name: String,
}

pub(super) fn installation(
    config: &Path,
    entry: &CatalogEntry,
    path: &Path,
) -> Option<Installation> {
    #[cfg(target_os = "linux")]
    {
        use quip_models::catalog::{find_tier, linux_ladder, linux_tier_manifest};
        let verified = platform_weights::verified_weights(config, entry.id, path).ok()?;
        let tier = find_tier(linux_ladder(entry), verified.tier.id)?;
        Some(Installation {
            location: verified.directory,
            manifest: linux_tier_manifest(entry, tier).ok()?,
            name: linux_tier_name(entry, tier.id).into(),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some(Installation {
            location: platform_weights::verified_model_path(config, entry.id, path).ok()?,
            manifest: platform_manifest(entry).ok()?,
            name: mac_model_name(entry).into(),
        })
    }
}

/// Call before downloading the setup tier. A different candidate, even
/// incomplete or with a stale receipt, must never invite a second set of
/// weights into the same directory. Verified installs skip the download.
pub fn check_default_download(
    config: &Path,
    model: &CatalogEntry,
    destination: &Path,
) -> Result<(), StorageError> {
    if cfg!(target_os = "linux") {
        use quip_models::catalog::{linux_ladder, linux_model_files};
        let default = linux_model_files(model);
        for files in MODEL_CATALOG
            .iter()
            .flat_map(linux_ladder)
            .filter_map(|tier| tier.linux_files())
        {
            for name in std::iter::once(files.weights).chain(files.projector) {
                if name == default.weights || Some(name) == default.projector {
                    continue;
                }
                match fs::symlink_metadata(destination.join(name)) {
                    Ok(_) => return Err(StorageError::DifferentWeights),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if let Some(records) = crate::settings::filesystem::Directory::open(config)?
            && crate::engine::weight_removal::registered_alternate(&records, model.id, destination)?
        {
            return Err(StorageError::DifferentWeights);
        }
    }
    Ok(())
}

/// The directory `model` downloads into, and the settings it was chosen
/// under: the settings file as it is when the download starts, with any
/// override saved into it, or the defaults without one. `override_path`
/// must be absolute. A directory whose files already match their receipt is
/// returned as the receipt names it; any other is created private to this
/// user. Callers hold the model's lock.
pub fn model_destination(
    store: &SettingsStore,
    config: &Path,
    model: &CatalogEntry,
    override_path: Option<&Path>,
) -> Result<(PathBuf, Settings), StorageError> {
    resolve_destination(store, config, model, override_path, None)
}

/// A service retry must use the same configured copy as the reviewed
/// job. Check the location before creating a directory or using any files.
pub(super) fn resolve_destination(
    store: &SettingsStore,
    config: &Path,
    model: &CatalogEntry,
    override_path: Option<&Path>,
    expected: Option<&Path>,
) -> Result<(PathBuf, Settings), StorageError> {
    if override_path.is_some_and(|path| !path.is_absolute()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the model directory must be an absolute path",
        )
        .into());
    }
    // An unrelated settings edit may win the first write. Re-read its fields
    // and validate the destination against the new snapshot before saving.
    for _ in 0..4 {
        let snapshot = match store.load() {
            Ok(snapshot) => Some(snapshot),
            Err(SettingsError::Missing) => None,
            Err(error) => return Err(error.into()),
        };
        let mut settings = snapshot
            .as_ref()
            .map(|snapshot| snapshot.settings.clone())
            .unwrap_or_default();
        let selected = match override_path {
            Some(path) => path.to_owned(),
            None => settings.model_storage.destination(config, model.id)?,
        };
        if let Some(expected) = expected
            && fs::canonicalize(&selected).ok().as_deref() != Some(expected)
        {
            return Err(StorageError::Changed);
        }
        check_model_destination(&settings, config, model.id, &selected)?;

        let selected = match platform_weights::verified_model_path(config, model.id, &selected) {
            Ok(verified) => verified,
            Err(_) => {
                check_default_download(config, model, &selected)?;
                prepare_destination(&selected)?
            }
        };
        if expected.is_some_and(|expected| selected != expected) {
            return Err(StorageError::Changed);
        }
        if override_path.is_none()
            || settings.model_storage.locations.get(model.id) == Some(&selected)
        {
            return Ok((selected, settings));
        }
        settings
            .model_storage
            .locations
            .insert(model.id.into(), selected.clone());
        let result = match snapshot {
            Some(snapshot) => store.update(&snapshot.stamp, settings),
            None => store.initialize(settings),
        };
        match result {
            Ok(saved) => return Ok((selected, saved.settings)),
            Err(SettingsError::AlreadyExists | SettingsError::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(SettingsError::Conflict.into())
}

/// Refuse a directory for `model` that contains, or lies inside, another
/// curated model's directory under `settings`.
pub fn check_model_destination(
    settings: &Settings,
    config: &Path,
    model: &str,
    destination: &Path,
) -> Result<(), StorageError> {
    let selected_location = existing_location(destination)?;
    for other in MODEL_CATALOG.iter().filter(|entry| entry.id != model) {
        let other_path = existing_location(&settings.model_storage.destination(config, other.id)?)?;
        if selected_location.starts_with(&other_path) || other_path.starts_with(&selected_location)
        {
            return Err(StorageError::Overlap(other.id));
        }
    }
    Ok(())
}

/// `path` with its existing part resolved, links included, and the missing
/// rest appended as written.
pub fn existing_location(path: &Path) -> io::Result<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(existing) {
            Ok(mut canonical) => {
                canonical.extend(missing.into_iter().rev());
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing.file_name().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "unusable model directory path")
                })?);
                existing = existing.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Create `path` as a directory only this user can use, or check that it is
/// one, and return its canonical path.
pub fn prepare_destination(path: &Path) -> Result<PathBuf, DownloadError> {
    if path.as_os_str().is_empty() || path.components().any(|part| part == Component::ParentDir) {
        return Err(DownloadError::UnsafeDestination(
            "expected a nonempty directory path without parent traversal",
        ));
    }
    let path: PathBuf = path.components().collect();
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(DownloadError::UnsafeDestination(
            "download destination must be a private directory owned by the current user",
        ));
    }
    let path = fs::canonicalize(path)?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(path)
}
