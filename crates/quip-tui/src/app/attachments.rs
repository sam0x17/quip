mod document;
use super::App;
use crate::clipboard::{self, Clipboard};
use crate::keymap::{Action::*, Keymap};
use crossterm::event::Event;
use quip_runtime::prompt::{Attachment, UserPrompt};
use quip_runtime::{Client, RuntimePaths};
use quip_types::{ClientAction, ServerResult};
use quip_types::{MAX_PROMPT_IMAGE_BYTES, MAX_PROMPT_IMAGES, SessionId};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use std::{collections::VecDeque, future::Future, pin::Pin};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Draft data is confined to the chat where it was pasted. A queued attachment
/// restored by another client uses its existing blob instead of rereading a path.
#[derive(Default)]
pub(super) struct Attachments {
    drafts: HashMap<SessionId, Vec<Attachment>>,
    pub(super) paste: Option<Paste>,
    pub(super) reading: bool,
    progress: Progress,
    queued: VecDeque<Event>,
    queued_bytes: usize,
    pub(super) submitted: Option<(SessionId, Vec<Attachment>)>,
}

pub(super) enum Paste {
    Clipboard,
    Drop { text: String, paths: Vec<PathBuf> },
}

impl Attachments {
    pub(super) fn queue(&mut self, event: Event) -> Result<(), &'static str> {
        let bytes = if let Event::Paste(text) = &event {
            text.len()
        } else {
            1
        };
        if self.queued.len() >= 256
            || self.queued_bytes.saturating_add(bytes) > crate::editor::MAX_INPUT_BYTES
        {
            return Err("Too much input while reading the attachment.");
        }
        self.queued_bytes += bytes;
        self.queued.push_back(event);
        Ok(())
    }

    pub(super) fn next_event(&mut self) -> Option<Event> {
        let event = self.queued.pop_front()?;
        self.queued_bytes -= if let Event::Paste(text) = &event {
            text.len()
        } else {
            1
        };
        Some(event)
    }

    pub(super) fn transfer(&self) -> Option<String> {
        self.reading.then(|| self.progress.label()).flatten()
    }
    pub(super) fn cancel(&mut self) {
        self.reading = false;
        self.queued.clear();
        self.queued_bytes = 0;
    }

    /// A failed paste must never send the partial draft, even with rebound
    /// submission or acceptance keys in the queued input.
    pub(super) fn discard_submits(&mut self, keymap: &Keymap) {
        let before = self.queued.len();
        self.queued
            .retain(|e| !matches!(e, Event::Key(k) if keymap.first_match(&[TuiInputSubmit, TuiSelectConfirm, AppMessageFollowUp, TuiInputTab], k).is_some()));
        self.queued_bytes -= before - self.queued.len();
    }

    pub(super) fn selected(&self, id: SessionId, text: &str) -> Vec<Attachment> {
        self.drafts
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|file| file.item.selected_by(text))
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

// An oversized file can only be accepted after a bounded local decode.
// Avoid following a replacement FIFO or device while opening a dropped file.
fn larger_image(path: &Path) -> Result<Option<Vec<u8>>, String> {
    use crate::images::fit::{SOURCE_BYTES, prepare};
    use rustix::fs::{Mode, OFlags, open};
    use std::io::{Read, Seek};
    if std::fs::metadata(path).map_err(|e| e.to_string())?.len()
        <= quip_types::MAX_UPLOAD_IMAGE_BYTES as u64
    {
        return Ok(None);
    }
    let mut file = std::fs::File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| e.to_string())?,
    );
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > SOURCE_BYTES as u64 {
        return Err("File exceeds the local image decoder’s budget.".into());
    }
    let mut header = [0; 16];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    if quip_types::image_media_type(&header).is_none() {
        return Err("Expected an image or a text document up to 4 MiB.".into());
    }
    file.rewind().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    prepare(bytes).map(Some)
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
            let file = if let Some(text) = document::extract(&path)? {
                Some(Attachment::text(label.clone(), text))
            } else if let Some(image) = larger_image(&path)? {
                Some(Attachment::image(label.clone(), image).map_err(|e| e.to_string())?)
            } else {
                let mut prompt =
                    UserPrompt::with_files(&[path], Path::new("/")).map_err(|e| e.to_string())?;
                prompt.attachments.pop().or_else(|| {
                    (!prompt.text.is_empty()).then(|| Attachment::text(label.clone(), prompt.text))
                })
            };
            if let Some(mut file) = file {
                file.item.label.clone_from(&label);
                bytes += file.item.source.byte_length;
                files.push(file);
            }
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

