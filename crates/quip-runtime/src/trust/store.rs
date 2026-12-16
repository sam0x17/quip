//! Saved project trust decisions, in `<state>/trust/projects.json`.
//!
//! The file is machine-local policy: it never enters the journal, an export
//! or an import, and the CLI can edit it without a daemon. The daemon and the
//! CLI serialize writes on `<state>/trust/lock`. A write reads the file under
//! the lock, applies its change, removes the grants of chats that no longer
//! exist, evicts what its [`Eviction`] allows to stay within the limits, and
//! replaces the file atomically with the next store revision. Reads are
//! cached by the status of the file and of `<state>/trust/`, so an unchanged
//! file is never parsed twice, and a directory made readable by others, or
//! private again, is noticed at the next read.
//!
//! Grants and records are ordered by revision, and an ephemeral chat's grant
//! is never written, so revisions must keep rising when the file is moved
//! aside or replaced by an older copy. A write's revision is therefore past
//! the file's and every revision this process has seen, and at least the
//! current time in microseconds: a decision saved after a move or a restore,
//! by this process or another, is newer than every grant made before it.
//!
//! A file that cannot be read or is invalid is never a narrowing and never
//! overwritten: readers keep the last good parse of this process, or no saved
//! decision at all, and every write is refused until the file is moved aside.

use super::{ProjectScan, ResourceKind, scan::MAX_MANIFEST_ENTRIES};
use crate::settings::{
    SettingsError,
    filesystem::{Directory, Lock},
};
use quip_types::{DefaultProjectTrust, SessionId};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

/// The format version of `projects.json`.
pub const STORE_VERSION: u32 = 1;
/// Largest `projects.json`.
pub const MAX_STORE_BYTES: usize = 8 * 1024 * 1024;
/// Most decisions saved by a user, which are never evicted.
pub const MAX_EXPLICIT_RECORDS: usize = 2048;
/// Most records that follow a trusted parent folder.
pub const MAX_DERIVED_RECORDS: usize = 2048;
/// Most chat grants. Past it, the oldest grants that admit nothing are
/// evicted, unless the write keeps grants ([`Eviction::KeepGrants`]);
/// trusted grants never are.
pub const MAX_GRANTS: usize = 512;
/// Largest approved entry, as compact JSON.
pub const MAX_ENTRY_BYTES: usize = 640;
/// Longest approved entry summary.
const MAX_SUMMARY_BYTES: usize = 128;
const MAX_PATH_BYTES: usize = 4096;
const MAX_ID_BYTES: usize = 64;

const DIRECTORY: &str = "trust";
const FILE: &str = "projects.json";
const LOCK: &str = "lock";

/// The contents of `projects.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreFile {
    pub version: u32,
    /// Raised by every write: past the file's revision and every revision
    /// the writing process has seen, and to at least the current time in
    /// microseconds.
    pub revision: u64,
    /// Decisions by canonical folder.
    #[serde(default)]
    pub records: BTreeMap<String, Record>,
    /// Grants by chat.
    #[serde(default)]
    pub sessions: BTreeMap<SessionId, Grant>,
}

/// A decision saved for a folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub trusted: bool,
    /// The store revision of the write that set it.
    pub revision: u64,
    pub decided_at_ms: u64,
    pub decided_by: DecidedBy,
    /// The resources the decision approved. An untrusted record has none,
    /// and a trusted one saved for a parent folder pins none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<ApprovedManifest>,
}

impl Record {
    /// Whether a user saved it, rather than it following a parent folder.
    pub fn is_explicit(&self) -> bool {
        self.parent().is_none()
    }

    /// The trusted parent folder a derived record follows.
    pub fn parent(&self) -> Option<&str> {
        match &self.decided_by {
            DecidedBy::Parent(parent) | DecidedBy::Baseline(parent) => Some(parent),
            DecidedBy::Tui | DecidedBy::Cli => None,
        }
    }

    /// Whether it is a baseline, which no user chose for its folder.
    pub fn is_baseline(&self) -> bool {
        matches!(self.decided_by, DecidedBy::Baseline(_))
    }
}

/// Who saved a record.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// A choice in the terminal.
    Tui,
    /// `quip trust`.
    Cli,
    /// Trust parent folder, chosen for this folder in the terminal or with
    /// `quip trust allow --parent`, which saved the folder it names as
    /// trusted in the same write. It applies only while that folder's own
    /// record is trusted and applies, and no folder between them is
    /// explicitly untrusted.
    Parent(String),
    /// A baseline, recorded when a new chat opened under the trusted folder
    /// it names. It applies as `Parent` does, but no user chose it for this
    /// folder: it replaces a chat's grant only as that folder's decision
    /// would.
    Baseline(String),
}

/// A user who saves a choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Decider {
    Tui,
    Cli,
}

impl From<Decider> for DecidedBy {
    fn from(decider: Decider) -> Self {
        match decider {
            Decider::Tui => Self::Tui,
            Decider::Cli => Self::Cli,
        }
    }
}

