use crate::{Result, RuntimeError, RuntimePaths};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const LOCK_OWNER: &[u8] = b"strapon state lock v1\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallationName {
    Quip,
    Strapon,
}

impl InstallationName {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Quip => "quip",
            Self::Strapon => "strapon",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Binding {
    application: String,
    version: u32,
    state: PathBuf,
    config: PathBuf,
}

impl Binding {
    pub(crate) fn installation_name(
        &self,
        state: &Path,
        config: &Path,
    ) -> Option<InstallationName> {
        if self.version != 1 || self.state != state || self.config != config {
            return None;
        }
        [InstallationName::Quip, InstallationName::Strapon]
            .into_iter()
            .find(|name| name.as_str() == self.application)
    }
}

/// Holds the exclusive OS lock until all database workers have stopped.
pub struct StateGuard {
    pub paths: RuntimePaths,
    _lock: StateLock,
}

struct StateLock {
    file: File,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        // A forked child can retain the open file description until exec.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

impl StateGuard {
    pub fn acquire(paths: &RuntimePaths) -> Result<Self> {
        private_directory(&paths.state)?;
        private_directory(&paths.config)?;
        let paths = RuntimePaths::new(
            fs::canonicalize(&paths.state)?,
            fs::canonicalize(&paths.config)?,
        )?;
        let binding_path = paths.state.join("binding.json");
        let lock_path = paths.state.join("daemon.lock");
        check_regular_if_present(&lock_path)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&lock_path)?;
        fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
            RuntimeError::State(format!(
                "another daemon owns this state directory, or it cannot be locked: {error}"
            ))
        })?;
        let mut lock = StateLock { file };
        let mut marker = Vec::new();
        (&mut lock.file)
            .take(LOCK_OWNER.len() as u64 + 1)
            .read_to_end(&mut marker)?;
        // An interrupted marker write is recoverable only before creating any
        // binding temporary files, or once a valid binding already exists.
        if !LOCK_OWNER.starts_with(&marker) {
            return Err(RuntimeError::State(
                "state lock contains an unknown ownership marker".into(),
            ));
        }
        check_regular_if_present(&binding_path)?;
        let binding_exists = binding_path.try_exists()?;
        if binding_exists {
            let existing: Binding = serde_json::from_slice(&fs::read(&binding_path)?)?;
            if existing
                .installation_name(&paths.state, &paths.config)
                .is_none()
            {
                return Err(RuntimeError::State(
                    "state/config binding differs; an offline rebind is required".into(),
                ));
            }
        } else {
            recover_binding_initialization(&paths.state, marker == LOCK_OWNER)?;
        }
        if !binding_exists || marker != LOCK_OWNER {
            persist_lock_owner(&mut lock.file, &paths.state, &marker, &mut File::sync_all)?;
        }
        if !binding_exists {
            let binding = Binding {
                application: InstallationName::Quip.as_str().into(),
                version: 1,
                state: paths.state.clone(),
                config: paths.config.clone(),
            };
            let temporary = paths
                .state
                .join(format!("binding.{}.tmp", quip_types::CommandId::new()));
            let result = (|| -> Result<()> {
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&temporary)?;
                file.write_all(&serde_json::to_vec(&binding)?)?;
                file.sync_all()?;
                fs::rename(&temporary, &binding_path)?;
                File::open(&paths.state)?.sync_all()?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temporary);
            }
            result?;
        }
        Ok(Self { paths, _lock: lock })
    }
}

fn persist_lock_owner(
    lock: &mut File,
    state: &Path,
    marker: &[u8],
    sync_file: &mut impl FnMut(&File) -> io::Result<()>,
) -> io::Result<()> {
    if marker != LOCK_OWNER {
        lock.seek(SeekFrom::Start(0))?;
        lock.write_all(LOCK_OWNER)?;
        lock.set_len(LOCK_OWNER.len() as u64)?;
    }
    // Complete bytes may have survived a process crash in the page cache before
    // either fsync. Retry both barriers before opening any binding temporary.
    sync_file(lock)?;
    sync_file(&File::open(state)?)?;
    Ok(())
}

fn recover_binding_initialization(state: &Path, owned: bool) -> Result<()> {
    let mut temporary_files = Vec::new();
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "daemon.lock" {
            continue;
        }
        let recognized = name
            .to_str()
            .and_then(|name| name.strip_prefix("binding."))
            .and_then(|name| name.strip_suffix(".tmp"))
            .is_some_and(|id| {
                id.parse::<quip_types::CommandId>()
                    .is_ok_and(|parsed| parsed.to_string() == id)
            });
        if !owned || !recognized {
            return Err(RuntimeError::State(
                "state directory contains unowned files; choose an empty Quip state directory"
                    .into(),
            ));
        }
        let path = entry.path();
        check_regular_if_present(&path)?;
        temporary_files.push(path);
    }
    // Validate the entire directory before deleting anything. A similarly named
    // unrelated file must leave every existing file available for inspection.
    if !temporary_files.is_empty() {
        for path in temporary_files {
            fs::remove_file(path)?;
        }
        File::open(state)?.sync_all()?;
    }
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    create_private_directories(path, &mut |parent| File::open(parent)?.sync_all())?;
    let metadata = fs::metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(RuntimeError::State(format!(
            "{} must be a directory owned by the current user with mode 0700",
            path.display()
        )));
    }
    Ok(())
}

fn create_private_directories(
    path: &Path,
    sync_directory: &mut impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match fs::metadata(existing) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "runtime directory path is occupied by another resource",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing);
                existing = directory_parent(existing).ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }

    // The deepest existing ancestor may be a directory created just before an
    // interrupted startup. Persist its entry before creating anything below it.
    if let Some(parent) = directory_parent(existing) {
        sync_directory(parent)?;
    }
    for directory in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && fs::metadata(directory)?.is_dir() => {}
            Err(error) => return Err(error),
        }
        if let Some(parent) = directory_parent(directory) {
            sync_directory(parent)?;
        }
    }
    Ok(())
}

fn directory_parent(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

pub(crate) fn check_regular_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if !metadata.is_file()
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.permissions().mode() & 0o077 != 0 =>
        {
            Err(RuntimeError::State(format!(
                "{} is not a private regular file owned by this user",
                path.display()
            )))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
