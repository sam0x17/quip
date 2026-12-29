//! Managed vision and tool models with native templates on both engines.
use super::*;

pub const MUSE_FAMILY: &str = "muse-glimmer-1.5";
pub const NANO_FAMILY: &str = "mistral-5-nano";
pub const MUSE_GGUF_ARCHITECTURE: &str = "muse-glimmer";
pub const NANO_GGUF_ARCHITECTURE: &str = "nemochonk";

const MUSE_LICENSE: CatalogLicense = CatalogLicense {
    spdx: Some("Apache-2.0"),
    name: "Apache License 2.0",
    url: "https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B-GGUF/blob/916bf4e6737f6e99751310a7d4c569f21da516aa/LICENSE",
};
const NANO_LICENSE: CatalogLicense = CatalogLicense {
    spdx: None,
    name: "Mistral 5 Ecosystem Open-Weight License",
    url: "https://huggingface.co/ggml-org/NemoChonk-Nano-95B-A7B-Preview-GGUF/blob/f3fb9c7ea5b4f026692ac12c81666e7692a6ed2b/LICENSE.md",
};

const fn profile(alias: &'static str, resident_gib: u32, mtp_enabled: bool) -> MacProfile {
    MacProfile {
        model_alias: alias,
        context_tokens: 1_048_576,
        max_output_tokens: 32_768,
        compaction_reserve_tokens: 65_536,
        recent_tail_tokens: 16_384,
        estimated_resident_memory_gib: resident_gib,
        default_reasoning: ReasoningLevel::High,
        inference_slots: 1,
        mtp_enabled,
        capabilities: ModelCapabilities {
            supports_text: true,
            supports_images: true,
            supports_tools: true,
            reasoning_levels: &[
                ReasoningLevel::Low,
                ReasoningLevel::High,
                ReasoningLevel::Xhigh,
            ],
            supports_streaming_usage: true,
            supports_developer_role: false,
            supports_store: false,
        },
    }
}

const fn linux(
    repository: &'static str,
    revision: &'static str,
    gguf_architecture: &'static str,
    candidate_quantizations: &'static [&'static str],
) -> LinuxCandidate {
    LinuxCandidate {
        backend: "llama.cpp",
        backend_source_revision: LLAMA_CPP_B13805_REVISION,
        model_artifact: PinnedArtifact {
            repository,
            revision,
            directory: None,
        },
        gguf_architecture,
        candidate_quantizations,
        selected_quantization: None,
        runtime_qualified: false,
        measured_context_tokens: None,
        measured_max_output_tokens: None,
        source_tensor_equivalence_established: false,
    }
}

pub(super) const MUSE_STANDARD: CatalogEntry = CatalogEntry {
    id: "muse-glimmer-1-5-standard",
    name: "Meta Muse Glimmer 1.5 30B Standard",
    variant: ModelVariant::Standard,
    source_family: "meta-models/Muse-Glimmer-1.5-30B",
    family: MUSE_FAMILY,
    license: MUSE_LICENSE,
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "seudonym/Muse-Glimmer-1.5-30B-QAD-INT4-MLX-4bit",
        revision: "65a1fcd3f48de9599e39d65b0fd87e389512b926",
        directory: Some("Muse-Glimmer-1.5-30B-QAD-INT4-MLX-4bit"),
    },
    mac_profile: profile("local-muse-glimmer-1-5-standard", 17, false),
    linux_candidate: linux(
        "meta-models/Muse-Glimmer-1.5-30B-GGUF",
        "916bf4e6737f6e99751310a7d4c569f21da516aa",
        MUSE_GGUF_ARCHITECTURE,
        &["INT4-Q4_K"],
    ),
};

const MUSE_STANDARD_MAC: [QuantTier; 1] = [mac_download::mlx_tier(
    &MUSE_STANDARD,
    "QAD-INT4",
    4,
    &[mac_download::snapshot(
        "Muse-Glimmer-1.5-30B-QAD-INT4-MLX-4bit",
        17_404_819_760,
    )],
)];