/// A decision for one chat: "this session only", `--approve` or
/// `--no-approve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// The discovery root it was made for. It applies only while the chat's
    /// folder is still this one.
    pub root: String,
    pub trusted: bool,
    /// The store revision of the write that set it; for an ephemeral chat's
    /// grant, which is never written, the revision it was made at.
    pub revision: u64,
    pub decided_at_ms: u64,
    /// When it was last set. Eviction removes the oldest untrusted grants
    /// first.
    pub last_used_ms: u64,
    /// The resources a trusted grant approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<ApprovedManifest>,
}

/// The resources a decision approved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedManifest {
    /// The scan's `manifest_digest` when it was approved.
    pub manifest_digest: String,
    /// At most 64, by id.
    pub entries: BTreeMap<String, ApprovedEntry>,
}

impl ApprovedManifest {
    /// The manifest of `scan`: its valid entries in id order, at most 64.
    pub fn of(scan: &ProjectScan) -> Self {
        let entries = scan
            .manifest()
            .filter_map(|(id, _)| {
                let entry = scan.entry(id)?;
                let resolved = entry.resolved()?;
                Some((
                    id.to_owned(),
                    ApprovedEntry {
                        entry_digest: resolved.entry_digest.clone(),
                        definition: resolved.definition_digest.clone(),
                        executable: resolved.executable_digest.clone(),
                        referenced: resolved.referenced_digest.clone(),
                        kind: entry.kind,
                        summary: entry.summary.clone(),
                    },
                ))
            })
            .collect();
        Self {
            manifest_digest: scan.manifest_digest.clone(),
            entries,
        }
    }
}

/// One approved resource, with the digests of its parts so that a changed
/// resource can name what changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedEntry {
    pub entry_digest: String,
    /// The definition's digest.
    pub definition: String,
    /// The executable record's digest, for a resource that starts a process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    /// The referenced files' digest.
    pub referenced: String,
    pub kind: ResourceKind,
    /// The display-safe summary the user reviewed, with a URL redacted.
    pub summary: String,
}

/// What the store knows about a grant's chat when it writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatPresence {
    /// The journal holds the chat. `root` is its current discovery root,
    /// when it can be found.
    Present {
        archived: bool,
        root: Option<String>,
    },
    /// The journal has no such chat: its grant is removed.
    Missing,
    /// The journal cannot be read here: the grant is kept and counts as a
    /// live chat's.
    Unknown,
}

/// What a write may evict to stay within the store's limits.
///
/// Evicting an untrusted grant returns its chat to the decision below it,
/// usually none. Under `default_project_trust = "ask"` or `"never"` the chat
/// then starts nothing the grant kept off, but `"always"` admits its pending
/// resources. Evicting a derived record can do the same: the record for an
/// untrusted grant's folder, and those it follows, can be what keeps a newer
/// decision for a folder above from replacing the grant (see
/// `derived_victims`). A writer that may have to evict therefore passes the
/// mode for the policy in force when it writes, read before it takes the
/// store lock, and one that cannot read the policy keeps grants. A grant or
/// record evicted under `"ask"` or `"never"` stays gone: once the policy
/// becomes `"always"`, that chat's pending resources start. The same holds
/// when the policy changes between the writer's read and its write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eviction {
    /// The oldest untrusted grants that may go (see `grant_victims`), then
    /// derived records: for a write under `"ask"` or `"never"`.
    UntrustedGrants,
    /// Derived records only, and none that an untrusted grant depends on,
    /// so every grant stays and keeps its effect: for a write under
    /// `"always"`, by a writer that cannot read the policy, or by one that
    /// only removes.
    KeepGrants,
}

impl Eviction {
    /// The mode for a write while `policy` is in force.
    pub fn under(policy: DefaultProjectTrust) -> Self {
        match policy {
            DefaultProjectTrust::Always => Self::KeepGrants,
            DefaultProjectTrust::Ask | DefaultProjectTrust::Never => Self::UntrustedGrants,
        }
    }
}

/// Why a store operation or a choice failed. The texts are display-safe.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TrustError {
    /// The folder or its resources changed since the user reviewed them.
    #[error("project resources changed; review them again")]
    Conflict,
    #[error("Child agents use the root chat's project trust.")]
    Child,
    #[error("too many project resources (limit 64)")]
    TooMany,
    #[error("{0} has no parent folder")]
    NoParent(String),
    #[error("the choice names another chat")]
    OtherChat,
    #[error("trust store is invalid; move it aside: {0}")]
    StoreInvalid(String),
    /// The change would leave a file that readers refuse.
    #[error("cannot save this decision: {0}")]
    Unsavable(String),
    #[error("trust store is full; remove decisions with quip trust revoke (see quip trust list)")]
    StoreFull,
    /// Nothing is saved for what a revocation names: a folder, `a folder
    /// above` one, or a chat.
    #[error("no trust decision is saved for {0}")]
    NoDecision(String),
    #[error("cannot write the trust store: {0}")]
    Io(String),
}

