//! Private, per-chat notes. The daemon supplies all session ids. Neither a
//! workspace path nor model-selected text is ever used as a file name.

use crate::settings::{
    SettingsError, SettingsResult,
    filesystem::{Directory, Lock},
};
use quip_agent::redact::SecretRedactor;
use quip_secrets::KnownSecrets;
mod working;
use quip_types::{BranchId, NodeId, SessionId};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
pub(crate) use working::Working;

const NOTES: &str = "MEMORY.md";
const DECISION: &str = "migration.json";
const LOCK: &str = "memory.lock";
// Storage and temporary edits use this limit. Only a short preview goes
// into the model request. File tools can search the full document.
const MAX_BYTES: usize = 1024 * 1024;
const MAX_DECISION: usize = 1024;
const FORMAT: &str = "Use UTF-8 Markdown without control characters in MEMORY.md.";
const FULL: &str = "MEMORY.md exceeds 1 MiB. The saved copy is unchanged. Shorten the temporary file and try again.";
const CONFLICT: &str = "Another writer changed chat memory. Your unsaved edits remain only in this turn's temporary file. Review them now and reconcile with the saved notes in a new turn.";
const STORAGE: &str = "Cannot access private chat memory. Check the Quip state directory, file ownership, permissions and sizes.";

#[derive(Clone)]
pub(crate) struct Memory {
    state: PathBuf,
    secrets: Option<Arc<SecretRedactor>>,
}

/// Pin the empty destination while Git prepares the workspace. No parent
/// text is published if checkout creation fails.
pub(crate) struct Snapshot {
    dir: Directory,
    _lock: Lock,
    text: String,
}

impl Snapshot {
    pub(crate) fn publish(self) -> Result<(), String> {
        replace(
            &self.dir,
            NOTES,
            MAX_BYTES,
            None,
            Some(self.text.as_bytes()),
        )
    }
}

/// Independent of the notes themselves. Edits cannot create an authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Migration {
    Skipped,
    // A pre-checkpoint approval remains limited to editing notes.
    Approved {
        child: SessionId,
        branch: BranchId,
        head: NodeId,
    },
    Review {
        child: SessionId,
        branch: BranchId,
        head: NodeId,
        checkpoint: NodeId,
    },
    Applied {
        checkpoint: NodeId,
    },
    Incomplete,
}

