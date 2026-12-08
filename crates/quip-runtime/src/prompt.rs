//! Client-side preparation of user messages and their content-addressed uploads.

mod files;

use crate::{Result, RuntimeError};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_types::*;
use sha2::{Digest, Sha256};
use std::{fmt, sync::Arc};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct UserPrompt {
    pub text: String,
    pub attachments: Vec<Attachment>,
}

impl fmt::Debug for UserPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserPrompt")
            .field("text_bytes", &self.text.len())
            .field("attachment_count", &self.attachments.len())
            .finish()
    }
}

impl From<String> for UserPrompt {
    fn from(text: String) -> Self {
        Self {
            text,
            attachments: Vec::new(),
        }
    }
}

impl From<&str> for UserPrompt {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Attachment {
    pub item: InputAttachment,
    bytes: Option<Arc<[u8]>>,
}

impl Attachment {
    pub fn image(label: String, bytes: Vec<u8>) -> Result<Self> {
        if bytes.len() > MAX_UPLOAD_IMAGE_BYTES {
            return Err(RuntimeError::State("attached image exceeds 4 MiB".into()));
        }
        let media_type = image_media_type(&bytes)
            .ok_or_else(|| RuntimeError::State("expected a PNG, JPEG, GIF or WebP image".into()))?;
        Ok(Self {
            item: InputAttachment {
                label,
                source: reference(&bytes, media_type),
            },
            bytes: Some(bytes.into()),
        })
    }

    pub fn text(label: String, text: String) -> Self {
        Self {
            item: InputAttachment {
                label,
                source: reference(text.as_bytes(), "text/plain"),
            },
            bytes: Some(text.into_bytes().into()),
        }
    }

    /// Reuse an upload already journaled in this chat (for example, a dequeued prompt).
    pub fn stored(item: InputAttachment) -> Self {
        Self { item, bytes: None }
    }
}

#[derive(Clone)]
pub struct PromptUpload {
    pub reference: BlobRef,
    bytes: Arc<[u8]>,
}

impl PromptUpload {
    pub fn action(&self) -> ClientAction {
        let base64 = STANDARD.encode(&self.bytes);
        if self.reference.media_type == "text/plain" {
            ClientAction::StoreTextBlob { base64 }
        } else {
            ClientAction::StoreImageBlob { base64 }
        }
    }

    pub fn check(&self, response: &ServerResult) -> Result<()> {
        if matches!(response, ServerResult::StoredBlob(reference) if reference == &self.reference) {
            Ok(())
        } else {
            Err(RuntimeError::State(
                "daemon returned an incorrect attachment receipt".into(),
            ))
        }
    }
}

fn reference(bytes: &[u8], media_type: &str) -> BlobRef {
    BlobRef {
        sha256: Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        byte_length: bytes.len() as u64,
        media_type: media_type.into(),
    }
}

impl UserPrompt {
    pub fn validate_limits(&self) -> Result<()> {
        if self.text.len() > MAX_STORED_TEXT_BYTES {
            return Err(RuntimeError::State(
                "prompt exceeds the 4 MiB input limit".into(),
            ));
        }
        if self.attachments.len() > MAX_PROMPT_IMAGES
            || self
                .attachments
                .iter()
                .try_fold(0u64, |sum, image| {
                    sum.checked_add(image.item.source.byte_length)
                })
                .is_none_or(|sum| sum > MAX_PROMPT_IMAGE_BYTES as u64)
        {
            return Err(RuntimeError::State(
                "attachments exceed the limit of 16 files or 32 MiB per prompt".into(),
            ));
        }
        Ok(())
    }

    pub fn prepare(&self) -> Result<(Message, Vec<PromptUpload>)> {
        self.validate_limits()?;
        let mut uploads = Vec::new();
        let mut message = Message::text(Role::User, &self.text);
        // Escaped text can greatly exceed its original size in a journal record.
        if self.text.len() > 256 * 1024 || serde_json::to_vec(&message)?.len() > 900_000 {
            let source = reference(self.text.as_bytes(), "text/plain");
            uploads.push(PromptUpload {
                reference: source.clone(),
                bytes: Arc::from(self.text.as_bytes()),
            });
            let mut end = MAX_TEXT_BLOB_PREVIEW_BYTES.min(self.text.len());
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
            message.content = vec![ContentBlock::TextBlob {
                source,
                preview: self.text[..end].into(),
                kind: TextBlobKind::Text,
            }];
        }
        for image in &self.attachments {
            if let Some(bytes) = &image.bytes {
                uploads.push(PromptUpload {
                    reference: image.item.source.clone(),
                    bytes: Arc::clone(bytes),
                });
            }
            message.content.push(image.item.block());
        }
        Ok((message, uploads))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};
    use tempfile::tempdir;

    #[test]
    fn file_arguments_embed_utf8_and_images_with_stable_references() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a λ.txt"), "\u{feff}hello\n").unwrap();
        fs::write(root.path().join("pic.png"), b"\x89PNG\r\n\x1a\nfixture").unwrap();
        let prompt = UserPrompt::with_files(
            &[PathBuf::from("a λ.txt"), PathBuf::from("pic.png")],
            root.path(),
        )
        .unwrap();
        assert!(prompt.text.contains("a λ.txt\">\nhello\n\n</file>"));
        assert_eq!(prompt.attachments.len(), 1);
        assert_eq!(prompt.attachments[0].item.source.media_type, "image/png");
        let (message, uploads) = prompt.prepare().unwrap();
        assert!(matches!(
            message.content.as_slice(),
            [ContentBlock::Text { .. }, ContentBlock::Image { .. }]
        ));
        assert_eq!(uploads.len(), 1);
        assert!(matches!(
            uploads[0].action(),
            ClientAction::StoreImageBlob { .. }
        ));
        let mut wrong = uploads[0].reference.clone();
        wrong.sha256.replace_range(..2, "ZZ");
        assert!(uploads[0].check(&ServerResult::StoredBlob(wrong)).is_err());
    }

    #[test]
    fn path_error_does_not_partially_return_a_prompt() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("ok"), "ok").unwrap();
        let error = UserPrompt::with_files(
            &[PathBuf::from("ok"), PathBuf::from("missing")],
            root.path(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("missing"));
    }

    #[test]
    fn image_count_is_bounded() {
        let attachments = (0..17)
            .map(|index| {
                Attachment::image(format!("[{index}]"), b"\x89PNG\r\n\x1a\nx".to_vec()).unwrap()
            })
            .collect();
        let prompt = UserPrompt {
            text: "inspect".into(),
            attachments,
        };
        assert!(prompt.prepare().is_err());
    }
}
