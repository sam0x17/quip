//! Image sizes for the upstream tool-result fallback text, read from the start of each stored image.

use super::{Update, Worker};
use crate::TuiError;
use quip_runtime::RuntimeError;
use quip_types::{
    BlobRef, ClientAction, MAX_BLOB_CHUNK_BYTES, ServerResult,
    image::{ImageDimensions, read_image_dimensions},
    image_media_type,
};
use std::io::Cursor;

/// Lost connections in a row, with no image read between them, after which the image being read
/// is reported without dimensions.
const LOST_CONNECTIONS: u8 = 3;

/// Images of a batch that a lost connection left unread.
#[derive(Debug, Default)]
pub(super) struct Unread {
    sources: Vec<BlobRef>,
    lost: u8,
}

impl Worker {
    /// Read the first chunk of each image, at most 64 KiB, and report the dimensions its header
    /// names. A JPEG whose frame header lies beyond that chunk names none, as does a read the
    /// daemon refuses. A lost connection keeps the image it was reading and those after it for
    /// [`Self::retry_image_dimensions`], so every image the client asked for is reported once.
    pub(super) async fn image_dimensions(&mut self, sources: Vec<BlobRef>) {
        let mut pending = std::mem::take(&mut self.unread_images.sources);
        pending.extend(sources);
        let mut pending = pending.into_iter();
        let mut read = Vec::new();
        while let Some(source) = pending.next() {
            match self.image_header(&source).await {
                Ok(dimensions) => {
                    self.unread_images.lost = 0;
                    read.push((source.sha256, dimensions));
                }
                Err(()) => {
                    self.unread_images.lost += 1;
                    if self.unread_images.lost < LOST_CONNECTIONS {
                        self.unread_images.sources.push(source);
                    } else {
                        self.unread_images.lost = 0;
                        read.push((source.sha256, None));
                    }
                    self.unread_images.sources.extend(pending);
                    break;
                }
            }
        }
        if !read.is_empty() {
            self.emit(Update::ImageDimensions(read)).await;
        }
    }

    /// Read the images a lost connection left, once a poll has reached the daemon again.
    pub(super) async fn retry_image_dimensions(&mut self) {
        if self.client.is_some() && !self.unread_images.sources.is_empty() {
            self.image_dimensions(Vec::new()).await;
        }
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

/// Upstream reads the header of the format the media type names, so bytes of another format name no
/// dimensions.
fn header_dimensions(media_type: &str, bytes: &[u8]) -> Option<ImageDimensions> {
    if image_media_type(bytes) != Some(media_type) {
        return None;
    }
    read_image_dimensions(Cursor::new(bytes))
}
