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

pub(crate) struct Working {
    source: Memory,
    id: SessionId,
    directory: Directory,
    path: PathBuf,
    last: Mutex<String>,
    _private: tempfile::TempDir,
}

impl Memory {
    pub(crate) fn working(&self, id: SessionId) -> Result<Working, String> {
        let text = self.read(id)?;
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
            .write(NOTES, text.as_bytes(), || Ok(()))
            .map_err(storage_error)?;
        Ok(Working {
            source: self.clone(),
            id,
            directory,
            path,
            last: Mutex::new(text),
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
    fn sample(&self) -> Result<String, String> {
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
        let mut contents = String::new();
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
        Ok(contents)
    }

    pub(crate) fn notes(&self) -> Result<String, String> {
        let mut last = self.last.lock().map_err(|_| STORAGE)?;
        let saved = self.source.read(self.id)?;
        if saved != *last {
            // A reviewer and the parent can both be active. Refresh a clean
            // copy before recall, but never discard a pending local edit or
            // advance its baseline past a conflicting save.
            if self.sample()? != *last {
                return Err(CONFLICT.into());
            }
            self.directory
                .write(NOTES, saved.as_bytes(), || {
                    if self.sample().as_ref() != Ok(&*last) {
                        return Err(SettingsError::Conflict);
                    }
                    Ok(())
                })
                .map_err(storage_error)?;
            *last = saved.clone();
        }
        Ok(saved)
    }

    pub(crate) fn flush(&self) -> Result<(), String> {
        let mut last = self.last.lock().map_err(|_| STORAGE)?;
        let contents = self.sample()?;
        if *last != contents {
            self.source.save(self.id, &last, &contents)?;
            *last = contents;
        }
        Ok(())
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
                let result = tokio::task::spawn_blocking(move || {
                    let next = copy.sample().ok()?;
                    if next == *copy.last.lock().ok()? {
                        return None;
                    }
                    if candidate.as_ref() == Some(&next) && permitted() {
                        let mut last = copy.last.lock().ok()?;
                        if copy.sample().ok()? == next
                            && copy.source.save(copy.id, &last, &next).is_ok()
                        {
                            *last = next;
                            return None;
                        }
                    }
                    Some(next)
                })
                .await;
                let Ok(next) = result else { break };
                candidate = next;
            }
        })
    }
}
