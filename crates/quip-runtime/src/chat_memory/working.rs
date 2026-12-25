//! The stable file lives in the daemon's state directory. The only path
//! given to the model is a private, disposable copy for one execution.
use super::*;
use rustix::fs::{Mode, OFlags};
use std::{
    fs::File,
    io::Read,
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::Mutex,
    time::Duration,
};

struct Baseline {
    // Recall may have filtered a value that was unknown at the last save.
    stored: Stamp,
    shown: Stamp,
    settled: bool,
}

pub(crate) struct Working {
    source: Memory,
    revocations: u64,
    id: SessionId,
    directory: Directory,
    path: PathBuf,
    last: Mutex<Baseline>,
    _private: tempfile::TempDir,
}

impl Memory {
    pub(crate) fn working(&self, id: SessionId) -> Result<Working, String> {
        let revocations = self.revocations()?;
        let saved = self.load(id)?;
        self.check_revocations(revocations)?;
        let temp = tempfile::Builder::new()
            .prefix("quip-memory-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|_| STORAGE)?;
        let directory = Directory::open(temp.path())
            .map_err(storage_error)?
            .ok_or(STORAGE)?;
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
                stored: saved.original,
                shown: saved.visible,
                settled: false,
            }),
            _private: temp,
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
        let mut saved = self.source.load(self.id)?;
        if saved.original != last.stored || saved.visible != last.shown {
            // A reviewer and the parent can both be active. Refresh a clean
            // copy before recall, but never discard a pending local edit or
            // advance its baseline past a conflicting save.
            let local = self.sample()?;
            if local.original != last.shown {
                return Err(CONFLICT.into());
            }
            if saved.original == last.stored {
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
        if last.stored != contents.visible || last.shown != contents.original {
            self.source.persist(self.id, last.stored, &contents.text)?;
        }
        last.stored = contents.visible;
        last.shown = contents.visible;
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
        if let Ok(mut last) = self.last.lock() {
            last.settled = false;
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

    /// Tool boundaries flush synchronously. For longer commands and editor
    /// renames, also detect changes that stay stable across two samples.
    pub(crate) fn watch(
        self: &Arc<Self>,
        allowed: impl Fn() -> bool + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let allowed = Arc::new(allowed);
        tokio::spawn(async move {
            let mut candidate = None;
            loop {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let Some(copy) = weak.upgrade() else { break };
                let permitted = allowed.clone();
                let result =
                    tokio::task::spawn_blocking(move || copy.observe(candidate, || permitted()))
                        .await;
                let Ok(next) = result else { break };
                candidate = next;
            }
        })
    }
}
