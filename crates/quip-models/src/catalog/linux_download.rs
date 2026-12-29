mod generation;

use super::{
    ABLITERATED_GGUF, CASCADE_GGUF, CASCADE_ID, CatalogEntry, ModelVariant, PinnedArtifact,
    STANDARD_GGUF, catalog_entry,
    quant::{LayerLayout, QuantFormat, QuantTier, TierFile, TierFileRole, find_tier},
};
use crate::download::{Artifact, ArtifactManifest, DownloadError};

/// The default Linux setup and download tier, independent of quality order.
pub const LINUX_WEIGHTS_QUANTIZATION: &str = "Q3_K_M";
pub const LINUX_PROJECTOR_QUANTIZATION: &str = "F16";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxModelFiles {
    pub weights: &'static str,
    /// Only models with vision ship a projector.
    pub projector: Option<&'static str>,
    pub weights_bytes: LinuxFileBytes,
    /// Zero for a text-only model.
    pub projector_bytes: LinuxFileBytes,
}

impl LinuxModelFiles {
    /// Both verification and retirement bind receipts to this exact tier.
    pub fn projector_quantization(self) -> &'static str {
        match self.projector {
            None => "none",
            Some("mmproj-Muse-Glimmer-1.5-30B-INT4.gguf") => "INT4",
            Some("mmproj-NemoChonk-Nano-95B-A7B-Preview-Q8_0.gguf") => "Q8_0",
            Some(
                "mmproj-NemoChonk-Nano-95B-A7B-Preview-BF16.gguf"
                | "mmproj-NemoChonk-Nano-95B-A7B-Heretic-BF16.gguf"
                | "mmproj.gguf",
            ) => "BF16",
            Some(_) => LINUX_PROJECTOR_QUANTIZATION,
        }
    }
}

/// Byte counts of one pinned GGUF file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxFileBytes {
    /// Exact file length, as pinned for download verification.
    pub size: u64,
    /// Tensor bytes llama.cpp places on the GPU with full offload. Metadata,
    /// token embeddings and any host-side PLE table stay in host memory.
    pub gpu_resident: u64,
    /// The part of `gpu_resident` that belongs to the multi-token prediction
    /// block, zero for a file without one. Whether the backend allocates it
    /// depends on its revision and speculative decoding settings.
    pub mtp: u64,
    /// How the GPU-resident bytes divide among the blocks and the output
    /// layer, for weights whose tier records it.
    pub layer_layout: Option<&'static LayerLayout>,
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

    fn of(file: &TierFile) -> Option<Self> {
        Some(Self {
            size: file.size,
            gpu_resident: file.gpu_resident_bytes?,
            mtp: file.mtp_bytes,
            layer_layout: file.layer_layout,
        })
    }
}

impl QuantTier {
    /// The GGUF weights and any projector of a llama.cpp tier, with their
    /// sizes and GPU-resident bytes. A vision tier still needs both files.
    pub fn linux_files(&self) -> Option<LinuxModelFiles> {
        let weights = self.file(TierFileRole::Weights)?;
        let projector = self.file(TierFileRole::Projector);
        let projector_bytes = match projector {
            Some(file) => LinuxFileBytes::of(file)?,
            None if self.pins == Some(CASCADE_GGUF) => LinuxFileBytes {
                size: 0,
                gpu_resident: 0,
                mtp: 0,
                layer_layout: None,
            },
            None => return None,
        };
        Some(LinuxModelFiles {
            weights: weights.path,
            projector: projector.map(|file| file.path),
            weights_bytes: LinuxFileBytes::of(weights)?,
            projector_bytes,
        })
    }
}

const fn gguf(
    role: TierFileRole,
    path: &'static str,
    size: u64,
    gpu_resident_bytes: u64,
    mtp_bytes: u64,
    layer_layout: Option<&'static LayerLayout>,
    sha256: Option<&'static str>,
) -> TierFile {
    TierFile {
        role,
        path,
        size,
        gpu_resident_bytes: Some(gpu_resident_bytes),
        mtp_bytes,
        layer_layout,
        sha256,
    }
}

