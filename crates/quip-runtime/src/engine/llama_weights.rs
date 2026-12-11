//! Verification receipts for the pinned llama.cpp GGUF weights and projector.

use super::verified_model::{self, ModelFormat, ModelPin};
use crate::capacity::gguf::{GgufLayout, HeaderLimits, LLAMA_CPP_PLACEMENT};
use quip_models::{
    catalog::{
        CatalogEntry, LINUX_PROJECTOR_QUANTIZATION, LINUX_WEIGHTS_QUANTIZATION, LinuxFileBytes,
        LinuxModelFiles, catalog_entry, linux_download_manifest, linux_model_files,
    },
    download::{Artifact, ArtifactManifest, DownloadCancellation, DownloadProgress},
};
use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

pub use super::verified_model::ModelVerificationError as LlamaWeightsError;

/// Fully verify the pinned GGUF files and return their recorded canonical
/// directory. Each verified file's header must also reproduce the pinned
/// GPU-resident bytes under the pinned llama.cpp placement, or no receipt is
/// written. Run this blocking operation outside the daemon's async worker
/// pool.
pub fn verify_model_for_setup(
    config: &Path,
    model: &str,
    weights: &Path,
    cancellation: &DownloadCancellation,
    progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, LlamaWeightsError> {
    let (pin, manifest, files) = model_manifest(model)?;
    verified_model::verify_model_for_setup(
        config,
        weights,
        pin,
        &manifest,
        &|artifact, file| check_layout(&files, artifact, file),
        cancellation,
        progress,
    )
}

/// Check a verified directory against its receipt without rehashing it,
/// and read each file's header again, as setup does when it reuses
/// verified files.
pub fn check_verified_layout(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<PathBuf, LlamaWeightsError> {
    let (pin, manifest, files) = model_manifest(model)?;
    verified_model::check_verified_contents(config, weights, pin, &manifest, &|artifact, file| {
        check_layout(&files, artifact, file)
    })
}

/// Read the GGUF header of a verified weights or projector file and compare
/// its layout with the pin. `files` must be the files of the tier whose
/// manifest is verified: a manifest file that is neither its weights nor its
/// projector is refused, so no GGUF file skips the check.
fn check_layout(
    files: &LinuxModelFiles,
    artifact: &Artifact,
    file: File,
) -> Result<(), LlamaWeightsError> {
    let pinned = match artifact.path() {
        path if path == files.weights => files.weights_bytes,
        path if path == files.projector => files.projector_bytes,
        path => {
            return Err(LlamaWeightsError::Content(format!(
                "{path} is neither the weights {} nor the projector {} whose GPU-resident \
                 bytes are pinned, so its layout cannot be checked",
                files.weights, files.projector
            )));
        }
    };
    let layout = GgufLayout::read(
        BufReader::new(file),
        artifact.size(),
        &LLAMA_CPP_PLACEMENT,
        &HeaderLimits::DEFAULT,
    )
    .map_err(|error| {
        LlamaWeightsError::Content(format!(
            "could not read the GGUF header of {}: {error}",
            artifact.path()
        ))
    })?;
    layout_matches_pin(artifact.path(), &layout, pinned).map_err(LlamaWeightsError::Content)
}

/// Whether a file's header layout reproduces its pinned GPU-resident and
/// multi-token prediction bytes. A difference means the backend's placement
/// rules or the file changed, so the capacity plan's inputs are wrong.
pub fn layout_matches_pin(
    path: &str,
    layout: &GgufLayout,
    pinned: LinuxFileBytes,
) -> Result<(), String> {
    if layout.gpu_resident_bytes == pinned.gpu_resident && layout.mtp_bytes == pinned.mtp {
        return Ok(());
    }
    Err(format!(
        "{path} puts {} bytes on the GPU, {} of them in the prediction block, under the \
         placement of llama.cpp {}, but its pin records {} and {}; the backend's placement \
         rules or the file changed",
        grouped(layout.gpu_resident_bytes),
        grouped(layout.mtp_bytes),
        &LLAMA_CPP_PLACEMENT.backend_revision[..9],
        grouped(pinned.gpu_resident),
        grouped(pinned.mtp),
    ))
}

fn grouped(value: u64) -> String {
    crate::capacity::grouped(value)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::gguf::{
        GgmlType,
        writer::{GgufFile, Value},
    };
    use sha2::{Digest, Sha256};
    use std::{fs, os::unix::fs::DirBuilderExt};

    const WEIGHTS: &str = "model-Q3_K_M.gguf";
    const PROJECTOR: &str = "mmproj-f16.gguf";

    /// A small weights file whose last block is a prediction block, and a
    /// projector, written in full.
    fn write(directory: &Path, projector_bytes: Option<&[u8]>) -> ArtifactManifest {
        let weights = GgufFile::new()
            .with("general.architecture", Value::Str("qwen4exp".into()))
            .with("qwen4exp.block_count", Value::U32(2))
            .with("qwen4exp.nextn_predict_layers", Value::U32(1))
            .tensor("token_embd.weight", GgmlType::Q8_0, &[64, 4])
            .tensor("per_layer_token_embd.weight", GgmlType::Q4_0, &[64, 4])
            .tensor("blk.0.attn_q.weight", GgmlType::F16, &[16, 16])
            .tensor("blk.1.nextn.eh_proj.weight", GgmlType::F16, &[16, 8]);
        let projector = GgufFile::new()
            .with("general.architecture", Value::Str("clip".into()))
            .tensor("v.blk.0.ln1.weight", GgmlType::F32, &[32]);
        let full = |file: &GgufFile| {
            let mut bytes = file.header();
            bytes.resize(file.file_len() as usize, 0);
            bytes
        };
        let projector = projector_bytes.map_or_else(|| full(&projector), <[u8]>::to_vec);
        let artifacts = [(WEIGHTS, full(&weights)), (PROJECTOR, projector)]
            .into_iter()
            .map(|(name, bytes)| {
                fs::write(directory.join(name), &bytes).unwrap();
                let digest: String = Sha256::digest(&bytes)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                Artifact::new(
                    name,
                    &format!("https://example.invalid/{name}"),
                    bytes.len() as u64,
                    &digest,
                )
                .unwrap()
            })
            .collect();
        ArtifactManifest::new("0123456789abcdef0123456789abcdef01234567", artifacts).unwrap()
    }

    fn files(manifest: &ArtifactManifest, gpu_resident: u64) -> LinuxModelFiles {
        let size = |name: &str| {
            manifest
                .artifacts()
                .iter()
                .find(|artifact| artifact.path() == name)
                .unwrap()
                .size()
        };
        LinuxModelFiles {
            weights: WEIGHTS,
            projector: PROJECTOR,
            weights_bytes: LinuxFileBytes {
                size: size(WEIGHTS),
                gpu_resident,
                mtp: 256,
            },
            projector_bytes: LinuxFileBytes {
                size: size(PROJECTOR),
                gpu_resident: 128,
                mtp: 0,
            },
        }
    }

    fn pin() -> ModelPin {
        ModelPin {
            model: "qwen4-abliterated",
            repository: "example/model",
            revision: "0123456789abcdef0123456789abcdef01234567",
            format: ModelFormat::Gguf {
                weights_quantization: LINUX_WEIGHTS_QUANTIZATION,
                projector_quantization: LINUX_PROJECTOR_QUANTIZATION,
            },
        }
    }

    fn directories(root: &Path) -> (PathBuf, PathBuf) {
        let config = root.join("config");
        let weights = root.join("weights");
        for directory in [&config, &weights] {
            fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
        }
        (config, weights)
    }

    fn verify(
        config: &Path,
        weights: &Path,
        manifest: &ArtifactManifest,
        files: &LinuxModelFiles,
    ) -> Result<PathBuf, LlamaWeightsError> {
        verified_model::verify_model_for_setup(
            config,
            weights,
            pin(),
            manifest,
            &|artifact, file| check_layout(files, artifact, file),
            &DownloadCancellation::new(),
            |_| {},
        )
    }

    #[test]
    fn setup_records_weights_whose_layout_matches_the_pin() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights) = directories(root.path());
        let manifest = write(&weights, None);
        // blk.0 and the prediction block blk.1 are F16: 512 + 256 bytes.
        let pinned = files(&manifest, 768);
        verify(&config, &weights, &manifest, &pinned).unwrap();
        verified_model::verified_model_path(&config, &weights, pin(), &manifest).unwrap();
        verified_model::check_verified_contents(&config, &weights, pin(), &manifest, &|a, f| {
            check_layout(&pinned, a, f)
        })
        .unwrap();
    }

    #[test]
    fn a_layout_that_disagrees_with_the_pin_is_a_setup_error_without_a_receipt() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights) = directories(root.path());
        let manifest = write(&weights, None);
        let error = verify(&config, &weights, &manifest, &files(&manifest, 769)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "model-Q3_K_M.gguf puts 768 bytes on the GPU, 256 of them in the prediction block, \
             under the placement of llama.cpp aa16847d7, but its pin records 769 and 256; the \
             backend's placement rules or the file changed"
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0, "no receipt");
        assert!(verified_model::verified_model_path(&config, &weights, pin(), &manifest).is_err());

        // Reusing verified files checks them again: a release whose
        // placement facts changed refuses an existing installation.
        let matching = files(&manifest, 768);
        verify(&config, &weights, &manifest, &matching).unwrap();
        let changed = files(&manifest, 769);
        assert!(matches!(
            verify(&config, &weights, &manifest, &changed),
            Err(LlamaWeightsError::Content(_))
        ));
        assert!(matches!(
            verified_model::check_verified_contents(
                &config,
                &weights,
                pin(),
                &manifest,
                &|a, f| check_layout(&changed, a, f)
            ),
            Err(LlamaWeightsError::Content(_))
        ));
    }

    #[test]
    fn a_manifest_file_without_pinned_placement_bytes_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights) = directories(root.path());
        let manifest = write(&weights, None);
        // The file facts of another tier, whose weights the manifest does
        // not hold.
        let other = LinuxModelFiles {
            weights: "model-Q4_K_M.gguf",
            ..files(&manifest, 768)
        };
        let error = verify(&config, &weights, &manifest, &other).unwrap_err();
        assert_eq!(
            error.to_string(),
            "model-Q3_K_M.gguf is neither the weights model-Q4_K_M.gguf nor the projector \
             mmproj-f16.gguf whose GPU-resident bytes are pinned, so its layout cannot be checked"
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0, "no receipt");
        assert!(verified_model::verified_model_path(&config, &weights, pin(), &manifest).is_err());
    }

    #[test]
    fn a_pinned_file_that_is_not_gguf_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights) = directories(root.path());
        let manifest = write(&weights, Some(b"not a GGUF header"));
        let error = verify(&config, &weights, &manifest, &files(&manifest, 768)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "could not read the GGUF header of mmproj-f16.gguf: the file is not a GGUF file"
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0);
    }

    #[test]
    fn the_catalog_pins_match_their_golden_layouts() {
        for entry in quip_models::catalog::MODEL_CATALOG {
            let files = linux_model_files(&entry);
            assert!(files.weights_bytes.gpu_resident > files.weights_bytes.mtp);
            let layout = GgufLayout {
                version: 3,
                architecture: Some("qwen4exp".into()),
                block_count: Some(41),
                nextn_predict_layers: 1,
                alignment: 32,
                data_offset: 0,
                tensor_count: 912,
                tensor_bytes: 0,
                gpu_resident_bytes: 17_644_137_984,
                mtp_bytes: 486_792_192,
                block_bytes: Vec::new(),
                attention_blocks: Vec::new(),
                output_bytes: 0,
                host_tensors: Vec::new(),
                type_bytes: Default::default(),
            };
            layout_matches_pin(files.weights, &layout, files.weights_bytes).unwrap();
            let shifted = GgufLayout {
                mtp_bytes: 0,
                ..layout
            };
            assert!(layout_matches_pin(files.weights, &shifted, files.weights_bytes).is_err());
        }
    }
}
