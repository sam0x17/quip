use super::{CatalogEntry, ModelVariant, PinnedArtifact, catalog_entry};
use crate::download::{Artifact, ArtifactManifest, DownloadError};

pub const LINUX_WEIGHTS_QUANTIZATION: &str = "Q3_K_M";
pub const LINUX_PROJECTOR_QUANTIZATION: &str = "F16";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxModelFiles {
    pub weights: &'static str,
    pub projector: &'static str,
    pub weights_bytes: LinuxFileBytes,
    pub projector_bytes: LinuxFileBytes,
}

/// Byte counts of one pinned GGUF file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxFileBytes {
    /// Exact file length, as pinned for download verification.
    pub size: u64,
    /// Tensor bytes llama.cpp places on the GPU with full offload. The rest of
    /// the file (metadata, the host-side PLE table and token embedding) stays
    /// in host memory.
    pub gpu_resident: u64,
    /// The part of `gpu_resident` that belongs to the multi-token prediction
    /// block, zero for a file without one. Whether the backend allocates it
    /// depends on its revision and speculative decoding settings.
    pub mtp: u64,
}

impl LinuxFileBytes {
    /// File bytes that stay in host memory with full offload, an upper bound
    /// on the host-side tensors.
    pub fn host_resident(self) -> u64 {
        self.size.saturating_sub(self.gpu_resident)
    }

    /// GPU-resident tensor bytes without the multi-token prediction block.
    pub fn gpu_resident_without_mtp(self) -> u64 {
        self.gpu_resident.saturating_sub(self.mtp)
    }
}

struct PinnedFile {
    path: &'static str,
    size: u64,
    sha256: &'static str,
    gpu_resident_bytes: u64,
    mtp_bytes: u64,
}

impl PinnedFile {
    fn bytes(&self) -> LinuxFileBytes {
        LinuxFileBytes {
            size: self.size,
            gpu_resident: self.gpu_resident_bytes,
            mtp: self.mtp_bytes,
        }
    }
}

// GPU-resident bytes come from a header-only GGUF tensor accounting of the
// verified files on the RTX 4090 qualification host (2026-12-09). Every
// Q3_K_M tensor except `per_layer_token_embd` (the 10,986.6 MiB PLE table)
// and `token_embd` is placed on the GPU: 16,826.8 MiB. Of that, the 30
// tensors of the multi-token prediction block `blk.40` take 464.2 MiB. The
// F16 projector's tensors all go to the GPU: 857.6 MiB. Both variants have
// the same tensor table: names, shapes, types and offsets hash identically.
const Q3_K_M_GPU_RESIDENT_BYTES: u64 = 17_644_137_984;
const Q3_K_M_MTP_BYTES: u64 = 486_792_192;
const F16_PROJECTOR_GPU_RESIDENT_BYTES: u64 = 899_263_424;

struct PinnedFiles {
    weights: PinnedFile,
    projector: PinnedFile,
}

// Sizes and SHA-256 digests come from the immutable Hugging Face trees listed
// in fixtures/backends/linux-candidates.json.
const ABLITERATED: PinnedFiles = PinnedFiles {
    weights: PinnedFile {
        path: "OpenUncensored_Qwen4-35B-A3B-Uncensored-Q3_K_M.gguf",
        size: 29_715_747_712,
        sha256: "f9f6ec43cb0ba206313d391cb37621b3a19d1c5b212db925f61c44bb95385d13",
        gpu_resident_bytes: Q3_K_M_GPU_RESIDENT_BYTES,
        mtp_bytes: Q3_K_M_MTP_BYTES,
    },
    projector: PinnedFile {
        path: "mmproj-OpenUncensored_Qwen4-35B-A3B-Uncensored-f16.gguf",
        size: 899_283_680,
        sha256: "7535e90d61ebe72f0e81594ca37bb68f18ff0ddd45cfe7cb295bb7126f2f1186",
        gpu_resident_bytes: F16_PROJECTOR_GPU_RESIDENT_BYTES,
        mtp_bytes: 0,
    },
};