impl From<TrustError> for quip_types::ProtocolError {
    fn from(error: TrustError) -> Self {
        use quip_types::ErrorCode;
        let code = match &error {
            TrustError::Conflict => ErrorCode::Conflict,
            TrustError::Child
            | TrustError::TooMany
            | TrustError::NoParent(_)
            | TrustError::OtherChat
            | TrustError::Unsavable(_) => ErrorCode::InvalidRequest,
            TrustError::NoDecision(_) => ErrorCode::NotFound,
            TrustError::StoreInvalid(_) | TrustError::StoreFull | TrustError::Io(_) => {
                ErrorCode::Internal
            }
        };
        Self::new(code, error.to_string())
    }
}

/// The saved decisions a reader uses.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// The file as last read, the last good parse of this process when the
    /// file turned invalid, or no decisions.
    pub file: Arc<StoreFile>,
    /// Why the file cannot be used, when it cannot.
    pub problem: Option<String>,
    /// Whether the file is invalid and this process never read a good one:
    /// no saved decision applies, and `default_project_trust = "always"`
    /// admits nothing.
    pub unreadable: bool,
}

impl Snapshot {
    fn empty() -> Self {
        Self {
            file: Arc::new(StoreFile::empty()),
            problem: None,
            unreadable: false,
        }
    }

    /// A persistent chat's grant.
    pub fn grant(&self, session_id: SessionId) -> Option<&Grant> {
        self.file.sessions.get(&session_id)
    }
}

/// `<state>/trust/`, with a cache of its last read.
pub struct TrustStore {
    directory: PathBuf,
    cache: Mutex<Cache>,
}

struct Cache {
    /// The status of the file and its directory the snapshot was read at;
    /// `None` re-reads.
    seen: Option<Seen>,
    snapshot: Arc<Snapshot>,
    last_good: Option<Arc<StoreFile>>,
    /// The highest store revision this process has read or written. A write
    /// never takes a revision at or below it, even after the file was moved
    /// aside or replaced by an older copy.
    high_water: u64,
}

/// What a read depends on: `projects.json`, and `<state>/trust/`, whose
/// owner and mode decide whether the file may be used at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    directory: Status,
    file: Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Missing,
    Present {
        dev: u64,
        ino: u64,
        size: u64,
        mode: u32,
        uid: u32,
        mtime_ns: i128,
        ctime_ns: i128,
    },
}

impl Status {
    /// The status of `path` itself, not of what a symbolic link leads to;
    /// `None` when it cannot be read.
    fn of(path: &Path) -> Option<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Some(Self::Present {
                dev: metadata.dev(),
                ino: metadata.ino(),
                size: metadata.len(),
                mode: metadata.mode(),
                uid: metadata.uid(),
                mtime_ns: nanoseconds(metadata.mtime(), metadata.mtime_nsec()),
                ctime_ns: nanoseconds(metadata.ctime(), metadata.ctime_nsec()),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Self::Missing),
            Err(_) => None,
        }
    }
}

impl fmt::Debug for TrustStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TrustStore")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

/// A grant prepared on a resource worker. Until the journal checks the
/// destination is unused, the saved decisions stay unchanged. Keep the writer
/// lock across publication, the SQLite commit and any rollback.
pub(super) struct FirstGrant {
    directory: Directory,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl FirstGrant {
    /// Never wait for another writer inside a journal job. Baseline
    /// writers can themselves be waiting on the journal.
    pub(super) fn try_lock(&self) -> quip_store::Result<Lock> {
        self.directory.try_lock(LOCK).map_err(|error| match error {
            SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
                quip_store::StoreError::Busy(
                    "Project trust is being saved. Try again shortly.".into(),
                )
            }
            _ => quip_store::StoreError::Invalid("Could not lock project trust.".into()),
        })
    }

    pub(super) fn publish(&self) -> Result<(), TrustError> {
        self.directory
            .write(FILE, &self.after, || Ok(()))
            .map_err(io_error)
    }

    pub(super) fn undo(&self) -> Result<(), TrustError> {
        self.directory
            .write(FILE, &self.before, || Ok(()))
            .map_err(io_error)
    }
}

impl TrustStore {
    /// The store of the state directory `state`. Nothing is created until a
    /// write.
    pub fn new(state: &Path) -> Self {
        Self {
            directory: state.join(DIRECTORY),
            cache: Mutex::new(Cache {
                seen: None,
                snapshot: Arc::new(Snapshot::empty()),
                last_good: None,
                high_water: 0,
            }),
        }
    }

    /// `<state>/trust/projects.json`.
    pub fn path(&self) -> PathBuf {
        self.directory.join(FILE)
    }

