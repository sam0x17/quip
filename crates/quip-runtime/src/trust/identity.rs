//! What a trust decision binds to: the identities of the files a launch
//! opens, digests of definitions and entries in one canonical JSON form, and a
//! cache that keeps an unchanged file from being hashed again at every scan.
//!
//! Digests hash compact JSON whose object keys are in sorted order and whose
//! numbers are integers. The structs below declare their fields in that order;
//! a digest must never go through `serde_json::Value`, whose maps keep
//! insertion order in this workspace.

use super::{NotUtf8, PathRef, ResourceKind};
use quip_tools::native::launch_check::{FileIdentity, LaunchCheckError, LaunchFile, digest_file};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

/// How many identities [`IdentityCache::new`] keeps.
pub(super) const CACHE_CAPACITY: usize = 4096;

/// One file a launch opens, as a decision records it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct FileRef {
    /// The path the launch gives the process: the executable as it was
    /// found, or an argument joined to the server's working directory.
    pub launch: PathRef,
    /// The canonical path of the file `launch` led to.
    pub path: PathRef,
    /// Lowercase hexadecimal SHA-256 of the file's content.
    pub sha256: String,
    pub size: u64,
}

impl FileRef {
    /// Records `file` with its paths relative to the project `base` when they
    /// are inside it.
    pub fn new(file: &LaunchFile, base: &Path) -> Result<Self, NotUtf8> {
        Ok(Self {
            launch: PathRef::new(&file.path, base)?,
            path: PathRef::new(&file.identity.path, base)?,
            sha256: hex(&file.identity.sha256),
            size: file.identity.size,
        })
    }
}

/// A project resource definition with every value as its file writes it.
/// Templates such as `${TOKEN}` stay unexpanded, so a changed environment
/// value never changes the digest and no environment value is hashed.
pub(super) struct Definition<'a> {
    pub kind: ResourceKind,
    pub name: &'a str,
    /// The definition's file, relative to the discovery root.
    pub source: &'a str,
    pub command: Option<&'a str>,
    pub args: &'a [String],
    pub cwd: Option<&'a str>,
    pub env: &'a BTreeMap<String, String>,
    pub url: Option<&'a str>,
}

/// `sha256:` and the SHA-256 of a definition's canonical JSON:
/// `{args, command, cwd, env: [[name, value]…], kind, name, source, url}`.
pub(super) fn definition_digest(definition: &Definition<'_>) -> String {
    #[derive(Serialize)]
    struct Canonical<'a> {
        args: &'a [String],
        command: Option<&'a str>,
        cwd: Option<&'a str>,
        env: Vec<(&'a str, &'a str)>,
        kind: ResourceKind,
        name: &'a str,
        source: &'a str,
        url: Option<&'a str>,
    }
    digest(&Canonical {
        args: definition.args,
        command: definition.command,
        cwd: definition.cwd,
        env: definition
            .env
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect(),
        kind: definition.kind,
        name: definition.name,
        source: definition.source,
        url: definition.url,
    })
}

/// The parts of one entry that [`entry_digest`] covers.
pub(super) struct EntryParts<'a> {
    pub kind: ResourceKind,
    pub id: &'a str,
    pub source: &'a str,
    pub definition_digest: &'a str,
    pub executable: Option<&'a FileRef>,
    pub referenced: &'a [FileRef],
}

/// `sha256:` and the SHA-256 of an entry's canonical JSON:
/// `{definition_digest, executable, id, kind, referenced, source}`.
pub(super) fn entry_digest(parts: &EntryParts<'_>) -> String {
    #[derive(Serialize)]
    struct Canonical<'a> {
        definition_digest: &'a str,
        executable: Option<&'a FileRef>,
        id: &'a str,
        kind: ResourceKind,
        referenced: &'a [FileRef],
        source: &'a str,
    }
    digest(&Canonical {
        definition_digest: parts.definition_digest,
        executable: parts.executable,
        id: parts.id,
        kind: parts.kind,
        referenced: parts.referenced,
        source: parts.source,
    })
}

