//! Verification receipts for the pinned llama.cpp GGUF weights and projector.

use super::verified_model::{self, ModelFormat, ModelPin};
use quip_models::{
    catalog::{
        CatalogEntry, LINUX_PROJECTOR_QUANTIZATION, LINUX_WEIGHTS_QUANTIZATION, LinuxModelFiles,
        catalog_entry, linux_download_manifest, linux_model_files,
    },
    download::{ArtifactManifest, DownloadCancellation, DownloadProgress},
};
use std::path::{Path, PathBuf};

pub use super::verified_model::ModelVerificationError as LlamaWeightsError;

/// Fully verify the pinned GGUF files and return their recorded canonical directory.
/// Run this blocking operation outside the daemon's async worker pool.
pub fn verify_model_for_setup(
    config: &Path,
    model: &str,
    weights: &Path,
    cancellation: &DownloadCancellation,
    progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, LlamaWeightsError> {
    let (pin, manifest, _) = model_manifest(model)?;
    verified_model::verify_model_for_setup(config, weights, pin, &manifest, cancellation, progress)
}

/// Check a previously verified directory against the current GGUF pin without rereading model data.
pub fn verified_model_path(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<PathBuf, LlamaWeightsError> {
    verified_weights(config, model, weights).map(|verified| verified.directory)
}

/// One quantization tier of a catalog model's GGUF weights and the pinned
/// files that hold it. Each downloadable tier has its own files, so the
/// engine launches and the capacity profile digests the files of the tier
/// that is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GgufTier {
    /// The weights' quantization, such as `Q3_K_M`.
    pub id: &'static str,
    /// The weights and projector files, their sizes and where full offload
    /// puts their bytes.
    pub files: LinuxModelFiles,
}

impl GgufTier {
    /// The tier setup installs for `entry`.
    pub fn setup(entry: &CatalogEntry) -> Self {
        Self {
            id: LINUX_WEIGHTS_QUANTIZATION,
            files: linux_model_files(entry),
        }
    }
}

/// A verified GGUF directory and the quantization tier its receipt records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedWeights {
    pub directory: PathBuf,
    pub tier: GgufTier,
}

/// Check a previously verified directory without rereading model data and
/// name the quantization tier of the pin its receipt matches.
pub fn verified_weights(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<VerifiedWeights, LlamaWeightsError> {
    let (pin, manifest, files) = model_manifest(model)?;
    let directory = verified_model::verified_model_path(config, weights, pin, &manifest)?;
    // The receipt records the pin's quantization, and only a receipt equal
    // to the pin verifies. Each downloadable tier has its own pin.
    let ModelFormat::Gguf {
        weights_quantization,
        ..
    } = pin.format
    else {
        return Err(LlamaWeightsError::Invalid(
            "the GGUF pin has no quantization",
        ));
    };
    Ok(VerifiedWeights {
        directory,
        tier: GgufTier {
            id: weights_quantization,
            files,
        },
    })
}

/// The pin, its download manifest and the files the manifest pins.
fn model_manifest(
    model: &str,
) -> Result<(ModelPin, ArtifactManifest, LinuxModelFiles), LlamaWeightsError> {
    let entry =
        catalog_entry(model).ok_or(LlamaWeightsError::Invalid("unknown pinned GGUF model"))?;
    let manifest = linux_download_manifest(entry)
        .map_err(|_| LlamaWeightsError::Invalid("the pinned GGUF model manifest is invalid"))?;
    let artifact = entry.linux_candidate.model_artifact;
    let pin = ModelPin {
        model: entry.id,
        repository: artifact.repository,
        revision: artifact.revision,
        format: ModelFormat::Gguf {
            weights_quantization: LINUX_WEIGHTS_QUANTIZATION,
            projector_quantization: LINUX_PROJECTOR_QUANTIZATION,
        },
    };
    Ok((pin, manifest, linux_model_files(entry)))
}

/// Stand sparse files of the pinned sizes in for `model`'s GGUF weights in
/// `weights` and record their verification receipt under `config` without
/// hashing them, as setup would after a download.
#[cfg(test)]
pub(crate) fn sparse_verified_fixture(config: &Path, model: &str, weights: &Path) {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let (pin, manifest, _) = model_manifest(model).unwrap();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(weights)
        .unwrap();
    for artifact in manifest.artifacts() {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(weights.join(artifact.path()))
            .unwrap()
            .set_len(artifact.size())
            .unwrap();
    }
    verified_model::record_identities_for_test(config, weights, pin, &manifest).unwrap();
}