const STANDARD: PinnedFiles = PinnedFiles {
    weights: PinnedFile {
        path: "Qwen4-35B-A3B-Q3_K_M.gguf",
        size: 29_715_747_104,
        sha256: "e36621e05ecf7f35b40ed0b774fed9a0875f7862956842c3b3cb22fe2899b713",
        gpu_resident_bytes: Q3_K_M_GPU_RESIDENT_BYTES,
        mtp_bytes: Q3_K_M_MTP_BYTES,
    },
    projector: PinnedFile {
        path: "mmproj-Qwen4-35B-A3B-f16.gguf",
        size: 899_283_168,
        sha256: "96366d806953a079b225b2357bda77c5bed90712d0147e2815f6747667c7bbad",
        gpu_resident_bytes: F16_PROJECTOR_GPU_RESIDENT_BYTES,
        mtp_bytes: 0,
    },
};

fn pinned_files(variant: ModelVariant) -> &'static PinnedFiles {
    match variant {
        ModelVariant::Abliterated => &ABLITERATED,
        ModelVariant::Standard => &STANDARD,
    }
}

/// Return the GGUF weights and projector filenames relative to the model
/// directory, with their pinned sizes, GPU-resident and MTP bytes.
pub fn linux_model_files(entry: &CatalogEntry) -> LinuxModelFiles {
    let files = pinned_files(entry.variant);
    LinuxModelFiles {
        weights: files.weights.path,
        projector: files.projector.path,
        weights_bytes: files.weights.bytes(),
        projector_bytes: files.projector.bytes(),
    }
}

