//! Prompt-token estimates for images sent to the pinned Qwen4 vision encoders.
//!
//! A backend expands each image into `<|vision_start|>`, one `<|image_pad|>`
//! per merged vision patch, and `<|vision_end|>`. The patch count depends only
//! on the decoded width and height, never on the encoded file size, so Quip
//! reads the dimensions from the stored header and repeats each backend's
//! resize arithmetic.
//!
//! Sources, all checked against the pinned artifacts:
//!
//! - Both Mac snapshots in `src/catalog/mac_snapshots.json` ship identical
//!   `preprocessor_config.json` (SHA-256 `87f21cf5…aad3b`): `patch_size` 16,
//!   `merge_size` 2, `size.shortest_edge` 65,536 (minimum pixels) and
//!   `size.longest_edge` 16,777,216 (maximum pixels). Their
//!   `processor_config.json` (`7d9a7834…276af`) names only the processor
//!   class and overrides none of these. `config.json` (`4c7777e8…eee84`)
//!   repeats `vision_config.patch_size` 16 and `spatial_merge_size` 2.
//! - `encoding_qwen4.py` (`65b904c1…0ad7`) renders an image part as
//!   `<|vision_start|><|image_pad|><|vision_end|>`. `processing_qwen4.py`
//!   (`8dc71255…bef8`) expands the pad to
//!   `image_grid_thw.prod() // merge_size**2` copies. A still image has one
//!   temporal patch, so the count is `(h_bar / 16) * (w_bar / 16) / 4`.
//! - oMLX 0.8.5 does not run the snapshot's transformers processor. Its
//!   `omlx/model_settings.py` lists `qwen4_moe` in `QWEN4_EXP_MODEL_TYPES`,
//!   `omlx/patches/mlx_vlm_qwen4_exp_compat/__init__.py` remaps that model
//!   type to the vendored `qwen4_exp` mlx-vlm module, and that module's
//!   `vendor/mlx_vlm/models/qwen4_exp/__init__.py` installs mlx-vlm's
//!   `Qwen3VLProcessor` as the AutoProcessor. In the pinned mlx-vlm source
//!   (`36494b42`), `models/qwen3_vl/processing_qwen3_vl.py` builds
//!   `Qwen3VLImageProcessor` from `preprocessor_config.json` through
//!   `_qwen_vl_image_kwargs` (`size.shortest_edge` becomes `min_pixels`,
//!   `size.longest_edge` becomes `max_pixels`) and computes `(h_bar, w_bar)`
//!   with `_smart_resize_image`, using `factor = patch_size * merge_size`.
//!   That function ports transformers' `qwen2_vl` `smart_resize`, and
//!   Python's `round` rounds half to even.
//! - oMLX 0.8.5 decodes request images in `omlx/utils/image.py`. When either
//!   side exceeds `DEFAULT_MAX_IMAGE_SIDE_LENGTH = 2048`, it calls
//!   `Image.draft` and then Pillow 13.0.0 `Image.thumbnail((2048, 2048))`
//!   before the processor sees the image. Quip's generated oMLX settings do
//!   not override `server.max_image_side_length`. oMLX's own memory-guard
//!   helper `_smart_resize_tokens` in `omlx/engine/vlm.py` uses the same
//!   formula.
//! - On Linux, both pinned F16 projectors declare
//!   `clip.projector_type = qwen3vl_merger`, `patch_size` 16 and
//!   `spatial_merge_size` 2, without image pixel limit keys. In llama.cpp
//!   `aa16847`, `tools/mtmd/mtmd-model.cpp` gives that projector
//!   `set_limit_image_tokens(8, 4096)`, then `set_default_max_tokens(46 * 46)`,
//!   and rounds half to even. Quip's router preset passes no
//!   `--image-min-tokens` or `--image-max-tokens`. `tools/mtmd/mtmd-image.cpp`
//!   (`calc_size_preserved_ratio`) sizes the image in single-precision floats,
//!   `n_output_tokens_x/y` divide each edge by 16 and then 2, and
//!   `tools/mtmd/mtmd.cpp` wraps the embeddings in `<|vision_start|>` and
//!   `<|vision_end|>`.
//!
//! Claude charges `ceil(w / 28) * ceil(h / 28)` tokens for an image after it
//! fits the image to its tier's longest edge and token limit, with no
//! delimiters (the claude-api skill's `vision-coordinates.md`, which gives
//! the `resized_size` fit that [`resized_size`] ports).
//!
//! An OpenAI Responses model charges one token per 32 x 32 patch of the
//! image it sees. Codex 0.175 fits a high-detail image within 2048 px and
//! 2,500 patches (`utils/image/src/lib.rs`, `PromptImageMode::HIGH_DETAIL`),
//! and an original-detail one within 6000 px and 10,000 patches
//! (`ORIGINAL_DETAIL`), the fit [`openai_size_within`] ports. The direct
//! path sends `detail: "auto"`, which the estimate takes as high, without a
//! per-model multiplier (an assumption); the Codex pipe sends original
//! detail to the models Codex gives its unified image budget.

