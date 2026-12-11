//! Storing imported text and images the same way for every importer.

use base64::{Engine, engine::general_purpose::STANDARD};
use quip_store::{BlobStore, StoreError};
use quip_types::{ContentBlock, MAX_TEXT_BLOB_PREVIEW_BYTES, TextBlobKind, image_media_type};

/// Why an imported image was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageRejection {
    TooLarge,
    InvalidBase64,
    Signature,
}

impl ImageRejection {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::TooLarge => "image exceeds the provider size limit",
            Self::InvalidBase64 => "image data is not valid base64",
            Self::Signature => "unsupported image MIME type or mismatching signature",
        }
    }
}

/// Text up to the preview limit inline; longer text as a blob with a
/// preview cut at a character boundary.
pub(crate) fn text_or_blob(
    blobs: &BlobStore,
    text: &str,
    kind: TextBlobKind,
) -> Result<ContentBlock, StoreError> {
    if text.len() <= MAX_TEXT_BLOB_PREVIEW_BYTES {
        return Ok(match kind {
            TextBlobKind::Text => ContentBlock::text(text),
            TextBlobKind::Thinking => ContentBlock::thinking(text),
        });
    }
    let mut end = MAX_TEXT_BLOB_PREVIEW_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let source = blobs.put(text.as_bytes(), "text/plain", text.len() as u64)?;
    Ok(ContentBlock::TextBlob {
        source,
        preview: text[..end].into(),
        kind,
        seal: None,
        item: None,
    })
}

/// Decodes base64 image data and stores it when it is within `maximum`
/// bytes and its signature matches the declared media type.
pub(crate) fn admit_image(
    blobs: &BlobStore,
    media_type: &str,
    data: &str,
    maximum: usize,
) -> Result<Result<ContentBlock, ImageRejection>, StoreError> {
    if data.len() > maximum.div_ceil(3) * 4 {
        return Ok(Err(ImageRejection::TooLarge));
    }
    let Ok(bytes) = STANDARD.decode(data) else {
        return Ok(Err(ImageRejection::InvalidBase64));
    };
    if bytes.len() > maximum {
        return Ok(Err(ImageRejection::TooLarge));
    }
    if image_media_type(&bytes) != Some(media_type) {
        return Ok(Err(ImageRejection::Signature));
    }
    let source = blobs.put(bytes.as_slice(), media_type, maximum as u64)?;
    Ok(Ok(ContentBlock::Image { source }))
}
