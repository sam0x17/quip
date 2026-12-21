use super::{OmlxError, config::ReviewedCode};
use crate::engine::verified_model::{self, ModelFormat, ModelPin, ModelVerificationError};
use quip_models::{
    catalog::{catalog_entry, mac_download_manifest},
    download::{ArtifactManifest, DownloadCancellation, DownloadProgress},
};
use std::path::{Path, PathBuf};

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
    progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, OmlxError> {
    let (pin, manifest) = model_manifest(model)?;
    Ok(verified_model::verify_model_for_setup(
        config,
        weights,
        pin,
        &manifest,
        &verified_model::no_content_check,
        cancellation,
        progress,
    )?)
}

/// Rehash all pinned files for an explicit local verification.
pub fn reverify_model_for_setup(
    config: &Path,
    model: &str,
    weights: &Path,
    cancellation: &DownloadCancellation,
    progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, OmlxError> {
    let (pin, manifest) = model_manifest(model)?;
    Ok(verified_model::reverify_model_for_setup(
        config,
        weights,
        pin,
        &manifest,
        &verified_model::no_content_check,
        cancellation,
        progress,
    )?)
}

/// Rehash optional local files without registering them for serving.
pub fn verify_unregistered_model(
    model: &str,
    weights: &Path,
    cancellation: &DownloadCancellation,
    progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, OmlxError> {
    let (pin, manifest) = model_manifest(model)?;
    Ok(verified_model::verify_unregistered_model(
        weights,
        pin,
        &manifest,
        &verified_model::no_content_check,
        cancellation,
        progress,
    )?)
}

/// Look for a prior installation at this location, including a missing directory.
pub fn has_model_receipt(config: &Path, model: &str, weights: &Path) -> bool {
    catalog_entry(model).is_some()
        && verified_model::receipt_at_path(config, model, weights, "omlx")
}

/// Recheck copied model installations before a managed Mac startup.
/// Never run a downloader or adopt a directory with no matching receipt.
/// Diagnostic reads and ordinary generation changes remain metadata-only.
pub fn recover_migrated_models(
    config: &Path,
    settings: &crate::settings::Settings,
) -> crate::settings::SettingsResult<()> {
    use crate::settings::{ExecutionSettings, SettingsStore, filesystem::Directory};
    let ExecutionSettings::ManagedOmlx(managed) = &settings.execution else {
        return Ok(());
    };
    settings.validate()?;
    let config = config.canonicalize()?;
    let Some(directory) = Directory::open(&config)? else {
        return Ok(());
    };
    let store = SettingsStore::open(&config)?;
    let mut notice = None;
    let others = quip_models::catalog::MODEL_CATALOG
        .iter()
        .map(|entry| entry.id)
        .filter(|id| *id != managed.model);
    for id in std::iter::once(managed.model.as_str()).chain(others) {
        let is_default = id == managed.model;
        let mut restore = || -> crate::settings::SettingsResult<()> {
            let weights = settings.model_storage.destination(&config, id)?;
            if !matches!(
                ready_model_path(&config, id, &weights),
                Err(OmlxError::StaleReceipt { .. })
            ) {
                return Ok(());
            }
            if notice.is_none() {
                // Serialize concurrent launches before taking any model lease.
                // A completed peer leaves a current receipt, so the second
                // launch skips the hash. Never wait on an active download.
                let started = std::time::Instant::now();
                notice = Some(loop {
                    match directory.try_lock(crate::paths::MODEL_VERIFICATION_LOCK) {
                        Err(crate::settings::SettingsError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && started.elapsed() < crate::paths::VerificationWait::LIMIT =>
                        {
                            std::thread::sleep(std::time::Duration::from_millis(200));
                        }
                        result => break result?,
                    }
                });
            }
            let _lease = store.lock_model_download(id)?;
            let (pin, manifest) = model_manifest(id)?;
            let mut started = false;
            let refreshed =
                verified_model::refresh_after_copy(&config, &weights, pin, &manifest, &mut |_| {
                    if !started {
                        eprintln!(
                            "quip: verifying local files for {id} after the installation changed"
                        );
                        started = true;
                    }
                })
                .map_err(OmlxError::from)?;
            if refreshed {
                eprintln!("quip: verified {id} and refreshed its receipt");
            }
            Ok(())
        };
        if let Err(error) = restore() {
            if is_default {
                return Err(error);
            }
            eprintln!("quip: could not verify optional model {id}. {error}");
        }
    }
    Ok(())
}

/// Check that a previously verified directory still matches the current pin.
/// Startup checks file metadata without reading model tensors.
pub fn verified_model_path(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<PathBuf, OmlxError> {
    let (pin, manifest) = model_manifest(model)?;
    Ok(verified_model::verified_model_path(
        config, weights, pin, &manifest,
    )?)
}

/// [`verified_model_path`], once the repository code the catalog reviewed
/// for `model` also still hashes to its pins there, as staging requires.
///
/// The receipt binds each file's identity, its change time included, so a
/// reviewed file written in place, replaced or removed makes the receipt
/// stale. When a reviewed file is what changed in a model verified there
/// before, the error is the state that names the repair rather than the
/// stale receipt's. The rehash is defence in depth for a change that kept
/// the identity, such as silent corruption; `quip model download` checks it
/// before it skips a model, so the command that state names repairs either.
pub fn ready_model_path(config: &Path, model: &str, weights: &Path) -> Result<PathBuf, OmlxError> {
    let entry = catalog_entry(model).ok_or(OmlxError::Invalid("unknown pinned oMLX model"))?;
    ready_model_path_for(config, model, weights, &ReviewedCode::of(entry)?)
}

/// [`ready_model_path`] against `reviewed`, the code reviewed for `model`.
pub(super) fn ready_model_path_for(
    config: &Path,
    model: &str,
    weights: &Path,
    reviewed: &ReviewedCode,
) -> Result<PathBuf, OmlxError> {
    match verified_model_path(config, model, weights) {
        Ok(verified) => {
            reviewed.check(&verified)?;
            Ok(verified)
        }
        // Replacing reviewed code cannot make a directory with extra entries safe.
        Err(OmlxError::Io(error)) if verified_model::is_unpinned_entry(&error) => {
            Err(OmlxError::Io(error))
        }
        Err(error) => Err(changed_reviewed_code(config, model, weights, reviewed).unwrap_or(error)),
    }
}

/// The reviewed-code state for a model whose receipt failed its check, when
/// the model was verified in `weights` before and a reviewed file there no
/// longer hashes to its pin. A model never verified there, such as one still
/// downloading, keeps the receipt's own error.
fn changed_reviewed_code(
    config: &Path,
    model: &str,
    weights: &Path,
    reviewed: &ReviewedCode,
) -> Option<OmlxError> {
    let (pin, manifest) = model_manifest(model).ok()?;
    if !verified_model::has_receipt(config, weights, pin, &manifest) {
        return None;
    }
    let weights = std::fs::canonicalize(weights).ok()?;
    match reviewed.check(&weights) {
        Err(changed @ OmlxError::ReviewedCodeChanged { .. }) => Some(changed),
        _ => None,
    }
}

/// Stand sparse files of the pinned sizes in for `model`'s oMLX snapshot in
/// `weights` and record their verification receipt under `config` without
/// hashing them, as setup would after a download.
#[cfg(any(
    all(test, target_os = "macos", target_arch = "aarch64"),
    feature = "test-fixtures"
))]
#[doc(hidden)]
pub fn sparse_verified_fixture(config: &Path, model: &str, weights: &Path) {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let (pin, manifest) = model_manifest(model).unwrap();
    for artifact in manifest.artifacts() {
        let path = weights.join(artifact.path());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())
            .unwrap();
        // A daemon test builds the plan again for each start.
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .set_len(artifact.size())
            .unwrap();
    }
    verified_model::record_identities_for_test(config, weights, pin, &manifest).unwrap();
}