use quip_types::ImageTier;
use std::io::{BufReader, Read, Seek};

/// `<|vision_start|>` and `<|vision_end|>` around every image.
pub const VISION_DELIMITER_TOKENS: u64 = 2;

const QWEN4_PATCH_SIZE: u64 = 16;
const QWEN4_MERGE_SIZE: u64 = 2;
const QWEN4_FACTOR: u64 = QWEN4_PATCH_SIZE * QWEN4_MERGE_SIZE;
const QWEN4_MIN_PIXELS: u64 = 65_536;
const QWEN4_MAX_PIXELS: u64 = 16_777_216;
const OMLX_MAX_IMAGE_SIDE: u64 = 2_048;
/// `image_min_pixels` after `set_limit_image_tokens(8, 4096)`.
const LLAMA_CPP_MIN_PIXELS: i64 = 8 * 1_024;
/// `image_max_pixels` after `set_default_max_tokens(46 * 46)`.
const LLAMA_CPP_MAX_PIXELS: i64 = 46 * 46 * 1_024;
/// Pillow's JPEG draft decoding can shift a downscaled edge by about one
/// pixel. The oMLX estimate takes the largest count within this distance.
const THUMBNAIL_SLACK: i64 = 2;
/// Claude's patch edge: an image costs one token per started 28 x 28 tile.
pub const ANTHROPIC_PATCH: u32 = 28;
/// Claude's high-resolution tier (Claude 4.7 and later).
pub const ANTHROPIC_HIGH_RES_EDGE: u32 = 2_576;
pub const ANTHROPIC_HIGH_RES_TOKENS: u64 = 4_784;
/// Claude's standard tier.
pub const ANTHROPIC_STANDARD_EDGE: u32 = 1_568;
pub const ANTHROPIC_STANDARD_TOKENS: u64 = 1_568;
/// An OpenAI patch edge: one token per started 32 x 32 patch.
pub const OPENAI_PATCH: u32 = 32;
/// The longest edge of a high-detail OpenAI image.
pub const OPENAI_MAX_EDGE: u32 = 2_048;
/// The most patches of a high-detail OpenAI image.
pub const OPENAI_MAX_PATCHES: u64 = 2_500;

/// The limits an OpenAI image is fitted to at one detail: Codex 0.175's
/// `PromptImageResizeLimits`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenAiImageLimits {
    /// The longest edge, in pixels.
    pub max_edge: u32,
    /// The most 32 x 32 patches.
    pub max_patches: u64,
}

/// High detail (`PromptImageMode::HIGH_DETAIL`): 2048 px and 2,500 patches.
pub const OPENAI_HIGH_DETAIL: OpenAiImageLimits = OpenAiImageLimits {
    max_edge: OPENAI_MAX_EDGE,
    max_patches: OPENAI_MAX_PATCHES,
};

