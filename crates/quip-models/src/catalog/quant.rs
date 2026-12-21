//! Quantization tier ladders: each model's quantized weights, ordered by
//! quality.
//!
//! A tier is a set of static file facts: its format, a quality rank, each
//! file's size and the bytes full offload puts on the GPU, and, for a tier
//! Quip can install, the immutable download pins. The capacity planner walks
//! a ladder from the highest rank down and chooses the best tier that fits
//! the host. Only a tier with pins can be chosen for download; a tier without
//! them is a planning fact the plan reports and nothing downloads.
//!
//! Formats are limited to what the pinned engines already run: a llama.cpp
//! GGUF quantization type, a GGUF file with per-tensor types chosen by a
//! named recipe (such as a sensitivity-guided mixed quantization), and MLX
//! weights at a bit width, optionally mixed per tensor. Adding a tier is
//! catalog data plus pins; the planner's rules do not change.

use super::PinnedArtifact;
use std::{fmt, str::FromStr};

/// How a tier's weights are quantized. `S` is the text type: `&'static str`
/// for catalog data, `String` for a parsed format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuantFormat<S = &'static str> {
    /// One llama.cpp quantization mix, such as `Q4_K_M`.
    GgufType(S),
    /// A GGUF file whose tensor types a named recipe chose per tensor.
    /// llama.cpp runs any mix of the types it knows.
    GgufMixed { recipe: S },
    /// MLX weights at `bits` per weight. A recipe names a mixed-bit layout
    /// in which some tensors use other widths.
    MlxBits { bits: u8, recipe: Option<S> },
}

/// The engine family that runs a format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuantEngine {
    LlamaCpp,
    Mlx,
}

impl<S: AsRef<str>> QuantFormat<S> {
    pub fn engine(&self) -> QuantEngine {
        match self {
            Self::GgufType(_) | Self::GgufMixed { .. } => QuantEngine::LlamaCpp,
            Self::MlxBits { .. } => QuantEngine::Mlx,
        }
    }

    /// The format with borrowed text, to compare formats of either kind.
    pub fn as_ref(&self) -> QuantFormat<&str> {
        match self {
            Self::GgufType(name) => QuantFormat::GgufType(name.as_ref()),
            Self::GgufMixed { recipe } => QuantFormat::GgufMixed {
                recipe: recipe.as_ref(),
            },
            Self::MlxBits { bits, recipe } => QuantFormat::MlxBits {
                bits: *bits,
                recipe: recipe.as_ref().map(AsRef::as_ref),
            },
        }
    }

    /// The format with owned text.
    pub fn to_owned_format(&self) -> QuantFormat<String> {
        match self.as_ref() {
            QuantFormat::GgufType(name) => QuantFormat::GgufType(name.to_owned()),
            QuantFormat::GgufMixed { recipe } => QuantFormat::GgufMixed {
                recipe: recipe.to_owned(),
            },
            QuantFormat::MlxBits { bits, recipe } => QuantFormat::MlxBits {
                bits,
                recipe: recipe.map(str::to_owned),
            },
        }
    }
}

/// `gguf:Q4_K_M`, `gguf-mixed:<recipe>`, `mlx:8bit` or `mlx:4bit:<recipe>`.
impl<S: AsRef<str>> fmt::Display for QuantFormat<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.as_ref() {
            QuantFormat::GgufType(name) => write!(formatter, "gguf:{name}"),
            QuantFormat::GgufMixed { recipe } => write!(formatter, "gguf-mixed:{recipe}"),
            QuantFormat::MlxBits { bits, recipe: None } => write!(formatter, "mlx:{bits}bit"),
            QuantFormat::MlxBits {
                bits,
                recipe: Some(recipe),
            } => write!(formatter, "mlx:{bits}bit:{recipe}"),
        }
    }
}

/// A format text that is not one of the forms [`QuantFormat`] prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidQuantFormat;

impl fmt::Display for InvalidQuantFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a quantization format is gguf:<type>, gguf-mixed:<recipe>, mlx:<bits>bit or \
             mlx:<bits>bit:<recipe>",
        )
    }
}

