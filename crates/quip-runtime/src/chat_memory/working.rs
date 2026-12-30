//! Reuse a saved chat's private working path across turns. The authoritative
//! notes, permission checks and secret filtering are fresh on every checkout.
use super::*;
use rustix::fs::{Mode, OFlags};
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::Mutex,
    time::Duration,
};

// Keep only the directory between runs. No open descriptor, permission
// grant, secret filter, save baseline or watcher survives with it.
pub(super) type Idle = Mutex<HashMap<SessionId, Folder>>;

pub(super) struct Folder {
    temp: tempfile::TempDir,
    dev: u64,
    ino: u64,
}

impl Folder {
    fn create() -> Result<(Self, Directory), String> {
        let temp = tempfile::Builder::new()
            .prefix("quip-memory-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|_| STORAGE)?;
        let directory = Directory::open(temp.path())
            .map_err(storage_error)?
            .ok_or(STORAGE)?;
        let meta = directory.descriptor().metadata().map_err(|_| STORAGE)?;
        Ok((
            Self {
                temp,
                dev: meta.dev(),
                ino: meta.ino(),
            },
            directory,
        ))
    }

    fn reopen(self) -> Option<(Self, Directory)> {
        let directory = Directory::open(self.temp.path()).ok()??;
        let meta = directory.descriptor().metadata().ok()?;
        (meta.dev() == self.dev && meta.ino() == self.ino).then_some((self, directory))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        // Never let TempDir recursively clean an unrelated replacement.
        if !fs::symlink_metadata(self.temp.path())
            .is_ok_and(|meta| meta.is_dir() && meta.dev() == self.dev && meta.ino() == self.ino)
        {
            self.temp.disable_cleanup(true);
        }
    }
}

struct Baseline {
    folder: Option<Folder>,
    // Recall may have filtered a value that was unknown at the last save.
    stored: Stamp,
    shown: Stamp,
    // The observer published new notes, but the working file may still
    // contain the previous version. That version is never a pending edit.
    pending_refresh: bool,
    settled: bool,
}

pub(crate) struct Working {
    source: Memory,
    revocations: u64,
    id: SessionId,
    directory: Directory,
    path: PathBuf,
    last: Mutex<Baseline>,
    closed: tokio::sync::watch::Sender<()>,
}

impl Memory {
    pub(crate) fn forget_working_files(&self, family: &[SessionId]) {
        if let Ok(mut idle) = self.idle.lock() {
            let removed: Vec<_> = family.iter().filter_map(|id| idle.remove(id)).collect();
            drop(idle);
            drop(removed);
        }
    }

    // A reviewer writes the parent's notes under an independent grant.
    // It must never borrow or return the parent's ordinary directory.
    pub(crate) fn working(&self, id: SessionId) -> Result<Working, String> {
        self.prepare(id, None)
    }

    pub(crate) fn session_working(&self, id: SessionId) -> Result<Working, String> {
        let folder = self.idle.lock().map_err(|_| STORAGE)?.remove(&id);
        self.prepare(id, folder)
    }