    /// The saved decisions. The status of the file and of its directory is
    /// read at every call, and the file only when either changed, so a
    /// change of the directory's mode applies without a restart.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        let seen = self.stat();
        let mut cache = self.lock_cache();
        if seen.is_some() && cache.seen == seen {
            return cache.snapshot.clone();
        }
        let read = self.read();
        // A file replaced during the read is read again at the next call.
        let after = self.stat();
        cache.seen = if after == seen { seen } else { None };
        cache.snapshot = Arc::new(match read {
            Ok(file) => {
                cache.high_water = cache.high_water.max(file.revision);
                let file = Arc::new(file);
                cache.last_good = Some(file.clone());
                Snapshot {
                    file,
                    problem: None,
                    unreadable: false,
                }
            }
            Err(reason) => {
                let problem = Some(format!("{}: {reason}", self.path().display()));
                match &cache.last_good {
                    Some(file) => Snapshot {
                        file: file.clone(),
                        problem,
                        unreadable: false,
                    },
                    None => Snapshot {
                        file: Arc::new(StoreFile::empty()),
                        problem,
                        unreadable: true,
                    },
                }
            }
        });
        cache.snapshot.clone()
    }

    /// Carry the draft's exact grant. It keeps its original priority and
    /// approved entries. Never displace another chat's decision on behalf
    /// of a submission which may still be refused.
    pub(super) fn first_grant(
        &self,
        id: SessionId,
        grant: &Grant,
        reviewed: &Snapshot,
    ) -> Result<FirstGrant, TrustError> {
        let directory =
            Directory::create(&self.directory).map_err(|error| self.directory_error(error))?;
        let snapshot = self.snapshot();
        if snapshot.problem.is_some()
            || snapshot.file != reviewed.file
            || snapshot.grant(id).is_some()
        {
            return Err(TrustError::Conflict);
        }
        let mut file = (*snapshot.file).clone();
        file.revision = self.next_revision(file.revision)?;
        file.sessions.insert(id, grant.clone());
        let after = encode(&file);
        if file.sessions.len() > MAX_GRANTS || after.len() > MAX_STORE_BYTES {
            return Err(TrustError::StoreFull);
        }
        validate(&file).map_err(TrustError::Unsavable)?;
        file.sessions.remove(&id);
        file.revision = self.next_revision(file.revision)?;
        Ok(FirstGrant {
            directory,
            before: encode(&file),
            after,
        })
    }

    fn next_revision(&self, previous: u64) -> Result<u64, TrustError> {
        previous
            .max(self.lock_cache().high_water)
            .checked_add(1)
            .map(|revision| revision.max(now_us()))
            .ok_or_else(|| TrustError::Io("the store revision is exhausted".into()))
    }

    /// Applies `change` to the file under the store lock and writes it with
    /// the next revision, unless nothing changed. Grants of chats that
    /// `chats` reports missing, or whose folder changed, are removed in the
    /// same write. Before the write would pass a limit it evicts, in order,
    /// the untrusted grants that keep off nothing a trusted decision for
    /// their folder approved, when `eviction` is
    /// [`Eviction::UntrustedGrants`], and derived records, with
    /// [`Eviction::KeepGrants`] only those no untrusted grant depends on,
    /// each oldest first, never what `change` wrote; when that is not enough
    /// the write is refused with [`TrustError::StoreFull`]. The caller passes
    /// the [`Eviction`] for the `default_project_trust` in force, read before
    /// this call, so that under `"always"` no untrusted grant is evicted or
    /// loses its effect. A write that only removes never has to evict.
    pub fn update<T>(
        &self,
        chats: &dyn Fn(SessionId) -> ChatPresence,
        eviction: Eviction,
        change: impl FnOnce(&mut Change<'_>) -> Result<T, TrustError>,
    ) -> Result<T, TrustError> {
        let directory =
            Directory::create(&self.directory).map_err(|error| self.directory_error(error))?;
        // Dropping the lock releases it.
        let _lock = directory
            .lock(LOCK)
            .map_err(|error| self.directory_error(error))?;
        let invalid = || TrustError::StoreInvalid(self.path().display().to_string());
        let mut file = match directory.read(FILE, MAX_STORE_BYTES) {
            Ok(None) => StoreFile::empty(),
            Ok(Some(bytes)) => parse(&bytes).map_err(|_| invalid())?,
            Err(SettingsError::Io(error)) => return Err(TrustError::Io(error.kind().to_string())),
            Err(_) => return Err(invalid()),
        };
        let before = file.clone();
        let revision = self.next_revision(file.revision)?;
        let mut change_state = Change {
            file: &mut file,
            revision,
            now_ms: crate::now_ms(),
            kept: BTreeSet::new(),
        };
        let value = change(&mut change_state)?;
        let kept = std::mem::take(&mut change_state.kept);
        let presence: BTreeMap<SessionId, ChatPresence> =
            file.sessions.keys().map(|id| (*id, chats(*id))).collect();
        collect(&mut file, &presence, &kept);
        if file == before {
            return Ok(value);
        }
        file.revision = revision;
        let bytes = fit(&mut file, &kept, eviction, MAX_STORE_BYTES)?;
        // A file the readers would refuse is never written.
        validate(&file).map_err(TrustError::Unsavable)?;
        directory.write(FILE, &bytes, || Ok(())).map_err(io_error)?;
        let seen = self.stat();
        let mut cache = self.lock_cache();
        cache.high_water = cache.high_water.max(revision);
        let file = Arc::new(file);
        cache.last_good = Some(file.clone());
        cache.snapshot = Arc::new(Snapshot {
            file,
            problem: None,
            unreadable: false,
        });
        cache.seen = seen;
        Ok(value)
    }

    /// Removes the grants of chats that `chats` reports missing or whose
    /// folder changed, writing only when there are some. The daemon runs it
    /// when it starts. Returns how many it removed. It only removes, so it
    /// never has to evict, and it keeps grants as a writer that does not
    /// read the policy must.
    pub fn collect_garbage(
        &self,
        chats: &dyn Fn(SessionId) -> ChatPresence,
    ) -> Result<usize, TrustError> {
        let snapshot = self.snapshot();
        if snapshot.problem.is_some() {
            return Ok(0);
        }
        let stale = |file: &StoreFile| {
            file.sessions
                .iter()
                .filter(|(id, grant)| stale(grant, &chats(**id)))
                .count()
        };
        if stale(&snapshot.file) == 0 {
            return Ok(0);
        }
        self.update(chats, Eviction::KeepGrants, |change| {
            Ok(stale(change.file()))
        })
    }

    fn stat(&self) -> Option<Seen> {
        Some(Seen {
            directory: Status::of(&self.directory)?,
            file: Status::of(&self.path())?,
        })
    }

    fn read(&self) -> Result<StoreFile, String> {
        let directory = match Directory::open(&self.directory) {
            Ok(Some(directory)) => directory,
            Ok(None) => return Ok(StoreFile::empty()),
            Err(error) => return Err(read_problem(error)),
        };
        match directory.read(FILE, MAX_STORE_BYTES) {
            Ok(None) => Ok(StoreFile::empty()),
            Ok(Some(bytes)) => parse(&bytes),
            Err(error) => Err(read_problem(error)),
        }
    }

    /// Why `<state>/trust/` or its lock cannot be written. One that is not
    /// private, or a lock with an unknown owner, is refused like an invalid
    /// file, and naming the directory tells the user what to move aside: a
    /// new one is created private at the next write.
    fn directory_error(&self, error: SettingsError) -> TrustError {
        match error {
            SettingsError::Invalid(_) => {
                TrustError::StoreInvalid(self.directory.display().to_string())
            }
            other => io_error(other),
        }
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One write's change to the file.
pub struct Change<'a> {
    file: &'a mut StoreFile,
    revision: u64,
    now_ms: u64,
    kept: BTreeSet<Key>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Record(String),
    Grant(SessionId),
}

impl Change<'_> {
    /// The file as read under the lock, with this change applied so far.
    pub fn file(&self) -> &StoreFile {
        self.file
    }

    /// The revision this write gives the file and what it sets.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Saves a decision for `path` at this write's revision.
    pub fn set_record(
        &mut self,
        path: &str,
        trusted: bool,
        decided_by: DecidedBy,
        approved: Option<ApprovedManifest>,
    ) {
        self.kept.insert(Key::Record(path.to_owned()));
        self.file.records.insert(
            path.to_owned(),
            Record {
                trusted,
                revision: self.revision,
                decided_at_ms: self.now_ms,
                decided_by,
                approved: approved.filter(|_| trusted),
            },
        );
    }

    /// Removes the decision saved for `path`, returning it.
    pub fn remove_record(&mut self, path: &str) -> Option<Record> {
        self.file.records.remove(path)
    }

    /// Saves a chat's grant for the folder `root` at this write's revision.
    pub fn set_grant(
        &mut self,
        session_id: SessionId,
        root: &str,
        trusted: bool,
        approved: Option<ApprovedManifest>,
    ) {
        self.kept.insert(Key::Grant(session_id));
        let grant = grant(root, trusted, approved, self.revision, self.now_ms);
        self.file.sessions.insert(session_id, grant);
    }

    /// Removes a chat's grant, returning it.
    pub fn remove_grant(&mut self, session_id: SessionId) -> Option<Grant> {
        self.file.sessions.remove(&session_id)
    }
}