impl Memory {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            state: state.to_owned(),
            secrets: None,
        }
    }

    // StateGuard already created and checked the daemon's state root. Pin it
    // again, then open each component beneath it with no symlink traversal.
    fn directory(&self, id: SessionId, create: bool) -> Result<Option<Directory>, String> {
        let Some(mut directory) = Directory::open(&self.state).map_err(storage_error)? else {
            return Ok(None);
        };
        for ancestor in directory.path().ancestors() {
            outside_repository(ancestor)?;
        }
        for name in ["memory", &id.to_string()] {
            let Some(child) = directory.child(name, create).map_err(storage_error)? else {
                return Ok(None);
            };
            outside_repository(child.path())?;
            directory = child;
        }
        Ok(Some(directory))
    }

    fn locked(&self, id: SessionId) -> Result<(Directory, Lock), String> {
        let dir = self.directory(id, true)?.ok_or(STORAGE)?;
        let lock = dir.try_lock(LOCK).map_err(storage_error)?;
        Ok((dir, lock))
    }

    pub(crate) fn read(&self, id: SessionId) -> Result<String, String> {
        let Some(dir) = self.directory(id, false)? else {
            return Ok(String::new());
        };
        let bytes = dir
            .read(NOTES, MAX_BYTES)
            .map_err(storage_error)?
            .unwrap_or_default();
        let text = String::from_utf8(bytes).map_err(|_| FORMAT)?;
        self.validate(&text)?;
        Ok(text)
    }

    pub(crate) fn with_secrets(mut self, secrets: Arc<SecretRedactor>) -> Self {
        self.secrets = Some(secrets);
        self
    }

    fn validate(&self, text: &str) -> Result<(), String> {
        if text.len() > MAX_BYTES {
            return Err(FULL.into());
        }
        if text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
        {
            return Err(FORMAT.into());
        }
        if KnownSecrets::default().redact_generated(text) != text
            || self
                .secrets
                .as_ref()
                .is_some_and(|s| s.redact(text) != text)
        {
            return Err(
                "Chat memory cannot contain credentials. Remove sensitive values first.".into(),
            );
        }
        Ok(())
    }

    fn save(&self, id: SessionId, previous: &str, text: &str) -> Result<(), String> {
        self.validate(text)?;
        let (dir, _lock) = self.locked(id)?;
        let current = dir.read(NOTES, MAX_BYTES).map_err(storage_error)?;
        if current.as_deref().unwrap_or_default() != previous.as_bytes()
            && current.as_deref() != Some(text.as_bytes())
        {
            return Err(CONFLICT.into());
        }
        replace(
            &dir,
            NOTES,
            MAX_BYTES,
            current.as_deref(),
            Some(text.as_bytes()),
        )
    }

    /// One explicitly requested copy. Later writes on either side are
    /// independent. Registration retries never overwrite earlier edits.
    pub(crate) fn prepare_snapshot(
        &self,
        from: SessionId,
        to: SessionId,
    ) -> Result<Option<Snapshot>, String> {
        let text = self.read(from)?;
        if text.is_empty() {
            return Ok(None);
        }
        let (dir, _lock) = self.locked(to)?;
        match dir.read(NOTES, MAX_BYTES).map_err(storage_error)? {
            Some(existing) if existing == text.as_bytes() => Ok(None),
            Some(_) => Err("Child memory already exists. No notes were copied.".into()),
            None => Ok(Some(Snapshot { dir, _lock, text })),
        }
    }

    // Discover pending reviews only on startup. Directory names are hints,
    // never authority. Read the decision through the normal pinned path.
    pub(crate) fn pending_reviews(&self) -> Vec<(SessionId, SessionId)> {
        let Some(dir) = Directory::open(&self.state)
            .ok()
            .flatten()
            .and_then(|state| state.child("memory", false).ok().flatten())
        else {
            return Vec::new();
        };
        let Ok(entries) = fs::read_dir(dir.path()) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let parent = entry.file_name().to_str()?.parse().ok()?;
                match self.migration(parent).ok()?? {
                    Migration::Review { child, .. } => Some((parent, child)),
                    _ => None,
                }
            })
            .collect()
    }

    pub(crate) fn migration(&self, id: SessionId) -> Result<Option<Migration>, String> {
        let Some(dir) = self.directory(id, false)? else {
            return Ok(None);
        };
        let bytes = dir.read(DECISION, MAX_DECISION).map_err(storage_error)?;
        decode(bytes.as_deref())
    }

    pub(crate) fn compare_migration(
        &self,
        id: SessionId,
        expected: Option<&Migration>,
        next: Option<&Migration>,
    ) -> Result<bool, String> {
        let (dir, _lock) = self.locked(id)?;
        let current = dir.read(DECISION, MAX_DECISION).map_err(storage_error)?;
        if decode(current.as_deref())?.as_ref() != expected {
            return Ok(false);
        }
        let bytes = next
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|_| STORAGE)?;
        replace(
            &dir,
            DECISION,
            MAX_DECISION,
            current.as_deref(),
            bytes.as_deref(),
        )?;
        Ok(true)
    }
}

fn outside_repository(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path.join(".git")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(STORAGE.into()),
        Ok(_) => Err("Chat memory requires Quip state outside a Git checkout.".into()),
    }
}

fn decode(bytes: Option<&[u8]>) -> Result<Option<Migration>, String> {
    bytes
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| "Cannot read the chat memory migration decision.".into())
}

// Cooperating writers are excluded by the caller's lock. Check for edits
// from other programs again just before the atomic replacement or unlink.
fn replace(
    dir: &Directory,
    name: &str,
    max: usize,
    current: Option<&[u8]>,
    next: Option<&[u8]>,
) -> Result<(), String> {
    if next == current {
        return Ok(());
    }
    let check = || -> SettingsResult<()> {
        if dir.read(name, max)?.as_deref() != current {
            return Err(SettingsError::Conflict);
        }
        Ok(())
    };
    match next {
        Some(bytes) => dir.write(name, bytes, check),
        None => dir.remove(name, check),
    }
    .map_err(storage_error)
}

fn storage_error(error: SettingsError) -> String {
    match error {
        SettingsError::Conflict => "Chat memory changed. Read it again before updating.",
        SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
            "Chat memory is busy. Try again."
        }
        _ => STORAGE,
    }
    .into()
}

#[cfg(test)]
mod tests;
