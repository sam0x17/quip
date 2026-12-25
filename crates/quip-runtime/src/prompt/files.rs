//! Read positional @files before opening a chat. The bytes belong to the
//! submitting client, whose cwd and filesystem can differ from the daemon's.

use super::{Attachment, PositionalFiles, UserPrompt, markers};
use crate::{Result, RuntimeError};
use quip_types::{
    MAX_PROMPT_IMAGE_BYTES, MAX_PROMPT_IMAGES, MAX_STORED_TEXT_BYTES, MAX_UPLOAD_IMAGE_BYTES,
    image_media_type,
};
use rustix::fs::{Mode, OFlags, open};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

impl UserPrompt {
    pub fn with_files(paths: &[PathBuf], cwd: &Path) -> Result<Self> {
        if paths.len() > 128 {
            return Err(RuntimeError::State(
                "a prompt can attach at most 128 files".into(),
            ));
        }
        let mut prompt = Self::default();
        let mut image_bytes = 0usize;
        for path in paths {
            let path = if let Ok(relative) = path.strip_prefix("~") {
                PathBuf::from(
                    std::env::var_os("HOME")
                        .ok_or_else(|| RuntimeError::State("HOME is unset".into()))?,
                )
                .join(relative)
            } else {
                cwd.join(path)
            };
            // Reject a marked label before a filesystem error can quote
            // it. Only an actual file body is exempt from prompt syntax.
            let name = path
                .to_str()
                .ok_or_else(|| RuntimeError::State("attachment paths must be UTF-8".into()))?;
            if name.chars().any(char::is_control) {
                return Err(RuntimeError::State(
                    "attachment paths must not contain control characters".into(),
                ));
            }
            if markers::marked(name) {
                return Err(RuntimeError::State(markers::BLOCKED.into()));
            }
            let metadata = std::fs::metadata(&path)
                .map_err(|error| RuntimeError::State(format!("{}: {error}", path.display())))?;
            if !metadata.is_file() {
                return Err(RuntimeError::State(format!(
                    "expected a regular file: {}",
                    path.display()
                )));
            }
            let fd = open(
                &path,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| RuntimeError::State(format!("{}: {error}", path.display())))?;
            let file = File::from(fd);
            let metadata = file.metadata()?;
            let limit = MAX_STORED_TEXT_BYTES.max(MAX_UPLOAD_IMAGE_BYTES);
            if !metadata.is_file() || metadata.len() > limit as u64 {
                return Err(RuntimeError::State(format!(
                    "expected a regular file up to 16 MiB (4 MiB for text): {}",
                    path.display()
                )));
            }
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > limit {
                return Err(RuntimeError::State(format!(
                    "attachment exceeds 16 MiB: {}",
                    path.display()
                )));
            }
            let escaped = name
                .replace('&', "&amp;")
                .replace('"', "&quot;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            let header = format!("<file name=\"{escaped}\">");
            let body = if image_media_type(&bytes).is_some() {
                image_bytes += bytes.len();
                if prompt.attachments.len() == MAX_PROMPT_IMAGES
                    || image_bytes > MAX_PROMPT_IMAGE_BYTES
                {
                    return Err(RuntimeError::State(
                        "attachments exceed 16 images or 32 MiB".into(),
                    ));
                }
                prompt.attachments.push(Attachment::image(escaped, bytes)?);
                String::new()
            } else {
                let text = std::str::from_utf8(&bytes).map_err(|_| {
                    RuntimeError::State(format!("expected UTF-8 text or a supported image: {name}"))
                })?;
                if text.contains('\0') {
                    return Err(RuntimeError::State(format!(
                        "unsupported binary attachment: {name}"
                    )));
                }
                format!("\n{}\n", text.strip_prefix('\u{feff}').unwrap_or(text))
            };
            if prompt.text.len() + header.len() + body.len() + "</file>\n".len()
                > MAX_STORED_TEXT_BYTES
            {
                return Err(RuntimeError::State(
                    "combined file text exceeds 4 MiB".into(),
                ));
            }
            prompt.text.push_str(&header);
            prompt.text.push_str(&body);
            prompt.text.push_str("</file>\n");
        }
        prompt.prefix_len = prompt.text.len();
        if !prompt.text.is_empty() {
            prompt.files = Some(PositionalFiles::captured(&prompt.text));
        }
        Ok(prompt)
    }
}
