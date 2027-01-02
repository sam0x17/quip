//! Pinned model artifacts and the existing Mac configuration.
//!
//! Catalog limits describe configuration, not a promise that every host can
//! admit that context. Runtime admission must also apply backend and measured
//! hardware limits. Linux artifacts remain candidates until qualified.

mod generation;
mod linux_download;
mod mac_download;
mod quant;

pub use generation::{MUSE_FAMILY, MUSE_GGUF_ARCHITECTURE, NANO_FAMILY, NANO_GGUF_ARCHITECTURE};
pub use linux_download::{
    LINUX_PROJECTOR_QUANTIZATION, LINUX_WEIGHTS_QUANTIZATION, LinuxFileBytes, LinuxModelFiles,
    linux_download_manifest, linux_ladder, linux_model_files, linux_setup_tier,
    linux_tier_manifest,
};
pub use mac_download::{
    MAC_DFLASH_BYTES, RemoteCodePin, mac_dflash, mac_dflash_manifest, mac_download_manifest,
    mac_ladder, mac_remote_code_pins,
};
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

/// The license a curated model is published under, recorded from its
/// pinned repository card, or from the card of the model it was converted
/// from when its own names none, at review time. Quip does not interpret
/// license terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogLicense {
    /// The SPDX identifier, when the license has one.
    pub spdx: Option<&'static str>,
    pub name: &'static str,
    /// The license text, at a pinned revision.
    pub url: &'static str,
}

impl CatalogLicense {
    /// How the license is shown: its SPDX identifier, or else its name.
    pub fn label(&self) -> &'static str {
        self.spdx.unwrap_or(self.name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub variant: ModelVariant,
    pub source_family: &'static str,
    /// The model family whose request profile drives the model.
    pub family: &'static str,
    pub license: CatalogLicense,
    /// The repository Python that oMLX may run for this entry, reviewed
    /// with its Mac snapshot. Each path is pinned by SHA-256 in that
    /// snapshot ([`mac_remote_code_pins`]), and staging lets oMLX run it only
    /// while every file still hashes to its pin. No other repository code
    /// ever runs.
    pub mac_remote_code: &'static [&'static str],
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
    recent_tail_tokens: 32_768,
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

/// The family of both Qwen4 entries.
pub const QWEN4_FAMILY: &str = "qwen4";

/// The Python both Qwen4 MLX snapshots ship. Their tokenizer and chat
/// rendering run it: `tokenizer_config.json`'s `auto_map` names
/// `tokenization_qwen4.Qwen4Tokenizer`.
pub const QWEN4_REMOTE_CODE: &[&str] = &[
    "encoding_qwen4.py",
    "tokenization_qwen4.py",
    "processing_qwen4.py",
    "qwen4_detector.py",
];

pub const LLAMA_CPP_CANDIDATE_REVISION: &str = "aa16847d7c49c1094d076dc8e1cdd2413b485a98";
pub const LLAMA_CPP_B13805_REVISION: &str = "7bbd213072979b31829186d401fdfd8bd917e655";

/// The GGUF architecture of both Qwen4 variants' weights.
pub const QWEN4_GGUF_ARCHITECTURE: &str = "qwen4exp";

pub use quip_types::models::CASCADE_ID;
pub const CASCADE_FAMILY: &str = CASCADE_ID;
pub const CASCADE_GGUF_ARCHITECTURE: &str = "nemotron_h_moe";
/// The Cascade chat template takes a boolean `enable_thinking` switch.
pub const CASCADE_REASONING_LEVELS: [ReasoningLevel; 2] =
    [ReasoningLevel::Off, ReasoningLevel::High];

pub const MAC_CASCADE_PROFILE: MacProfile = MacProfile {
    model_alias: "local-nemotron-cascade-3",
    context_tokens: 1_048_576,
    max_output_tokens: 32_768,
    compaction_reserve_tokens: 65_536,
    recent_tail_tokens: 32_768,
    // The seven oQ8e weight shards total 31.26 GiB.
    estimated_resident_memory_gib: 32,
    default_reasoning: ReasoningLevel::High,
    capabilities: ModelCapabilities {
        supports_text: true,
        supports_images: false,
        supports_tools: true,
        reasoning_levels: &CASCADE_REASONING_LEVELS,
        supports_streaming_usage: true,
        supports_developer_role: false,
        supports_store: false,
    },
    inference_slots: 1,
    mtp_enabled: false,
};

const CASCADE_GGUF: PinnedArtifact = PinnedArtifact {
    repository: "mradermacher/Nemotron-Labs-Cascade-3-30B-A3B-GGUF",
    revision: "a09b21b91d2be085c9a59edeb43d5a4ea7a3ade4",
    directory: None,
};

const CASCADE: CatalogEntry = CatalogEntry {
    id: CASCADE_ID,
    name: "NVIDIA Nemotron Labs Cascade 3 30B A3B (oQ8e)",
    variant: ModelVariant::Standard,
    source_family: "nvidia/Nemotron-Labs-Cascade-3-30B-A3B",
    family: CASCADE_FAMILY,
    // Both pinned conversion cards name NVIDIA's source and this license.
    license: CatalogLicense {
        spdx: None,
        name: "OpenMDW-1.1",
        url: "https://openmdw.ai/license/1-1/",
    },
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "dsif2012/Nemotron-Labs-Cascade-3-30B-A3B-oQ8e",
        revision: "e148438c3c8a06a097f0b47c526e6051ab8a8e44",
        directory: Some("Nemotron-Labs-Cascade-3-30B-A3B-oQ8e"),
    },
    mac_profile: MAC_CASCADE_PROFILE,
    linux_candidate: LinuxCandidate {
        backend: "llama.cpp",
        backend_source_revision: LLAMA_CPP_CANDIDATE_REVISION,
        model_artifact: CASCADE_GGUF,
        gguf_architecture: CASCADE_GGUF_ARCHITECTURE,
        candidate_quantizations: &["Q3_K_M", "Q4_K_M"],
        selected_quantization: None,
        runtime_qualified: false,
        measured_context_tokens: None,
        measured_max_output_tokens: None,
        source_tensor_equivalence_established: false,
    },
};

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