/// A grant made at `revision`.
pub(super) fn grant(
    root: &str,
    trusted: bool,
    approved: Option<ApprovedManifest>,
    revision: u64,
    now_ms: u64,
) -> Grant {
    Grant {
        root: root.to_owned(),
        trusted,
        revision,
        decided_at_ms: now_ms,
        last_used_ms: now_ms,
        approved: approved.filter(|_| trusted),
    }
}

impl StoreFile {
    fn empty() -> Self {
        Self {
            version: STORE_VERSION,
            ..Self::default()
        }
    }

    /// The nearest folder strictly above `path` with an explicit record.
    pub fn nearest_explicit_ancestor(&self, path: &str) -> Option<(&str, &Record)> {
        Path::new(path).ancestors().skip(1).find_map(|ancestor| {
            let (key, record) = self.records.get_key_value(ancestor.to_str()?)?;
            record.is_explicit().then_some((key.as_str(), record))
        })
    }

    /// How many derived records that apply in this file no longer apply in
    /// `after`, the same file after a change. `quip trust deny --parent` and
    /// `revoke --parent` report it.
    pub fn derived_stopped(&self, after: &StoreFile) -> usize {
        let still = after.applying_derived();
        self.applying_derived()
            .into_iter()
            .filter(|path| !still.contains(path))
            .count()
    }

