//! Tool-result images: their sizes for the upstream fallback text, read from the start of each
//! stored image, and whole images for the terminal to draw.

use super::{Update, Worker};
use crate::{TuiError, terminal_caps::ImageProtocol};
use quip_runtime::RuntimeError;
use quip_types::{
    BlobRef, ClientAction, MAX_BLOB_CHUNK_BYTES, MAX_UPLOAD_IMAGE_BYTES, ServerResult,
    image::{ImageDimensions, read_image_dimensions},
    image_media_type,
};
use std::{io::Cursor, sync::Arc};

/// Lost connections in a row, with no image read between them, after which the image being read
/// is given up: reported without dimensions, or as an image that cannot be drawn.
const LOST_CONNECTIONS: u8 = 3;

/// Images that a lost connection left unread.
#[derive(Debug, Default)]
pub(super) struct Unread {
    /// The images of a batch whose headers are still to be read.
    sources: Vec<BlobRef>,
    lost: u8,
    /// The image whose whole read lost its connection, and the protocol it is read for.
    whole: Option<(BlobRef, ImageProtocol)>,
    /// Lost connections in a row while reading whole images.
    whole_lost: u8,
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

    /// Read a stored image in chunks and make it ready for `protocol` on a blocking thread,
    /// which reports it, so the worker goes on with other actions meanwhile. An image larger
    /// than an upload may be, a read the daemon refuses and bytes that do not match the stored
    /// length are reported as images that cannot be drawn. A lost connection reports nothing:
    /// the image is kept for [`Self::retry_image_fetch`], which reads it again once a poll has
    /// reached the daemon, and is reported as one that cannot be drawn after the third loss in
    /// a row. The client asks for one image at a time, so it waits for that report rather than
    /// asking again while the daemon is away.
    pub(super) async fn fetch_image(&mut self, source: BlobRef, protocol: ImageProtocol) {
        let sha256 = source.sha256.clone();
        let read = self.read_whole_blob(&source).await;
        if read.is_err() {
            self.unread_images.whole_lost += 1;
            if self.unread_images.whole_lost < LOST_CONNECTIONS {
                self.unread_images.whole = Some((source, protocol));
                return;
            }
        }
        self.unread_images.whole_lost = 0;
        let bytes = match read {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(reason)) => {
                self.emit(Update::ImageFetched(sha256, protocol, Err(reason)))
                    .await;
                return;
            }
            Err(()) => {
                let reason = "the connection to the daemon was lost while reading the image";
                self.emit(Update::ImageFetched(sha256, protocol, Err(reason.into())))
                    .await;
                return;
            }
        };
        let updates = self.updates.clone();
        tokio::spawn(async move {
            let media_type = source.media_type.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                crate::images::prepare(&media_type, &bytes, protocol)
            })
            .await
            .unwrap_or_else(|_| Err("the image could not be made ready".into()))
            .map(Arc::new);
            let _ = updates
                .send(Update::ImageFetched(sha256, protocol, prepared))
                .await;
        });
    }

    /// Read the whole image a lost connection left, once a poll has reached the daemon again.
    pub(super) async fn retry_image_fetch(&mut self) {
        if self.client.is_some()
            && let Some((source, protocol)) = self.unread_images.whole.take()
        {
            self.fetch_image(source, protocol).await;
        }
    }

    /// The whole blob, or why it cannot be had. `Err` means the connection failed.
    async fn read_whole_blob(&mut self, source: &BlobRef) -> Result<Result<Vec<u8>, String>, ()> {
        let Ok(length) = usize::try_from(source.byte_length) else {
            return Ok(Err("the image is too large".into()));
        };
        if length > MAX_UPLOAD_IMAGE_BYTES {
            return Ok(Err(format!(
                "the image is larger than {} MiB",
                MAX_UPLOAD_IMAGE_BYTES / (1024 * 1024)
            )));
        }
        let mut bytes = Vec::with_capacity(length);
        while bytes.len() < length {
            let chunk = (length - bytes.len()).min(MAX_BLOB_CHUNK_BYTES as usize) as u32;
            let result = self
                .ask(ClientAction::ReadBlob {
                    reference: source.clone(),
                    offset: bytes.len() as u64,
                    length: chunk,
                })
                .await;
            match result {
                Ok(ServerResult::BlobChunk {
                    reference,
                    offset,
                    bytes: read,
                }) if reference == *source
                    && offset == bytes.len() as u64
                    && read.len() == chunk as usize =>
                {
                    bytes.extend_from_slice(&read);
                }
                Ok(_) => return Ok(Err("the daemon sent another part of the image".into())),
                Err(TuiError::Runtime(RuntimeError::Remote(error))) => {
                    return Ok(Err(error.message));
                }
                Err(_) => return Err(()),
            }
        }
        Ok(Ok(bytes))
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
