//! Client-side preparation of user messages and their content-addressed uploads.

mod files;
#[doc(hidden)]
pub mod markers;

use crate::{Result, RuntimeError};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_types::*;
use sha2::{Digest, Sha256};
use std::{fmt, sync::Arc};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct UserPrompt {
    pub text: String,
    pub attachments: Vec<Attachment>,
    // Positional file contents and piped data preceding an explicit prompt.
    prefix_len: usize,
    // Only the positional file reader can identify the embedded @file
    // bytes. They are ordinary source data, even when a file documents
    // private prompt syntax. Never infer this range from markup in text.
    files: Option<Box<PositionalFiles>>,
}

// The prompt text is public and editable. Offsets alone do not prove that
// the original, validated file headers and contents are still present.
#[derive(Clone, PartialEq, Eq)]
struct PositionalFiles {
    range: std::ops::Range<usize>,
    digest: [u8; 32],
}

impl PositionalFiles {
    fn captured(text: &str) -> Box<Self> {
        Box::new(Self {
            range: 0..text.len(),
            digest: Sha256::digest(text.as_bytes()).into(),
        })
    }

    fn unchanged(&self, body: &str) -> bool {
        body.get(self.range.clone()).is_some_and(|text| {
            let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
            digest == self.digest
        })
    }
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
        Self::new(text, Vec::new())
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
    /// The local bytes of a staged attachment, until the daemon holds it.
    pub fn pending_bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    pub fn image(label: String, bytes: Vec<u8>) -> Result<Self> {
        if bytes.len() > MAX_UPLOAD_IMAGE_BYTES {
            return Err(RuntimeError::State("attached image exceeds 16 MiB".into()));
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
    pub fn new(text: String, attachments: Vec<Attachment>) -> Self {
        Self {
            text,
            attachments,
            prefix_len: 0,
            files: None,
        }
    }

    /// Prefixes are data. Resolve any slash template against the user's invocation alone.
    pub fn append_invocation(&mut self, invocation: &str) {
        self.prefix_len = self.text.len();
        self.text.push_str(invocation);
    }

    pub fn prepend_stdin(&mut self, stdin: &str) {
        if !self.text.is_empty() {
            self.prefix_len += stdin.len();
        }
        if let Some(files) = &mut self.files {
            files.range.start += stdin.len();
            files.range.end += stdin.len();
        }
        self.text.insert_str(0, stdin);
    }

    pub fn starts_with_attachment(text: &str, attachments: &[Attachment]) -> bool {
        attachments
            .iter()
            .any(|file| file.item.starts(text.trim_start()))
    }

    pub fn input_prefix(&self) -> &str {
        self.text.get(..self.prefix_len).unwrap_or_default()
    }

    /// Restore the CLI file and stdin boundary if the editor retained that prefix.
    pub fn restore_prefix(&mut self, prefix: &str) {
        // Recovery restores a template boundary, never file provenance.
        self.files = None;
        if self.text.starts_with(prefix) {
            self.prefix_len = prefix.len();
        }
    }

    pub fn template_input(&self) -> Option<&str> {
        let input = self.text.get(self.prefix_len..)?.trim_start();
        (input.starts_with('/') && !Self::starts_with_attachment(input, &self.attachments))
            .then_some(input)
    }

    /// Check direct user input before invoking a template or uploading data.
    /// Explicit @files and attachment payloads are data. Piped text is input,
    /// including a marker spanning the join with a command-line argument.
    pub fn validate_ordinary_input(&self) -> Result<()> {
        self.validate_limits()?;
        self.check_markers(&self.text)
    }

    /// Check an original launch before the terminal stages it. Ordinary
    /// editor text and restored drafts must still be checked in full.
    pub fn blocked_launch_input(&self) -> bool {
        self.check_markers(&self.text).is_err()
    }

    fn check_markers(&self, body: &str) -> Result<()> {
        let blocked = match &self.files {
            Some(files) => {
                !files.unchanged(body)
                    || self.prefix_len < files.range.end
                    || markers::marked(&body[..files.range.start])
                    || markers::marked(&body[files.range.end..])
            }
            None => markers::marked(body),
        };
        if blocked {
            return Err(RuntimeError::State(markers::BLOCKED.into()));
        }
        Ok(())
    }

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

    /// Freeze the template result after any positional files or piped input.
    pub fn expand_body(&self, expanded: &str) -> Result<String> {
        let prefix = self.input_prefix();
        if prefix.len().saturating_add(expanded.len()) > MAX_STORED_TEXT_BYTES {
            return Err(RuntimeError::State(
                "expanded prompt and its inputs exceed 4 MiB".into(),
            ));
        }
        // Check the final text so a marker assembled at the boundary with
        // piped input is rejected before the first upload.
        let body = format!("{prefix}{expanded}");
        self.check_markers(&body)?;
        Ok(body)
    }

    /// A queued address must stay inline to be recognized before delivery.
    /// Reserve room in the 1 MiB queue record for both forms, escaped
    /// labels and metadata.
    pub fn fits_inline_queue(text: &str) -> bool {
        const LIMIT: usize = 256 * 1024;
        text.len() <= LIMIT && serde_json::to_vec(text).is_ok_and(|json| json.len() <= LIMIT)
    }

    /// Freeze both forms separately so an edit recovers the invocation and
    /// delivery never runs a changed template. Upload before queueing.
    pub fn prepare_queued(
        &self,
        kind: QueuedInputKind,
        expanded: Option<&str>,
    ) -> Result<(QueuedInput, Vec<PromptUpload>)> {
        // A queued draft is editable. It cannot inherit authority from
        // an earlier positional file capture.
        self.validate_limits()?;
        if markers::marked(&self.text) || expanded.is_some_and(markers::marked) {
            return Err(RuntimeError::State(markers::BLOCKED.into()));
        }
        let mut uploads: Vec<_> = self
            .attachments
            .iter()
            .filter_map(|file| {
                Some(PromptUpload {
                    reference: file.item.source.clone(),
                    bytes: Arc::clone(file.bytes.as_ref()?),
                })
            })
            .collect();
        let mut body = |text: &str| -> Result<QueuedBody> {
            if text.len() > MAX_STORED_TEXT_BYTES {
                return Err(RuntimeError::State(
                    "queued text exceeds the input limit".into(),
                ));
            }
            if Self::fits_inline_queue(text) {
                return Ok(text.into());
            }
            let source = reference(text.as_bytes(), "text/plain");
            if !uploads.iter().any(|upload| upload.reference == source) {
                uploads.push(PromptUpload {
                    reference: source.clone(),
                    bytes: Arc::from(text.as_bytes()),
                });
            }
            Ok(QueuedBody::Stored {
                source: Box::new(source),
                preview: QueuedBody::preview(text),
            })
        };
        let input = QueuedInput {
            id: NodeId::new(),
            kind,
            text: body(&self.text)?,
            expanded: expanded.map(body).transpose()?,
            attachments: self
                .attachments
                .iter()
                .map(|file| file.item.clone())
                .collect(),
        };
        Ok((input, uploads))
    }

    pub fn prepare(&self) -> Result<(Message, Vec<PromptUpload>)> {
        self.prepare_with_text(None)
    }

    pub fn prepare_with_text(
        &self,
        expanded: Option<&str>,
    ) -> Result<(Message, Vec<PromptUpload>)> {
        self.validate_ordinary_input()?;
        let body = match expanded {
            Some(expanded) => std::borrow::Cow::Owned(self.expand_body(expanded)?),
            None => std::borrow::Cow::Borrowed(self.text.as_str()),
        };
        let mut uploads = Vec::new();
        let mut message = Message::text(Role::User, body.as_ref());
        // Escaped text can greatly exceed its original size in a journal record.
        if body.len() > 256 * 1024 || serde_json::to_vec(&message)?.len() > 900_000 {
            let source = reference(body.as_bytes(), "text/plain");
            uploads.push(PromptUpload {
                reference: source.clone(),
                bytes: Arc::from(body.as_bytes()),
            });
            let mut end = MAX_TEXT_BLOB_PREVIEW_BYTES.min(body.len());
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            message.content = vec![ContentBlock::TextBlob {
                source,
                preview: body[..end].into(),
                kind: TextBlobKind::Text,
                seal: None,
                item: None,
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
    fn ordinary_prompts_refuse_markers_before_storing_or_queueing() {
        for text in [
            "/secret",
            "/secret synthetic-value",
            "note /secret\u{feff}synthetic-value",
            "note secret`synthetic-value`",
            "secret```first\nsecond```",
            "secr\x1b[0met`synthetic-value`",
        ] {
            let prompt = UserPrompt::from(text);
            for error in [
                prompt.validate_ordinary_input().err(),
                prompt.prepare().err(),
                prompt.prepare_queued(QueuedInputKind::Steering, None).err(),
            ] {
                assert!(
                    matches!(error, Some(RuntimeError::State(ref msg)) if msg == markers::BLOCKED)
                );
            }
        }
        for text in [
            "a secret",
            "/secrets item",
            "/secret.txt",
            "docs/secret/file",
        ] {
            assert!(UserPrompt::from(text).prepare().is_ok());
        }
    }

    #[test]
    fn piped_and_expanded_markers_are_checked_at_the_join() {
        let mut prompt = UserPrompt::from("ret`demo`");
        prompt.prepend_stdin("sec");
        assert!(prompt.validate_ordinary_input().is_err());

        let mut command = UserPrompt::from("/review");
        command.prepend_stdin("secr");
        assert!(command.validate_ordinary_input().is_ok());
        assert!(command.prepare_with_text(Some("et`demo`")).is_err());
        assert!(command.expand_body("et`demo`").is_err());
        assert!(
            command
                .prepare_queued(QueuedInputKind::FollowUp, Some("secret`demo`"))
                .is_err()
        );
        assert!(command.prepare_with_text(Some("et recipe")).is_ok());
    }

    #[test]
    fn file_contents_are_data_and_never_an_escape_for_user_input() {
        let root = tempdir().unwrap();
        let path = PathBuf::from("source.rs");
        fs::write(
            root.path().join(&path),
            "// Example: /secret fake\n// secret`demo`",
        )
        .unwrap();
        let mut source = UserPrompt::with_files(&[path], root.path()).unwrap();
        assert!(source.prepare().is_ok());
        assert!(
            source
                .prepare_queued(QueuedInputKind::FollowUp, None)
                .is_err()
        );
        let mut edited = source.clone();
        edited.text = edited.text.replace("demo", "edit");
        assert!(edited.validate_ordinary_input().is_err());
        let mut recovered = source.clone();
        recovered.restore_prefix(source.input_prefix());
        assert!(recovered.validate_ordinary_input().is_err());
        let mut explicit = source.clone();
        explicit.append_invocation("/secret fake");
        assert!(explicit.validate_ordinary_input().is_err());
        let mut piped = source.clone();
        piped.prepend_stdin("/secret fake");
        assert!(piped.validate_ordinary_input().is_err());
        source.append_invocation("/review");
        source.prepend_stdin("Read the files\n");
        assert!(source.prepare_with_text(Some("Inspect source")).is_ok());
        assert!(source.prepare_with_text(Some("secret`demo`")).is_err());
        assert!(
            UserPrompt::from("<file name='sample'>secret`demo`</file>")
                .prepare()
                .is_err()
        );
    }

    #[test]
    fn positional_filenames_are_checked_before_lookup_and_diagnostics() {
        let root = tempdir().unwrap();
        for name in ["secret fixture", "example-secret`demo`.rs", "secret"] {
            let error = UserPrompt::with_files(&[PathBuf::from(name)], root.path()).unwrap_err();
            assert!(matches!(error, RuntimeError::State(ref msg) if msg == markers::BLOCKED));
        }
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
        let prompt = UserPrompt::new("inspect".into(), attachments);
        assert!(prompt.prepare().is_err());
    }
}

#[cfg(test)]
mod queued_text_tests {
    use super::*;

    #[test]
    fn old_inline_queue_json_stays_identical_and_large_bodies_are_uploaded_once() {
        let (small, uploads) = UserPrompt::from("hello")
            .prepare_queued(QueuedInputKind::Steering, None)
            .unwrap();
        assert!(uploads.is_empty());
        let previous = serde_json::json!({"id":small.id,"kind":small.kind,"text":"hello"});
        assert_eq!(serde_json::to_value(&small).unwrap(), previous);
        assert_eq!(
            serde_json::from_value::<QueuedInput>(previous).unwrap(),
            small
        );
        let escaped = "\u{0001}".repeat(200_000);
        let prompt = UserPrompt::from(escaped.as_str());
        let (large, uploads) = prompt
            .prepare_queued(QueuedInputKind::Steering, Some(&escaped))
            .unwrap();
        assert_eq!(uploads.len(), 1);
        assert_eq!(large.text.byte_length(), escaped.len() as u64);
        assert!(large.text.complete().is_none());
        assert_eq!(large.expanded.as_ref(), Some(&large.text));
        assert!(serde_json::to_vec(&large).unwrap().len() < 4096);
    }
}