    fn prepare(&self, id: SessionId, folder: Option<Folder>) -> Result<Working, String> {
        let revocations = self.revocations()?;
        let saved = self.load(id)?;
        self.check_revocations(revocations)?;
        let (folder, directory) = match folder.and_then(Folder::reopen) {
            Some(pair) => pair,
            None => Folder::create()?,
        };
        for component in directory.path().ancestors() {
            outside_repository(component)?;
        }
        let path = directory.path().join(NOTES);
        if path
            .to_str()
            .is_none_or(|name| name.chars().any(char::is_control))
        {
            return Err(STORAGE.into());
        }
        // Replace even an unchanged file. Edits made while idle and handles
        // still open in a previous command must not carry into this run.
        directory
            .write(NOTES, saved.text.as_bytes(), || {
                self.validate(&saved.text)
                    .map_err(|_| SettingsError::Conflict)
            })
            .map_err(storage_error)?;
        Ok(Working {
            source: self.clone(),
            revocations,
            id,
            directory,
            path,
            last: Mutex::new(Baseline {
                folder: Some(folder),
                stored: saved.original,
                shown: saved.visible,
                pending_refresh: false,
                settled: false,
            }),
            closed: tokio::sync::watch::channel(()).0,
        })
    }
}

impl Working {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    // Editors often replace the inode with a mode-0644 file. Only the
    // disposable copy may have that mode, inside its pinned 0700 directory.
    fn sample(&self) -> Result<Sample, String> {
        let file = File::from(
            rustix::fs::openat(
                self.directory.descriptor(),
                NOTES,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|_| STORAGE)?,
        );
        let before = file.metadata().map_err(|_| STORAGE)?;
        let dir = fs::symlink_metadata(self.directory.path()).map_err(|_| STORAGE)?;
        let pinned = self
            .directory
            .descriptor()
            .metadata()
            .map_err(|_| STORAGE)?;
        if dir.mode() & 0o077 != 0
            || dir.dev() != pinned.dev()
            || dir.ino() != pinned.ino()
            || !before.is_file()
            || before.nlink() != 1
            || before.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(STORAGE.into());
        }
        if before.len() > MAX_BYTES as u64 {
            return Err(FULL.into());
        }
        let mut contents = String::with_capacity(before.len() as usize);
        file.take(MAX_BYTES as u64 + 1)
            .read_to_string(&mut contents)
            .map_err(|_| FORMAT)?;
        let after = fs::symlink_metadata(&self.path).map_err(|_| STORAGE)?;
        if before.ino() != after.ino()
            || before.dev() != after.dev()
            || after.nlink() != 1
            || before.len() != after.len()
            || after.len() != contents.len() as u64
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Err("MEMORY.md is changing. Try again after the edit finishes.".into());
        }
        Ok(self.source.sample(contents))
    }

    fn rewrite(&self, expected: Stamp, text: &str) -> Result<(), String> {
        self.source.validate(text)?;
        self.directory
            .write(NOTES, text.as_bytes(), || {
                if !self
                    .sample()
                    .is_ok_and(|sample| sample.original == expected)
                    || self.source.validate(text).is_err()
                {
                    return Err(SettingsError::Conflict);
                }
                Ok(())
            })
            .map_err(storage_error)
    }

    pub(crate) fn notes(&self) -> Result<String, String> {
        let mut last = self.last.lock().map_err(|_| STORAGE)?;
        if last.folder.is_none() {
            return Err(STORAGE.into());
        }
        let mut saved = self.source.load(self.id)?;
        if last.pending_refresh || saved.original != last.stored || saved.visible != last.shown {
            // A reviewer and the parent can both be active. Refresh a clean
            // copy before recall, but never discard a pending local edit or
            // advance its baseline past a conflicting save.
            let local = self.sample()?;
            if local.original != last.shown {
                return Err(CONFLICT.into());
            }
            if !last.pending_refresh && saved.original == last.stored {
                // A value may also expire before we can persist the scrub.
                // Keep the filtered view and only scrub it further.
                saved.text = local.text;
                saved.visible = local.visible;
            }
            if last.shown != saved.visible {
                self.rewrite(last.shown, &saved.text)?;
            }
            last.stored = saved.original;
            last.shown = saved.visible;
            last.pending_refresh = false;
        }
        Ok(saved.text)
    }

    pub(crate) fn flush(&self) -> Result<(), String> {
        let mut last = self.last.lock().map_err(|_| STORAGE)?;
        if last.settled {
            return Err("This turn's memory file is closed.".into());
        }
        self.save_changes(&mut last)
    }

    /// Publish only against the exact notes the observer saw. Hold the
    /// watcher's fence and the saved chat's lock across both replacements.
    pub(crate) fn refine(
        &self,
        expected: &str,
        revised: &str,
        allowed: impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut last = self.last.lock().map_err(|_| STORAGE)?;
        if last.settled || last.folder.is_none() || !allowed() || expected == revised {
            return Err(CONFLICT.into());
        }
        self.source.validate(expected)?;
        self.source.validate(revised)?;
        self.source.check_revocations(self.revocations)?;
        let original = stamp(expected);
        if last.pending_refresh || last.shown != original || last.stored != original {
            return Err(CONFLICT.into());
        }
        let dir = self.source.directory(self.id, false)?.ok_or(CONFLICT)?;
        let _lock = dir.try_lock(LOCK).map_err(storage_error)?;
        let published = stamp(revised);
        let mut checked = false;
        let result = dir.write(NOTES, revised.as_bytes(), || {
            if !allowed()
                || !self
                    .sample()
                    .is_ok_and(|s| s.original == original && s.text == expected)
                || self.source.stored_stamp(&dir)? != Some(original)
                || self.source.validate(revised).is_err()
                || self.source.check_revocations(self.revocations).is_err()
            {
                return Err(SettingsError::Conflict);
            }
            checked = true;
            Ok(())
        });
        // A failed directory sync can follow a successful rename. Confirm
        // the exact bytes under the lock, but never accept a failed check
        // just because another writer already saved the proposed text.
        let retry_sync = result.is_err();
        if let Err(error) = result
            && (!checked
                || self.source.stored_stamp(&dir).map_err(storage_error)? != Some(published))
        {
            return Err(storage_error(error));
        }

        // A later local edit must compare against this publication even
        // when the working copy changed before we could refresh it.
        last.stored = published;
        last.pending_refresh = true;
        if retry_sync {
            dir.descriptor().sync_all().map_err(|_| STORAGE)?;
        }
        if allowed()
            && (self.rewrite(original, revised).is_ok()
                || self
                    .sample()
                    .is_ok_and(|s| s.original == published && s.visible == published))
        {
            last.shown = published;
            last.pending_refresh = false;
        }
        Ok(())
    }

    fn save_changes(&self, last: &mut Baseline) -> Result<(), String> {
        let contents = self.sample()?;
        self.save_sample(last, contents)
    }

    fn save_sample(&self, last: &mut Baseline, contents: Sample) -> Result<(), String> {
        // The first sample may have hidden a value that disappeared before
        // this read. Never publish an unverified edit, even on final settle.
        // A byte-for-byte copy of our filtered view is safe to persist.
        if contents.original != last.shown {
            self.source.check_revocations(self.revocations)?;
        }
        // An editor can write its own file before the watcher runs. Replace
        // that particular edit only, then publish the same filtered bytes.
        if contents.visible != contents.original {
            self.rewrite(contents.original, &contents.text)?;
        }
        if last.pending_refresh && contents.original == last.shown {
            // A watcher or final flush saw the stale working file. Keep
            // any additional filtering local until notes() refreshes it.
            last.shown = contents.visible;
            return Ok(());
        }
        if last.stored != contents.visible || last.shown != contents.original {
            self.source.persist(self.id, last.stored, &contents.text)?;
        }
        last.stored = contents.visible;
        last.shown = contents.visible;
        last.pending_refresh = false;
        Ok(())
    }

    /// A watcher may already be running on a blocking thread. Serialize
    /// closing with its save, even if permissions were withdrawn.
    pub(crate) fn settle(&self, allowed: impl FnOnce() -> bool) {
        if let Ok(mut last) = self.last.lock()
            && !last.settled
        {
            last.settled = true;
            if allowed() {
                let _ = self.save_changes(&mut last);
            }
        }
    }

    pub(crate) fn resume(&self) {
        if let Ok(mut last) = self.last.lock()
            && last.folder.is_some()
        {
            last.settled = false;
        }
    }

    // Called once, after the executor has finished (including any queued
    // input). Fence late workers before passing the path to the next run.
    pub(crate) fn park(&self) {
        let Ok(mut last) = self.last.lock() else {
            return;
        };
        let Some(folder) = last.folder.take() else {
            return;
        };
        if !last.settled
            || last.pending_refresh
            || !self
                .sample()
                .is_ok_and(|s| s.original == last.shown && s.visible == s.original)
        {
            last.settled = true;
            return;
        }
        drop(last);
        // Editors can leave backup copies of previous notes. Only retain
        // MEMORY.md, and unlink siblings relative to the pinned directory.
        let Ok(entries) = fs::read_dir(self.directory.path()) else {
            return;
        };
        for entry in entries {
            let Ok(entry) = entry else { return };
            let name = entry.file_name();
            if name != NOTES
                && rustix::fs::unlinkat(
                    self.directory.descriptor(),
                    &name,
                    rustix::fs::AtFlags::empty(),
                )
                .is_err()
            {
                return;
            }
        }
        if let Ok(mut idle) = self.source.idle.lock() {
            let previous = idle.insert(self.id, folder);
            drop(idle);
            drop(previous);
        }
    }

    pub(super) fn observe(
        &self,
        candidate: Option<Stamp>,
        allowed: impl FnOnce() -> bool,
    ) -> Option<Stamp> {
        let next = self.sample().ok()?;
        let mut last = self.last.lock().ok()?;
        if last.settled
            || (next.original == next.visible
                && next.visible == last.stored
                && next.original == last.shown)
        {
            return None;
        }
        if candidate == Some(next.original)
            && allowed()
            && let Ok(fresh) = self.sample()
            && fresh.original == next.original
            && self.save_sample(&mut last, fresh).is_ok()
        {
            return None;
        }
        Some(next.original)
    }

    /// Tool completion and settlement still save synchronously, including
    /// when the OS cannot provide a watch. Only sample in response to events.
    pub(crate) fn watch(
        self: &Arc<Self>,
        allowed: impl Fn() -> bool + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let mut closed = self.closed.subscribe();
        let allowed = Arc::new(allowed);
        let changes = changes::Changes::new(self.directory.path());
        tokio::spawn(async move {
            let Ok(mut changes) = changes else { return };
            loop {
                tokio::select! {
                    _ = closed.changed() => break,
                    result = changes.changed() => if result.is_err() { break },
                }
                // Coalesce bursts and confirm a stable sample before publishing.
                // A refused edit waits for another write, never a retry loop.
                let mut candidate = None;
                for _ in 0..2 {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let Some(copy) = weak.upgrade() else { return };
                    let permitted = allowed.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        copy.observe(candidate, || permitted())
                    })
                    .await;
                    let Ok(Some(next)) = result else { break };
                    candidate = Some(next);
                }
            }
        })
    }
}