#[derive(Clone, Default)]
struct Progress {
    acknowledged: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
}

impl Progress {
    fn label(&self) -> Option<String> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let done = self.acknowledged.load(Ordering::Relaxed).min(total);
        let pct = done * 100 / total;
        let filled = pct / 10;
        Some(format!(
            "Uploading [{}{}] {pct}% · {:.1}/{:.1} MiB",
            "━".repeat(filled),
            "─".repeat(10 - filled),
            done as f64 / 1048576.,
            total as f64 / 1048576.
        ))
    }
}

async fn upload(
    paths: &RuntimePaths,
    id: SessionId,
    files: &mut [Attachment],
    progress: &Progress,
) -> Result<(), String> {
    let (_, uploads) = UserPrompt::new(String::new(), files.to_vec())
        .prepare()
        .map_err(|e| e.to_string())?;
    if uploads.is_empty() {
        return Ok(());
    }
    let total = uploads
        .iter()
        .map(|u| u.reference.byte_length as usize)
        .sum();
    progress.total.store(total, Ordering::Relaxed);
    // Use a separate socket so a large upload cannot delay the stream or
    // interrupt the chat when its own connection is cancelled.
    let mut client = Client::connect(paths)
        .await
        .map_err(|_| "Cannot connect to the remote chat. Paste again after reconnecting.")?;
    let binding = client
        .request(ClientAction::BindSession { session_id: id })
        .await;
    if !matches!(binding,Ok(ServerResult::BoundSession{session,ephemeral:false}) if session.id==id)
    {
        return Err("Could not verify the remote chat. Paste again after reconnecting.".into());
    }
    let mut done = 0;
    for file in uploads {
        client
            .upload(&file, |part| {
                progress.acknowledged.store(done + part, Ordering::Relaxed)
            })
            .await
            .map_err(|e| format!("Attachment transfer failed. Paste again. {e}"))?;
        done += file.reference.byte_length as usize;
    }
    // Enter now needs only the verified content references.
    for file in files {
        *file = Attachment::stored(file.item.clone());
    }
    Ok(())
}

pub(super) struct Read {
    pub(super) target: SessionId,
    pub(super) dropped_text: Option<String>,
    pub(super) future: Pin<Box<dyn Future<Output = Result<Pasted, String>> + Send>>,
}

impl Read {
    pub(super) fn start(
        target: SessionId,
        paste: Paste,
        remote: Option<RuntimePaths>,
        attachments: &mut Attachments,
    ) -> Self {
        let progress = Progress::default();
        attachments.progress = progress.clone();
        let dropped_text = match &paste {
            Paste::Drop { text, .. } => Some(text.clone()),
            Paste::Clipboard => None,
        };
        Self {
            target,
            dropped_text,
            future: Box::pin(async move {
                let mut pasted = paste.read().await?;
                if let (Some(paths), Pasted::Files(_, files)) = (remote, &mut pasted) {
                    tokio::time::timeout(
                        Duration::from_secs(300),
                        upload(&paths, target, files, &progress),
                    )
                    .await
                    .map_err(|_| {
                        "Transfer timed out. Paste again after reconnecting.".to_string()
                    })??;
                }
                Ok(pasted)
            }),
        }
    }
}
pub(super) enum Pasted {
    Text(String),
    Files(String, Vec<Attachment>),
}

