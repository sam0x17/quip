use super::OmlxError;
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
