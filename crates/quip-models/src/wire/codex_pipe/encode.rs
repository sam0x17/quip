//! What the pipe does to a projected history before injecting it, so that
//! Codex's own normalizations (CP §6.2) have nothing left to change:
//! images fitted to Codex's limits (CP §6.4), and calls paired with their
//! outputs (the orphan guard).
//!
//! Codex reads every injected image: one in PNG, JPEG or WebP within 2048
//! px and 2,500 patches goes on byte for byte, under the media type its
//! bytes show; a larger one is resized to [`openai_size`] and re-encoded,
//! and a GIF is always re-encoded as PNG; one it can't read becomes a text
//! placeholder. Quip resizes PNG and JPEG images itself, with the same
//! filter and size, and labels each image by its bytes, so Codex passes
//! them unchanged. GIF images, and WebP images over the limits, are left to
//! Codex, and the echo audit checks that the picture Codex sends has the
//! fitted size ([`ImageFacts`]). An image no format matches, or a PNG or
//! JPEG that doesn't decode, fails the step before anything is sent.
//!
//! Codex gives a call without an output a synthetic `"aborted"` output and
//! drops an output without a call, both silently. The projection never
//! makes either, and [`check_pairs`] fails the step if it ever did.

use crate::{
    ErrorKind, ModelError, Result,
    vision::{openai_size, read_image_dimensions},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat as Codec, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::Value;
use std::{collections::HashSet, io::Cursor};

/// The JPEG quality Codex re-encodes a resized JPEG at
/// (`utils/image/src/lib.rs`), which Quip matches.
pub const JPEG_QUALITY: u8 = 85;

/// An image's format, as its bytes show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageFormat {
    /// The format whose magic bytes start `bytes`.
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else {
            None
        }
    }

    pub fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

/// What an image data URL holds, for the echo audit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageFacts {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
}

impl ImageFacts {
    /// The facts of a base64 data URL's image; `None` when it isn't one, or
    /// its size can't be read.
    pub fn of(url: &str) -> Option<Self> {
        let bytes = data_url_bytes(url)?;
        Self::of_bytes(&bytes)
    }

    fn of_bytes(bytes: &[u8]) -> Option<Self> {
        let format = ImageFormat::sniff(bytes)?;
        let size = read_image_dimensions(Cursor::new(bytes))?;
        Some(Self {
            format,
            width: size.width,
            height: size.height,
        })
    }

    /// What Codex sends for an image with these facts: the same format,
    /// except PNG for a GIF, at the fitted size.
    pub fn as_codex_sends(self) -> Self {
        let (width, height) = openai_size(self.width, self.height);
        Self {
            format: match self.format {
                ImageFormat::Gif => ImageFormat::Png,
                other => other,
            },
            width,
            height,
        }
    }

    /// Whether Codex re-encodes the image rather than passing it on: a GIF,
    /// or an image over the limits.
    pub fn reencoded_by_codex(self) -> bool {
        self.format == ImageFormat::Gif
            || openai_size(self.width, self.height) != (self.width, self.height)
    }
}

/// The bytes of a base64 data URL.
fn data_url_bytes(url: &str) -> Option<Vec<u8>> {
    let (header, encoded) = url.strip_prefix("data:")?.split_once(',')?;
    header.strip_suffix(";base64")?;
    STANDARD.decode(encoded).ok()
}

/// Fits every image in `items`, user messages' and tool results' alike, to
/// Codex's limits (see the module docs).
pub fn fit_images(items: &mut [Value]) -> Result<()> {
    for item in items {
        let parts = match item.get("type").and_then(Value::as_str) {
            Some("message") => item.get_mut("content"),
            Some("function_call_output") => item.get_mut("output"),
            _ => None,
        };
        let Some(Value::Array(parts)) = parts else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(Value::as_str) != Some("input_image") {
                continue;
            }
            let Some(url) = part.get("image_url").and_then(Value::as_str) else {
                continue;
            };
            if let Some(fitted) = fit(url)? {
                part["image_url"] = Value::String(fitted);
            }
        }
    }
    Ok(())
}

/// The data URL Quip sends for `url`, when it differs.
fn fit(url: &str) -> Result<Option<String>> {
    let bytes = data_url_bytes(url).ok_or_else(unreadable)?;
    let facts = ImageFacts::of_bytes(&bytes).ok_or_else(unreadable)?;
    let (width, height) = openai_size(facts.width, facts.height);
    let fits = (width, height) == (facts.width, facts.height);
    let bytes = match facts.format {
        ImageFormat::Png | ImageFormat::Jpeg => {
            let codec = match facts.format {
                ImageFormat::Png => Codec::Png,
                _ => Codec::Jpeg,
            };
            let decoded =
                image::load_from_memory_with_format(&bytes, codec).map_err(|_| undecodable())?;
            if fits {
                bytes
            } else {
                encode(
                    &decoded.resize_exact(width, height, FilterType::Triangle),
                    facts.format,
                )?
            }
        }
        // Codex re-encodes these itself; the audit checks the result.
        ImageFormat::Gif | ImageFormat::Webp => bytes,
    };
    let fitted = format!(
        "data:{};base64,{}",
        facts.format.media_type(),
        STANDARD.encode(&bytes)
    );
    Ok((fitted != url).then_some(fitted))
}

fn encode(image: &DynamicImage, format: ImageFormat) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let encoded = match format {
        ImageFormat::Jpeg => {
            let rgb = image.to_rgb8();
            JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode_image(&rgb)
        }
        _ => DynamicImage::ImageRgba8(image.to_rgba8())
            .write_to(&mut Cursor::new(&mut out), Codec::Png),
    };
    encoded.map_err(|_| undecodable())?;
    Ok(out)
}