impl std::error::Error for InvalidQuantFormat {}

impl FromStr for QuantFormat<String> {
    type Err = InvalidQuantFormat;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let name = |text: &str| valid_name(text).then(|| text.to_owned());
        let (kind, rest) = text.split_once(':').ok_or(InvalidQuantFormat)?;
        match kind {
            "gguf" => name(rest).map(QuantFormat::GgufType),
            "gguf-mixed" => name(rest).map(|recipe| QuantFormat::GgufMixed { recipe }),
            "mlx" => {
                let (bits, recipe) = match rest.split_once(':') {
                    Some((bits, recipe)) => (bits, Some(name(recipe).ok_or(InvalidQuantFormat)?)),
                    None => (rest, None),
                };
                let bits = bits
                    .strip_suffix("bit")
                    .filter(|digits| {
                        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                    })
                    .and_then(|digits| digits.parse::<u8>().ok())
                    .filter(|bits| (1..=16).contains(bits));
                bits.map(|bits| QuantFormat::MlxBits { bits, recipe })
            }
            _ => None,
        }
        .ok_or(InvalidQuantFormat)
    }
}

/// Type and recipe names: 1 to 64 ASCII letters, digits, `_`, `.` or `-`.
fn valid_name(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// What a tier file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TierFileRole {
    /// A GGUF weights file.
    Weights,
    /// A GGUF vision projector.
    Projector,
    /// A directory snapshot, such as MLX safetensors shards with their
    /// configuration. The embedded snapshot metadata pins each file.
    Snapshot,
}

/// One file of a tier, with the facts the planner needs before download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TierFile {
    pub role: TierFileRole,
    /// The file name, or the directory name of a snapshot.
    pub path: &'static str,
    /// Exact length in bytes; for a snapshot, the sum of its files.
    pub size: u64,
    /// Tensor bytes the pinned llama.cpp build places on the GPU with full
    /// offload: every tensor except the ones it keeps in host memory (the
    /// PLE table and token embedding for Qwen4). Computed from the file's
    /// header when the tier is recorded, and checked against the verified
    /// file after download. `None` on unified memory, where GPU and host
    /// share one pool.
    pub gpu_resident_bytes: Option<u64>,
    /// The part of `gpu_resident_bytes` in the multi-token prediction block,
    /// zero for a file without one.
    pub mtp_bytes: u64,
    /// How a weights file's GPU-resident bytes divide among its blocks and
    /// output layer, which a layer split across several GPUs needs.
    /// Recorded from the header with `gpu_resident_bytes` and checked the
    /// same way. `None` for a projector, a snapshot, or weights recorded
    /// without it, which then cannot be planned across several GPUs.
    pub layer_layout: Option<&'static LayerLayout>,
    /// The file's SHA-256 when the tier is pinned. A snapshot's files are
    /// pinned by the embedded snapshot metadata instead.
    pub sha256: Option<&'static str>,
}

/// How a GGUF weights file's GPU-resident bytes divide among llama.cpp's
/// layer slots under full offload: one slot per block, then one for the
/// output layer. A layer split across several GPUs gives each GPU a
/// contiguous run of slots, so it plans each GPU's share from these facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerLayout {
    /// GPU-resident bytes of every block in order, the multi-token
    /// prediction blocks included with their bytes.
    pub block_bytes: &'static [u64],
    /// The blocks the pinned build allocates: all but the multi-token
    /// prediction blocks, which come last and stay unallocated while
    /// speculative decoding is off.
    pub allocated_blocks: u32,
    /// The allocated blocks that hold KV cache, those with an `attn_k`
    /// tensor, ascending. Other blocks may hold recurrent state or contain
    /// only feed-forward layers.
    pub attention_blocks: &'static [u32],
    /// GPU-resident bytes outside the blocks: the output layer, which goes
    /// to the last GPU of a split.
    pub output_bytes: u64,
}

