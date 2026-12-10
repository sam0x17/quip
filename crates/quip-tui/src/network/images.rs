//! Image sizes for Pi's tool-result fallback text, read from the start of each stored image.

use super::{Update, Worker};
use crate::TuiError;
use quip_runtime::RuntimeError;
use quip_types::{
    BlobRef, ClientAction, MAX_BLOB_CHUNK_BYTES, ServerResult,
    image::{ImageDimensions, read_image_dimensions},
    image_media_type,
};
use std::io::Cursor;

impl Worker {
    /// Read the first chunk of each image, at most 64 KiB, and report the dimensions its header
    /// names. A JPEG whose frame header lies beyond that chunk names none, as does a read the
    /// daemon refuses. A failed connection ends the batch without reporting the image it was
    /// reading or those after it.
    pub(super) async fn image_dimensions(&mut self, sources: Vec<BlobRef>) {
        let mut read = Vec::with_capacity(sources.len());
        for source in sources {
            let Ok(dimensions) = self.image_header(&source).await else {
                break;
            };
            read.push((source.sha256, dimensions));
        }
        self.emit(Update::ImageDimensions(read)).await;
    }

    /// `Err` means the connection failed rather than the daemon refusing the read.
    async fn image_header(&mut self, source: &BlobRef) -> Result<Option<ImageDimensions>, ()> {
        let length = source.byte_length.min(u64::from(MAX_BLOB_CHUNK_BYTES)) as u32;
        if length == 0 {
            return Ok(None);
        }
        let result = self
            .ask(ClientAction::ReadBlob {
                reference: source.clone(),
                offset: 0,
                length,
            })
            .await;
        match result {
            Ok(ServerResult::BlobChunk {
                reference,
                offset: 0,
                bytes,
            }) if reference == *source && bytes.len() == length as usize => {
                Ok(header_dimensions(&source.media_type, &bytes))
            }
            Ok(_) | Err(TuiError::Runtime(RuntimeError::Remote(_))) => Ok(None),
            Err(_) => Err(()),
        }
    }
}

/// Pi reads the header of the format the media type names, so bytes of another format name no
/// dimensions.
fn header_dimensions(media_type: &str, bytes: &[u8]) -> Option<ImageDimensions> {
    if image_media_type(bytes) != Some(media_type) {
        return None;
    }
    read_image_dimensions(Cursor::new(bytes))
}