pub(super) const MUSE_ABLITERATED: CatalogEntry = CatalogEntry {
    id: "muse-glimmer-1-5-abliterated",
    name: "Meta Muse Glimmer 1.5 30B OpenUncensored",
    variant: ModelVariant::Abliterated,
    source_family: "OpenUncensored/Muse-Glimmer-1.5-30B-Uncensored",
    family: MUSE_FAMILY,
    license: MUSE_LICENSE,
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "mlx-community/Muse-Glimmer-1.5-30B-Uncensored-MLX-4bit",
        revision: "b9b46f683a2a5831612adc0a0f6312454e68ad12",
        directory: Some("Muse-Glimmer-1.5-30B-Uncensored-MLX-4bit"),
    },
    mac_profile: profile("local-muse-glimmer-1-5-abliterated", 19, false),
    linux_candidate: linux(
        "mradermacher/Muse-Glimmer-1.5-30B-Uncensored-GGUF",
        "19856ef12ebac919b10161a8d3f6bbf9784f6584",
        MUSE_GGUF_ARCHITECTURE,
        &["Q4_K_M"],
    ),
};

const MUSE_ABLITERATED_MAC: [QuantTier; 1] = [mac_download::mlx_tier(
    &MUSE_ABLITERATED,
    "MLX-4bit",
    4,
    &[mac_download::snapshot(
        "Muse-Glimmer-1.5-30B-Uncensored-MLX-4bit",
        19_542_750_403,
    )],
)];

pub(super) const MUSE_QAD: CatalogEntry = CatalogEntry {
    id: "muse-glimmer-1-5-qad-abliterated",
    name: "Meta Muse Glimmer 1.5 30B Abliterated QAD",
    variant: ModelVariant::Abliterated,
    source_family: "mrfakename/Muse-Glimmer-1.5-30B-abliterated",
    family: MUSE_FAMILY,
    license: MUSE_LICENSE,
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "lukejstern/Muse-Glimmer-1.5-30B-abliterated-QAD-INT4-MLX-4bit",
        revision: "31eca710f17029b3c762efdb56bec85e29176b58",
        directory: Some("Muse-Glimmer-1.5-30B-abliterated-QAD-INT4-MLX-4bit"),
    },
    mac_profile: profile("local-muse-glimmer-1-5-qad-abliterated", 17, false),
    linux_candidate: linux(
        "mrfakename/Muse-Glimmer-1.5-30B-abliterated-GGUF",
        "765cb7ae2727d12af19b7b1ab97ff3bab1cf8e64",
        MUSE_GGUF_ARCHITECTURE,
        &["INT4-Q4_K"],
    ),
};

const MUSE_QAD_MAC: [QuantTier; 1] = [mac_download::mlx_tier(
    &MUSE_QAD,
    "QAD-INT4",
    4,
    &[mac_download::snapshot(
        "Muse-Glimmer-1.5-30B-abliterated-QAD-INT4-MLX-4bit",
        17_404_819_688,
    )],
)];

pub(super) const NANO_STANDARD: CatalogEntry = CatalogEntry {
    id: "mistral-5-nano-standard",
    name: "Mistral 5 Nano Preview 95B A7B Standard",
    variant: ModelVariant::Standard,
    source_family: "mistralai/NemoChonk-Nano-95B-A7B-Preview",
    family: NANO_FAMILY,
    license: NANO_LICENSE,
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "mlx-community/NemoChonk-Nano-95B-A7B-Preview-oQ4e-mtp",
        revision: "61c1d01de54b593656b7120aadff1bf0b321c20f",
        directory: Some("NemoChonk-Nano-95B-A7B-Preview-oQ4e-mtp"),
    },
    mac_profile: profile("local-mistral-5-nano-standard", 55, true),
    linux_candidate: linux(
        "ggml-org/NemoChonk-Nano-95B-A7B-Preview-GGUF",
        "f3fb9c7ea5b4f026692ac12c81666e7692a6ed2b",
        NANO_GGUF_ARCHITECTURE,
        &["Q2_K"],
    ),
};

const NANO_STANDARD_MAC: [QuantTier; 1] = [mac_download::mlx_tier(
    &NANO_STANDARD,
    "oQ4e",
    4,
    &[mac_download::snapshot(
        "NemoChonk-Nano-95B-A7B-Preview-oQ4e-mtp",
        58_472_944_055,
    )],
)];

pub(super) const NANO_ABLITERATED: CatalogEntry = CatalogEntry {
    id: "mistral-5-nano-abliterated",
    name: "Mistral 5 Nano Preview 95B A7B OpenUncensored",
    variant: ModelVariant::Abliterated,
    source_family: "OpenUncensored/NemoChonk-Nano-95B-A7B-Uncensored",
    family: NANO_FAMILY,
    license: NANO_LICENSE,
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "dsif2012/NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp",
        revision: "3c5ad4cee3b3e05662e2f8ad41277eadd18c7878",
        directory: Some("NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp"),
    },
    mac_profile: profile("local-mistral-5-nano-abliterated", 55, true),
    linux_candidate: linux(
        "mudler/NemoChonk-Nano-95B-A7B-Uncensored-APEX-GGUF",
        "8df211141d81b6886686d2266c91a1a36929cb85",
        NANO_GGUF_ARCHITECTURE,
        &["APEX-I-Mini"],
    ),
};