impl LayerLayout {
    /// llama.cpp's layer slots with every layer on the GPUs: each block and
    /// the output layer.
    pub fn slots(&self) -> u32 {
        self.block_bytes.len() as u32 + 1
    }

    /// The bytes slot `slot` puts on its GPU: a block's while it is
    /// allocated, nothing for a prediction block, and the output layer's
    /// for the last slot.
    pub fn slot_bytes(&self, slot: u32) -> u64 {
        match self.block_bytes.get(slot as usize) {
            Some(&bytes) if slot < self.allocated_blocks => bytes,
            Some(_) => 0,
            None => self.output_bytes,
        }
    }

    /// Whether slot `slot` is a block that holds KV cache.
    pub fn holds_kv(&self, slot: u32) -> bool {
        self.attention_blocks.binary_search(&slot).is_ok()
    }

    /// GPU bytes the pinned build allocates: the allocated blocks and the
    /// output layer.
    pub fn allocated_bytes(&self) -> u64 {
        (0..self.slots()).map(|slot| self.slot_bytes(slot)).sum()
    }
}

/// One rung of a model's quantization ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuantTier {
    /// The tier's ID in receipts and reports, such as `Q3_K_M`.
    pub id: &'static str,
    pub format: QuantFormat,
    /// Higher is better quality. Ranks compare tiers of one model only.
    pub quality_rank: u32,
    pub files: &'static [TierFile],
    /// The immutable repository revision a downloadable tier comes from.
    /// Without pins a tier is planning data only.
    pub pins: Option<PinnedArtifact>,
}

impl QuantTier {
    /// Whether setup may download this tier: it has pins and every file has
    /// a digest, or belongs to a pinned snapshot.
    pub fn downloadable(&self) -> bool {
        self.pins.is_some()
            && !self.files.is_empty()
            && self
                .files
                .iter()
                .all(|file| file.sha256.is_some() || file.role == TierFileRole::Snapshot)
    }

    pub fn file(&self, role: TierFileRole) -> Option<&'static TierFile> {
        self.files.iter().find(|file| file.role == role)
    }

    /// Every file's size, which a download needs on disk.
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

/// Order tiers by quality, best first; equal ranks keep their ID order so
/// the order never depends on how the ladder was written.
pub fn sort_ladder(tiers: &mut [QuantTier]) {
    tiers.sort_by(|a, b| {
        b.quality_rank
            .cmp(&a.quality_rank)
            .then_with(|| a.id.cmp(b.id))
    });
}

