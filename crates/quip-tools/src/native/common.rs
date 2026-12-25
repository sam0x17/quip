use super::{ArtifactSink, Cancellation, CaptureEdges, ToolContext, ToolLimits};
use crate::{ToolError, ToolResult};
use quip_types::{BlobRef, ContentBlock, ToolDisplay};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufWriter, Cursor, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) fn check_cancelled(cancellation: &Cancellation) -> Result<(), ToolError> {
    if cancellation.is_cancelled() {
        Err(ToolError::Cancelled)
    } else {
        Ok(())
    }
}

/// Only native reads accept the explicit locations advertised for resource
/// overrides. The editor, shell and normal `~/` paths keep their meaning.
pub(crate) fn resolve_read_path(context: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    let resource = path.strip_prefix('@').unwrap_or(path);
    if resource.starts_with("quip-resource://") {
        return crate::ResourceLabels::from_snapshot(&context.environment, &context.cwd)
            .resolve(resource)
            .ok_or_else(|| {
                ToolError::Invalid("resource location unavailable in this chat".into())
            });
    }
    resolve_path(context, path)
}

pub(crate) fn resolve_path(context: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    let path = path.strip_prefix('@').unwrap_or(path);
    if path.starts_with("quip-resource://") {
        return Err(ToolError::Invalid(
            "resource locations are read-only".into(),
        ));
    }
    if path.is_empty() || path.contains('\0') {
        return Err(ToolError::Invalid(
            "path must be nonempty and contain no NUL".into(),
        ));
    }
    if path == "~" || path.starts_with("~/") {
        let home = context
            .environment
            .iter()
            .find(|(key, _)| key == "HOME")
            .map(|(_, value)| PathBuf::from(value))
            .ok_or_else(|| {
                ToolError::Invalid("HOME is missing from this chat's environment".into())
            })?;
        let home = if home.is_absolute() {
            home
        } else {
            context.cwd.join(home)
        };
        return Ok(if path == "~" {
            home
        } else {
            home.join(&path[2..])
        });
    }
    let path = Path::new(path);
    Ok(if path.is_absolute() {
        path.into()
    } else {
        context.cwd.join(path)
    })
}

/// The `display` object of a result's structured content.
pub(crate) fn display(facts: ToolDisplay) -> Value {
    serde_json::to_value(facts).unwrap_or_default()
}

#[derive(Clone, Copy)]
pub(crate) enum DisplayMode {
    Head,
    Tail,
}

enum CaptureBuffer {
    /// Buffered: a patch arrives a few bytes at a time, and a system call for
    /// each made a long edit take seconds on a busy machine.
    File(BufWriter<File>),
    Memory(Cursor<Vec<u8>>),
}

impl CaptureBuffer {
    /// Everything written so far, from its start.
    fn reader(&mut self) -> std::io::Result<&mut dyn Read> {
        Ok(match self {
            Self::File(file) => {
                file.flush()?;
                let file = file.get_mut();
                file.rewind()?;
                file
            }
            Self::Memory(buffer) => {
                buffer.set_position(0);
                buffer
            }
        })
    }
}

/// Stage at most max_artifact_bytes of raw output under the sink's storage policy.
pub(crate) struct OutputCapture {
    raw: CaptureBuffer,
    artifacts: Arc<dyn ArtifactSink>,
    display: VecDeque<u8>,
    mode: DisplayMode,
    limits: ToolLimits,
    bytes: u64,
    newlines: u64,
    ends_line: bool,
    limited: bool,
    utf8: Utf8Validation,
}

impl OutputCapture {
    pub(crate) fn new(context: &ToolContext, mode: DisplayMode) -> Result<Self, ToolError> {
        Ok(Self {
            raw: if context.artifacts.keep_capture_in_memory() {
                CaptureBuffer::Memory(Cursor::new(Vec::new()))
            } else {
                CaptureBuffer::File(BufWriter::new(tempfile::tempfile()?))
            },
            artifacts: context.artifacts.clone(),
            display: VecDeque::new(),
            mode,
            limits: context.limits.clone(),
            bytes: 0,
            newlines: 0,
            ends_line: true,
            limited: false,
            utf8: Utf8Validation::default(),
        })
    }