const ABLITERATED: CatalogEntry = CatalogEntry {
    id: "qwen4-abliterated",
    name: "Qwen4 35B A3B Uncensored (8-bit)",
    variant: ModelVariant::Abliterated,
    source_family: "OpenUncensored/Qwen4-35B-A3B-Uncensored",
    family: QWEN4_FAMILY,
    // The pinned MLX card names no license. It and the GGUF card name this
    // base model, whose card at this revision names Apache-2.0, as the GGUF
    // card does.
    license: CatalogLicense {
        spdx: Some("Apache-2.0"),
        name: "Apache License 2.0",
        url: "https://huggingface.co/OpenUncensored/Qwen4-35B-A3B-Uncensored/blob/0b86787a3396095bc19ab2746ac58040ee53cc01/LICENSE",
    },
    mac_remote_code: QWEN4_REMOTE_CODE,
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
};

const STANDARD: CatalogEntry = CatalogEntry {
    id: "qwen4-standard",
    name: "Qwen4 35B A3B Standard (8-bit)",
    variant: ModelVariant::Standard,
    source_family: "Qwen/Qwen4-35B-A3B",
    family: QWEN4_FAMILY,
    // The pinned MLX and GGUF cards name Apache-2.0, as this base model's
    // card does at this revision.
    license: CatalogLicense {
        spdx: Some("Apache-2.0"),
        name: "Apache License 2.0",
        url: "https://huggingface.co/Qwen/Qwen4-35B-A3B/blob/c93e56b88723044caa5fb44d752795e41f7a0cc8/LICENSE",
    },
    mac_remote_code: QWEN4_REMOTE_CODE,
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
};

