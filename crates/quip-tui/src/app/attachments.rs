mod document;
use super::{App, Screen, input};
use crate::clipboard::{self, Clipboard};
use crate::editor::Editor;
use crate::images::fit;
use crate::keymap::{Action::*, Keymap};
use crossterm::event::{Event, KeyEventKind};
use quip_runtime::daemon_state::{Backoff, is_connection_dropped, is_daemon_absent, is_draining};
use quip_runtime::prompt::{Attachment, PromptUpload, UserPrompt};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::{
    ClientAction, MAX_PROMPT_IMAGE_BYTES, MAX_PROMPT_IMAGES, ServerResult, SessionId,
};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    future::Future,
    io::Read as _,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Draft data is confined to the chat where it was pasted. A queued attachment
/// restored by another client uses its existing blob instead of rereading a path.
#[derive(Default)]
pub(super) struct Attachments {
    drafts: HashMap<SessionId, Vec<Attachment>>,
    /// SSH turns a successful upload into a stored reference before Enter.
    /// Keep the same local bytes only while their draft still owns them.
    uploaded_previews: HashMap<SessionId, Vec<Attachment>>,
    pub(super) paste: Option<Paste>,
    pub(super) reading: bool,
    progress: Arc<Progress>,
    queued: VecDeque<Event>,
    queued_bytes: usize,
    pub(super) submitted: Option<(SessionId, Vec<Attachment>)>,
}

pub(super) enum Paste {
    Clipboard,
    Drop { text: String, paths: Vec<PathBuf> },
}

impl Attachments {
    pub(super) fn pending_input(&self) -> bool {
        self.reading || self.paste.is_some() || !self.queued.is_empty() || self.submitted.is_some()
    }

    /// Even a label erased from the editor can still have a staged file.
    pub(super) fn is_empty(&self) -> bool {
        self.drafts.is_empty()
            && self.paste.is_none()
            && !self.reading
            && self.queued.is_empty()
            && self.submitted.is_none()
    }

    pub(super) fn queue(&mut self, event: Event) -> Result<(), &'static str> {
        let bytes = if let Event::Paste(text) = &event {
            text.len()
        } else {
            1
        };
        // Bound event storage as well as pasted bytes. An outage can easily
        // last for more than a few hundred keystrokes.
        if self.queued.len() >= crate::editor::MAX_INPUT_BYTES / size_of::<Event>()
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

    /// Check the leading label without cloning staged files on each draw.
    pub(super) fn starts_with_attachment(&self, id: SessionId, input: &str) -> bool {
        self.drafts
            .get(&id)
            .is_some_and(|files| UserPrompt::starts_with_attachment(input, files))
    }

    // Erased labels stay selectable until the next paste. During a
    // directory retry a snapshot can exist only in the pending submission.
    fn staged_and_submitted(&self, id: SessionId) -> impl Iterator<Item = &Attachment> {
        self.drafts.get(&id).into_iter().flatten().chain(
            self.submitted
                .iter()
                .filter(move |(owner, _)| *owner == id)
                .flat_map(|(_, files)| files),
        )
    }

    pub(super) fn selected(&self, id: SessionId, text: &str) -> Vec<Attachment> {
        self.selected_by_any(id, &[Some(text)])
    }