// GPU-resident bytes come from a header-only GGUF tensor accounting: every
// tensor except `per_layer_token_embd` (the PLE table) and `token_embd` is
// placed on the GPU. Q3_K_M: 16,826.8 MiB, measured on the verified files on
// the RTX 4090 qualification host (2026-12-09), of which the 30 tensors of
// the multi-token prediction block `blk.40` take 464.2 MiB. Q4_K_M: 21,626.0
// MiB with the same 464.2 MiB block, from the file header read from Hugging
// Face (2026-12-10); its PLE table is Q5_0. The F16 projector's tensors all
// go to the GPU: 857.6 MiB. Both variants have the same tensor tables: names,
// shapes, types and offsets match per tier. The header summaries behind
// these values are golden test data of `quip_runtime::capacity::gguf`.
const Q3_K_M_GPU_RESIDENT_BYTES: u64 = 17_644_137_984;
const Q3_K_M_MTP_BYTES: u64 = 486_792_192;
const Q4_K_M_GPU_RESIDENT_BYTES: u64 = 22_676_516_352;
const Q4_K_M_MTP_BYTES: u64 = 486_792_192;
const F16_PROJECTOR_GPU_RESIDENT_BYTES: u64 = 899_263_424;

// Each tier's GPU-resident bytes by block, from the same header summaries:
// blocks `blk.0` to `blk.39`, then the prediction block `blk.40`, which the
// pinned build leaves unallocated. Both tiers hold KV cache in every fourth
// block, from `blk.3` to `blk.39`, and recurrent state in the others, and
// their output layer (`output.weight` and the hyper-connection head) takes
// 523.3 MiB. A layer split across several GPUs plans each GPU's share from
// these.
const QWEN4_ATTENTION_BLOCKS: [u32; 10] = [3, 7, 11, 15, 19, 23, 27, 31, 35, 39];
const QWEN4_OUTPUT_BYTES: u64 = 548_765_696;
const Q3_K_M_LAYER_LAYOUT: LayerLayout = LayerLayout {
    block_bytes: &[
        501_691_136,
        490_582_784,
        468_136_704,
        496_974_848,
        432_485_120,
        432_485_120,
        432_485_120,
        496_974_848,
        432_485_120,
        432_485_120,
        390_738_688,
        388_054_016,
        390_738_688,
        390_738_688,
        390_738_688,
        388_054_016,
        390_738_688,
        390_738_688,
        390_738_688,
        388_054_016,
        390_738_688,
        390_738_688,
        390_738_688,
        388_054_016,
        390_738_688,
        390_738_688,
        390_738_688,
        388_054_016,
        390_738_688,
        390_738_688,
        390_738_688,
        427_768_832,
        390_738_688,
        390_738_688,
        390_738_688,
        427_768_832,
        390_738_688,
        390_738_688,
        390_738_688,
        599_735_296,
        Q3_K_M_MTP_BYTES,
    ],
    allocated_blocks: 40,
    attention_blocks: &QWEN4_ATTENTION_BLOCKS,
    output_bytes: QWEN4_OUTPUT_BYTES,
};
const Q4_K_M_LAYER_LAYOUT: LayerLayout = LayerLayout {
    block_bytes: &[
        642_200_320,
        664_646_400,
        642_200_320,
        637_484_032,
        572_994_304,
        572_994_304,
        572_994_304,
        637_484_032,
        572_994_304,
        572_994_304,
        503_788_288,
        499_072_000,
        503_788_288,
        503_788_288,
        503_788_288,
        499_072_000,
        503_788_288,
        503_788_288,
        503_788_288,
        499_072_000,
        503_788_288,
        503_788_288,
        503_788_288,
        499_072_000,
        503_788_288,
        503_788_288,
        503_788_288,
        499_072_000,
        503_788_288,
        503_788_288,
        503_788_288,
        568_278_016,
        503_788_288,
        503_788_288,
        503_788_288,
        568_278_016,
        503_788_288,
        503_788_288,
        503_788_288,
        836_713_472,
        Q4_K_M_MTP_BYTES,
    ],
    allocated_blocks: 40,
    attention_blocks: &QWEN4_ATTENTION_BLOCKS,
    output_bytes: QWEN4_OUTPUT_BYTES,
};

