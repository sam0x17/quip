//! Verification receipts for the pinned llama.cpp GGUF weights and projector.

use super::verified_model::{self, ModelFormat, ModelPin};
use quip_models::{
    catalog::{
        LINUX_PROJECTOR_QUANTIZATION, LINUX_WEIGHTS_QUANTIZATION, catalog_entry,
        linux_download_manifest,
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
    let (pin, manifest) = model_manifest(model)?;
    verified_model::verify_model_for_setup(config, weights, pin, &manifest, cancellation, progress)
}

/// Check a previously verified directory against the current GGUF pin without rereading model data.
pub fn verified_model_path(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<PathBuf, LlamaWeightsError> {
    let (pin, manifest) = model_manifest(model)?;
    verified_model::verified_model_path(config, weights, pin, &manifest)
}

fn model_manifest(model: &str) -> Result<(ModelPin, ArtifactManifest), LlamaWeightsError> {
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
    Ok((pin, manifest))
}