    // Filter the staged list once so overlapping drafts keep the same
    // attachment order when the editor switches back from history.
    pub(super) fn selected_by_any(&self, id: SessionId, texts: &[Option<&str>]) -> Vec<Attachment> {
        self.drafts
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|file| {
                texts
                    .iter()
                    .flatten()
                    .any(|text| file.item.selected_by(text))
            })
            .cloned()
            .collect()
    }

    /// Drop just the snapshots restored for a successful directory retry.
    /// A newer edit can still refer to the same file.
    pub(super) fn discard_submitted(
        &mut self,
        id: SessionId,
        sent: &[Attachment],
        keep: &[Attachment],
    ) {
        if let Some(files) = self.drafts.get_mut(&id) {
            files.retain(|file| !sent.contains(file) || keep.contains(file));
            if files.is_empty() {
                self.drafts.remove(&id);
            }
        }
        self.retain_previews(id);
    }

    pub(super) fn forget(&mut self, id: SessionId) {
        self.drafts.remove(&id);
        self.uploaded_previews.remove(&id);
    }

    /// A receipt may belong to an earlier prompt. Keep preview bytes for
    /// files still referenced by this draft or a displaced edit.
    pub(super) fn replace(&mut self, id: SessionId, keep: Vec<Attachment>) {
        self.drafts.remove(&id);
        self.restore(id, keep);
        self.retain_previews(id);
    }

    pub(super) fn transfer_files(
        &mut self,
        from: SessionId,
        to: SessionId,
        files: Vec<Attachment>,
    ) {
        let previews = self
            .uploaded_previews
            .get(&from)
            .into_iter()
            .flatten()
            .filter(|preview| files.iter().any(|f| f.item == preview.item))
            .cloned()
            .collect();
        self.restore(to, files);
        self.remember_previews(to, previews);
    }

    fn remember_previews(&mut self, id: SessionId, previews: Vec<Attachment>) {
        if previews.is_empty() {
            return;
        }
        let cache = self.uploaded_previews.entry(id).or_default();
        for preview in previews {
            if !cache.iter().any(|f| f.item == preview.item) {
                cache.push(preview);
            }
        }
        self.retain_previews(id);
    }

    fn retain_previews(&mut self, id: SessionId) {
        if let Some(previews) = self.uploaded_previews.get_mut(&id) {
            let files = self.drafts.get(&id);
            previews.retain(|preview| {
                files.is_some_and(|files| files.iter().any(|f| f.item == preview.item))
            });
            if previews.is_empty() {
                self.uploaded_previews.remove(&id);
            }
        }
    }

    /// Return the staged image for display only. Submission continues to
    /// use the uploaded reference, without putting the bytes on the wire twice.
    pub(super) fn pictures(
        &self,
        id: SessionId,
        text: &str,
        limit: usize,
    ) -> (Vec<Attachment>, bool) {
        let previews = self.uploaded_previews.get(&id);
        let mut files: Vec<_> = self
            .drafts
            .get(&id)
            .into_iter()
            .flatten()
            .rev()
            .filter(|f| f.item.source.media_type.starts_with("image/") && f.item.selected_by(text))
            .take(limit + 1)
            .map(|f| {
                previews
                    .and_then(|p| p.iter().find(|v| v.item == f.item))
                    .unwrap_or(f)
                    .clone()
            })
            .collect();
        let truncated = files.len() > limit;
        files.truncate(limit);
        files.reverse();
        (files, truncated)
    }

    pub(super) fn restore(&mut self, id: SessionId, files: Vec<Attachment>) {
        if files.is_empty() {
            return;
        }
        let existing = self.drafts.entry(id).or_default();
        for file in files {
            if !existing.iter().any(|f| f.item == file.item) {
                existing.push(file);
            }
        }
    }

    // The editor and the drafts displaced by an update share one set of
    // snapshots. Keep the originals in order and count each file once.
    pub(super) fn editor_files(
        &self,
        id: SessionId,
        editor: &Editor,
        replacing: Option<std::ops::Range<usize>>,
    ) -> Vec<Attachment> {
        let text = editor.text();
        self.drafts
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|file| {
                let named = |text: &str| file.item.selected_by(text);
                // The label must already be present in full. Splitting
                // a longer filename at the cursor cannot select a prefix.
                (named(text)
                    && replacing.as_ref().is_none_or(|range| {
                        named(&text[..range.start]) || named(&text[range.end..])
                    }))
                    || editor.history_draft().is_some_and(|(t, ..)| named(t))
                    || editor.unsent_for(id).any(|(t, _)| named(t))
            })
            .cloned()
            .collect()
    }

    fn draft(&self, id: SessionId, editor: &Editor) -> Draft {
        let cursor = editor.cursor();
        let range = editor.selection().unwrap_or(cursor..cursor);
        let mut files = self.editor_files(id, editor, Some(range));
        // An unanswered submission can still come back as an editable
        // draft. A second paste must not reuse its label for new bytes.
        if let Some((owner, sent)) = &self.submitted
            && *owner == id
        {
            for file in sent {
                if !files.iter().any(|other| other.item == file.item) {
                    files.push(file.clone());
                }
            }
        }
        let elsewhere = self
            .drafts
            .iter()
            .filter(|(session, _)| **session != id)
            .flat_map(|(_, files)| files)
            .fold(0u64, |n, file| {
                n.saturating_add(file.item.source.byte_length)
            });
        let limit = (64u64 * 1024 * 1024)
            .saturating_sub(elsewhere)
            .min(MAX_PROMPT_IMAGE_BYTES as u64);
        let remaining = files.iter().fold(limit, |n, file| {
            n.saturating_sub(file.item.source.byte_length)
        });
        Draft {
            files,
            remaining: remaining as usize,
        }
    }

    fn stage(
        &mut self,
        id: SessionId,
        files: Vec<Attachment>,
        editor: &Editor,
    ) -> Result<(), String> {
        // Recheck after the asynchronous read before changing the live draft.
        let mut draft = self.draft(id, editor);
        for file in files {
            draft.add(file)?;
        }
        self.drafts.insert(id, draft.files);
        self.retain_previews(id);
        Ok(())
    }
}