    /// The folders whose derived records apply.
    fn applying_derived(&self) -> BTreeSet<&str> {
        self.records
            .iter()
            .filter(|(path, record)| !record.is_explicit() && self.applies(path, record))
            .map(|(path, _)| path.as_str())
            .collect()
    }

    /// Whether `record`, saved in this file for the folder `path`, applies.
    /// An explicit record always does. A derived one applies while its
    /// parent folder's own record is trusted and applies, and no folder
    /// between the two has an explicit untrusted record: the closest
    /// decision wins. A parent whose record now follows a folder
    /// further up, after Trust parent folder was chosen there, keeps the
    /// records that follow it applying while its own record does.
    pub fn applies(&self, path: &str, record: &Record) -> bool {
        let (mut path, mut record) = (path, record);
        while let Some(parent) = record.parent() {
            let below = Path::new(path);
            // A file's records follow folders above them; a change checks
            // this only when it is written.
            if below == Path::new(parent)
                || !below.starts_with(parent)
                || self.denied_between(parent, path)
            {
                return false;
            }
            match self.records.get_key_value(parent) {
                Some((key, next)) if next.trusted => (path, record) = (key, next),
                _ => return false,
            }
        }
        true
    }

    /// The revision of the decision that `record`, saved for the folder
    /// `path`, carries: its own, except that a baseline carries the decision
    /// of the folder it follows, which no later baseline makes newer.
    pub fn decision_revision(&self, path: &str, record: &Record) -> u64 {
        let (mut path, mut record) = (path, record);
        while let DecidedBy::Baseline(parent) = &record.decided_by {
            match self.records.get_key_value(parent.as_str()) {
                Some((key, next)) if key != path && Path::new(path).starts_with(key) => {
                    (path, record) = (key, next)
                }
                // A baseline whose folder has no record applies to nothing.
                _ => return 0,
            }
        }
        record.revision
    }

    /// Whether a folder strictly between `upper` and `lower`, below it, has
    /// an explicit untrusted record.
    fn denied_between(&self, upper: &str, lower: &str) -> bool {
        let upper = Path::new(upper);
        Path::new(lower)
            .ancestors()
            .skip(1)
            .take_while(|ancestor| *ancestor != upper)
            .filter_map(|ancestor| self.records.get(ancestor.to_str()?))
            .any(|record| record.is_explicit() && !record.trusted)
    }

    /// Whether `grant`, an untrusted grant, keeps off in its chat what a
    /// trusted decision saved for its own folder approves: that decision
    /// applies and was made before the grant, which therefore governs (the
    /// resolution's `supersedes`). A baseline carries the decision of the
    /// folder it follows.
    fn holds_off_trusted_folder(&self, grant: &Grant) -> bool {
        let Some(record) = self.records.get(&grant.root) else {
            return false;
        };
        if !record.trusted || !self.applies(&grant.root, record) {
            return false;
        }
        let decided = if record.is_baseline() {
            self.decision_revision(&grant.root, record)
        } else {
            record.revision
        };
        decided <= grant.revision
    }
}

/// Removes grants that `stale` finds, except those this write set.
fn collect(
    file: &mut StoreFile,
    presence: &BTreeMap<SessionId, ChatPresence>,
    kept: &BTreeSet<Key>,
) {
    file.sessions.retain(|id, grant| {
        kept.contains(&Key::Grant(*id))
            || !stale(grant, presence.get(id).unwrap_or(&ChatPresence::Unknown))
    });
}

/// A grant of a chat the journal no longer has, or made for a folder that is
/// no longer the chat's.
fn stale(grant: &Grant, presence: &ChatPresence) -> bool {
    match presence {
        ChatPresence::Missing => true,
        ChatPresence::Present {
            root: Some(root), ..
        } => *root != grant.root,
        ChatPresence::Present { root: None, .. } | ChatPresence::Unknown => false,
    }
}