/// Every curated model. A new entry needs a reviewed snapshot, pinned
/// ladder tiers, a family, a license and its reviewed remote code.
pub static MODEL_CATALOG: &[CatalogEntry] = &[
    ABLITERATED,
    STANDARD,
    CASCADE,
    generation::MUSE_STANDARD,
    generation::MUSE_ABLITERATED,
    generation::MUSE_QAD,
    generation::NANO_STANDARD,
    generation::NANO_ABLITERATED,
    generation::NANO_HERETIC,
    generation::NANO_KITANI,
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
        assert_eq!(MODEL_CATALOG.len(), 10);
        assert!(catalog_entry("unknown").is_none());
        for entry in MODEL_CATALOG {
            let profile = entry.mac_profile;
            assert_eq!(profile.context_tokens, 1_048_576);
            assert_eq!(profile.max_output_tokens, 32_768);
            assert_eq!(profile.compaction_reserve_tokens, 65_536);
            assert_eq!(profile.recent_tail_tokens, 32_768);
            let expected = match entry.family {
                CASCADE_FAMILY => 32,
                QWEN4_FAMILY => 58,
                MUSE_FAMILY | NANO_FAMILY => {
                    mac_ladder(entry)[0].total_bytes().div_ceil(1 << 30) as u32
                }
                _ => unreachable!(),
            };
            assert_eq!(profile.estimated_resident_memory_gib, expected);
            assert_eq!(profile.default_reasoning, ReasoningLevel::High);
            assert!(!profile.capabilities.supports_developer_role);
            assert!(!profile.capabilities.supports_store);
            assert_eq!(profile.mtp_enabled, entry.family == NANO_FAMILY);
        }
    }

    /// Each entry names its family, a license with the URL of its text and
    /// the reviewed remote code its Mac snapshot pins; curated IDs leave
    /// the `hf-` prefix to models added from Hugging Face.
    #[test]
    fn entries_name_their_family_license_and_pinned_remote_code() {
        for entry in MODEL_CATALOG {
            assert!(!entry.id.starts_with("hf-"), "{}", entry.id);
            let license = entry.license;
            assert!(!license.name.is_empty(), "{}", entry.id);
            if entry.id == CASCADE_ID {
                assert_eq!(entry.family, CASCADE_FAMILY);
                assert_eq!(license.label(), "OpenMDW-1.1");
                assert_eq!(license.url, "https://openmdw.ai/license/1-1/");
                assert!(entry.mac_remote_code.is_empty());
            } else if matches!(entry.family, MUSE_FAMILY | NANO_FAMILY) {
                assert!(entry.mac_remote_code.is_empty());
                assert_eq!(
                    license.spdx,
                    (entry.family == MUSE_FAMILY).then_some("Apache-2.0")
                );
                assert!(license.url.starts_with("https://huggingface.co/"));
            } else {
                assert_eq!(entry.family, QWEN4_FAMILY, "{}", entry.id);
                assert_eq!(license.label(), "Apache-2.0", "{}", entry.id);
                assert!(
                    license.url.starts_with("https://huggingface.co/")
                        && license.url.ends_with("/LICENSE"),
                    "{}",
                    entry.id
                );
                assert_eq!(
                    entry.mac_remote_code,
                    [
                        "encoding_qwen4.py",
                        "tokenization_qwen4.py",
                        "processing_qwen4.py",
                        "qwen4_detector.py"
                    ]
                );
            }
            let pins = mac_remote_code_pins(entry).unwrap();
            let manifest = mac_download_manifest(entry).unwrap();
            assert_eq!(pins.len(), entry.mac_remote_code.len());
            for (pin, path) in pins.iter().zip(entry.mac_remote_code) {
                assert_eq!(pin.path, *path);
                let artifact = manifest
                    .artifacts()
                    .iter()
                    .find(|artifact| artifact.path() == pin.path)
                    .unwrap();
                assert_eq!(pin.size, artifact.size(), "{path}");
                assert_eq!(pin.sha256, artifact.sha256(), "{path}");
            }
            // The snapshot ships no Python beyond the reviewed files, the
            // only ones staging hashes before it lets oMLX run them.
            let mut shipped: Vec<&str> = manifest
                .artifacts()
                .iter()
                .map(|artifact| artifact.path())
                .filter(|path| path.to_ascii_lowercase().ends_with(".py"))
                .collect();
            shipped.sort_unstable();
            let mut reviewed = entry.mac_remote_code.to_vec();
            reviewed.sort_unstable();
            assert_eq!(shipped, reviewed, "{}", entry.id);
        }
        // Both Qwen snapshots ship the same reviewed code.
        assert_eq!(
            mac_remote_code_pins(&MODEL_CATALOG[0]).unwrap(),
            mac_remote_code_pins(&MODEL_CATALOG[1]).unwrap()
        );
        assert_eq!(
            CatalogLicense {
                spdx: None,
                name: "Custom terms",
                url: "https://example.com/LICENSE",
            }
            .label(),
            "Custom terms"
        );
    }

    #[test]
    fn cascade_has_a_distinct_text_and_tool_profile() {
        let entry = catalog_entry(CASCADE_ID).unwrap();
        assert_eq!(entry.variant, ModelVariant::Standard);
        assert_eq!(entry.family, CASCADE_FAMILY);
        assert_eq!(entry.linux_candidate.gguf_architecture, "nemotron_h_moe");
        let profile = entry.mac_profile;
        assert_eq!(profile.model_alias, "local-nemotron-cascade-3");
        let caps = profile.capabilities;
        assert!(caps.supports_text && caps.supports_tools && caps.supports_streaming_usage);
        assert!(!caps.supports_images);
        assert_eq!(
            caps.reasoning_levels,
            [ReasoningLevel::Off, ReasoningLevel::High]
        );
        assert_eq!(DEFAULT_MODEL_ID, "qwen4-abliterated");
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
        for entry in MODEL_CATALOG {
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
            if matches!(entry.family, QWEN4_FAMILY | CASCADE_FAMILY) {
                assert_eq!(candidate.candidate_quantizations, ["Q3_K_M", "Q4_K_M"]);
            } else {
                assert_eq!(candidate.backend_source_revision, LLAMA_CPP_B13805_REVISION);
                assert_eq!(candidate.candidate_quantizations.len(), 1);
            }
            assert_eq!(candidate.backend_source_revision.len(), 40);
            assert_eq!(candidate.model_artifact.revision.len(), 40);
            let expected = match entry.family {
                CASCADE_FAMILY => "nemotron_h_moe",
                QWEN4_FAMILY => "qwen4exp",
                MUSE_FAMILY => "muse-glimmer",
                NANO_FAMILY => "nemochonk",
                _ => unreachable!(),
            };
            assert_eq!(candidate.gguf_architecture, expected);
        }
    }

    #[test]
    fn ladders_offer_only_pinned_tiers_and_list_every_candidate() {
        for entry in MODEL_CATALOG {
            let ladder = linux_ladder(entry);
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
            if matches!(entry.family, MUSE_FAMILY | NANO_FAMILY) {
                assert_eq!(downloadable, entry.linux_candidate.candidate_quantizations);
                assert_eq!(linux_setup_tier(entry), &ladder[0]);
                assert_eq!(
                    linux_download_manifest(entry).unwrap().total_bytes(),
                    ladder[0].total_bytes()
                );
            } else {
                assert_eq!(downloadable, ["Q4_K_M", "Q3_K_M"]);
                assert_eq!(linux_setup_tier(entry).id, LINUX_WEIGHTS_QUANTIZATION);
                let q4 = find_tier(ladder, "Q4_K_M").unwrap();
                assert_eq!(q4.format, QuantFormat::GgufType("Q4_K_M"));
                assert!(q4.quality_rank > linux_setup_tier(entry).quality_rank);
                assert_eq!(q4.pins, Some(entry.linux_candidate.model_artifact));
                assert!(q4.file(TierFileRole::Weights).unwrap().sha256.is_some());
                assert!(linux_tier_manifest(entry, q4).is_ok());
            }
            for tier in ladder {
                assert_eq!(tier.format.engine(), QuantEngine::LlamaCpp);
                assert!(tier.linux_files().is_some());
            }

            let mac = mac_ladder(entry);
            assert_eq!(mac.len(), 1, "one pinned MLX snapshot per model");
            assert!(mac[0].downloadable());
            assert_eq!(mac[0].pins, Some(entry.mac_artifact));
            assert_eq!(mac[0].format.engine(), QuantEngine::Mlx);
            assert!(mac[0].linux_files().is_none());
        }
    }
}