const LIMIT: &str = "Attachments exceed the draft limit (16 files, 32 MiB per chat, 64 MiB total).";

struct Draft {
    files: Vec<Attachment>,
    remaining: usize,
}

impl Draft {
    fn previous(&self, label: &str) -> Option<&Attachment> {
        self.files.iter().find(|file| file.item.label == label)
    }

    fn add(&mut self, file: Attachment) -> Result<(), String> {
        // One label must never name two different snapshots.
        if let Some(previous) = self.previous(&file.item.label) {
            if previous.item != file.item {
                return Err("The draft already contains an earlier version of this file.".into());
            }
            return Ok(());
        }
        if self.files.len() >= MAX_PROMPT_IMAGES
            || file.item.source.byte_length > self.remaining as u64
        {
            return Err(LIMIT.into());
        }
        self.remaining -= file.item.source.byte_length as usize;
        self.files.push(file);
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

// Hold an open descriptor for each image until all document sizes are
// known. Read and decode at most one source at a time, even on a large drop.
struct ImageFile {
    file: File,
    len: usize,
}

impl ImageFile {
    fn open(path: &Path) -> Result<Option<Self>, String> {
        use rustix::fs::{Mode, OFlags, open};
        use std::io::Seek;
        if !std::fs::metadata(path)
            .map_err(|e| e.to_string())?
            .is_file()
        {
            return Err("Expected a regular attachment file.".into());
        }
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
        let mut file = File::from(open(path, flags, Mode::empty()).map_err(|e| e.to_string())?);
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.len() > fit::SOURCE_BYTES as u64 {
            return Err("Expected a regular file within the local image decoder’s budget.".into());
        }
        let len = metadata.len() as usize;
        let mut header = [0; 16];
        let header = &mut header[..len.min(16)];
        file.read_exact(header).map_err(|e| e.to_string())?;
        if quip_types::image_media_type(header).is_none() {
            if len > quip_types::MAX_STORED_TEXT_BYTES {
                return Err("Expected an image or a text document up to 4 MiB.".into());
            }
            return Ok(None);
        }
        file.rewind().map_err(|e| e.to_string())?;
        Ok(Some(Self { file, len }))
    }

    fn fit(self, label: String, room: usize) -> Result<Attachment, String> {
        let mut bytes = Vec::with_capacity(self.len + 1);
        self.file
            .take(self.len as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() != self.len || quip_types::image_media_type(&bytes).is_none() {
            return Err("Image changed while reading. Paste it again.".into());
        }
        Attachment::image(label, fit::prepare(bytes, room)?).map_err(|e| e.to_string())
    }
}

fn capture(paths: Vec<PathBuf>, mut draft: Draft) -> Result<(String, Vec<Attachment>), String> {
    if paths.len() > MAX_PROMPT_IMAGES {
        return Err("A draft can attach at most 16 files.".into());
    }
    let mut labels = Vec::new();
    let mut images = Vec::new();
    for path in paths {
        let label = path
            .to_str()
            .filter(|p| !p.chars().any(char::is_control) && p.len() <= 4096)
            .ok_or("Attachment paths must be UTF-8 and fit in 4096 bytes.")?
            .to_owned();
        if !path.is_absolute() {
            return Err("Expected an absolute attachment path.".into());
        }
        let repeated = labels.contains(&label);
        labels.push(label.clone());
        if repeated {
            continue;
        }
        if let Some(text) = document::extract(&path)? {
            draft.add(Attachment::text(label, text))?;
        } else if let Some(image) = ImageFile::open(&path)? {
            images.push((label, image));
        } else {
            let prompt =
                UserPrompt::with_files(&[path], Path::new("/")).map_err(|e| e.to_string())?;
            if !prompt.attachments.is_empty() {
                return Err("File changed while reading. Paste it again.".into());
            }
            if !prompt.text.is_empty() {
                draft.add(Attachment::text(label, prompt.text))?;
            } else if draft.previous(&label).is_some() {
                return Err("The draft already contains an earlier version of this file.".into());
            }
        }
    }
    // Recheck duplicates at their saved size. Then keep smaller originals
    // intact and redistribute unused space among the remaining images.
    images.sort_by_key(|(label, image)| (draft.previous(label).is_none(), image.len));
    let mut pending = images.into_iter();
    while let Some((label, image)) = pending.next() {
        let room = if let Some(previous) = draft.previous(&label) {
            previous.item.source.byte_length as usize
        } else {
            let count = 1 + pending.len();
            if draft.files.len() + count > MAX_PROMPT_IMAGES || draft.remaining < count {
                return Err(LIMIT.into());
            }
            draft.remaining / count
        };
        draft.add(image.fit(label, room)?)?;
    }
    // Carry one snapshot per pasted file, including repeats. A receipt
    // can release the earlier draft while this read is in progress.
    let mut files = draft.files;
    files.retain(|file| labels.contains(&file.item.label));
    files.sort_by_key(|file| labels.iter().position(|label| *label == file.item.label));
    Ok((labels.join("\n"), files))
}

#[derive(Default)]
struct Progress {
    target: Option<SessionId>,
    acknowledged: AtomicUsize,
    total: AtomicUsize,
    interrupted: AtomicBool,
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
        let action = if self.interrupted.load(Ordering::Relaxed) {
            "Retrying upload"
        } else {
            "Uploading"
        };
        Some(format!(
            "{action} [{}{}] {pct}% · {:.1}/{:.1} MiB",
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
    // Keep the original bytes until all receipts have been verified. A
    // partial file belongs to the failed socket, so restart only that file.
    let mut remaining = uploads.as_slice();
    let mut backoff = Backoff::default();
    while !remaining.is_empty() {
        let left: usize = remaining
            .iter()
            .map(|file| file.reference.byte_length as usize)
            .sum();
        let done = total - left;
        progress.acknowledged.store(done, Ordering::Relaxed);
        let result = transfer(paths, id, &mut remaining, done, progress).await;
        if let Err(error) = result {
            if !is_daemon_absent(&error)
                && !is_connection_dropped(&error)
                && !is_draining(&error)
                && !matches!(&error, RuntimeError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut)
            {
                return Err(format!("Attachment transfer failed. {error}"));
            }
            progress.interrupted.store(true, Ordering::Relaxed);
            tokio::time::sleep(backoff.next_delay()).await;
        }
    }
    // Enter now needs only the verified content references.
    for file in files {
        *file = Attachment::stored(file.item.clone());
    }
    Ok(())
}

// Use an independent socket so cancelling the upload cannot interrupt the chat.
// Each replacement must confirm the same saved chat before receiving any bytes.
async fn transfer(
    paths: &RuntimePaths,
    id: SessionId,
    remaining: &mut &[PromptUpload],
    mut done: usize,
    progress: &Progress,
) -> quip_runtime::Result<()> {
    let transfer = async {
        let mut client = Client::connect(paths).await?;
        let binding = client
            .request(ClientAction::BindSession { session_id: id })
            .await?;
        if !matches!(binding, ServerResult::BoundSession{session, ephemeral: false} if session.id == id)
        {
            return Err(RuntimeError::State(
                "Could not verify the remote chat.".into(),
            ));
        }
        while let Some((file, rest)) = remaining.split_first() {
            client
                .upload(file, |part| {
                    progress.acknowledged.store(done + part, Ordering::Relaxed)
                })
                .await?;
            done += file.reference.byte_length as usize;
            *remaining = rest;
        }
        Ok(())
    };
    // A slow but advancing transfer has no absolute deadline.
    tokio::pin!(transfer);
    loop {
        let before = progress.acknowledged.load(Ordering::Relaxed);
        match tokio::time::timeout(Duration::from_secs(120), &mut transfer).await {
            Ok(result) => return result,
            Err(_) if progress.acknowledged.load(Ordering::Relaxed) == before => {
                return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
            }
            Err(_) => {}
        }
    }
}

// The prompt and attachment byte limits are independent. Only the labels
// and their separator spaces have to fit beside the existing editor text.
struct LabelSpace {
    leading: &'static str,
    trailing: &'static str,
    available: usize,
}

impl LabelSpace {
    fn new(editor: &Editor) -> Self {
        let text = editor.text();
        let cursor = editor.cursor();
        let replaced = editor.selection().unwrap_or(cursor..cursor);
        let (before, after) = (&text[..replaced.start], &text[replaced.end..]);
        let leading = before.chars().last().is_some_and(|ch| !ch.is_whitespace());
        let trailing = after.chars().next().is_some_and(|ch| !ch.is_whitespace());
        Self {
            leading: if leading { " " } else { "" },
            trailing: if trailing { " " } else { "" },
            available: crate::editor::MAX_INPUT_BYTES - (text.len() - replaced.len()),
        }
    }

    fn fits(&self, label: &str) -> bool {
        self.leading.len() + label.len() + self.trailing.len() <= self.available
    }
}

const LABEL_LIMIT: &str = "Attachments exceed available editor space.";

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
        editor: &Editor,
        attachments: &mut Attachments,
    ) -> Self {
        if let Paste::Drop { text, .. } = &paste
            && editor.check_insertion(text).is_err()
        {
            return Self {
                target,
                dropped_text: None,
                future: Box::pin(async { Ok(Pasted::Blocked) }),
            };
        }
        let draft = attachments.draft(target, editor);
        let space = LabelSpace::new(editor);
        let boundary = crate::terminal::markers::Boundary::at(editor);
        let progress = Arc::new(Progress {
            target: Some(target),
            ..Progress::default()
        });
        attachments.progress = progress.clone();
        let dropped_text = match &paste {
            Paste::Drop { text, paths }
                if editor.selection().is_none()
                    && !attachments.staged_and_submitted(target).any(|file| {
                        file.item.selected_by(text)
                            || paths.iter().any(|path| path == Path::new(&file.item.label))
                    }) =>
            {
                Some(text.clone())
            }
            _ => None,
        };
        Self {
            target,
            dropped_text,
            future: Box::pin(async move {
                let mut pasted = paste.read(draft).await?;
                if let Pasted::Files(label, _) = &pasted
                    && boundary.rejects(&format!("{}{label}{}", space.leading, space.trailing))
                {
                    return Ok(Pasted::Blocked);
                }
                if let (Some(paths), Pasted::Files(label, files)) = (remote, &mut pasted) {
                    if !space.fits(label) {
                        return Err(LABEL_LIMIT.into());
                    }
                    let pictures: Vec<_> = files
                        .iter()
                        .filter(|f| {
                            f.item.source.media_type.starts_with("image/")
                                && f.pending_bytes().is_some()
                        })
                        .cloned()
                        .collect();
                    upload(&paths, target, files, &progress).await?;
                    if !pictures.is_empty() {
                        return Ok(Pasted::Uploaded(
                            std::mem::take(label),
                            std::mem::take(files),
                            pictures,
                        ));
                    }
                }
                Ok(pasted)
            }),
        }
    }
}
pub(super) enum Pasted {
    Blocked,
    Text(String),
    Files(String, Vec<Attachment>),
    Uploaded(String, Vec<Attachment>, Vec<Attachment>),
}

impl Paste {
    async fn read(self, draft: Draft) -> Result<Pasted, String> {
        let input = match self {
            Self::Drop { paths, .. } => Clipboard::Files(paths),
            Self::Clipboard => clipboard::read().await?,
        };
        tokio::task::spawn_blocking(move || draft.read(input))
            .await
            .map_err(|e| e.to_string())?
    }
}

impl Draft {
    fn read(self, input: Clipboard) -> Result<Pasted, String> {
        let (label, files) = match input {
            Clipboard::Files(ref paths)
                if paths
                    .iter()
                    .any(|path| path.to_str().is_some_and(crate::terminal::markers::marked)) =>
            {
                return Ok(Pasted::Blocked);
            }
            Clipboard::Files(paths) => capture(paths, self)?,
            Clipboard::Image(bytes) => {
                if self.files.len() >= MAX_PROMPT_IMAGES || self.remaining == 0 {
                    return Err(LIMIT.into());
                }
                let bytes = fit::prepare(bytes, self.remaining)?;
                let label = format!("[Image {}]", quip_types::NodeId::new());
                let image = Attachment::image(label.clone(), bytes).map_err(|e| e.to_string())?;
                (label, vec![image])
            }
            Clipboard::Text(mut text) if crate::terminal::markers::marked(&text) => {
                zeroize::Zeroize::zeroize(&mut text);
                return Ok(Pasted::Blocked);
            }
            Clipboard::Text(text) => return Ok(Pasted::Text(text)),
        };
        if blocked_files(&label, &files) {
            return Ok(Pasted::Blocked);
        }
        Ok(Pasted::Files(label, files))
    }
}

pub(super) fn blocked_files(label: &str, files: &[Attachment]) -> bool {
    crate::terminal::markers::marked(label)
        || files
            .iter()
            .any(|file| super::upgrade::blocked_attachment(&file.item, file.pending_bytes()))
}

impl App {
    /// Escape drops the attachment, not the typing that followed it. Apply
    /// edits to the original composer only, without dispatching shortcuts,
    /// accepting dialogs or starting another file transfer.
    pub(super) fn cancel_paste(&mut self) {
        let target = self.attachments.progress.target;
        if self.screen == Screen::Chat
            && !self.switching
            && self
                .session
                .as_ref()
                .is_some_and(|s| target.is_none_or(|id| id == s.id))
        {
            self.attachments.discard_submits(&self.keymap);
            while let Some(event) = self.attachments.next_event() {
                if self.public_event(&event) {
                    break;
                }
                match event {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        input::dialog_key(&mut self.editor, key, &self.keymap, false);
                    }
                    Event::Paste(text) => self.insert(&text),
                    _ => {}
                }
            }
        }
        self.attachments.cancel();
    }

    /// A failed drop can complete a partially erased label on either
    /// side of the cursor. Check the actual edit only on the error path.
    pub(super) fn restore_drop_text(&mut self, id: SessionId, text: &str) {
        if self.reject_public_insert(text) {
            return;
        }
        if self.editor.selection().is_some() {
            return;
        }
        if self.attachments.staged_and_submitted(id).next().is_some() {
            let current = self.editor.text();
            let room = crate::editor::MAX_INPUT_BYTES - current.len();
            let Ok(inserted) = crate::editor::normalize(text, room) else {
                return;
            };
            let mut proposed = current.to_owned();
            proposed.insert_str(self.editor.cursor(), &inserted);
            if self
                .attachments
                .staged_and_submitted(id)
                .any(|file| file.item.selected_by(&proposed) && !file.item.selected_by(current))
            {
                return;
            }
        }
        self.insert(text);
    }

    pub(super) fn finish_paste(&mut self, id: SessionId, pasted: Pasted) -> bool {
        let (label, files, previews) = match pasted {
            Pasted::Blocked => {
                self.discard_public_input();
                return false;
            }
            Pasted::Text(mut text) if self.reject_clipboard_text(&text) => {
                zeroize::Zeroize::zeroize(&mut text);
                return false;
            }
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
            Pasted::Files(label, files) => (label, files, Vec::new()),
            Pasted::Uploaded(label, files, previews) => (label, files, previews),
        };
        let space = LabelSpace::new(&self.editor);
        if !space.fits(&label) {
            self.status = LABEL_LIMIT.into();
            return false;
        }
        let insert = format!("{}{label}{}", space.leading, space.trailing);
        if blocked_files(&label, &files) || self.editor.check_insertion(&insert).is_err() {
            self.discard_public_input();
            return false;
        }
        if let Err(error) = self.attachments.stage(id, files, &self.editor) {
            self.status = error;
            return false;
        }
        self.attachments.remember_previews(id, previews);
        self.insert(&insert);
        if self
            .attachments
            .progress
            .interrupted
            .load(Ordering::Relaxed)
        {
            self.attachments.discard_submits(&self.keymap);
            self.status = "Upload recovered. Review the draft before sending.".into();
        }
        true
    }
}

#[cfg(test)]
mod tests;
