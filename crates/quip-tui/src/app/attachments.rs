use super::App;
use crate::clipboard::{self, Clipboard};
use quip_runtime::prompt::{Attachment, UserPrompt};
use quip_types::{MAX_PROMPT_IMAGE_BYTES, MAX_PROMPT_IMAGES, SessionId};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

/// Draft data is confined to the chat where it was pasted. A queued attachment
/// restored by another client uses its existing blob instead of rereading a path.
#[derive(Default)]
pub(super) struct Attachments {
    drafts: HashMap<SessionId, Vec<Attachment>>,
    pub(super) paste: Option<Paste>,
}

pub(super) enum Paste {
    Clipboard,
    Drop { text: String, paths: Vec<PathBuf> },
}

impl Attachments {
    pub(super) fn selected(&self, id: SessionId, text: &str) -> Vec<Attachment> {
        self.drafts
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|file| text.contains(&file.item.label))
            .cloned()
            .collect()
    }

    pub(super) fn forget(&mut self, id: SessionId) {
        self.drafts.remove(&id);
    }

    pub(super) fn restore(&mut self, id: SessionId, files: Vec<Attachment>) {
        let existing = self.drafts.entry(id).or_default();
        for file in files {
            if !existing.iter().any(|f| f.item == file.item) {
                existing.push(file);
            }
        }
    }

    fn stage(&mut self, id: SessionId, files: &[Attachment], draft: &str) -> Result<(), String> {
        let mut current = self.selected(id, draft);
        for file in files {
            // Inserting the same displayed path twice after it changed would
            // give one label two meanings. Keep the original snapshot.
            if let Some(previous) = current.iter().find(|f| f.item.label == file.item.label) {
                if previous.item != file.item {
                    return Err(
                        "The draft already contains an earlier version of this file.".into(),
                    );
                }
            } else {
                current.push(file.clone());
            }
        }
        let bytes: u64 = current.iter().map(|f| f.item.source.byte_length).sum();
        let total: u64 = self
            .drafts
            .iter()
            .filter(|(session, _)| **session != id)
            .flat_map(|(_, files)| files)
            .map(|file| file.item.source.byte_length)
            .sum();
        if current.len() > MAX_PROMPT_IMAGES
            || bytes > MAX_PROMPT_IMAGE_BYTES as u64
            || bytes + total > 64 * 1024 * 1024
        {
            return Err(
                "Attachments exceed the draft limit (16 files, 32 MiB per chat, 64 MiB total)."
                    .into(),
            );
        }
        self.drafts.insert(id, current);
        Ok(())
    }
}

pub(super) fn dropped_paths(text: &str) -> Option<Vec<PathBuf>> {
    if text.is_empty() || text.len() > 64 * 1024 {
        return None;
    }
    let text = text.trim();
    if !text.starts_with(['/', '\'', '"']) {
        return None;
    }
    // Some terminals paste a single unquoted path (including its spaces);
    // others shell-escape it, or send several newline-delimited paths.
    let lines: Vec<_> = text.lines().map(PathBuf::from).collect();
    if lines.len() <= MAX_PROMPT_IMAGES && lines.iter().all(|p| p.is_absolute() && p.is_file()) {
        return Some(lines);
    }
    let paths: Vec<_> = shell_words::split(text)
        .ok()?
        .into_iter()
        .map(PathBuf::from)
        .collect();
    (!paths.is_empty()
        && paths.len() <= MAX_PROMPT_IMAGES
        && paths.iter().all(|p| p.is_absolute() && p.is_file()))
    .then_some(paths)
}

async fn capture(paths: Vec<PathBuf>) -> Result<(String, Vec<Attachment>), String> {
    tokio::task::spawn_blocking(move || {
        if paths.len() > MAX_PROMPT_IMAGES {
            return Err("A draft can attach at most 16 files.".into());
        }
        let mut labels = Vec::new();
        let mut files = Vec::new();
        let mut bytes = 0;
        for path in paths {
            let label = path
                .to_str()
                .filter(|p| !p.chars().any(char::is_control) && p.len() <= 4096)
                .ok_or("Attachment paths must be UTF-8 and fit in 4096 bytes.")?
                .to_owned();
            if !path.is_absolute() {
                return Err("Expected an absolute attachment path.".into());
            }
            let mut prompt =
                UserPrompt::with_files(&[path], Path::new("/")).map_err(|e| e.to_string())?;
            if let Some(file) = prompt.attachments.pop() {
                files.push(file);
            } else if !prompt.text.is_empty() {
                files.push(Attachment::text(label.clone(), prompt.text));
            }
            bytes += files
                .last()
                .filter(|file| file.item.label == label)
                .map_or(0, |file| file.item.source.byte_length);
            if bytes > MAX_PROMPT_IMAGE_BYTES as u64 {
                return Err("Combined attachments exceed 32 MiB.".into());
            }
            labels.push(label);
        }
        Ok((labels.join("\n"), files))
    })
    .await
    .map_err(|e| e.to_string())?
}

impl App {
    pub(super) async fn finish_paste(&mut self, paste: Paste) {
        let Some(id) = self.session.as_ref().map(|session| session.id) else {
            return;
        };
        let result = match paste {
            Paste::Drop { text, paths } => {
                let captured = capture(paths).await;
                if captured.is_err() {
                    self.insert(&text);
                }
                captured
            }
            Paste::Clipboard => match clipboard::read().await {
                Ok(Clipboard::Image(bytes)) => {
                    let label = format!("[Image {}]", quip_types::NodeId::new());
                    Attachment::image(label.clone(), bytes)
                        .map(|image| (label, vec![image]))
                        .map_err(|e| e.to_string())
                }
                Ok(Clipboard::Files(paths)) => capture(paths).await,
                Ok(Clipboard::Text(text)) => {
                    self.insert(&text);
                    return;
                }
                Err(error) => Err(error),
            },
        };
        let (label, files) = match result {
            Ok(result) => result,
            Err(error) => {
                self.status = crate::transcript::safe_text(&error);
                return;
            }
        };
        let editor = self.editor.text();
        let (before, after) = editor.split_at(self.editor.cursor());
        let leading = before.chars().last().is_some_and(|ch| !ch.is_whitespace());
        let trailing = after.chars().next().is_some_and(|ch| !ch.is_whitespace());
        let insert = format!(
            "{}{label}{}",
            if leading { " " } else { "" },
            if trailing { " " } else { "" }
        );
        if editor.len().saturating_add(insert.len()) > crate::editor::MAX_INPUT_BYTES {
            self.status = "Attachments exceed available editor space.".into();
            return;
        }
        if let Err(error) = self.attachments.stage(id, &files, editor) {
            self.status = error;
            return;
        }
        self.insert(&insert);
    }
}