// Sizes and SHA-256 digests come from the immutable Hugging Face trees listed
// in fixtures/backends/linux-candidates.json. Each weights file uses its own pin.
const ABLITERATED_Q3_K_M: TierFile = gguf(
    TierFileRole::Weights,
    "OpenUncensored_Qwen4-35B-A3B-Uncensored-Q3_K_M.gguf",
    29_715_747_712,
    Q3_K_M_GPU_RESIDENT_BYTES,
    Q3_K_M_MTP_BYTES,
    Some(&Q3_K_M_LAYER_LAYOUT),
    Some("f9f6ec43cb0ba206313d391cb37621b3a19d1c5b212db925f61c44bb95385d13"),
);
const ABLITERATED_Q4_K_M: TierFile = gguf(
    TierFileRole::Weights,
    "OpenUncensored_Qwen4-35B-A3B-Uncensored-Q4_K_M.gguf",
    37_308_183_424,
    Q4_K_M_GPU_RESIDENT_BYTES,
    Q4_K_M_MTP_BYTES,
    Some(&Q4_K_M_LAYER_LAYOUT),
    Some("c848774f675be4e90a964f8734d670389c8bee0acc63ff0620a5265be4551d20"),
);
const ABLITERATED_PROJECTOR: TierFile = gguf(
    TierFileRole::Projector,
    "mmproj-OpenUncensored_Qwen4-35B-A3B-Uncensored-f16.gguf",
    899_283_680,
    F16_PROJECTOR_GPU_RESIDENT_BYTES,
    0,
    None,
    Some("7535e90d61ebe72f0e81594ca37bb68f18ff0ddd45cfe7cb295bb7126f2f1186"),
);
const STANDARD_Q3_K_M: TierFile = gguf(
    TierFileRole::Weights,
    "Qwen4-35B-A3B-Q3_K_M.gguf",
    29_715_747_104,
    Q3_K_M_GPU_RESIDENT_BYTES,
    Q3_K_M_MTP_BYTES,
    Some(&Q3_K_M_LAYER_LAYOUT),
    Some("e36621e05ecf7f35b40ed0b774fed9a0875f7862956842c3b3cb22fe2899b713"),
);
const STANDARD_Q4_K_M: TierFile = gguf(
    TierFileRole::Weights,
    "Qwen4-35B-A3B-Q4_K_M.gguf",
    37_308_182_816,
    Q4_K_M_GPU_RESIDENT_BYTES,
    Q4_K_M_MTP_BYTES,
    Some(&Q4_K_M_LAYER_LAYOUT),
    Some("e460b427a02773d2efb8f7c267460763333991ef46fb7e6db632894f7a2da3e7"),
);
const STANDARD_PROJECTOR: TierFile = gguf(
    TierFileRole::Projector,
    "mmproj-Qwen4-35B-A3B-f16.gguf",
    899_283_168,
    F16_PROJECTOR_GPU_RESIDENT_BYTES,
    0,
    None,
    Some("96366d806953a079b225b2357bda77c5bed90712d0147e2815f6747667c7bbad"),
);