fn unreadable() -> ModelError {
    ModelError::new(
        ErrorKind::InvalidRequest,
        "an image in this conversation isn't a PNG, JPEG, GIF or WebP image the Codex pipe can read",
    )
}

fn undecodable() -> ModelError {
    ModelError::new(
        ErrorKind::InvalidRequest,
        "an image in this conversation doesn't decode, so the Codex pipe won't send it",
    )
}

/// Fails unless every `function_call` in `items` has a later
/// `function_call_output` with its call id, and every output a call before
/// it. Names what is missing by kind, never by content.
pub fn check_pairs(items: &[Value]) -> Result<()> {
    let mut open = HashSet::new();
    let mut called = HashSet::new();
    for item in items {
        let call_id = || item.get("call_id").and_then(Value::as_str).unwrap_or("");
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                open.insert(call_id());
                called.insert(call_id());
            }
            Some("function_call_output") => {
                if !called.contains(call_id()) {
                    return Err(orphan("a tool result without its call"));
                }
                open.remove(call_id());
            }
            _ => {}
        }
    }
    if open.is_empty() {
        Ok(())
    } else {
        Err(orphan("a tool call without its result"))
    }
}

fn orphan(what: &str) -> ModelError {
    ModelError::new(
        ErrorKind::InvalidRequest,
        format!(
            "the conversation holds {what}, which Codex would change, so the Codex pipe won't send it"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use serde_json::json;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 7, 255])
        });
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut out), Codec::Png)
            .unwrap();
        out
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            width,
            height,
            Rgba([9, 99, 199, 255]),
        ));
        encode(&image, ImageFormat::Jpeg).unwrap()
    }

    fn url(media_type: &str, bytes: &[u8]) -> String {
        format!("data:{media_type};base64,{}", STANDARD.encode(bytes))
    }

    fn user_image(url: &str) -> Value {
        json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "look"},
            {"type": "input_image", "image_url": url, "detail": "auto"},
        ]})
    }

    fn image_url(item: &Value) -> &str {
        item["content"][1]["image_url"].as_str().unwrap()
    }

    #[test]
    fn images_within_the_limits_pass_unchanged_under_their_own_type() {
        let small = png(40, 30);
        let mut items = vec![user_image(&url("image/png", &small))];
        let before = items.clone();
        fit_images(&mut items).unwrap();
        assert_eq!(items, before);
        // Labelled as JPEG, but PNG bytes: Codex would relabel it.
        let mut items = vec![user_image(&url("image/jpeg", &small))];
        fit_images(&mut items).unwrap();
        assert_eq!(image_url(&items[0]), url("image/png", &small));
    }

    #[test]
    fn large_png_and_jpeg_images_are_resized_to_codex_size() {
        for (bytes, format) in [
            (png(3000, 1000), ImageFormat::Png),
            (jpeg(1800, 1800), ImageFormat::Jpeg),
        ] {
            let mut items = vec![user_image(&url(format.media_type(), &bytes))];
            fit_images(&mut items).unwrap();
            let facts = ImageFacts::of(image_url(&items[0])).unwrap();
            let original = ImageFacts::of_bytes(&bytes).unwrap();
            assert_eq!(facts.format, format);
            assert_eq!(
                (facts.width, facts.height),
                openai_size(original.width, original.height)
            );
            assert!(!facts.reencoded_by_codex(), "Codex passes it on");
        }
    }

    #[test]
    fn tool_result_images_are_fitted_too() {
        let bytes = png(2100, 50);
        let mut items = vec![
            json!({"type": "function_call_output", "call_id": "c", "output": [
                {"type": "input_image", "image_url": url("image/png", &bytes), "detail": "auto"},
            ]}),
        ];
        fit_images(&mut items).unwrap();
        let facts = ImageFacts::of(items[0]["output"][0]["image_url"].as_str().unwrap()).unwrap();
        assert_eq!(facts.width, 2048);
    }

    #[test]
    fn unreadable_images_fail_before_anything_is_sent() {
        for bytes in [&b"not an image at all"[..], b"\x89PNG\r\n\x1a\nbroken"] {
            let mut items = vec![user_image(&url("image/png", bytes))];
            let error = fit_images(&mut items).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidRequest);
            assert!(error.message.contains("image"), "{}", error.message);
        }
    }

    #[test]
    fn codex_reencodes_gifs_as_png_and_large_images_at_the_fitted_size() {
        let gif = ImageFacts {
            format: ImageFormat::Gif,
            width: 10,
            height: 10,
        };
        assert!(gif.reencoded_by_codex());
        assert_eq!(gif.as_codex_sends().format, ImageFormat::Png);
        let webp = ImageFacts {
            format: ImageFormat::Webp,
            width: 4096,
            height: 1024,
        };
        assert!(webp.reencoded_by_codex());
        let sent = webp.as_codex_sends();
        assert_eq!(
            (sent.format, sent.width, sent.height),
            (ImageFormat::Webp, 2048, 512)
        );
    }

    #[test]
    fn calls_and_outputs_must_pair() {
        let call = |id: &str| json!({"type": "function_call", "call_id": id, "name": "read", "arguments": "{}"});
        let output =
            |id: &str| json!({"type": "function_call_output", "call_id": id, "output": "ok"});
        assert!(check_pairs(&[call("a"), call("b"), output("b"), output("a")]).is_ok());
        let unanswered = check_pairs(&[call("a"), call("b"), output("a")]).unwrap_err();
        assert!(
            unanswered
                .message
                .contains("a tool call without its result")
        );
        let stray = check_pairs(&[output("a"), call("a")]).unwrap_err();
        assert!(stray.message.contains("a tool result without its call"));
        assert_eq!(stray.kind, ErrorKind::InvalidRequest);
    }
}