/// Evicts what `eviction` allows until the file is within its count limits
/// and `max_bytes`, and returns its bytes.
fn fit(
    file: &mut StoreFile,
    kept: &BTreeSet<Key>,
    eviction: Eviction,
    max_bytes: usize,
) -> Result<Vec<u8>, TrustError> {
    let explicit = file.records.values().filter(|r| r.is_explicit()).count();
    if explicit > MAX_EXPLICIT_RECORDS {
        return Err(TrustError::StoreFull);
    }
    while file.records.len() - explicit > MAX_DERIVED_RECORDS {
        let victim = derived_victims(file, kept, eviction)
            .next()
            .ok_or(TrustError::StoreFull)?;
        file.records.remove(&victim);
    }
    while file.sessions.len() > MAX_GRANTS {
        let victim = grant_victims(file, kept, eviction)
            .next()
            .ok_or(TrustError::StoreFull)?;
        file.sessions.remove(&victim);
    }
    loop {
        let bytes = encode(file);
        if bytes.len() <= max_bytes {
            return Ok(bytes);
        }
        // Free at least the excess, item by item, then measure again.
        let mut excess = bytes.len() - max_bytes;
        let grants: Vec<SessionId> = grant_victims(file, kept, eviction).collect();
        let records: Vec<String> = derived_victims(file, kept, eviction).collect();
        let mut freed_any = false;
        for victim in grants
            .into_iter()
            .map(Key::Grant)
            .chain(records.into_iter().map(Key::Record))
        {
            if excess == 0 {
                break;
            }
            let freed = match &victim {
                Key::Grant(id) => file
                    .sessions
                    .remove(id)
                    .map(|grant| serde_json::to_vec(&(id, grant)).map_or(0, |bytes| bytes.len())),
                Key::Record(path) => file.records.remove(path).map(|record| {
                    serde_json::to_vec(&(path, record)).map_or(0, |bytes| bytes.len())
                }),
            };
            if let Some(freed) = freed {
                freed_any = true;
                excess = excess.saturating_sub(freed);
            }
        }
        if !freed_any {
            return Err(TrustError::StoreFull);
        }
    }
}

/// Derived records not written by this change, oldest first. Under
/// [`Eviction::KeepGrants`] none at or above the folder of an untrusted
/// grant goes, since the record there and the records it follows can be
/// what keeps the grant in force. A decision for a folder above that is
/// newer than the grant replaces it (the resolution's `supersedes`), but
/// while the folder's own record applies, that record decides first, and
/// one older than the grant leaves the grant in force. Removing it, or a
/// record it needs to apply, would hand the folder to the decision above,
/// which under `"always"` admits the chat's pending resources. An ephemeral
/// chat's grant is never written, so the store cannot keep records for it.
fn derived_victims<'a>(
    file: &'a StoreFile,
    kept: &'a BTreeSet<Key>,
    eviction: Eviction,
) -> impl Iterator<Item = String> + use<'a> {
    let shielding: BTreeSet<&Path> = match eviction {
        Eviction::UntrustedGrants => BTreeSet::new(),
        Eviction::KeepGrants => file
            .sessions
            .values()
            .filter(|grant| !grant.trusted)
            .flat_map(|grant| Path::new(&grant.root).ancestors())
            .collect(),
    };
    let mut victims: Vec<(&u64, &String)> = file
        .records
        .iter()
        .filter(|(path, record)| {
            !record.is_explicit()
                && !kept.contains(&Key::Record((*path).clone()))
                && !shielding.contains(Path::new(path.as_str()))
        })
        .map(|(path, record)| (&record.revision, path))
        .collect();
    victims.sort();
    victims.into_iter().map(|(_, path)| path.clone())
}

/// Grants that may be evicted, oldest first: untrusted grants ("Do not
/// trust (this session only)" and `--no-approve`), which admit nothing.
/// Losing one returns its chat to the decision below it, usually none,
/// which starts nothing the grant kept off unless `default_project_trust`
/// is `"always"`: that policy then admits the chat's pending resources. A
/// write under `"always"` therefore passes [`Eviction::KeepGrants`], and
/// then there are none: only derived records may go, and not those an
/// untrusted grant depends on (see `derived_victims`). A grant made after a
/// trusted decision saved for its own folder, which it keeps off in that
/// chat, always stays, since removing it would start what that decision
/// approved. A trusted grant is never evicted, since its chat would lose
/// resources it runs.
fn grant_victims<'a>(
    file: &'a StoreFile,
    kept: &'a BTreeSet<Key>,
    eviction: Eviction,
) -> impl Iterator<Item = SessionId> + use<'a> {
    let mut victims: Vec<(u64, u64, SessionId)> = match eviction {
        Eviction::KeepGrants => Vec::new(),
        Eviction::UntrustedGrants => file
            .sessions
            .iter()
            .filter(|(id, _)| !kept.contains(&Key::Grant(**id)))
            .filter(|(_, grant)| !grant.trusted && !file.holds_off_trusted_folder(grant))
            .map(|(id, grant)| (grant.last_used_ms, grant.revision, *id))
            .collect(),
    };
    victims.sort();
    victims.into_iter().map(|(.., id)| id)
}

fn encode(file: &StoreFile) -> Vec<u8> {
    serde_json::to_vec(file).expect("the trust store has string keys and no floats")
}

/// Parses and checks `projects.json`. The reason never quotes the file.
pub(super) fn parse(bytes: &[u8]) -> Result<StoreFile, String> {
    #[derive(Deserialize)]
    struct Probe {
        version: u32,
    }
    let position = |error: serde_json::Error| {
        format!(
            "not a valid trust store (line {}, column {})",
            error.line(),
            error.column()
        )
    };
    let probe: Probe = serde_json::from_slice(bytes).map_err(position)?;
    if probe.version != STORE_VERSION {
        return Err(format!("unknown trust store version {}", probe.version));
    }
    let file: StoreFile = serde_json::from_slice(bytes).map_err(position)?;
    validate(&file)?;
    Ok(file)
}