const NANO_ABLITERATED_MAC: [QuantTier; 1] = [mac_download::mlx_tier(
    &NANO_ABLITERATED,
    "oQ4e",
    4,
    &[mac_download::snapshot(
        "NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp",
        58_472_944_679,
    )],
)];

pub(super) const NANO_HERETIC: CatalogEntry = CatalogEntry {
    id: "mistral-5-nano-heretic",
    name: "Mistral 5 Nano Preview 95B A7B Heretic",
    variant: ModelVariant::Abliterated,
    source_family: "synthetic0x/NemoChonk-Nano-95B-A7B-Heretic",
    family: NANO_FAMILY,
    license: NANO_LICENSE,
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "underlotus/NemoChonk-Nano-95B-A7B-Heretic-oQ4e-mtp",
        revision: "df6c3be8edb8ccd3fb2a2e26671e8843da68f284",
        directory: Some("NemoChonk-Nano-95B-A7B-Heretic-oQ4e-mtp"),
    },
    mac_profile: profile("local-mistral-5-nano-heretic", 55, true),
    linux_candidate: linux(
        "synthetic0x/NemoChonk-Nano-95B-A7B-Heretic-GGUF",
        "94088afb2daffec819dabacb361a96c1e4bbcb08",
        NANO_GGUF_ARCHITECTURE,
        &["IQ3_XXS"],
    ),
};

const NANO_HERETIC_MAC: [QuantTier; 1] = [mac_download::mlx_tier(
    &NANO_HERETIC,
    "oQ4e",
    4,
    &[mac_download::snapshot(
        "NemoChonk-Nano-95B-A7B-Heretic-oQ4e-mtp",
        58_472_944_055,
    )],
)];

pub(super) const NANO_KITANI: CatalogEntry = CatalogEntry {
    id: "mistral-5-nano-kitani",
    name: "Mistral 5 Nano Preview 95B A7B Kitani Abliterated",
    variant: ModelVariant::Abliterated,
    source_family: "kitaniai/NemoChonk-Nano-95B-A7B-Abliterated",
    family: NANO_FAMILY,
    license: NANO_LICENSE,
    mac_remote_code: &[],
    mac_artifact: PinnedArtifact {
        repository: "KeyAI-LLM/NemoChonk-Nano-95B-A7B-Abliterated-oQ4e-mtp",
        revision: "e60b91d986848e19589ea0a0f2052a61561f3f58",
        directory: Some("NemoChonk-Nano-95B-A7B-Abliterated-oQ4e-mtp"),
    },
    mac_profile: profile("local-mistral-5-nano-kitani", 55, true),
    linux_candidate: linux(
        "mudler/NemoChonk-Nano-95B-A7B-Abliterated-APEX-GGUF",
        "27cae298311826a1a94afba9c6c13901632dfcdf",
        NANO_GGUF_ARCHITECTURE,
        &["APEX-I-Mini"],
    ),
};

const NANO_KITANI_MAC: [QuantTier; 1] = [mac_download::mlx_tier(
    &NANO_KITANI,
    "oQ4e",
    4,
    &[mac_download::snapshot(
        "NemoChonk-Nano-95B-A7B-Abliterated-oQ4e-mtp",
        58_472_944_055,
    )],
)];

pub(super) fn ladder(id: &str) -> Option<&'static [QuantTier]> {
    match id {
        "muse-glimmer-1-5-standard" => Some(&MUSE_STANDARD_MAC),
        "muse-glimmer-1-5-abliterated" => Some(&MUSE_ABLITERATED_MAC),
        "muse-glimmer-1-5-qad-abliterated" => Some(&MUSE_QAD_MAC),
        "mistral-5-nano-standard" => Some(&NANO_STANDARD_MAC),
        "mistral-5-nano-abliterated" => Some(&NANO_ABLITERATED_MAC),
        "mistral-5-nano-heretic" => Some(&NANO_HERETIC_MAC),
        "mistral-5-nano-kitani" => Some(&NANO_KITANI_MAC),
        _ => None,
    }
}