/// Original detail (`PromptImageMode::ORIGINAL_DETAIL`): 6000 px and 10,000
/// patches.
pub const OPENAI_ORIGINAL_DETAIL: OpenAiImageLimits = OpenAiImageLimits {
    max_edge: 6_000,
    max_patches: 10_000,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

/// The image preprocessing used by a configured backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageTokenProfile {
    /// Managed oMLX 0.8.5: downscale to fit 2048 pixels, then the model's
    /// processor limits.
    Qwen4Omlx,
    /// Managed llama.cpp with the pinned Qwen4 projector, at most 46 x 46
    /// merged patches per image.
    Qwen4LlamaCpp,
    /// An endpoint whose image settings Quip does not control. Uses the
    /// largest of the oMLX, model processor and llama.cpp counts.
    #[default]
    Qwen4Conservative,
    /// Claude 4.7 and later, and any Claude model Quip does not know: fit
    /// 2576 px and 4,784 tokens.
    AnthropicHighRes,
    /// Older Claude models: fit 1568 px and 1,568 tokens.
    AnthropicStandard,
    /// An OpenAI Responses model: fit 2048 px and 2,500 patches of 32 x 32,
    /// one token each.
    OpenAiResponses,
    /// An OpenAI Responses model sent images at original detail, as the
    /// Codex pipe sends them to the models Codex gives its unified image
    /// budget: fit 6000 px and 10,000 patches of 32 x 32, one token each.
    OpenAiOriginal,
}

impl ImageTokenProfile {
    /// The profile that charges images for an external tier.
    pub fn for_image_tier(tier: ImageTier) -> Option<Self> {
        match tier {
            ImageTier::AnthropicHighRes => Some(Self::AnthropicHighRes),
            ImageTier::AnthropicStandard => Some(Self::AnthropicStandard),
            ImageTier::OpenAi => Some(Self::OpenAiResponses),
        }
    }

    /// Prompt tokens for one image. A Qwen4 count includes its two
    /// delimiters; Claude's has none. Unknown dimensions use the profile's
    /// per-image maximum.
    pub fn image_tokens(self, dimensions: Option<ImageDimensions>) -> u64 {
        if let Some(limits) = self.openai_limits() {
            return dimensions.map_or(limits.max_patches, |dimensions| {
                let (width, height) =
                    openai_size_within(dimensions.width, dimensions.height, limits);
                openai_patches(width, height).min(limits.max_patches)
            });
        }
        if let Some((edge, limit)) = self.anthropic_limits() {
            return dimensions.map_or(limit, |dimensions| {
                let (width, height) =
                    resized_size(dimensions.width, dimensions.height, edge, limit);
                anthropic_tiles(width, height)
            });
        }
        let patches = match dimensions {
            Some(dimensions) => self.merged_patches(dimensions),
            None => self.max_merged_patches(),
        };
        patches.saturating_add(VISION_DELIMITER_TOKENS)
    }

    /// The limits of an OpenAI profile.
    fn openai_limits(self) -> Option<OpenAiImageLimits> {
        match self {
            Self::OpenAiResponses => Some(OPENAI_HIGH_DETAIL),
            Self::OpenAiOriginal => Some(OPENAI_ORIGINAL_DETAIL),
            _ => None,
        }
    }

    /// The longest edge and token limit of a Claude tier.
    fn anthropic_limits(self) -> Option<(u32, u64)> {
        match self {
            Self::AnthropicHighRes => Some((ANTHROPIC_HIGH_RES_EDGE, ANTHROPIC_HIGH_RES_TOKENS)),
            Self::AnthropicStandard => Some((ANTHROPIC_STANDARD_EDGE, ANTHROPIC_STANDARD_TOKENS)),
            _ => None,
        }
    }

    /// The count for an image whose dimensions cannot be read: the most the
    /// backend produces for one image up to 200 times wider than it is tall.
    /// The mlx-vlm and transformers processors reject narrower images.
    pub fn unknown_image_tokens(self) -> u64 {
        self.image_tokens(None)
    }

