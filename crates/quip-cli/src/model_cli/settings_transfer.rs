use super::{asset_download, check_model_destination, existing_location};
use quip_models::{
    catalog::{CatalogEntry, catalog_entry, mac_download_manifest},
    download::{
        ArtifactManifest, DownloadCancellation, DownloadError, DownloadOptions, DownloadProgress,
        Downloader,
    },
};
use quip_runtime::{
    engine::omlx::{verified_model_path, verify_model_for_setup},
    migration::{ExistingModel, QwenPiSource},
    settings::{ExecutionSettings, Settings},
};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Stage the selected Mac model. The caller owns setup and model locks, and
/// publishes any returned legacy location with the settings transaction.
pub(crate) async fn stage_settings_model(
    config: &Path,
    settings: &Settings,
    id: &str,
    cancellation: &DownloadCancellation,
    progress: impl Fn(&'static str, DownloadProgress) + Clone + Send + Sync + 'static,
) -> Result<PathBuf, String> {
    check_cancelled(cancellation)?;
    if !matches!(settings.execution, ExecutionSettings::ManagedOmlx(_)) {
        return Err("Model transfer requires managed oMLX settings.".into());
    }
    let model = catalog_entry(id).ok_or_else(|| "Unknown managed model.".to_owned())?;
    let requested = settings
        .model_storage
        .destination(config, model.id)
        .map_err(|error| error.to_string())?;
    check_model_destination(settings, config, model.id, &requested)
        .map_err(|error| error.to_string())?;
    if let Ok(verified) = verified_model_path(config, model.id, &requested) {
        check_cancelled(cancellation)?;
        return Ok(verified);
    }

    let manifest = mac_download_manifest(model).map_err(|error| error.to_string())?;
    let legacy = legacy_sources().map_err(|error| error.to_string())?;
    let explicit_location = settings.model_storage.directory.is_some()
        || settings.model_storage.locations.contains_key(model.id);
    if !explicit_location && !requested.try_exists().map_err(|error| error.to_string())? {
        if let Some(candidate) = legacy
            .as_ref()
            .and_then(|(_, models)| models.iter().find(|entry| entry.id == model.id))
        {
            check_model_destination(settings, config, model.id, &candidate.canonical_directory)
                .map_err(|error| error.to_string())?;
            let result = verify(
                config,
                model.id,
                &candidate.canonical_directory,
                cancellation,
                progress.clone(),
            )
            .await;
            check_cancelled(cancellation)?;
            if let Ok(available) = result {
                return Ok(available);
            }
        }
    }

    let resolved = existing_location(&requested).map_err(|error| error.to_string())?;
    let protected = protected_model_path(config, &resolved, legacy.as_ref())
        .map_err(|error| error.to_string())?;
    if protected || has_all_artifacts(&manifest, &requested) {
        let verified = verify(config, model.id, &requested, cancellation, progress.clone()).await;
        check_cancelled(cancellation)?;
        match verified {
            Ok(path) => return Ok(path),
            Err(error) if protected => {
                return Err(format!(
                    "Could not verify the existing model in {}. Choose another location with `quip model download {} --destination DIRECTORY`. {}",
                    requested.display(),
                    model.id,
                    error,
                ));
            }
            Err(_) => {}
        }
    }

    check_cancelled(cancellation)?;
    let destination =
        asset_download::prepare_destination(&requested).map_err(|error| error.to_string())?;
    // Recheck the canonical path returned after creation before writing files.
    check_model_destination(settings, config, model.id, &destination)
        .map_err(|error| error.to_string())?;
    if protected_model_path(config, &destination, legacy.as_ref())
        .map_err(|error| error.to_string())?
    {
        return Err(format!(
            "The download destination {} is an existing model location. Choose a separate location for {}.",
            destination.display(),
            model.id,
        ));
    }
    download(
        model,
        &manifest,
        &destination,
        cancellation,
        progress.clone(),
    )
    .await?;
    verify(config, model.id, &destination, cancellation, progress).await
}

async fn verify(
    config: &Path,
    model: &'static str,
    directory: &Path,
    cancellation: &DownloadCancellation,
    progress: impl Fn(&'static str, DownloadProgress) + Send + 'static,
) -> Result<PathBuf, String> {
    check_cancelled(cancellation)?;
    let config = config.to_owned();
    let directory = directory.to_owned();
    let token = cancellation.clone();
    let result = tokio::task::spawn_blocking(move || {
        verify_model_for_setup(&config, model, &directory, &token, |sample| {
            progress("Verifying", sample);
        })
    })
    .await
    .map_err(|error| error.to_string())?;
    check_cancelled(cancellation)?;
    result.map_err(|error| error.to_string())
}

async fn download(
    model: &CatalogEntry,
    manifest: &ArtifactManifest,
    destination: &Path,
    cancellation: &DownloadCancellation,
    progress: impl Fn(&'static str, DownloadProgress),
) -> Result<(), String> {
    let downloader =
        Downloader::new(DownloadOptions::default()).map_err(|error| error.to_string())?;
    let free = available_disk_bytes(destination).map_err(|error| error.to_string())?;
    if free < manifest.total_bytes() {
        let manifest = manifest.clone();
        let directory = destination.to_owned();
        let token = cancellation.clone();
        let needed =
            tokio::task::spawn_blocking(move || manifest.additional_disk_bytes(&directory, &token))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
        let free = available_disk_bytes(destination).map_err(|error| error.to_string())?;
        if needed > free {
            return Err(format!(
                "{} needs {needed} more bytes, with {free} free in {}",
                model.name,
                destination.display()
            ));
        }
    }

    let result = downloader
        .download(manifest, destination, cancellation, |sample| {
            progress("Downloading", sample);
        })
        .await;
    check_cancelled(cancellation)?;
    result.map(|_| ()).map_err(|error| error.to_string())
}

fn available_disk_bytes(directory: &Path) -> io::Result<u64> {
    let free = rustix::fs::statvfs(directory)?;
    Ok(free.f_frsize.saturating_mul(free.f_bavail))
}

fn has_all_artifacts(manifest: &ArtifactManifest, directory: &Path) -> bool {
    manifest.artifacts().iter().all(|artifact| {
        fs::symlink_metadata(directory.join(artifact.path()))
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == artifact.size())
    })
}

fn check_cancelled(cancellation: &DownloadCancellation) -> Result<(), String> {
    if cancellation.is_cancelled() {
        return Err(DownloadError::Cancelled.to_string());
    }
    Ok(())
}

fn legacy_sources() -> Result<Option<(QwenPiSource, Vec<ExistingModel>)>, String> {
    let source = match QwenPiSource::from_environment(None, None) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let candidates = source
        .model_candidates()
        .map_err(|error| error.to_string())?;
    Ok(Some((source, candidates)))
}

fn protected_model_path(
    config: &Path,
    destination: &Path,
    legacy: Option<&(QwenPiSource, Vec<ExistingModel>)>,
) -> io::Result<bool> {
    if let Some((source, candidates)) = legacy {
        for path in [&source.runtime, &source.config] {
            if overlaps(destination, &existing_location(path)?) {
                return Ok(true);
            }
        }
        if candidates
            .iter()
            .any(|model| overlaps(destination, &model.canonical_directory))
        {
            return Ok(true);
        }
    }

    // A stale receipt can still identify weights in use by a daemon running
    // a prior settings revision. Protect its location even when activation
    // would currently reject its contents.
    for entry in fs::read_dir(config)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with("verified-omlx-") && name.ends_with(".json"))
        {
            let path = receipt_location(&entry.path())?;
            if overlaps(destination, &existing_location(&path)?) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn overlaps(path: &Path, other: &Path) -> bool {
    path.starts_with(other) || other.starts_with(path)
}

fn receipt_location(path: &Path) -> io::Result<PathBuf> {
    #[derive(Deserialize)]
    struct Location {
        canonical_path: PathBuf,
    }
    const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

    let open = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(rustix::fs::open(path, open, Mode::empty())?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::other(
            "could not inspect an oMLX verification receipt",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(io::Error::other(
            "oMLX verification receipt exceeds its byte limit",
        ));
    }
    let location: Location = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if !location.canonical_path.is_absolute() {
        return Err(io::Error::other(
            "oMLX verification receipt path must be absolute",
        ));
    }
    Ok(location.canonical_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::settings::ManagedOmlxSettings;
    use std::os::unix::fs::symlink;

    fn managed_settings() -> Settings {
        Settings {
            execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(PathBuf::from(
                "/tmp/quip-fixture-python",
            ))),
            ..Settings::default()
        }
    }

    #[tokio::test]
    async fn cancelled_transfer_does_not_create_the_selected_destination() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let token = DownloadCancellation::new();
        token.cancel();
        let error = stage_settings_model(
            &config,
            &managed_settings(),
            "qwen4-standard",
            &token,
            |_, _| panic!("cancelled transfer emitted progress"),
        )
        .await
        .unwrap_err();
        assert_eq!(error, DownloadError::Cancelled.to_string());
        assert!(!config.exists());
    }

    #[tokio::test]
    async fn cannot_stage_into_an_alias_of_the_other_configured_model() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("active");
        let alias = root.path().join("alias");
        fs::create_dir(&active).unwrap();
        fs::write(active.join("config.json"), b"active").unwrap();
        symlink(&active, &alias).unwrap();
        let mut settings = managed_settings();
        settings
            .model_storage
            .locations
            .insert("qwen4-abliterated".into(), active.clone());
        settings
            .model_storage
            .locations
            .insert("qwen4-standard".into(), alias);
        let error = stage_settings_model(
            root.path(),
            &settings,
            "qwen4-standard",
            &DownloadCancellation::new(),
            |_, _| panic!("unsafe transfer emitted progress"),
        )
        .await
        .unwrap_err();
        assert!(error.contains("overlaps the location for qwen4-abliterated"));
        assert_eq!(fs::read(active.join("config.json")).unwrap(), b"active");
        assert_eq!(fs::read_dir(active).unwrap().count(), 1);
    }

    #[test]
    fn protects_stale_receipts_and_legacy_directories_outside_the_runtime() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap();
        let active = config.join("old-active");
        let legacy_weights = config.join("external-legacy-weights");
        let legacy = (
            QwenPiSource {
                runtime: config.join("legacy-runtime"),
                config: config.join("legacy-config"),
            },
            vec![ExistingModel {
                id: "qwen4-standard",
                canonical_directory: legacy_weights.clone(),
            }],
        );
        let receipt = config.join("verified-omlx-qwen4-abliterated-stale.json");
        fs::write(
            receipt,
            serde_json::to_vec(&serde_json::json!({"canonical_path": active})).unwrap(),
        )
        .unwrap();
        for protected in [
            active,
            legacy_weights,
            legacy.0.runtime.join("models/model-weights"),
        ] {
            assert!(protected_model_path(&config, &protected, Some(&legacy)).unwrap());
        }
        assert!(
            !protected_model_path(&config, &config.join("new-destination"), Some(&legacy)).unwrap()
        );
    }
}
