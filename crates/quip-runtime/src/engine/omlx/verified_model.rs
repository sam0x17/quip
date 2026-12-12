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
/// for `model` also still hashes to its pins there, as staging requires. A
/// receipt holds file identities, so bytes changed in place keep it
/// matching; `quip model download` checks this before it skips a model, so
/// the command the engine's state names repairs such a change.
pub fn ready_model_path(config: &Path, model: &str, weights: &Path) -> Result<PathBuf, OmlxError> {
    let verified = verified_model_path(config, model, weights)?;
    let entry = catalog_entry(model).ok_or(OmlxError::Invalid("unknown pinned oMLX model"))?;
    ReviewedCode::of(entry)?.check(&verified)?;
    Ok(verified)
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
    use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt};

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
}