    fn merged_patches(self, dimensions: ImageDimensions) -> u64 {
        let width = u64::from(dimensions.width);
        let height = u64::from(dimensions.height);
        match self {
            Self::Qwen4Omlx => omlx_patches(width, height),
            Self::Qwen4LlamaCpp => llama_cpp_patches(width, height),
            Self::Qwen4Conservative => omlx_patches(width, height)
                .max(processor_patches(width, height))
                .max(llama_cpp_patches(width, height)),
            Self::AnthropicHighRes
            | Self::AnthropicStandard
            | Self::OpenAiResponses
            | Self::OpenAiOriginal => self.image_tokens(Some(dimensions)),
        }
    }

    fn max_merged_patches(self) -> u64 {
        let area = QWEN4_FACTOR * QWEN4_FACTOR;
        match self {
            // Both edges stay at or below 2048 pixels after downscaling.
            Self::Qwen4Omlx => (OMLX_MAX_IMAGE_SIDE / QWEN4_FACTOR).pow(2),
            Self::Qwen4LlamaCpp => LLAMA_CPP_MAX_PIXELS as u64 / area,
            Self::Qwen4Conservative => QWEN4_MAX_PIXELS / area,
            Self::AnthropicHighRes => ANTHROPIC_HIGH_RES_TOKENS,
            Self::AnthropicStandard => ANTHROPIC_STANDARD_TOKENS,
            Self::OpenAiResponses => OPENAI_MAX_PATCHES,
            Self::OpenAiOriginal => OPENAI_ORIGINAL_DETAIL.max_patches,
        }
    }
}

/// The wire tier for a tier of the Claude fallback table.
pub fn claude_image_tier(tier: quip_external_config::claude::models::ImageTier) -> ImageTier {
    use quip_external_config::claude::models::ImageTier as Claude;
    match tier {
        Claude::HighRes => ImageTier::AnthropicHighRes,
        Claude::Standard => ImageTier::AnthropicStandard,
    }
}

/// An OpenAI model's patches for an image of this size: one per started
/// 32 x 32 patch.
fn openai_patches(width: u32, height: u32) -> u64 {
    u64::from(width.div_ceil(OPENAI_PATCH)) * u64::from(height.div_ceil(OPENAI_PATCH))
}

/// The size a high-detail OpenAI image is sent at: scaled to fit 2048 px,
/// then by area to fit 2,500 patches with the patch grid rounded down.
pub fn openai_size(width: u32, height: u32) -> (u32, u32) {
    openai_size_within(width, height, OPENAI_HIGH_DETAIL)
}

/// The size an OpenAI image is sent at within `limits`: scaled to fit the
/// longest edge, then by area to fit the patches with the patch grid
/// rounded down. A port of Codex 0.175's
/// `prompt_image_output_dimensions_for_limits`.
pub fn openai_size_within(width: u32, height: u32, limits: OpenAiImageLimits) -> (u32, u32) {
    let fits = |w: u32, h: u32| {
        w <= limits.max_edge && h <= limits.max_edge && openai_patches(w, h) <= limits.max_patches
    };
    let (width, height) = (width.max(1), height.max(1));
    if fits(width, height) {
        return (width, height);
    }
    let edge_scale = (f64::from(limits.max_edge) / f64::from(width.max(height))).min(1.0);
    let width = ((f64::from(width) * edge_scale).round() as u32).max(1);
    let height = ((f64::from(height) * edge_scale).round() as u32).max(1);
    if fits(width, height) {
        return (width, height);
    }
    let (w, h) = (f64::from(width), f64::from(height));
    let patch = f64::from(OPENAI_PATCH);
    let mut scale = (patch * patch * limits.max_patches as f64 / w / h).sqrt();
    let wide = w * scale / patch;
    let high = h * scale / patch;
    scale *= (wide.floor() / wide).min(high.floor() / high);
    (
        ((w * scale).floor() as u32).max(1),
        ((h * scale).floor() as u32).max(1),
    )
}

/// Claude's tokens for an image of this size: one per started 28 x 28 tile.
fn anthropic_tiles(width: u32, height: u32) -> u64 {
    u64::from(width.div_ceil(ANTHROPIC_PATCH)) * u64::from(height.div_ceil(ANTHROPIC_PATCH))
}