    /// Returns false once the full capture limit is reached. The caller must stop producing output.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<bool, ToolError> {
        let remaining = self.limits.max_artifact_bytes.saturating_sub(self.bytes);
        let count = bytes
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let kept = &bytes[..count];
        match &mut self.raw {
            CaptureBuffer::File(file) => file.write_all(kept)?,
            CaptureBuffer::Memory(buffer) => buffer.write_all(kept)?,
        }
        self.utf8.push(kept);
        self.bytes += count as u64;
        if let Some(&last) = kept.last() {
            self.newlines += kept.iter().filter(|&&byte| byte == b'\n').count() as u64;
            self.ends_line = last == b'\n';
        }
        match self.mode {
            DisplayMode::Head => {
                let remaining = self
                    .limits
                    .max_inline_bytes
                    .saturating_sub(self.display.len());
                self.display.extend(kept.iter().take(remaining).copied());
            }
            DisplayMode::Tail => {
                if kept.len() >= self.limits.max_inline_bytes {
                    self.display.clear();
                    self.display.extend(
                        kept[kept.len() - self.limits.max_inline_bytes..]
                            .iter()
                            .copied(),
                    );
                } else {
                    let remove = self
                        .display
                        .len()
                        .saturating_add(kept.len())
                        .saturating_sub(self.limits.max_inline_bytes);
                    self.display.drain(..remove);
                    self.display.extend(kept.iter().copied());
                }
            }
        }
        self.limited |= count < bytes.len();
        Ok(!self.limited)
    }

    pub(crate) fn captured_bytes(&self) -> u64 {
        self.bytes
    }
    /// Lines in everything captured so far, counting a final unterminated one.
    pub(crate) fn captured_lines(&self) -> u64 {
        self.newlines + u64::from(!self.ends_line)
    }
    pub(crate) fn is_limited(&self) -> bool {
        self.limited
    }

    /// The newest displayed output, at most `max_bytes`, starting at a
    /// character boundary. Invalid UTF-8 is replaced.
    pub(crate) fn tail(&self, max_bytes: usize) -> String {
        let skip = self.display.len().saturating_sub(max_bytes);
        let mut bytes: Vec<u8> = self.display.iter().skip(skip).copied().collect();
        if skip > 0 {
            let start = bytes
                .iter()
                .position(|byte| byte & 0xc0 != 0x80)
                .unwrap_or(bytes.len());
            bytes.drain(..start);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Whether `tail` showing `shown` bytes leaves captured output out.
    pub(crate) fn omits(&self, shown: usize) -> bool {
        // Lossy decoding can expand even an unfinished character to three
        // bytes, hiding a cut at the opposite end of the preview.
        self.bytes > shown as u64
            || self.limited
            || self.utf8.invalid
            || !self.utf8.pending.is_empty()
    }

    /// Write every captured byte to `writer`.
    pub(crate) fn copy_to(&mut self, writer: &mut dyn Write) -> std::io::Result<()> {
        let reader = self.raw.reader()?;
        std::io::copy(reader, writer)?;
        Ok(())
    }

    /// Where captured output is stored, and the most it keeps.
    pub(crate) fn storage(&self) -> (Arc<dyn ArtifactSink>, u64) {
        (self.artifacts.clone(), self.limits.max_artifact_bytes)
    }

    /// Store every captured byte as one artifact.
    pub(crate) fn store_all(&mut self) -> Result<BlobRef, ToolError> {
        self.store_capture(CaptureEdges {
            cut_end: self.limited,
            ..CaptureEdges::default()
        })
    }

    fn store_capture(&mut self, edges: CaptureEdges) -> Result<BlobRef, ToolError> {
        let reader = self.raw.reader()?;
        self.artifacts
            .store_capture(reader, self.limits.max_artifact_bytes, edges)
    }

    pub(crate) fn finish(
        self,
        structured_content: Value,
        is_error: bool,
    ) -> Result<ToolResult, ToolError> {
        self.finish_with_storage(structured_content, is_error, false)
    }

    /// Only a shell with an independently verified stop can retain a failed
    /// receipt when storing the raw output fails. Other callers need the
    /// attachment itself, so they propagate the storage error.
    pub(crate) fn finish_with_storage(
        mut self,
        mut structured_content: Value,
        is_error: bool,
        retain_on_failure: bool,
    ) -> Result<ToolResult, ToolError> {
        let display: Vec<u8> = std::mem::take(&mut self.display).into();
        let invalid_utf8 = self.utf8.invalid || !self.utf8.pending.is_empty();
        let mut visible = display.as_slice();
        if !invalid_utf8 {
            match self.mode {
                DisplayMode::Head => {
                    if let Err(error) = std::str::from_utf8(visible) {
                        visible = &visible[..error.valid_up_to()];
                    }
                }
                DisplayMode::Tail => {
                    while visible.first().is_some_and(|byte| byte & 0xc0 == 0x80) {
                        visible = &visible[1..];
                    }
                }
            }
        }
        let mut text = String::from_utf8_lossy(visible).into_owned();
        let line_count = text.lines().count();
        if line_count > self.limits.max_inline_lines {
            match self.mode {
                DisplayMode::Head => {
                    if let Some((boundary, _)) = text
                        .match_indices('\n')
                        .nth(self.limits.max_inline_lines - 1)
                    {
                        text.truncate(boundary + 1);
                    }
                }
                DisplayMode::Tail => {
                    let skip = line_count - self.limits.max_inline_lines;
                    if let Some((boundary, _)) = text.match_indices('\n').nth(skip - 1) {
                        text = text[boundary + 1..].to_owned();
                    }
                }
            }
        }
        let shortened_bytes = text.len() > self.limits.max_inline_bytes;
        if shortened_bytes {
            match self.mode {
                DisplayMode::Head => {
                    let mut boundary = self.limits.max_inline_bytes;
                    while !text.is_char_boundary(boundary) {
                        boundary -= 1;
                    }
                    text.truncate(boundary);
                }
                DisplayMode::Tail => {
                    let mut start = text.len() - self.limits.max_inline_bytes;
                    while !text.is_char_boundary(start) {
                        start += 1;
                    }
                    text = text[start..].to_owned();
                }
            }
        }
        let truncated = self.bytes > display.len() as u64
            || line_count > self.limits.max_inline_lines
            || shortened_bytes
            || self.limited;
        let mut storage_failed = false;
        let full_output = if truncated || invalid_utf8 {
            let edges = CaptureEdges::captured(&structured_content, self.limited);
            match self.store_capture(edges) {
                Ok(reference) => Some(reference),
                Err(_) if retain_on_failure => {
                    storage_failed = true;
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let display_bytes = text.len();
        let display_lines = text.lines().count();
        let complete_lines = if truncated {
            text.bytes().filter(|&byte| byte == b'\n').count()
        } else {
            display_lines
        };
        let mut content = vec![ContentBlock::text(text)];
        if let Some(reference) = &full_output {
            content.push(ContentBlock::Resource {
                source: reference.clone(),
                description: "Full captured raw output; use read with this blob reference and offset/limit for additional text lines.".into(),
            });
        }
        if !structured_content.is_object() {
            structured_content = serde_json::json!({});
        }
        if storage_failed {
            structured_content["output_complete"] = false.into();
            structured_content["output_store_failed"] = true.into();
            content.push(ContentBlock::text(
                "Quip could not save the raw output. Only the preview is available. Check the command's effects before retrying and continue with the remaining work.",
            ));
        }
        structured_content["captured_bytes"] = self.bytes.into();
        structured_content["display_truncated"] = truncated.into();
        structured_content["output_limit"] = self.limited.into();
        structured_content["invalid_utf8"] = invalid_utf8.into();
        structured_content["display_bytes"] = display_bytes.into();
        structured_content["display_lines"] = display_lines.into();
        structured_content["display_complete_lines"] = complete_lines.into();
        Ok(ToolResult {
            content,
            is_error: is_error || self.limited || storage_failed,
            full_output,
            structured_content,
        })
    }
}

#[derive(Default)]
struct Utf8Validation {
    pending: Vec<u8>,
    invalid: bool,
}

impl Utf8Validation {
    fn push(&mut self, mut bytes: &[u8]) {
        if self.invalid {
            return;
        }
        if !self.pending.is_empty() {
            let width = match self.pending[0] {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => {
                    self.invalid = true;
                    return;
                }
            };
            let count = (width - self.pending.len()).min(bytes.len());
            self.pending.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if self.pending.len() < width {
                return;
            }
            if std::str::from_utf8(&self.pending).is_err() {
                self.invalid = true;
                return;
            }
            self.pending.clear();
        }
        if let Err(error) = std::str::from_utf8(bytes) {
            if error.error_len().is_some() {
                self.invalid = true;
            } else {
                self.pending
                    .extend_from_slice(&bytes[error.valid_up_to()..]);
            }
        }
    }
}
