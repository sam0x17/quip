//! Prepare pasted images on the machine with the clipboard. Bound both
//! encoded input and decoded pixels before allocating any large surface.
use super::MAX_PIXELS;
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::png::PngEncoder,
};
use quip_types::{MAX_UPLOAD_IMAGE_BYTES, image_media_type};
use std::io::Cursor;

/// Budget a four-channel source for the same area the terminal can render.
pub(crate) const SOURCE_BYTES: usize = MAX_PIXELS as usize * 4;
const TOO_LARGE: &str = "Image exceeds the safe decoding budget (40 megapixels).";

pub(crate) fn prepare(bytes: Vec<u8>, room: usize) -> Result<Vec<u8>, String> {
    let limit = room.min(MAX_UPLOAD_IMAGE_BYTES);
    if limit == 0 {
        return Err("No space left for this image. Remove an attachment first.".into());
    }
    if bytes.len() > SOURCE_BYTES {
        return Err(TOO_LARGE.into());
    }
    let supported = image_media_type(&bytes).is_some();
    if supported && bytes.len() <= limit {
        return Ok(bytes);
    }
    let format = image::guess_format(&bytes).map_err(|_| "Unsupported clipboard image.")?;
    if !(supported || (cfg!(target_os = "macos") && format == ImageFormat::Tiff)) {
        return Err("Expected a PNG, JPEG, GIF or WebP image.".into());
    }
    let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(SOURCE_BYTES as u64);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| "Cannot read the image within the decoder limits.")?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > MAX_PIXELS
        || decoder.total_bytes() > SOURCE_BYTES as u64
    {
        return Err(TOO_LARGE.into());
    }
    let orientation = decoder
        .orientation()
        .map_err(|_| "Cannot read image orientation.")?;
    let mut pixels = DynamicImage::from_decoder(decoder).map_err(|_| "Cannot decode the image.")?;
    drop(bytes);
    pixels.apply_orientation(orientation);
    encode(pixels, limit)
}

fn encode(mut pixels: DynamicImage, limit: usize) -> Result<Vec<u8>, String> {
    let mut output = vec![0; limit];
    loop {
        // Try lossless encoding at full resolution first. A slice writer
        // stops at the wire budget even for incompressible input.
        let mut writer = Cursor::new(&mut output[..]);
        if pixels
            .write_with_encoder(PngEncoder::new(&mut writer))
            .is_ok()
        {
            let written = writer.position() as usize;
            output.truncate(written);
            return Ok(output);
        }
        let (w, h) = (pixels.width(), pixels.height());
        let edge = w.max(h);
        if edge == 1 {
            return Err("Cannot encode image within the model’s attachment budget.".into());
        }
        let next = (edge * 7 / 8).max(1);
        pixels = pixels.resize(next, next, image::imageops::FilterType::Triangle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;
    #[test]
    fn preserves_fitting_bytes_and_resizes_noise_proportionally() {
        let mut seed = 1u32;
        let source = image::RgbImage::from_fn(240, 120, |_, _| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            image::Rgb([(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8])
        });
        let source = DynamicImage::ImageRgb8(source);
        let original = encode(source, 128 * 1024).unwrap();
        assert_eq!(prepare(original.clone(), original.len()).unwrap(), original);
        let fitted = prepare(original, 24 * 1024).unwrap();
        assert!(fitted.len() <= 24 * 1024);
        let (w, h) = image::load_from_memory(&fitted).unwrap().dimensions();
        assert!(w < 240 && w > 0 && w.abs_diff(h * 2) <= 2);
    }
    #[test]
    fn oversized_corrupt_image_is_an_error() {
        let mut invalid = b"\x89PNG\r\n\x1a\n".to_vec();
        invalid.resize(MAX_UPLOAD_IMAGE_BYTES + 1, 0);
        assert!(prepare(invalid, usize::MAX).is_err());
    }
}