/// The size Claude resizes an image to before padding: the largest
/// aspect-preserving size whose 28-pixel-padded edges fit `max_edge` and whose
/// tiles fit `max_tokens`. A port of the claude-api skill's `resized_size`,
/// keeping Python's `round`, which sends exact halves to the even neighbour as
/// the API does.
pub fn resized_size(width: u32, height: u32, max_edge: u32, max_tokens: u64) -> (u32, u32) {
    let fits = |w: u32, h: u32| {
        u64::from(w.div_ceil(ANTHROPIC_PATCH)) * u64::from(ANTHROPIC_PATCH) <= u64::from(max_edge)
            && u64::from(h.div_ceil(ANTHROPIC_PATCH)) * u64::from(ANTHROPIC_PATCH)
                <= u64::from(max_edge)
            && anthropic_tiles(w, h) <= max_tokens
    };
    if fits(width, height) || width == 0 || height == 0 {
        return (width, height);
    }
    if height > width {
        let (h, w) = resized_size(height, width, max_edge, max_tokens);
        return (w, h);
    }
    let aspect = f64::from(width) / f64::from(height);
    let other = |w: u32| ((f64::from(w) / aspect).round_ties_even() as u32).max(1);
    // `low` always fits; `high` never does.
    let (mut low, mut high) = (1, width);
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if fits(middle, other(middle)) {
            low = middle;
        } else {
            high = middle;
        }
    }
    (low, other(low))
}

/// mlx-vlm `_smart_resize_image` (transformers `smart_resize`), returning
/// merged patches. Values use `f64` like Python. Products above 2^53 can
/// differ from Python's exact integer division in the last bit, far beyond
/// any image a backend decodes.
fn processor_patches(width: u64, height: u64) -> u64 {
    if width == 0 || height == 0 {
        return 0;
    }
    let factor = QWEN4_FACTOR as f64;
    let (h, w) = (height as f64, width as f64);
    let round = |value: f64| (value / factor).round_ties_even() as u64 * QWEN4_FACTOR;
    let mut h_bar = round(h);
    let mut w_bar = round(w);
    let area = height.saturating_mul(width) as f64;
    if h_bar.saturating_mul(w_bar) > QWEN4_MAX_PIXELS {
        let beta = (area / QWEN4_MAX_PIXELS as f64).sqrt();
        h_bar = ((h / beta / factor).floor() as u64 * QWEN4_FACTOR).max(QWEN4_FACTOR);
        w_bar = ((w / beta / factor).floor() as u64 * QWEN4_FACTOR).max(QWEN4_FACTOR);
    } else if h_bar.saturating_mul(w_bar) < QWEN4_MIN_PIXELS {
        let beta = (QWEN4_MIN_PIXELS as f64 / area).sqrt();
        h_bar = (h * beta / factor).ceil() as u64 * QWEN4_FACTOR;
        w_bar = (w * beta / factor).ceil() as u64 * QWEN4_FACTOR;
    }
    (h_bar / QWEN4_PATCH_SIZE) * (w_bar / QWEN4_PATCH_SIZE) / (QWEN4_MERGE_SIZE * QWEN4_MERGE_SIZE)
}

/// oMLX's 2048-pixel downscale followed by the model processor. A draft
/// decode can move the thumbnail's edges slightly, so a downscaled image is
/// charged the largest count within `THUMBNAIL_SLACK` pixels of Pillow's size.
fn omlx_patches(width: u64, height: u64) -> u64 {
    if width <= OMLX_MAX_IMAGE_SIDE && height <= OMLX_MAX_IMAGE_SIDE {
        return processor_patches(width, height);
    }
    let (width, height) = pillow_thumbnail(width, height, OMLX_MAX_IMAGE_SIDE);
    let side = |value: u64, offset: i64| {
        (value as i64 + offset).clamp(1, OMLX_MAX_IMAGE_SIDE as i64) as u64
    };
    let mut patches = 0;
    for dw in -THUMBNAIL_SLACK..=THUMBNAIL_SLACK {
        for dh in -THUMBNAIL_SLACK..=THUMBNAIL_SLACK {
            patches = patches.max(processor_patches(side(width, dw), side(height, dh)));
        }
    }
    patches
}