/// The tier with `id` in `ladder`.
pub fn find_tier<'a>(ladder: &'a [QuantTier], id: &str) -> Option<&'a QuantTier> {
    ladder.iter().find(|tier| tier.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIXED: QuantTier = QuantTier {
        id: "LAMQ-3.6",
        format: QuantFormat::GgufMixed {
            recipe: "sensitivity-3.6bpw",
        },
        quality_rank: 1,
        files: &[],
        pins: None,
    };

    #[test]
    fn formats_print_and_parse_in_every_form() {
        let cases: [(QuantFormat, &str); 4] = [
            (QuantFormat::GgufType("Q4_K_M"), "gguf:Q4_K_M"),
            (
                QuantFormat::GgufMixed {
                    recipe: "sensitivity-3.6bpw",
                },
                "gguf-mixed:sensitivity-3.6bpw",
            ),
            (
                QuantFormat::MlxBits {
                    bits: 8,
                    recipe: None,
                },
                "mlx:8bit",
            ),
            (
                QuantFormat::MlxBits {
                    bits: 4,
                    recipe: Some("mixed_4_6"),
                },
                "mlx:4bit:mixed_4_6",
            ),
        ];
        for (format, text) in cases {
            assert_eq!(format.to_string(), text);
            let parsed: QuantFormat<String> = text.parse().unwrap();
            assert_eq!(parsed.as_ref(), format.as_ref());
            assert_eq!(parsed, format.to_owned_format());
            assert_eq!(parsed.to_string(), text);
        }
        assert_eq!(
            QuantFormat::GgufType("Q3_K_M").engine(),
            QuantEngine::LlamaCpp
        );
        assert_eq!(MIXED.format.engine(), QuantEngine::LlamaCpp);
        let mlx: QuantFormat = QuantFormat::MlxBits {
            bits: 8,
            recipe: None,
        };
        assert_eq!(mlx.engine(), QuantEngine::Mlx);
        for invalid in [
            "",
            "Q4_K_M",
            "gguf:",
            "gguf:Q4 K M",
            "gguf-mixed:a/b",
            "mlx:8",
            "mlx:bit",
            "mlx:0bit",
            "mlx:17bit",
            "mlx:8bit:",
            "safetensors:fp8",
        ] {
            assert_eq!(
                invalid.parse::<QuantFormat<String>>(),
                Err(InvalidQuantFormat),
                "{invalid:?}"
            );
        }
        assert!(
            format!("gguf:{}", "Q".repeat(65))
                .parse::<QuantFormat<String>>()
                .is_err()
        );
    }

    #[test]
    fn a_tier_without_pins_or_digests_is_not_downloadable() {
        const FILE: TierFile = TierFile {
            role: TierFileRole::Weights,
            path: "model.gguf",
            size: 10,
            gpu_resident_bytes: Some(8),
            mtp_bytes: 0,
            layer_layout: None,
            sha256: None,
        };
        const HASHED: TierFile = TierFile {
            sha256: Some("00"),
            ..FILE
        };
        const SNAPSHOT: TierFile = TierFile {
            role: TierFileRole::Snapshot,
            ..FILE
        };
        const PINS: Option<PinnedArtifact> = Some(PinnedArtifact {
            repository: "example/model",
            revision: "0123456789abcdef0123456789abcdef01234567",
            directory: None,
        });
        assert!(!MIXED.downloadable());
        let unhashed = QuantTier {
            files: &[FILE],
            pins: PINS,
            ..MIXED
        };
        assert!(!unhashed.downloadable(), "a file without a digest");
        let pinned = QuantTier {
            files: &[HASHED],
            ..unhashed
        };
        assert!(pinned.downloadable());
        assert!(
            !QuantTier {
                pins: None,
                ..pinned
            }
            .downloadable()
        );
        assert!(
            QuantTier {
                files: &[SNAPSHOT],
                ..pinned
            }
            .downloadable(),
            "a pinned snapshot's metadata holds its digests"
        );
        assert!(
            !QuantTier {
                files: &[],
                ..pinned
            }
            .downloadable()
        );
        assert_eq!(pinned.total_bytes(), 10);
        assert_eq!(pinned.file(TierFileRole::Weights), Some(&HASHED));
        assert_eq!(pinned.file(TierFileRole::Projector), None);
    }

    #[test]
    fn ladders_sort_by_quality_rank_then_id() {
        let tier = |id: &'static str, quality_rank: u32, format: QuantFormat| QuantTier {
            id,
            format,
            quality_rank,
            files: &[],
            pins: None,
        };
        let mut ladder = [
            tier("Q3_K_M", 10, QuantFormat::GgufType("Q3_K_M")),
            tier(
                "MLX-4",
                15,
                QuantFormat::MlxBits {
                    bits: 4,
                    recipe: Some("mixed_4_6"),
                },
            ),
            tier("Q4_K_M", 20, QuantFormat::GgufType("Q4_K_M")),
            tier(
                "LAMQ-3.6",
                15,
                QuantFormat::GgufMixed {
                    recipe: "sensitivity-3.6bpw",
                },
            ),
        ];
        sort_ladder(&mut ladder);
        assert_eq!(
            ladder.map(|tier| tier.id),
            ["Q4_K_M", "LAMQ-3.6", "MLX-4", "Q3_K_M"]
        );
        assert_eq!(find_tier(&ladder, "MLX-4").unwrap().quality_rank, 15);
        assert!(find_tier(&ladder, "Q2_K").is_none());
    }
}
