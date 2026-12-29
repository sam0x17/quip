//! Verification receipts for the pinned llama.cpp GGUF weights and projector.

use super::verified_model::{self, ModelFormat, ModelPin};
use crate::capacity::gguf::{GgufLayout, HeaderLimits, LLAMA_CPP_PLACEMENT};
use quip_models::{
    catalog::{
        CatalogEntry, LinuxFileBytes, LinuxModelFiles, QuantTier, catalog_entry, linux_ladder,
        linux_model_files, linux_setup_tier, linux_tier_manifest,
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
    let (pin, manifest, files) = model_manifest(model, weights)?;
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

/// Rehash all pinned files for an explicit local verification.
pub fn reverify_model_for_setup(
    config: &Path,
    model: &str,
    weights: &Path,
    cancellation: &DownloadCancellation,
    progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, LlamaWeightsError> {
    let (pin, manifest, files) = model_manifest(model, weights)?;
    verified_model::reverify_model_for_setup(
        config,
        weights,
        pin,
        &manifest,
        &|artifact, file| check_layout(&files, artifact, file),
        cancellation,
        progress,
    )
}

/// Rehash optional local files without registering them for serving.
pub fn verify_unregistered_model(
    model: &str,
    weights: &Path,
    cancellation: &DownloadCancellation,
    progress: impl FnMut(DownloadProgress),
) -> Result<PathBuf, LlamaWeightsError> {
    let (pin, manifest, files) = model_manifest(model, weights)?;
    verified_model::verify_unregistered_model(
        weights,
        pin,
        &manifest,
        &|artifact, file| check_layout(&files, artifact, file),
        cancellation,
        progress,
    )
}

/// Look for a prior installation at this location, including a missing directory.
pub fn has_model_receipt(config: &Path, model: &str, weights: &Path) -> bool {
    catalog_entry(model).is_some()
        && verified_model::receipt_at_path(config, model, weights, "llama-gguf")
}

/// Check a verified directory against its receipt without rehashing it,
/// and read each file's header again, as setup does when it reuses
/// verified files.
pub fn check_verified_layout(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<PathBuf, LlamaWeightsError> {
    let (pin, manifest, files) = model_manifest(model, weights)?;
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
        path if Some(path) == files.projector => files.projector_bytes,
        path if files.projector.is_none() => {
            return Err(LlamaWeightsError::Content(format!(
                "{path} is not the pinned weights file {}",
                files.weights
            )));
        }
        path => {
            return Err(LlamaWeightsError::Content(format!(
                "{path} is neither the weights {} nor the projector {} whose GPU-resident \
                 bytes are pinned, so its layout cannot be checked",
                files.weights,
                files.projector.unwrap_or_default()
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
/// multi-token prediction bytes and, for weights whose pin records it, the
/// layer layout: each block's GPU-resident bytes, the blocks that hold KV
/// cache and the output layer's bytes. A difference means the backend's
/// placement rules or the file changed, so the capacity plan's inputs are
/// wrong.
pub fn layout_matches_pin(
    path: &str,
    layout: &GgufLayout,
    pinned: LinuxFileBytes,
) -> Result<(), String> {
    let revision = layout
        .architecture
        .as_deref()
        .and_then(|arch| {
            quip_models::catalog::MODEL_CATALOG
                .iter()
                .map(|entry| entry.linux_candidate)
                .find(|candidate| candidate.gguf_architecture == arch)
        })
        .map_or(LLAMA_CPP_PLACEMENT.backend_revision, |candidate| {
            candidate.backend_source_revision
        });
    let revision = &revision[..9];
    let mismatch = |read: String, recorded: String| {
        Err(format!(
            "{path} {read}, under the placement of llama.cpp {revision}, but its pin records \
             {recorded}; the backend's placement rules or the file changed"
        ))
    };
    if layout.gpu_resident_bytes != pinned.gpu_resident || layout.mtp_bytes != pinned.mtp {
        return mismatch(
            format!(
                "puts {} bytes on the GPU, {} of them in the prediction block",
                grouped(layout.gpu_resident_bytes),
                grouped(layout.mtp_bytes),
            ),
            format!(
                "{} and {}",
                grouped(pinned.gpu_resident),
                grouped(pinned.mtp)
            ),
        );
    }
    let Some(pin) = pinned.layer_layout else {
        return Ok(());
    };
    let allocated = (layout.block_bytes.len() as u64).saturating_sub(layout.nextn_predict_layers);
    if layout.block_bytes.len() != pin.block_bytes.len()
        || allocated != u64::from(pin.allocated_blocks)
    {
        let counts = |blocks: usize, allocated: u64| {
            format!(
                "{blocks} {}, {allocated} allocated",
                if blocks == 1 { "block" } else { "blocks" }
            )
        };
        return mismatch(
            format!("has {}", counts(layout.block_bytes.len(), allocated)),
            counts(pin.block_bytes.len(), u64::from(pin.allocated_blocks)),
        );
    }
    if let Some((block, (read, recorded))) = layout
        .block_bytes
        .iter()
        .zip(pin.block_bytes)
        .enumerate()
        .find(|(_, (read, recorded))| read != recorded)
    {
        return mismatch(
            format!("puts {} bytes of block {block} on the GPU", grouped(*read)),
            grouped(*recorded),
        );
    }
    if layout.attention_blocks != pin.attention_blocks {
        let blocks = |blocks: &[u32]| match blocks {
            [] => "no block".to_owned(),
            [block] => format!("block {block}"),
            blocks => {
                let list: Vec<String> = blocks.iter().map(u32::to_string).collect();
                format!("blocks {}", list.join(", "))
            }
        };
        return mismatch(
            format!("holds KV cache in {}", blocks(&layout.attention_blocks)),
            blocks(pin.attention_blocks),
        );
    }
    if layout.output_bytes != pin.output_bytes {
        return mismatch(
            format!(
                "puts {} bytes of its output layer on the GPU",
                grouped(layout.output_bytes)
            ),
            grouped(pin.output_bytes),
        );
    }
    Ok(())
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

/// [`verified_model_path`]: llama.cpp runs no repository code, so a
/// verified directory is ready to serve.
pub fn ready_model_path(
    config: &Path,
    model: &str,
    weights: &Path,
) -> Result<PathBuf, LlamaWeightsError> {
    verified_model_path(config, model, weights)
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
            id: linux_setup_tier(entry).id,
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
    let (pin, manifest, files) = model_manifest(model, weights)?;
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

/// Select a manifest by its distinct weights filename. This is only a
/// hint. The normal verifier still checks the entire directory against
/// this exact pin, including the projector and any unexpected entries.
fn model_manifest(
    model: &str,
    weights: &Path,
) -> Result<(ModelPin, ArtifactManifest, LinuxModelFiles), LlamaWeightsError> {
    let entry =
        catalog_entry(model).ok_or(LlamaWeightsError::Invalid("unknown pinned GGUF model"))?;
    let mut found = None;
    for tier in linux_ladder(entry)
        .iter()
        .filter(|tier| tier.downloadable())
    {
        let Some(files) = tier.linux_files() else {
            continue;
        };
        if weights.join(files.weights).try_exists()? && found.replace(tier).is_some() {
            return Err(LlamaWeightsError::Invalid(
                "the model directory contains more than one GGUF weights tier",
            ));
        }
    }
    // For an empty directory keep the ordinary setup diagnostics.
    tier_manifest(entry, found.unwrap_or_else(|| linux_setup_tier(entry)))
}

fn tier_manifest(
    entry: &CatalogEntry,
    tier: &QuantTier,
) -> Result<(ModelPin, ArtifactManifest, LinuxModelFiles), LlamaWeightsError> {
    let manifest = linux_tier_manifest(entry, tier)
        .map_err(|_| LlamaWeightsError::Invalid("the pinned GGUF model manifest is invalid"))?;
    let files = tier.linux_files().ok_or(LlamaWeightsError::Invalid(
        "the GGUF tier is missing pinned files",
    ))?;
    let artifact = entry.linux_candidate.model_artifact;
    let pin = ModelPin {
        model: entry.id,
        repository: artifact.repository,
        revision: artifact.revision,
        format: ModelFormat::Gguf {
            weights_quantization: tier.id,
            projector_quantization: files.projector_quantization(),
        },
    };
    Ok((pin, manifest, files))
}

/// Stand sparse files of the pinned sizes in for `model`'s GGUF weights in
/// `weights` and record their verification receipt under `config` without
/// hashing them, as setup would after a download.
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub fn sparse_verified_fixture(config: &Path, model: &str, weights: &Path) {
    let tier = linux_setup_tier(catalog_entry(model).unwrap());
    sparse_tier_fixture(config, model, weights, tier.id);
}

/// Like [`sparse_verified_fixture`] for an explicitly named pinned tier.
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub fn sparse_tier_fixture(config: &Path, model: &str, weights: &Path, quantization: &str) {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let entry = catalog_entry(model).unwrap();
    let tier = linux_ladder(entry)
        .iter()
        .find(|tier| tier.id == quantization)
        .unwrap();
    let (pin, manifest, _) = tier_manifest(entry, tier).unwrap();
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
    use quip_models::catalog::{LINUX_WEIGHTS_QUANTIZATION, LayerLayout};
    use sha2::{Digest, Sha256};
    use std::{fs, os::unix::fs::DirBuilderExt};

    const WEIGHTS: &str = "model-Q3_K_M.gguf";
    const PROJECTOR: &str = "mmproj-f16.gguf";
    /// The layer layout of [`write`]'s weights: blk.0 holds KV cache and
    /// blk.1 is the prediction block.
    const LAYOUT: LayerLayout = LayerLayout {
        block_bytes: &[512, 256],
        allocated_blocks: 1,
        attention_blocks: &[0],
        output_bytes: 0,
    };

    /// A small weights file whose last block is a prediction block, and a
    /// projector, written in full.
    fn write(directory: &Path, projector_bytes: Option<&[u8]>) -> ArtifactManifest {
        let weights = GgufFile::new()
            .with("general.architecture", Value::Str("qwen4exp".into()))
            .with("qwen4exp.block_count", Value::U32(2))
            .with("qwen4exp.nextn_predict_layers", Value::U32(1))
            .tensor("token_embd.weight", GgmlType::Q8_0, &[64, 4])
            .tensor("per_layer_token_embd.weight", GgmlType::Q4_0, &[64, 4])
            .tensor("blk.0.attn_k.weight", GgmlType::F16, &[16, 16])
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
            projector: Some(PROJECTOR),
            weights_bytes: LinuxFileBytes {
                size: size(WEIGHTS),
                gpu_resident,
                mtp: 256,
                layer_layout: Some(&LAYOUT),
            },
            projector_bytes: LinuxFileBytes {
                size: size(PROJECTOR),
                gpu_resident: 128,
                mtp: 0,
                layer_layout: None,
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
                projector_quantization: quip_models::catalog::LINUX_PROJECTOR_QUANTIZATION,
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
    fn verified_gguf_files_require_one_exact_tier_and_its_own_receipt() {
        for entry in quip_models::catalog::MODEL_CATALOG {
            let root = tempfile::tempdir().unwrap();
            let (config, weights) = directories(root.path());
            let setup = GgufTier::setup(entry);
            if entry.linux_candidate.backend_source_revision
                == quip_models::catalog::LLAMA_CPP_B13805_REVISION
            {
                sparse_verified_fixture(&config, entry.id, &weights);
                let verified = verified_weights(&config, entry.id, &weights).unwrap();
                assert_eq!(verified.tier, setup);
                assert_eq!(verified.tier.id, linux_setup_tier(entry).id);
                assert!(check_verified_layout(&config, entry.id, &weights).is_err());
                fs::remove_file(weights.join(setup.files.weights)).unwrap();
                assert!(verified_weights(&config, entry.id, &weights).is_err());
                continue;
            }
            sparse_tier_fixture(&config, entry.id, &weights, "Q4_K_M");
            let verified = verified_weights(&config, entry.id, &weights).unwrap();
            assert_eq!(verified.tier.id, "Q4_K_M");
            if entry.family == quip_models::catalog::CASCADE_FAMILY {
                assert!(verified.tier.files.projector.is_none());
                assert_eq!(
                    verified.tier.files.weights_bytes.gpu_resident,
                    24_265_012_992
                );
            } else {
                assert!(verified.tier.files.weights.ends_with("-Q4_K_M.gguf"));
                assert_eq!(
                    verified.tier.files.weights_bytes.gpu_resident,
                    22_676_516_352
                );
            }
            // Sparse files cannot pass a real header check even with the test receipt.
            assert!(check_verified_layout(&config, entry.id, &weights).is_err());
            let q3 = weights.join(setup.files.weights);
            File::create(&q3)
                .unwrap()
                .set_len(setup.files.weights_bytes.size)
                .unwrap();
            assert!(
                matches!(verified_weights(&config, entry.id, &weights), Err(LlamaWeightsError::Invalid(message)) if message.contains("more than one"))
            );
            fs::remove_file(weights.join(verified.tier.files.weights)).unwrap();
            assert!(verified_weights(&config, entry.id, &weights).is_err());
        }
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
    fn a_layer_layout_that_disagrees_with_the_pin_is_a_setup_error_without_a_receipt() {
        let root = tempfile::tempdir().unwrap();
        let (config, weights) = directories(root.path());
        let manifest = write(&weights, None);
        let pinned_with = |gpu_resident: u64, layout: LayerLayout| {
            let mut pinned = files(&manifest, gpu_resident);
            pinned.weights_bytes.layer_layout = Some(Box::leak(Box::new(layout)));
            pinned
        };
        let refused = |layout: LayerLayout| {
            let pinned = pinned_with(768, layout);
            let error = verify(&config, &weights, &manifest, &pinned).unwrap_err();
            assert!(matches!(error, LlamaWeightsError::Content(_)));
            assert_eq!(fs::read_dir(&config).unwrap().count(), 0, "no receipt");
            error.to_string()
        };
        assert_eq!(
            refused(LayerLayout {
                block_bytes: &[500, 268],
                ..LAYOUT
            }),
            "model-Q3_K_M.gguf puts 512 bytes of block 0 on the GPU, under the placement of \
             llama.cpp aa16847d7, but its pin records 500; the backend's placement rules or \
             the file changed"
        );
        assert_eq!(
            refused(LayerLayout {
                block_bytes: &[512, 256, 0],
                ..LAYOUT
            }),
            "model-Q3_K_M.gguf has 2 blocks, 1 allocated, under the placement of llama.cpp \
             aa16847d7, but its pin records 3 blocks, 1 allocated; the backend's placement \
             rules or the file changed"
        );
        assert_eq!(
            refused(LayerLayout {
                allocated_blocks: 2,
                ..LAYOUT
            }),
            "model-Q3_K_M.gguf has 2 blocks, 1 allocated, under the placement of llama.cpp \
             aa16847d7, but its pin records 2 blocks, 2 allocated; the backend's placement \
             rules or the file changed"
        );
        assert_eq!(
            refused(LayerLayout {
                block_bytes: &[768],
                allocated_blocks: 1,
                attention_blocks: &[0],
                output_bytes: 0,
            }),
            "model-Q3_K_M.gguf has 2 blocks, 1 allocated, under the placement of llama.cpp \
             aa16847d7, but its pin records 1 block, 1 allocated; the backend's placement \
             rules or the file changed"
        );
        assert_eq!(
            refused(LayerLayout {
                attention_blocks: &[],
                ..LAYOUT
            }),
            "model-Q3_K_M.gguf holds KV cache in block 0, under the placement of llama.cpp \
             aa16847d7, but its pin records no block; the backend's placement rules or the \
             file changed"
        );
        assert_eq!(
            refused(LayerLayout {
                attention_blocks: &[0, 1],
                ..LAYOUT
            }),
            "model-Q3_K_M.gguf holds KV cache in block 0, under the placement of llama.cpp \
             aa16847d7, but its pin records blocks 0, 1; the backend's placement rules or the \
             file changed"
        );
        assert_eq!(
            refused(LayerLayout {
                output_bytes: 64,
                ..LAYOUT
            }),
            "model-Q3_K_M.gguf puts 0 bytes of its output layer on the GPU, under the \
             placement of llama.cpp aa16847d7, but its pin records 64; the backend's placement \
             rules or the file changed"
        );
        // The GPU-resident bytes are compared first, with their own text.
        let both = pinned_with(
            769,
            LayerLayout {
                output_bytes: 64,
                ..LAYOUT
            },
        );
        assert!(
            verify(&config, &weights, &manifest, &both)
                .unwrap_err()
                .to_string()
                .starts_with(
                    "model-Q3_K_M.gguf puts 768 bytes on the GPU, 256 of them in the \
                     prediction block,"
                )
        );

        // Verified files that a release with layout pins reads again are
        // refused the same way when the layout differs.
        let matching = files(&manifest, 768);
        verify(&config, &weights, &manifest, &matching).unwrap();
        let changed = pinned_with(
            768,
            LayerLayout {
                attention_blocks: &[1],
                ..LAYOUT
            },
        );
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
        for entry in quip_models::catalog::MODEL_CATALOG
            .iter()
            .filter(|entry| entry.family == quip_models::catalog::QWEN4_FAMILY)
        {
            let files = linux_model_files(entry);
            assert!(files.weights_bytes.gpu_resident > files.weights_bytes.mtp);
            let pinned = files.weights_bytes.layer_layout.unwrap();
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
                block_bytes: pinned.block_bytes.to_vec(),
                attention_blocks: pinned.attention_blocks.to_vec(),
                output_bytes: 548_765_696,
                host_tensors: Vec::new(),
                type_bytes: Default::default(),
            };
            layout_matches_pin(files.weights, &layout, files.weights_bytes).unwrap();
            let shifted = GgufLayout {
                mtp_bytes: 0,
                ..layout.clone()
            };
            assert!(layout_matches_pin(files.weights, &shifted, files.weights_bytes).is_err());
            // Bytes moved from one block to the next keep the totals but
            // not the layout.
            let mut moved = layout.clone();
            moved.block_bytes[19] -= 1;
            moved.block_bytes[20] += 1;
            assert_eq!(
                layout_matches_pin(files.weights, &moved, files.weights_bytes).unwrap_err(),
                format!(
                    "{} puts 388,054,015 bytes of block 19 on the GPU, under the placement of \
                     llama.cpp aa16847d7, but its pin records 388,054,016; the backend's \
                     placement rules or the file changed",
                    files.weights
                )
            );
            // A projector's pin records no layer layout.
            assert!(files.projector_bytes.layer_layout.is_none());
        }
    }
}
