//! Pinned model artifacts and the existing Mac configuration.
//!
//! Catalog limits describe configuration, not a promise that every host can
//! admit that context. Runtime admission must also apply backend and measured
//! hardware limits. Linux artifacts remain candidates until qualified.

mod linux_download;
mod mac_download;
mod quant;

pub use linux_download::{
    LINUX_PROJECTOR_QUANTIZATION, LINUX_WEIGHTS_QUANTIZATION, LinuxFileBytes, LinuxModelFiles,
    linux_download_manifest, linux_ladder, linux_model_files, linux_setup_tier,
    linux_tier_manifest,
};
pub use mac_download::{mac_download_manifest, mac_ladder};
pub use quant::{
    InvalidQuantFormat, LayerLayout, QuantEngine, QuantFormat, QuantTier, TierFile, TierFileRole,
    find_tier, sort_ladder,
};

pub use quip_types::{ReasoningLevel, Sampling};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelVariant {
    #[default]
    Abliterated,
    Standard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedArtifact {
    pub repository: &'static str,
    pub revision: &'static str,
    /// The directory used by the existing Mac installation. GGUF candidates
    /// select individual files only after qualification chooses a quantization.
    pub directory: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub supports_text: bool,
    pub supports_images: bool,
    pub supports_tools: bool,
    pub reasoning_levels: &'static [ReasoningLevel],
    pub supports_streaming_usage: bool,
    pub supports_developer_role: bool,
    pub supports_store: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacProfile {
    pub model_alias: &'static str,
    pub context_tokens: u32,
    pub max_output_tokens: u32,
    pub compaction_reserve_tokens: u32,
    pub recent_tail_tokens: u32,
    /// Weight-residency estimate only; request/KV-cache headroom is additional.
    pub estimated_resident_memory_gib: u32,
    pub default_reasoning: ReasoningLevel,
    pub capabilities: ModelCapabilities,
    pub inference_slots: u32,
    pub mtp_enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxCandidate {
    pub backend: &'static str,
    pub backend_source_revision: &'static str,
    pub model_artifact: PinnedArtifact,
    /// The `general.architecture` the GGUF files declare, which keys the
    /// capacity planner's VRAM estimates.
    pub gguf_architecture: &'static str,
    pub candidate_quantizations: &'static [&'static str],
    pub selected_quantization: Option<&'static str>,
    pub runtime_qualified: bool,
    pub measured_context_tokens: Option<u32>,
    pub measured_max_output_tokens: Option<u32>,
    /// The cards identify matching source families, but do not establish exact
    /// original tensor identity between these GGUF and the MLX conversions.
    pub source_tensor_equivalence_established: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub variant: ModelVariant,
    pub source_family: &'static str,
    pub mac_artifact: PinnedArtifact,
    pub mac_profile: MacProfile,
    pub linux_candidate: LinuxCandidate,
}

pub const DEFAULT_MODEL_ID: &str = "qwen4-abliterated";

pub const QWEN_REASONING_LEVELS: [ReasoningLevel; 4] = [
    ReasoningLevel::Off,
    ReasoningLevel::Low,
    ReasoningLevel::High,
    ReasoningLevel::Xhigh,
];

pub const MAC_QWEN_PROFILE: MacProfile = MacProfile {
    model_alias: "local-qwen4",
    context_tokens: 1_048_576,
    max_output_tokens: 32_768,
    compaction_reserve_tokens: 65_536,
    recent_tail_tokens: 16_384,
    estimated_resident_memory_gib: 58,
    default_reasoning: ReasoningLevel::High,
    capabilities: ModelCapabilities {
        supports_text: true,
        supports_images: true,
        supports_tools: true,
        reasoning_levels: &QWEN_REASONING_LEVELS,
        supports_streaming_usage: true,
        supports_developer_role: false,
        supports_store: false,
    },
    inference_slots: 1,
    mtp_enabled: false,
};

pub const LLAMA_CPP_CANDIDATE_REVISION: &str = "aa16847d7c49c1094d076dc8e1cdd2413b485a98";

/// The GGUF architecture of both Qwen4 variants' weights.
pub const QWEN4_GGUF_ARCHITECTURE: &str = "qwen4exp";

const ABLITERATED_GGUF: PinnedArtifact = PinnedArtifact {
    repository: "bartowski/OpenUncensored_Qwen4-35B-A3B-Uncensored-GGUF",
    revision: "e5f9144f581c49e996fcd679039991ca77d894e1",
    directory: None,
};

const STANDARD_GGUF: PinnedArtifact = PinnedArtifact {
    repository: "bartowski/Qwen4-35B-A3B-GGUF",
    revision: "beca70cfdea28322e3ed11e224848936fb0ccfc6",
    directory: None,
};

pub const MODEL_CATALOG: [CatalogEntry; 2] = [
    CatalogEntry {
        id: "qwen4-abliterated",
        name: "Qwen4 35B A3B Uncensored (8-bit)",
        variant: ModelVariant::Abliterated,
        source_family: "OpenUncensored/Qwen4-35B-A3B-Uncensored",
        mac_artifact: PinnedArtifact {
            repository: "zviratko/Qwen4-35B-A3B-Uncensored-oQ8e-mtp",
            revision: "8bc9462d38ad77ac86149115145712cccc5f51d3",
            directory: Some("Qwen4-35B-A3B-Uncensored-oQ8e-mtp"),
        },
        mac_profile: MAC_QWEN_PROFILE,
        linux_candidate: LinuxCandidate {
            backend: "llama.cpp",
            backend_source_revision: LLAMA_CPP_CANDIDATE_REVISION,
            model_artifact: ABLITERATED_GGUF,
            gguf_architecture: QWEN4_GGUF_ARCHITECTURE,
            candidate_quantizations: &["Q3_K_M", "Q4_K_M"],
            selected_quantization: None,
            runtime_qualified: false,
            measured_context_tokens: None,
            measured_max_output_tokens: None,
            source_tensor_equivalence_established: false,
        },
    },
    CatalogEntry {
        id: "qwen4-standard",
        name: "Qwen4 35B A3B Standard (8-bit)",
        variant: ModelVariant::Standard,
        source_family: "Qwen/Qwen4-35B-A3B",
        mac_artifact: PinnedArtifact {
            repository: "mlx-community/Qwen4-35B-A3B-oQ8e-mtp",
            revision: "a6ecad024f2202ba0f0969d5f98d2e4498494619",
            directory: Some("Qwen4-35B-A3B-oQ8e-mtp"),
        },
        mac_profile: MAC_QWEN_PROFILE,
        linux_candidate: LinuxCandidate {
            backend: "llama.cpp",
            backend_source_revision: LLAMA_CPP_CANDIDATE_REVISION,
            model_artifact: STANDARD_GGUF,
            gguf_architecture: QWEN4_GGUF_ARCHITECTURE,
            candidate_quantizations: &["Q3_K_M", "Q4_K_M"],
            selected_quantization: None,
            runtime_qualified: false,
            measured_context_tokens: None,
            measured_max_output_tokens: None,
            source_tensor_equivalence_established: false,
        },
    },
];

pub fn catalog_entry(id: &str) -> Option<&'static CatalogEntry> {
    MODEL_CATALOG.iter().find(|entry| entry.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_catalog_preserves_both_pins_and_existing_limits() {
        let uncensored = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        assert_eq!(uncensored.variant, ModelVariant::Abliterated);
        assert_eq!(
            uncensored.mac_artifact.revision,
            "8bc9462d38ad77ac86149115145712cccc5f51d3"
        );
        let standard = catalog_entry("qwen4-standard").unwrap();
        assert_eq!(standard.variant, ModelVariant::Standard);
        assert_eq!(
            standard.mac_artifact.revision,
            "a6ecad024f2202ba0f0969d5f98d2e4498494619"
        );
        assert_eq!(MODEL_CATALOG.len(), 2);
        assert!(catalog_entry("unknown").is_none());
        for entry in MODEL_CATALOG {
            let profile = entry.mac_profile;
            assert_eq!(profile.context_tokens, 1_048_576);
            assert_eq!(profile.max_output_tokens, 32_768);
            assert_eq!(profile.compaction_reserve_tokens, 65_536);
            assert_eq!(profile.recent_tail_tokens, 16_384);
            assert_eq!(profile.estimated_resident_memory_gib, 58);
            assert_eq!(profile.default_reasoning, ReasoningLevel::High);
            assert!(!profile.capabilities.supports_developer_role);
            assert!(!profile.capabilities.supports_store);
            assert!(!profile.mtp_enabled);
        }
    }

    #[test]
    fn reasoning_wire_names_and_sampling_match_the_reference_configuration() {
        assert_eq!(ReasoningLevel::default(), ReasoningLevel::High);
        assert_eq!(
            QWEN_REASONING_LEVELS.map(ReasoningLevel::as_str),
            ["off", "low", "high", "xhigh"]
        );
        assert_eq!(
            ReasoningLevel::Off.sampling(),
            Sampling {
                temperature: 0.7,
                top_p: 0.8,
                top_k: Some(20)
            }
        );
        for level in [
            ReasoningLevel::Low,
            ReasoningLevel::High,
            ReasoningLevel::Xhigh,
        ] {
            assert_eq!(
                level.sampling(),
                Sampling {
                    temperature: 1.0,
                    top_p: 0.95,
                    top_k: Some(20)
                }
            );
        }
    }

    /// The Pirate Face planner maps each torrent file to one pin by SHA-256
    /// and refuses a pin set with repeated content, so no manifest may have one.
    #[test]
    fn every_manifest_pins_distinct_content() {
        for entry in &MODEL_CATALOG {
            for manifest in [
                mac_download_manifest(entry).unwrap(),
                linux_download_manifest(entry).unwrap(),
            ] {
                let artifacts = manifest.artifacts();
                let hashes: std::collections::BTreeSet<&str> =
                    artifacts.iter().map(|artifact| artifact.sha256()).collect();
                assert_eq!(hashes.len(), artifacts.len(), "{}", entry.id);
            }
        }
    }

    #[test]
    fn linux_candidates_cannot_claim_a_measured_profile() {
        for entry in MODEL_CATALOG {
            let candidate = entry.linux_candidate;
            assert!(!candidate.runtime_qualified);
            assert_eq!(candidate.measured_context_tokens, None);
            assert_eq!(candidate.measured_max_output_tokens, None);
            assert_eq!(candidate.selected_quantization, None);
            assert!(!candidate.source_tensor_equivalence_established);
            assert_eq!(candidate.candidate_quantizations, ["Q3_K_M", "Q4_K_M"]);
            assert_eq!(candidate.backend_source_revision.len(), 40);
            assert_eq!(candidate.model_artifact.revision.len(), 40);
            assert_eq!(candidate.gguf_architecture, "qwen4exp");
        }
    }

    #[test]
    fn ladders_offer_only_pinned_tiers_and_list_every_candidate() {
        for entry in MODEL_CATALOG {
            let ladder = linux_ladder(&entry);
            let mut sorted = ladder.to_vec();
            sort_ladder(&mut sorted);
            assert_eq!(sorted, ladder, "ladders are written best quality first");
            let mut ids: Vec<&str> = ladder.iter().map(|tier| tier.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, entry.linux_candidate.candidate_quantizations);
            let downloadable: Vec<&str> = ladder
                .iter()
                .filter(|tier| tier.downloadable())
                .map(|tier| tier.id)
                .collect();
            assert_eq!(downloadable, [LINUX_WEIGHTS_QUANTIZATION]);
            assert_eq!(linux_setup_tier(&entry).id, LINUX_WEIGHTS_QUANTIZATION);
            let q4 = find_tier(ladder, "Q4_K_M").unwrap();
            assert_eq!(q4.format, QuantFormat::GgufType("Q4_K_M"));
            assert!(q4.quality_rank > linux_setup_tier(&entry).quality_rank);
            assert!(q4.pins.is_none());
            assert!(q4.file(TierFileRole::Weights).unwrap().sha256.is_none());
            assert!(matches!(
                linux_tier_manifest(&entry, q4),
                Err(crate::download::DownloadError::InvalidManifest(_))
            ));
            for tier in ladder {
                assert_eq!(tier.format.engine(), QuantEngine::LlamaCpp);
                assert!(tier.linux_files().is_some());
            }

            let mac = mac_ladder(&entry);
            assert_eq!(mac.len(), 1, "the 8-bit MLX snapshot is the only Mac tier");
            assert!(mac[0].downloadable());
            assert_eq!(mac[0].pins, Some(entry.mac_artifact));
            assert_eq!(mac[0].format.engine(), QuantEngine::Mlx);
            assert!(mac[0].linux_files().is_none());
        }
    }
}