/// Pillow 13 `Image.thumbnail` sizing for a square bounding box.
fn pillow_thumbnail(width: u64, height: u64, bound: u64) -> (u64, u64) {
    if bound >= width && bound >= height {
        return (width, height);
    }
    // Python's `min(floor, ceil, key=...)` keeps the first value on ties.
    fn round_aspect(number: f64, key: impl Fn(f64) -> f64) -> u64 {
        let (floor, ceil) = (number.floor(), number.ceil());
        let chosen = if key(ceil) < key(floor) { ceil } else { floor };
        (chosen as u64).max(1)
    }
    let size = bound as f64;
    let aspect = width as f64 / height as f64;
    if 1.0 >= aspect {
        let width = round_aspect(size * aspect, |n| (aspect - n / size).abs());
        (width, bound)
    } else {
        let height = round_aspect(size / aspect, |n| {
            if n == 0.0 {
                0.0
            } else {
                (aspect - size / n).abs()
            }
        });
        (bound, height)
    }
}

/// llama.cpp `calc_size_preserved_ratio` in single precision, as compiled.
fn llama_cpp_patches(width: u64, height: u64) -> u64 {
    if width == 0 || height == 0 {
        return 0;
    }
    let align = QWEN4_FACTOR as i64;
    let factor = align as f32;
    let round = |value: f32| (value / factor).round_ties_even() as i64 * align;
    let ceil = |value: f32| (value / factor).ceil() as i64 * align;
    let floor = |value: f32| (value / factor).floor() as i64 * align;
    let (w, h) = (width as f32, height as f32);
    let mut w_bar = round(w).max(align);
    let mut h_bar = round(h).max(align);
    if h_bar.saturating_mul(w_bar) > LLAMA_CPP_MAX_PIXELS {
        let beta = (h * w / LLAMA_CPP_MAX_PIXELS as f32).sqrt();
        h_bar = floor(h / beta).max(align);
        w_bar = floor(w / beta).max(align);
    } else if h_bar.saturating_mul(w_bar) < LLAMA_CPP_MIN_PIXELS {
        let beta = (LLAMA_CPP_MIN_PIXELS as f32 / (h * w)).sqrt();
        h_bar = ceil(h * beta);
        w_bar = ceil(w * beta);
    }
    let edge = |value: i64| (value / QWEN4_PATCH_SIZE as i64 / QWEN4_MERGE_SIZE as i64) as u64;
    edge(w_bar) * edge(h_bar)
}

/// Read the stored pixel dimensions from a PNG, JPEG, GIF or WebP header
/// without decoding the image. Returns `None` for other formats and for
/// truncated or inconsistent headers. EXIF orientation is ignored because
/// every estimate above is symmetric in width and height.
pub fn read_image_dimensions<R: Read + Seek>(reader: R) -> Option<ImageDimensions> {
    let mut reader = BufReader::with_capacity(4_096, reader);
    let mut header = [0_u8; 30];
    let length = fill(&mut reader, &mut header)?;
    let header = &header[..length];
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(header)
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        gif(header)
    } else if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP") {
        webp(header)
    } else if header.starts_with(&[0xff, 0xd8]) {
        jpeg(&mut reader, header)
    } else {
        None
    }
}

