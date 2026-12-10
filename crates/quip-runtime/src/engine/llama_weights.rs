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
    verified_weights(config, model, weights).map(|verified| verified.directory)
}

/// A verified GGUF directory and the quantization tier its receipt records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedWeights {
    pub directory: PathBuf,
    /// The weights' quantization, such as `Q3_K_M`.
    pub tier: &'static str,
}

/// Check a previously verified directory without rereading model data and
/// name the quantization tier of the pin its receipt matches.
pub fn verified_weights(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<VerifiedWeights, LlamaWeightsError> {
    let (pin, manifest) = model_manifest(model)?;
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
        tier: weights_quantization,
    })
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