/// `sha256:` and the SHA-256 of a manifest's canonical JSON, the list
/// `[[id, entry_digest]…]` in the order given, which callers sort by id.
pub(super) fn manifest_digest<'a>(entries: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    digest(&entries.collect::<Vec<_>>())
}

/// `sha256:` and the SHA-256 of `value`'s compact JSON.
pub(super) fn digest<T: Serialize + ?Sized>(value: &T) -> String {
    let json = serde_json::to_vec(value).expect("digest input has string keys and no floats");
    format!("sha256:{}", hex(&Sha256::digest(&json)))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// File identities by canonical path and status, least recently used first
/// out. A scan looks each file up by a fresh status, so a file is read and
/// hashed again only when it changed, when it is new to the cache, or when
/// its last hash was taken so soon after a change that the status cannot
/// prove the content unchanged.
pub struct IdentityCache {
    inner: Mutex<Lru>,
}

type Key = (PathBuf, u64, u64, u64, i128, i128);

struct Lru {
    capacity: usize,
    tick: u64,
    entries: HashMap<Key, (FileIdentity, u64)>,
    order: BTreeMap<u64, Key>,
}

impl Default for IdentityCache {
    fn default() -> Self {
        Self::new()
    }
}

impl IdentityCache {
    /// A cache of 4096 identities.
    pub fn new() -> Self {
        Self::with_capacity(CACHE_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Lru {
                capacity: capacity.max(1),
                tick: 0,
                entries: HashMap::new(),
                order: BTreeMap::new(),
            }),
        }
    }

    /// The launch file for `path`, which may be at most `max` bytes: `path`
    /// as the launch names it and the identity of the file it leads to,
    /// hashed with [`digest_file`] unless the cache holds it.
    pub fn file(&self, path: &Path, max: u64) -> Result<LaunchFile, LaunchCheckError> {
        self.file_with(path, max, digest_file)
    }

    fn file_with(
        &self,
        path: &Path,
        max: u64,
        hash: impl FnOnce(&Path, u64) -> Result<FileIdentity, LaunchCheckError>,
    ) -> Result<LaunchFile, LaunchCheckError> {
        let identity = match self.cached(path) {
            Some(identity) if identity.size > max => {
                return Err(LaunchCheckError::TooLarge(identity.path));
            }
            Some(identity) => identity,
            None => {
                let identity = hash(path, max)?;
                self.insert(identity.clone());
                identity
            }
        };
        Ok(LaunchFile {
            path: path.to_path_buf(),
            identity,
        })
    }

    /// How many identities the cache holds.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn cached(&self, path: &Path) -> Option<FileIdentity> {
        let canonical = fs::canonicalize(path).ok()?;
        let metadata = fs::symlink_metadata(&canonical).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let nanoseconds = |seconds: i64, nanoseconds: i64| {
            i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
        };
        let key = (
            canonical,
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            nanoseconds(metadata.mtime(), metadata.mtime_nsec()),
            nanoseconds(metadata.ctime(), metadata.ctime_nsec()),
        );
        let mut lru = self.lock();
        lru.tick += 1;
        let tick = lru.tick;
        let (identity, used) = lru.entries.get_mut(&key)?;
        // A status taken this soon after a change does not prove that the
        // content is the one hashed, so such an identity is hashed again.
        if identity.racy {
            return None;
        }
        let previous = std::mem::replace(used, tick);
        let identity = identity.clone();
        lru.order.remove(&previous);
        lru.order.insert(tick, key);
        Some(identity)
    }

    fn insert(&self, identity: FileIdentity) {
        let key = (
            identity.path.clone(),
            identity.dev,
            identity.ino,
            identity.size,
            identity.mtime_ns,
            identity.ctime_ns,
        );
        let mut lru = self.lock();
        lru.tick += 1;
        let tick = lru.tick;
        if let Some((_, previous)) = lru.entries.insert(key.clone(), (identity, tick)) {
            lru.order.remove(&previous);
        }
        lru.order.insert(tick, key);
        while lru.entries.len() > lru.capacity {
            let Some((_, oldest)) = lru.order.pop_first() else {
                break;
            };
            lru.entries.remove(&oldest);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Lru> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;