// Cascade has 52 blocks and a separate output layer. Its pinned GGUF
// headers contain 401 tensors. The token embedding stays on the host,
// and there is no prediction block or vision projector.
const CASCADE_Q3_K_M_LAYOUT: LayerLayout = LayerLayout {
    block_bytes: &[
        20_461_312,
        852_623_360,
        20_461_312,
        812_088_320,
        20_461_312,
        13_300_224,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        13_300_224,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        13_257_216,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        13_257_216,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        13_257_216,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        13_257_216,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
        20_461_312,
        812_088_320,
    ],
    allocated_blocks: 52,
    attention_blocks: &[5, 12, 19, 26, 33, 42],
    output_bytes: 374_352_384,
};
const CASCADE_Q3_K_M: TierFile = gguf(
    TierFileRole::Weights,
    "Nemotron-Labs-Cascade-3-30B-A3B.Q3_K_M.gguf",
    19_849_243_104,
    19_643_158_272,
    0,
    Some(&CASCADE_Q3_K_M_LAYOUT),
    Some("140052f1c7afc54004e979fab1458277f2f5e8a81e5a69c25b40ae9ad0e83cd5"),
);
const CASCADE_Q4_K_M_LAYOUT: LayerLayout = LayerLayout {
    block_bytes: &[
        25_385_728,
        1_136_368_640,
        25_385_728,
        1_136_368_640,
        25_385_728,
        14_719_488,
        893_158_400,
        25_385_728,
        1_136_368_640,
        25_385_728,
        893_158_400,
        25_385_728,
        14_719_488,
        893_158_400,
        25_385_728,
        893_158_400,
        25_385_728,
        1_136_368_640,
        25_385_728,
        14_977_536,
        1_136_368_640,
        25_385_728,
        893_158_400,
        25_385_728,
        893_158_400,
        25_385_728,
        14_719_488,
        893_158_400,
        25_385_728,
        1_136_368_640,
        25_385_728,
        893_158_400,
        25_385_728,
        14_719_488,
        893_158_400,
        25_385_728,
        893_158_400,
        25_385_728,
        1_136_368_640,
        25_385_728,
        893_158_400,
        25_385_728,
        14_977_536,
        893_158_400,
        25_385_728,
        1_136_368_640,
        25_385_728,
        1_136_368_640,
        25_385_728,
        1_136_368_640,
        25_385_728,
        1_136_368_640,
    ],
    allocated_blocks: 52,
    attention_blocks: &[5, 12, 19, 26, 33, 42],
    output_bytes: 374_352_384,
};
const CASCADE_Q4_K_M: TierFile = gguf(
    TierFileRole::Weights,
    "Nemotron-Labs-Cascade-3-30B-A3B.Q4_K_M.gguf",
    24_515_138_016,
    24_265_012_992,
    0,
    Some(&CASCADE_Q4_K_M_LAYOUT),
    Some("422bc7c5936014f965ecab18d0f39d0bfc3ff8a15ee110251a4250ac03fb408f"),
);

/// Each tier belongs to the same revision of the variant's repository.
const fn ladder(
    q4: &'static [TierFile],
    q3: &'static [TierFile],
    pins: PinnedArtifact,
) -> [QuantTier; 2] {
    [
        QuantTier {
            id: "Q4_K_M",
            format: QuantFormat::GgufType("Q4_K_M"),
            quality_rank: 2,
            files: q4,
            pins: Some(pins),
        },
        QuantTier {
            id: LINUX_WEIGHTS_QUANTIZATION,
            format: QuantFormat::GgufType(LINUX_WEIGHTS_QUANTIZATION),
            quality_rank: 1,
            files: q3,
            pins: Some(pins),
        },
    ]
}

const ABLITERATED_LADDER: [QuantTier; 2] = ladder(
    &[ABLITERATED_Q4_K_M, ABLITERATED_PROJECTOR],
    &[ABLITERATED_Q3_K_M, ABLITERATED_PROJECTOR],
    ABLITERATED_GGUF,
);
const STANDARD_LADDER: [QuantTier; 2] = ladder(
    &[STANDARD_Q4_K_M, STANDARD_PROJECTOR],
    &[STANDARD_Q3_K_M, STANDARD_PROJECTOR],
    STANDARD_GGUF,
);
const CASCADE_LADDER: [QuantTier; 2] = ladder(&[CASCADE_Q4_K_M], &[CASCADE_Q3_K_M], CASCADE_GGUF);

/// The llama.cpp quantization ladder of `entry`, best quality first.
pub fn linux_ladder(entry: &CatalogEntry) -> &'static [QuantTier] {
    if let Some(ladder) = generation::ladder(entry.id) {
        return ladder;
    }
    if entry.id == CASCADE_ID {
        return &CASCADE_LADDER;
    }
    match entry.variant {
        ModelVariant::Abliterated => &ABLITERATED_LADDER,
        ModelVariant::Standard => &STANDARD_LADDER,
    }
}