fn model_manifest(model: &str) -> Result<(ModelPin, ArtifactManifest), OmlxError> {
    let entry = catalog_entry(model).ok_or(OmlxError::Invalid("unknown pinned oMLX model"))?;
    let manifest = mac_download_manifest(entry)
        .map_err(|_| OmlxError::Invalid("the pinned oMLX model manifest is invalid"))?;
    let pin = ModelPin {
        model: entry.id,
        repository: entry.mac_artifact.repository,
        revision: entry.mac_artifact.revision,
        format: ModelFormat::Omlx,
    };
    Ok((pin, manifest))
}

impl From<ModelVerificationError> for OmlxError {
    fn from(error: ModelVerificationError) -> Self {
        match error {
            ModelVerificationError::Invalid(message) => Self::Invalid(message),
            ModelVerificationError::Stale { model } => Self::StaleReceipt { model },
            ModelVerificationError::Io(error) => Self::Io(error),
            ModelVerificationError::Json(error) => Self::Json(error),
            // oMLX snapshots have no content facts beyond their digests.
            ModelVerificationError::Content(message) => Self::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message,
            )),
        }
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;
    use std::{
        fs::{DirBuilder, OpenOptions},
        io::Write,
        os::unix::fs::DirBuilderExt,
    };

    #[test]
    fn a_matching_receipt_is_not_ready_while_reviewed_code_differs() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap().join("config");
        DirBuilder::new().mode(0o700).create(&config).unwrap();
        let weights = config.join("models").join("qwen4-standard");
        assert!(ready_model_path(&config, "qwen4-standard", &weights).is_err());

        // The stand-ins hold zeros where the reviewed tokenizer code was, as
        // if it changed after the download, and their receipt still matches.
        sparse_verified_fixture(&config, "qwen4-standard", &weights);
        verified_model_path(&config, "qwen4-standard", &weights).unwrap();
        assert_eq!(
            ready_model_path(&config, "qwen4-standard", &weights)
                .unwrap_err()
                .to_string(),
            "qwen4-standard's reviewed tokenizer code changed on disk; run quip model download \
             qwen4-standard to repair it"
        );
    }

    /// Writing a reviewed file in place changes its change time, so the
    /// receipt goes stale even when the length and modification time stay;
    /// the model then gets the state that names the repair, while a stale
    /// receipt from any other file keeps its own error.
    #[test]
    fn a_reviewed_file_changed_after_verification_names_the_repair() {
        const STATE: &str = "qwen4-standard's reviewed tokenizer code changed on disk; run quip \
                             model download qwen4-standard to repair it";
        const STALE: &str = "the verification receipt is stale for qwen4-standard. Run `quip models verify qwen4-standard` to recheck local files. Use `quip model download qwen4-standard` to repair missing or damaged files.";
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap().join("config");
        DirBuilder::new().mode(0o700).create(&config).unwrap();
        let weights = config.join("models").join("qwen4-standard");
        let entry = catalog_entry("qwen4-standard").unwrap();

        // A model still downloading, never verified, keeps the receipt's
        // error although its reviewed files are not there yet.
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&weights)
            .unwrap();
        let unverified = ready_model_path(&config, "qwen4-standard", &weights).unwrap_err();
        assert_eq!(
            unverified.to_string(),
            "the model has no verification receipt; verify the model before starting it"
        );

        // The stand-ins' code standing in for the pins, as the managed
        // plan's fixture does.
        sparse_verified_fixture(&config, "qwen4-standard", &weights);
        let reviewed = ReviewedCode::fixture(entry, &weights);
        let ready = || ready_model_path_for(&config, "qwen4-standard", &weights, &reviewed);
        ready().unwrap();

        let write_in_place = |name: &str| {
            let path = weights.join(name);
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            let mut file = OpenOptions::new().write(true).open(&path).unwrap();
            file.write_all(b"#").unwrap();
            file.set_modified(modified).unwrap();
        };
        // Another file written in place makes the receipt stale and is not
        // reviewed code.
        write_in_place("config.json");
        assert_eq!(ready().unwrap_err().to_string(), STALE);
        sparse_verified_fixture(&config, "qwen4-standard", &weights);
        ready().unwrap();

        write_in_place("tokenization_qwen4.py");
        assert_eq!(
            verified_model_path(&config, "qwen4-standard", &weights)
                .unwrap_err()
                .to_string(),
            STALE
        );
        assert_eq!(ready().unwrap_err().to_string(), STATE);
        assert_eq!(
            ready_model_path(&config, "qwen4-standard", &weights)
                .unwrap_err()
                .to_string(),
            STATE
        );

        std::fs::remove_file(weights.join("tokenization_qwen4.py")).unwrap();
        assert_eq!(ready().unwrap_err().to_string(), STATE);
    }
}