impl Paste {
    pub(super) async fn read(self) -> Result<Pasted, String> {
        let (label, files) = match self {
            Self::Drop { paths, .. } => capture(paths).await?,
            Self::Clipboard => match clipboard::read().await? {
                Clipboard::Image(bytes) => {
                    let bytes =
                        tokio::task::spawn_blocking(move || crate::images::fit::prepare(bytes))
                            .await
                            .map_err(|e| e.to_string())??;
                    let label = format!("[Image {}]", quip_types::NodeId::new());
                    let image =
                        Attachment::image(label.clone(), bytes).map_err(|e| e.to_string())?;
                    (label, vec![image])
                }
                Clipboard::Files(paths) => capture(paths).await?,
                Clipboard::Text(text) => return Ok(Pasted::Text(text)),
            },
        };
        Ok(Pasted::Files(label, files))
    }
}

impl App {
    pub(super) fn finish_paste(&mut self, id: SessionId, pasted: Pasted) -> bool {
        let (label, files) = match pasted {
            Pasted::Text(text) => {
                // The paste replaces any selection.
                let selected = self.editor.selection().map_or(0, |range| range.len());
                if (self.editor.text().len() - selected).saturating_add(text.len())
                    > crate::editor::MAX_INPUT_BYTES
                {
                    self.status = "Clipboard text exceeds available editor space.".into();
                    return false;
                }
                self.insert(&text);
                return true;
            }
            Pasted::Files(label, files) => (label, files),
        };
        let editor = self.editor.text();
        // The labels replace any selection, so the text around it decides their spaces.
        let cursor = self.editor.cursor();
        let replaced = self.editor.selection().unwrap_or(cursor..cursor);
        let (before, after) = (&editor[..replaced.start], &editor[replaced.end..]);
        let leading = before.chars().last().is_some_and(|ch| !ch.is_whitespace());
        let trailing = after.chars().next().is_some_and(|ch| !ch.is_whitespace());
        let insert = format!(
            "{}{label}{}",
            if leading { " " } else { "" },
            if trailing { " " } else { "" }
        );
        if (editor.len() - replaced.len()).saturating_add(insert.len())
            > crate::editor::MAX_INPUT_BYTES
        {
            self.status = "Attachments exceed available editor space.".into();
            return false;
        }
        if let Err(error) = self.attachments.stage(id, &files, editor) {
            self.status = error;
            return false;
        }
        self.insert(&insert);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn marked_paths_carry_captured_contents_without_rereading_an_edit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("λ screenshot.txt");
        fs::write(&path, "original body").unwrap();
        let escaped = shell_words::quote(path.to_str().unwrap()).into_owned();
        assert_eq!(dropped_paths(&escaped), Some(vec![path.clone()]));
        let (label, files) = capture(vec![path.clone()]).await.unwrap();
        fs::write(path, "changed body").unwrap();
        let id = SessionId::new();
        let mut registry = Attachments::default();
        registry.stage(id, &files, "").unwrap();
        assert!(registry.selected(SessionId::new(), &label).is_empty());
        assert!(registry.selected(id, &format!("{label}.backup")).is_empty());
        let draft = format!("inspect {label}");
        let files = registry.selected(id, &draft);
        let prompt = UserPrompt::new(draft, files);
        let (message, uploads) = prompt.prepare().unwrap();
        assert!(
            matches!(&message.content[1], quip_types::ContentBlock::TextBlob { preview, .. } if preview == &label)
        );
        let quip_types::ClientAction::StoreTextBlob { base64 } = uploads[0].action() else {
            panic!()
        };
        use base64::Engine;
        let body = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(base64)
                .unwrap(),
        )
        .unwrap();
        assert!(body.contains("original body"));
        assert!(!body.contains("changed body"));
    }
}