/// Build the pinned Q3_K_M weights and F16 projector download manifest.
pub fn linux_download_manifest(entry: &CatalogEntry) -> Result<ArtifactManifest, DownloadError> {
    let pin = entry.linux_candidate.model_artifact;
    if !catalog_entry(entry.id).is_some_and(|known| {
        known.variant == entry.variant && known.linux_candidate.model_artifact == pin
    }) {
        return Err(DownloadError::InvalidManifest(
            "Linux snapshot does not match the catalog pin",
        ));
    }
    let files = pinned_files(entry.variant);
    let artifacts = [&files.weights, &files.projector]
        .into_iter()
        .map(|file| {
            Artifact::new(
                file.path,
                &resolver_url(pin, file.path),
                file.size,
                file.sha256,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    ArtifactManifest::new(pin.revision, artifacts)
}

fn resolver_url(pin: PinnedArtifact, path: &str) -> String {
    format!(
        "https://huggingface.co/{}/resolve/{}/{path}",
        pin.repository, pin.revision
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::MODEL_CATALOG;
    use serde::Deserialize;
    use std::{fs, io, path::Path};

    #[test]
    fn linux_manifests_include_both_files_for_each_variant() {
        for (entry, bytes) in MODEL_CATALOG.iter().zip([30_615_031_392, 30_615_030_272]) {
            let manifest = linux_download_manifest(entry).unwrap();
            let files = linux_model_files(entry);
            assert_eq!(manifest.total_bytes(), bytes);
            assert_eq!(manifest.artifacts().len(), 2);
            for path in [files.weights, files.projector] {
                assert!(manifest.artifacts().iter().any(|file| file.path() == path));
            }
        }
    }

    #[test]
    fn pinned_files_record_the_bytes_full_offload_puts_on_the_gpu() {
        const MIB: f64 = 1024.0 * 1024.0;
        for entry in MODEL_CATALOG {
            let files = linux_model_files(&entry);
            let manifest = linux_download_manifest(&entry).unwrap();
            assert_eq!(files.weights_bytes.gpu_resident, 17_644_137_984);
            assert_eq!(files.projector_bytes.gpu_resident, 899_263_424);
            // The figures the 2026-12-09 qualification reports.
            let mib = |bytes: u64| (bytes as f64 / MIB * 10.0).round() / 10.0;
            assert_eq!(mib(files.weights_bytes.gpu_resident), 16_826.8);
            assert_eq!(mib(files.projector_bytes.gpu_resident), 857.6);
            // The multi-token prediction block `blk.40` and the rest.
            assert_eq!(files.weights_bytes.mtp, 486_792_192);
            assert_eq!(mib(files.weights_bytes.mtp), 464.2);
            assert_eq!(
                files.weights_bytes.gpu_resident_without_mtp(),
                17_157_345_792
            );
            assert_eq!(
                mib(files.weights_bytes.gpu_resident_without_mtp()),
                16_362.5
            );
            assert_eq!(files.projector_bytes.mtp, 0);
            assert_eq!(
                files.projector_bytes.gpu_resident_without_mtp(),
                files.projector_bytes.gpu_resident
            );
            // The host-side remainder holds the 10,986.6 MiB PLE table and the
            // 515.3 MiB token embedding plus a little metadata.
            assert!((11_501..11_513).contains(&(files.weights_bytes.host_resident() >> 20)));
            assert!(files.projector_bytes.host_resident() < 1 << 20);
            // Download pins are unchanged: the manifest carries sizes and
            // digests only.
            for (path, bytes) in [
                (files.weights, files.weights_bytes),
                (files.projector, files.projector_bytes),
            ] {
                let artifact = manifest
                    .artifacts()
                    .iter()
                    .find(|artifact| artifact.path() == path)
                    .unwrap();
                assert_eq!(artifact.size(), bytes.size);
                assert!(bytes.gpu_resident < bytes.size);
            }
        }
    }

    #[test]
    fn rejects_a_changed_revision_or_model_variant() {
        let mut entry = MODEL_CATALOG[0];
        entry.linux_candidate.model_artifact.revision = "another-revision";
        assert!(linux_download_manifest(&entry).is_err());

        let mut entry = MODEL_CATALOG[0];
        entry.variant = ModelVariant::Standard;
        assert!(linux_download_manifest(&entry).is_err());
    }

    #[derive(Deserialize)]
    struct Evidence {
        models: Vec<EvidenceModel>,
    }

    #[derive(Deserialize)]
    struct EvidenceModel {
        id: String,
        repo: String,
        revision: String,
        artifacts: Vec<EvidenceFile>,
    }

    #[derive(Deserialize)]
    struct EvidenceFile {
        role: String,
        quantization: String,
        file: String,
        bytes: u64,
        // Recorded only for files that were accounted on the qualification host.
        #[serde(default)]
        gpu_resident_bytes: Option<u64>,
        // Recorded only for accounted files with a multi-token prediction block.
        #[serde(default)]
        mtp_bytes: Option<u64>,
        sha256: String,
        download_url: String,
    }

    #[test]
    fn packaged_pins_match_the_repository_evidence() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let evidence =
            match fs::read_to_string(root.join("fixtures/backends/linux-candidates.json")) {
                Ok(evidence) => serde_json::from_str::<Evidence>(&evidence).unwrap(),
                // Cargo packages include their own pins. The evidence is a
                // workspace file and available when running repository tests.
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound && !root.join(".git").exists() =>
                {
                    return;
                }
                Err(error) => panic!("read Linux model evidence: {error}"),
            };
        assert_eq!(evidence.models.len(), MODEL_CATALOG.len());
        for entry in MODEL_CATALOG {
            let recorded = evidence
                .models
                .iter()
                .find(|model| model.id == entry.id)
                .unwrap();
            let pin = entry.linux_candidate.model_artifact;
            assert_eq!(pin.repository, recorded.repo);
            assert_eq!(pin.revision, recorded.revision);
            let manifest = linux_download_manifest(&entry).unwrap();
            let files = linux_model_files(&entry);
            for (role, quantization, path, bytes) in [
                (
                    "weights",
                    LINUX_WEIGHTS_QUANTIZATION,
                    files.weights,
                    files.weights_bytes,
                ),
                (
                    "vision_projector",
                    LINUX_PROJECTOR_QUANTIZATION,
                    files.projector,
                    files.projector_bytes,
                ),
            ] {
                let expected = recorded
                    .artifacts
                    .iter()
                    .find(|file| file.role == role && file.quantization == quantization)
                    .unwrap();
                let actual = manifest
                    .artifacts()
                    .iter()
                    .find(|file| file.path() == path)
                    .unwrap();
                assert_eq!(actual.path(), expected.file);
                assert_eq!(actual.size(), expected.bytes);
                assert_eq!(actual.sha256(), expected.sha256);
                assert_eq!(resolver_url(pin, path), expected.download_url);
                assert_eq!(expected.gpu_resident_bytes, Some(bytes.gpu_resident));
                assert_eq!(expected.mtp_bytes.unwrap_or(0), bytes.mtp);
                assert_eq!(expected.bytes, bytes.size);
            }
        }
    }
}