fn validate(file: &StoreFile) -> Result<(), String> {
    let explicit = file.records.values().filter(|r| r.is_explicit()).count();
    if explicit > MAX_EXPLICIT_RECORDS
        || file.records.len() - explicit > MAX_DERIVED_RECORDS
        || file.sessions.len() > MAX_GRANTS
    {
        return Err("more decisions than a trust store holds".into());
    }
    for (path, record) in &file.records {
        check_path(path)?;
        if record.revision > file.revision {
            return Err(format!("the record for {path} is newer than the store"));
        }
        if let Some(parent) = record.parent() {
            check_path(parent)?;
            if !(Path::new(path).starts_with(parent) && path != parent) {
                return Err(format!(
                    "the record for {path} follows a folder that is not above it"
                ));
            }
            if !record.trusted || record.approved.is_none() {
                return Err(format!(
                    "the record for {path} follows a parent folder but approves nothing"
                ));
            }
        }
        check_approved(record.trusted, record.approved.as_ref())
            .map_err(|reason| format!("the record for {path}: {reason}"))?;
    }
    for (id, grant) in &file.sessions {
        check_path(&grant.root)?;
        if grant.revision > file.revision {
            return Err(format!("the grant of chat {id} is newer than the store"));
        }
        check_approved(grant.trusted, grant.approved.as_ref())
            .map_err(|reason| format!("the grant of chat {id}: {reason}"))?;
    }
    Ok(())
}

/// A canonical absolute folder: no `.` or `..`, no empty component, no
/// trailing `/` except for `/` itself.
fn check_path(path: &str) -> Result<(), String> {
    let canonical = path.len() <= MAX_PATH_BYTES
        && !path.contains('\0')
        && path.starts_with('/')
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
        && Path::new(path)
            .components()
            .collect::<PathBuf>()
            .as_os_str()
            == path;
    if canonical {
        Ok(())
    } else {
        Err("a saved folder is not a canonical absolute path".into())
    }
}

fn check_approved(trusted: bool, approved: Option<&ApprovedManifest>) -> Result<(), String> {
    let Some(approved) = approved else {
        return Ok(());
    };
    if !trusted {
        return Err("an untrusted decision approves resources".into());
    }
    if approved.entries.len() > MAX_MANIFEST_ENTRIES {
        return Err("it approves more than 64 resources".into());
    }
    if !digest(&approved.manifest_digest) {
        return Err("a digest is malformed".into());
    }
    for (id, entry) in &approved.entries {
        let kind_matches = match id.split_once('/') {
            Some(("mcp", name)) => {
                !name.is_empty()
                    && matches!(entry.kind, ResourceKind::McpStdio | ResourceKind::McpHttp)
            }
            Some(("extension", name)) => !name.is_empty() && entry.kind == ResourceKind::Extension,
            _ => false,
        };
        if id.len() > MAX_ID_BYTES || id.chars().any(char::is_control) || !kind_matches {
            return Err("an approved resource has an invalid id".into());
        }
        if ![&entry.entry_digest, &entry.definition, &entry.referenced]
            .into_iter()
            .chain(&entry.executable)
            .all(|value| digest(value))
        {
            return Err("a digest is malformed".into());
        }
        if entry.summary.len() > MAX_SUMMARY_BYTES || entry.summary.chars().any(char::is_control) {
            return Err("an approved resource's summary is too long or not displayable".into());
        }
        let bytes = serde_json::to_vec(entry).map_or(usize::MAX, |bytes| bytes.len());
        if bytes > MAX_ENTRY_BYTES {
            return Err("an approved resource exceeds 640 bytes".into());
        }
    }
    Ok(())
}

/// `sha256:` and 64 lowercase hexadecimal digits.
fn digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn read_problem(error: SettingsError) -> String {
    match error {
        SettingsError::Io(error) => format!("cannot be read: {}", error.kind()),
        SettingsError::Invalid(reason) => reason.to_owned(),
        SettingsError::Conflict => "changed while it was read".to_owned(),
        other => other.to_string(),
    }
}

fn io_error(error: SettingsError) -> TrustError {
    match error {
        SettingsError::Io(error) => TrustError::Io(error.kind().to_string()),
        SettingsError::Invalid(reason) => TrustError::Io(reason.to_owned()),
        SettingsError::Conflict => TrustError::Io("the trust directory was replaced".to_owned()),
        other => TrustError::Io(other.to_string()),
    }
}

/// The current time in microseconds, the least revision a write takes. A
/// write lasts far longer than a microsecond, so a later write by any
/// process reads a later time.
fn now_us() -> u64 {
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    u64::try_from(micros).unwrap_or(u64::MAX)
}

fn nanoseconds(seconds: i64, nanoseconds: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
}

#[cfg(test)]
mod tests;