/// The tier setup installs for `entry`.
pub fn linux_setup_tier(entry: &CatalogEntry) -> &'static QuantTier {
    match linux_ladder(entry) {
        [only] => only,
        ladder => find_tier(ladder, LINUX_WEIGHTS_QUANTIZATION)
            .expect("multi-tier Linux ladders include the default tier"),
    }
}

/// Return the GGUF weights and optional projector paths relative to the model
/// directory, with their pinned sizes, GPU-resident and MTP bytes.
pub fn linux_model_files(entry: &CatalogEntry) -> LinuxModelFiles {
    linux_setup_tier(entry)
        .linux_files()
        .expect("the setup tier has the required GGUF files")
}

/// Build the default download manifest, including the pinned projector for vision.
pub fn linux_download_manifest(entry: &CatalogEntry) -> Result<ArtifactManifest, DownloadError> {
    linux_tier_manifest(entry, linux_setup_tier(entry))
}

/// Build the download manifest of one tier of `entry`'s ladder. A tier
/// without download pins, or one from another ladder, is refused.
pub fn linux_tier_manifest(
    entry: &CatalogEntry,
    tier: &QuantTier,
) -> Result<ArtifactManifest, DownloadError> {
    let pin = entry.linux_candidate.model_artifact;
    if !catalog_entry(entry.id).is_some_and(|known| {
        known.variant == entry.variant && known.linux_candidate.model_artifact == pin
    }) {
        return Err(DownloadError::InvalidManifest(
            "Linux snapshot does not match the catalog pin",
        ));
    }
    if !linux_ladder(entry).contains(tier) {
        return Err(DownloadError::InvalidManifest(
            "the quantization tier is not in this model's ladder",
        ));
    }
    if !tier.downloadable() || tier.pins != Some(pin) {
        return Err(DownloadError::InvalidManifest(
            "the quantization tier has no download pins in this release",
        ));
    }
    let artifacts = tier
        .files
        .iter()
        .map(|file| {
            let sha256 = file.sha256.ok_or(DownloadError::InvalidManifest(
                "the quantization tier has no download pins in this release",
            ))?;
            Artifact::new(file.path, &resolver_url(pin, file.path), file.size, sha256)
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
    use crate::catalog::{MODEL_CATALOG, QWEN4_FAMILY};
    use serde::Deserialize;
    use std::{fs, io, path::Path};

    #[test]
    fn linux_manifests_include_both_files_for_each_qwen_variant() {
        for (entry, bytes) in MODEL_CATALOG.iter().zip([30_615_031_392, 30_615_030_272]) {
            let manifest = linux_download_manifest(entry).unwrap();
            let files = linux_model_files(entry);
            assert_eq!(manifest.total_bytes(), bytes);
            assert_eq!(manifest.artifacts().len(), 2);
            for path in [files.weights, files.projector.unwrap()] {
                assert!(manifest.artifacts().iter().any(|file| file.path() == path));
            }
        }
    }

    #[test]
    fn cascade_tiers_pin_only_weights_while_vision_still_requires_a_projector() {
        let entry = catalog_entry(CASCADE_ID).unwrap();
        assert_eq!(
            linux_download_manifest(entry).unwrap().total_bytes(),
            19_849_243_104
        );
        for tier in linux_ladder(entry) {
            let files = tier.linux_files().unwrap();
            assert_eq!(files.projector, None);
            assert_eq!(files.projector_bytes.size, 0);
            assert_eq!(files.projector_bytes.gpu_resident, 0);
            assert_eq!(files.weights_bytes.mtp, 0);
            let manifest = linux_tier_manifest(entry, tier).unwrap();
            assert_eq!(manifest.artifacts().len(), 1);
            assert_eq!(manifest.artifacts()[0].path(), files.weights);
            assert_eq!(manifest.total_bytes(), files.weights_bytes.size);
        }
        let mut vision = *linux_setup_tier(&MODEL_CATALOG[1]);
        vision.files = &[STANDARD_Q3_K_M];
        assert!(vision.linux_files().is_none());
        assert!(linux_tier_manifest(&MODEL_CATALOG[1], &vision).is_err());
    }

    #[test]
    fn pinned_files_record_the_bytes_full_offload_puts_on_the_gpu() {
        const MIB: f64 = 1024.0 * 1024.0;
        for entry in MODEL_CATALOG.iter().filter(|e| e.family == QWEN4_FAMILY) {
            let files = linux_model_files(entry);
            let manifest = linux_download_manifest(entry).unwrap();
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
                (files.projector.unwrap(), files.projector_bytes),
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
    fn layer_layouts_account_for_every_gpu_resident_byte() {
        for entry in MODEL_CATALOG {
            for tier in linux_ladder(entry) {
                let files = tier.linux_files().unwrap();
                let bytes = files.weights_bytes;
                let layout = bytes.layer_layout.unwrap();
                assert!(files.projector_bytes.layer_layout.is_none());
                assert_eq!(
                    layout.block_bytes.iter().sum::<u64>() + layout.output_bytes,
                    bytes.gpu_resident,
                    "{}",
                    tier.id
                );
                assert_eq!(
                    layout.block_bytes[layout.allocated_blocks as usize..]
                        .iter()
                        .sum::<u64>(),
                    bytes.mtp
                );
                assert_eq!(layout.allocated_bytes(), bytes.gpu_resident_without_mtp());
                if entry.id == CASCADE_ID {
                    assert_eq!(layout.block_bytes.len(), 52);
                    assert_eq!(layout.allocated_blocks, 52);
                    assert_eq!(layout.slots(), 53);
                    assert_eq!(layout.slot_bytes(52), 374_352_384);
                    assert_eq!(layout.attention_blocks, [5, 12, 19, 26, 33, 42]);
                    continue;
                }
                if matches!(
                    entry.family,
                    crate::catalog::MUSE_FAMILY | crate::catalog::NANO_FAMILY
                ) {
                    let blocks = if entry.family == crate::catalog::MUSE_FAMILY {
                        52
                    } else {
                        40
                    };
                    assert_eq!(layout.allocated_blocks as usize, blocks);
                    assert_eq!(
                        layout.block_bytes.len(),
                        blocks + usize::from(bytes.mtp > 0)
                    );
                    if entry.family == crate::catalog::MUSE_FAMILY {
                        assert!(
                            layout
                                .attention_blocks
                                .iter()
                                .copied()
                                .eq((3..52).step_by(4))
                        );
                    } else {
                        assert_eq!(layout.attention_blocks, [3, 7, 12, 17, 22, 27, 32, 36]);
                    }
                    continue;
                }
                // 40 Qwen blocks and the prediction block, then the output layer.
                assert_eq!(layout.block_bytes.len(), 41);
                assert_eq!(layout.allocated_blocks, 40);
                assert_eq!(layout.slots(), 42);
                assert_eq!(layout.slot_bytes(40), 0, "the prediction block");
                assert_eq!(layout.slot_bytes(41), layout.output_bytes);
                assert_eq!(layout.slot_bytes(42), layout.output_bytes);
                assert_eq!(layout.slot_bytes(0), layout.block_bytes[0]);
                assert_eq!(layout.attention_blocks.len(), 10);
                assert!(
                    layout
                        .attention_blocks
                        .windows(2)
                        .all(|pair| pair[0] < pair[1])
                );
                assert!(layout.attention_blocks.iter().all(|block| *block < 40));
                assert!(layout.holds_kv(3) && layout.holds_kv(39));
                assert!(!layout.holds_kv(2) && !layout.holds_kv(40) && !layout.holds_kv(41));
            }
        }
        let q3 = linux_model_files(&MODEL_CATALOG[0]).weights_bytes;
        assert_eq!(q3.layer_layout.unwrap().allocated_bytes(), 17_157_345_792);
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
            let mut recorded_weights = 0;
            for tier in linux_ladder(entry) {
                let manifest = linux_tier_manifest(entry, tier).unwrap();
                let files = tier.linux_files().unwrap();
                let weights = ("weights", tier.id, files.weights, files.weights_bytes);
                let projector = files.projector.map(|path| {
                    (
                        "vision_projector",
                        files.projector_quantization(),
                        path,
                        files.projector_bytes,
                    )
                });
                assert_eq!(
                    projector.is_some(),
                    entry.mac_profile.capabilities.supports_images
                );
                for (role, quantization, path, bytes) in std::iter::once(weights).chain(projector) {
                    let expected = recorded
                        .artifacts
                        .iter()
                        .find(|file| file.role == role && file.quantization == quantization)
                        .unwrap();
                    assert_eq!(path, expected.file);
                    assert_eq!(resolver_url(pin, path), expected.download_url);
                    assert_eq!(expected.gpu_resident_bytes, Some(bytes.gpu_resident));
                    assert_eq!(expected.mtp_bytes.unwrap_or(0), bytes.mtp);
                    assert_eq!(expected.bytes, bytes.size);
                    if tier.downloadable() {
                        let actual = manifest
                            .artifacts()
                            .iter()
                            .find(|file| file.path() == path)
                            .unwrap();
                        assert_eq!(actual.size(), expected.bytes);
                        assert_eq!(actual.sha256(), expected.sha256);
                    }
                }
                recorded_weights += 1;
            }
            // Every recorded weights file is a ladder tier.
            assert_eq!(
                recorded_weights,
                recorded
                    .artifacts
                    .iter()
                    .filter(|file| file.role == "weights")
                    .count()
            );
        }
    }

    #[test]
    fn the_larger_gguf_tier_has_separate_pins_and_does_not_change_setup() {
        const MIB: f64 = 1024.0 * 1024.0;
        let mib = |bytes: u64| (bytes as f64 / MIB * 10.0).round() / 10.0;
        for entry in MODEL_CATALOG
            .iter()
            .filter(|entry| linux_ladder(entry).len() > 1)
        {
            let q4 = find_tier(linux_ladder(entry), "Q4_K_M").unwrap();
            let files = q4.linux_files().unwrap();
            if entry.id == CASCADE_ID {
                assert_eq!(files.weights_bytes.gpu_resident, 24_265_012_992);
                assert_eq!(files.weights_bytes.mtp, 0);
                assert_eq!(files.projector_bytes.gpu_resident, 0);
            } else {
                assert_eq!(mib(files.weights_bytes.gpu_resident), 21_626.0);
                assert_eq!(files.weights_bytes.mtp, 486_792_192);
                assert_eq!(files.projector_bytes.gpu_resident, 899_263_424);
            }
            let q4_files = linux_tier_manifest(entry, q4).unwrap();
            assert_eq!(q4_files.total_bytes(), q4.total_bytes());
            let mut changed = *q4;
            changed.pins = None;
            assert!(linux_tier_manifest(entry, &changed).is_err());
            let setup = linux_setup_tier(entry);
            let paths = |manifest: ArtifactManifest| -> Vec<(String, u64, String)> {
                manifest
                    .artifacts()
                    .iter()
                    .map(|file| {
                        (
                            file.path().to_owned(),
                            file.size(),
                            file.sha256().to_owned(),
                        )
                    })
                    .collect()
            };
            assert_eq!(
                paths(linux_tier_manifest(entry, setup).unwrap()),
                paths(linux_download_manifest(entry).unwrap())
            );
            assert_ne!(
                paths(q4_files),
                paths(linux_download_manifest(entry).unwrap())
            );
            let other = linux_ladder(&MODEL_CATALOG[usize::from(entry.id == MODEL_CATALOG[0].id)]);
            assert!(linux_tier_manifest(entry, &other[0]).is_err());
            assert!(matches!(
                linux_tier_manifest(entry, &other[1]),
                Err(DownloadError::InvalidManifest(
                    "the quantization tier is not in this model's ladder"
                ))
            ));
        }
    }
}
