use super::{CatalogEntry, ModelVariant, PinnedArtifact, catalog_entry};
use crate::download::{Artifact, ArtifactManifest, DownloadError};

pub const LINUX_WEIGHTS_QUANTIZATION: &str = "Q3_K_M";
pub const LINUX_PROJECTOR_QUANTIZATION: &str = "F16";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxModelFiles {
    pub weights: &'static str,
    pub projector: &'static str,
}

struct PinnedFile {
    path: &'static str,
    size: u64,
    sha256: &'static str,
}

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
    },
    projector: PinnedFile {
        path: "mmproj-OpenUncensored_Qwen4-35B-A3B-Uncensored-f16.gguf",
        size: 899_283_680,
        sha256: "7535e90d61ebe72f0e81594ca37bb68f18ff0ddd45cfe7cb295bb7126f2f1186",
    },
};

const STANDARD: PinnedFiles = PinnedFiles {
    weights: PinnedFile {
        path: "Qwen4-35B-A3B-Q3_K_M.gguf",
        size: 29_715_747_104,
        sha256: "e36621e05ecf7f35b40ed0b774fed9a0875f7862956842c3b3cb22fe2899b713",
    },
    projector: PinnedFile {
        path: "mmproj-Qwen4-35B-A3B-f16.gguf",
        size: 899_283_168,
        sha256: "96366d806953a079b225b2357bda77c5bed90712d0147e2815f6747667c7bbad",
    },
};

fn pinned_files(variant: ModelVariant) -> &'static PinnedFiles {
    match variant {
        ModelVariant::Abliterated => &ABLITERATED,
        ModelVariant::Standard => &STANDARD,
    }
}

/// Return the GGUF weights and projector filenames relative to the model directory.
pub fn linux_model_files(entry: &CatalogEntry) -> LinuxModelFiles {
    let files = pinned_files(entry.variant);
    LinuxModelFiles {
        weights: files.weights.path,
        projector: files.projector.path,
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
            for (role, quantization, path) in [
                ("weights", LINUX_WEIGHTS_QUANTIZATION, files.weights),
                (
                    "vision_projector",
                    LINUX_PROJECTOR_QUANTIZATION,
                    files.projector,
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
            }
        }
    }
}