/// Read until the buffer is full or the input ends.
fn fill(reader: &mut impl Read, buffer: &mut [u8]) -> Option<usize> {
    let mut length = 0;
    while length < buffer.len() {
        match reader.read(&mut buffer[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(length)
}

fn dimensions(width: u32, height: u32) -> Option<ImageDimensions> {
    (width > 0 && height > 0).then_some(ImageDimensions { width, height })
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn le16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn le24(bytes: &[u8], at: usize) -> Option<u32> {
    let value = bytes.get(at..at + 3)?;
    Some(u32::from(value[0]) | u32::from(value[1]) << 8 | u32::from(value[2]) << 16)
}

/// The first chunk must be a 13-byte IHDR with 31-bit dimensions.
fn png(header: &[u8]) -> Option<ImageDimensions> {
    if be32(header, 8)? != 13 || header.get(12..16)? != b"IHDR" {
        return None;
    }
    let (width, height) = (be32(header, 16)?, be32(header, 20)?);
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        return None;
    }
    dimensions(width, height)
}

/// The logical screen size, which Pillow reports as the image size.
fn gif(header: &[u8]) -> Option<ImageDimensions> {
    dimensions(u32::from(le16(header, 6)?), u32::from(le16(header, 8)?))
}

fn webp(header: &[u8]) -> Option<ImageDimensions> {
    let chunk = header.get(12..16)?;
    let payload = header.get(20..)?;
    match chunk {
        // Lossy: a key frame tag, start code, then two 14-bit dimensions.
        b"VP8 " => {
            if payload.first()? & 1 != 0 || payload.get(3..6)? != [0x9d, 0x01, 0x2a] {
                return None;
            }
            dimensions(
                u32::from(le16(payload, 6)? & 0x3fff),
                u32::from(le16(payload, 8)? & 0x3fff),
            )
        }
        // Lossless: signature byte, then 14-bit width-1 and height-1 and a
        // three-bit version that must be zero.
        b"VP8L" => {
            if *payload.first()? != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes(payload.get(1..5)?.try_into().ok()?);
            if bits >> 29 != 0 {
                return None;
            }
            dimensions((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
        }
        // Extended: flags, reserved bytes, then 24-bit canvas width-1 and height-1.
        b"VP8X" => dimensions(le24(payload, 4)? + 1, le24(payload, 7)? + 1),
        _ => None,
    }
}

/// Walk marker segments to the first start-of-frame. Skipped payloads, such
/// as EXIF data and its embedded thumbnail, are never interpreted.
fn jpeg<R: Read + Seek>(reader: &mut BufReader<R>, header: &[u8]) -> Option<ImageDimensions> {
    const MAX_SEGMENTS: usize = 1_024;
    const MAX_FILL_BYTES: usize = 4_096;
    // Restart parsing just after the start-of-image marker.
    reader
        .seek_relative(2 - i64::try_from(header.len()).ok()?)
        .ok()?;
    let byte = |reader: &mut BufReader<R>| {
        let mut value = [0_u8; 1];
        (fill(reader, &mut value)? == 1).then_some(value[0])
    };
    let mut fill_bytes = 0;
    for _ in 0..MAX_SEGMENTS {
        if byte(reader)? != 0xff {
            return None;
        }
        let mut marker = byte(reader)?;
        while marker == 0xff {
            fill_bytes += 1;
            if fill_bytes > MAX_FILL_BYTES {
                return None;
            }
            marker = byte(reader)?;
        }
        match marker {
            // Standalone markers carry no length.
            0x01 | 0xd0..=0xd7 => continue,
            // A scan, end of image or second start before any frame header.
            0xd8 | 0xd9 | 0xda | 0x00 => return None,
            _ => {}
        }
        let mut length = [0_u8; 2];
        if fill(reader, &mut length)? != 2 {
            return None;
        }
        let length = u16::from_be_bytes(length);
        if length < 2 {
            return None;
        }
        // SOF0-SOF15, excluding DHT (C4), JPG (C8) and DAC (CC).
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let mut frame = [0_u8; 5];
            if length < 7 || fill(reader, &mut frame)? != 5 {
                return None;
            }
            // Precision, then height and width. Height zero defers the line
            // count to a later DNL marker, which needs the scan data.
            let height = u16::from_be_bytes([frame[1], frame[2]]);
            let width = u16::from_be_bytes([frame[3], frame[4]]);
            return dimensions(u32::from(width), u32::from(height));
        }
        reader.seek_relative(i64::from(length) - 2).ok()?;
    }
    None
}

#[cfg(test)]
mod tests;
