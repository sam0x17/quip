//! The probe's synthetic image: a deterministic PNG at the largest size a
//! backend's vision encoder takes, so the vision path's peak memory is part
//! of every validation.

use flate2::{Compression, Crc, write::ZlibEncoder};
use quip_models::vision::{ImageDimensions, ImageTokenProfile};
use std::io::Write;

/// One synthetic image and the prompt tokens it costs.
#[derive(Clone, PartialEq, Eq)]
pub struct ProbeImage {
    dimensions: ImageDimensions,
    tokens: u64,
    png: Vec<u8>,
}

impl std::fmt::Debug for ProbeImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProbeImage")
            .field("dimensions", &self.dimensions)
            .field("tokens", &self.tokens)
            .field("png_bytes", &self.png.len())
            .finish()
    }
}

impl ProbeImage {
    /// The square image that costs `profile`'s per-image maximum: 2,048
    /// pixels a side and 4,098 tokens on oMLX, 1,472 pixels and 2,118 tokens
    /// on llama.cpp, with the two delimiters.
    pub fn largest(profile: ImageTokenProfile) -> Self {
        let side = match profile {
            // oMLX downscales anything larger to 2,048 pixels a side.
            ImageTokenProfile::Qwen4Omlx => 2_048,
            // 46 x 46 merged 32-pixel patches.
            ImageTokenProfile::Qwen4LlamaCpp => 46 * 32,
            // The model processor's 16,777,216-pixel limit.
            ImageTokenProfile::Qwen4Conservative => 4_096,
            ImageTokenProfile::MuseGlimmer => 64 * 28,
            ImageTokenProfile::MistralNano => 55 * 28,
            // A probe measures only a managed engine; an external model's
            // profile gets the edge its provider fits an image to.
            ImageTokenProfile::AnthropicHighRes => 2_576,
            ImageTokenProfile::AnthropicStandard => 1_568,
            ImageTokenProfile::OpenAiResponses => 2_048,
            ImageTokenProfile::OpenAiOriginal => 6_000,
        };
        let dimensions = ImageDimensions {
            width: side,
            height: side,
        };
        Self {
            dimensions,
            tokens: profile.image_tokens(Some(dimensions)),
            png: png(side, side),
        }
    }

    pub fn dimensions(&self) -> ImageDimensions {
        self.dimensions
    }

    /// The image's prompt tokens, with its two delimiters.
    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    pub fn png(&self) -> &[u8] {
        &self.png
    }
}

/// An 8-bit RGB PNG of a fixed gradient. Its content is irrelevant to the
/// encoder's cost, which follows the dimensions only.
fn png(width: u32, height: u32) -> Vec<u8> {
    let row = 1 + 3 * width as usize;
    let mut pixels = Vec::with_capacity(row * height as usize);
    for y in 0..height {
        // Filter type 0 (none) for every scanline.
        pixels.push(0);
        for x in 0..width {
            pixels.extend_from_slice(&[(x / 8) as u8, (y / 8) as u8, ((x ^ y) & 0xff) as u8]);
        }
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&pixels)
        .expect("compressing into memory cannot fail");
    let data = encoder
        .finish()
        .expect("compressing into memory cannot fail");

    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    // Bit depth 8, color type 2 (RGB), deflate, adaptive filtering, no
    // interlace.
    header.extend_from_slice(&[8, 2, 0, 0, 0]);

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &data);
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let length = u32::try_from(data.len()).expect("a probe image chunk fits a PNG chunk");
    png.extend_from_slice(&length.to_be_bytes());
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let mut crc = Crc::new();
    crc.update(kind);
    crc.update(data);
    png.extend_from_slice(&crc.sum().to_be_bytes());
}
