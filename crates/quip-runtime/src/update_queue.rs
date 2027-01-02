//! One approved local daemon update per installed state/configuration pair.

use crate::{
    RuntimePaths, SettingsError,
    binding::InstallationName,
    service::{ServiceError, ServiceResult},
    settings::filesystem::{Directory, Lock},
};
use quip_types::CommandId;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

const VERSION: u32 = 2;
const RECORD: &str = "pending-update.json";
const LOCK: &str = "pending-update.lock";
const MAX_RECORD_BYTES: usize = 16 * 1024;
const SOURCE_CHECK_LOCK: &str = "source-update.lock";
const WAIT_NOTICE: &str = "source-update-waiting.lock";
const SOURCE_CHECK_TIME: &str = "source-update-checked.json";
const REMOTE_CHECK_TIME: &str = "source-update-remote-requested.json";
const REMOTE_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Shared by every terminal using this installation.
pub const SOURCE_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Serializes source discovery and builds without holding the activation lock.
pub struct SourceUpdateCheck<'a> {
    _lock: Lock,
    queue: &'a UpdateQueue,
    automatic: bool,
    owned: Option<Approval>,
}

impl SourceUpdateCheck<'_> {
    /// Publish only into an empty queue or over this check's own pending
    /// build. A new process may activate an existing approval but cannot
    /// infer from its digest that it can replace it.
    pub fn stage_automatic(
        &mut self,
        expected_stamp: Option<CommandId>,
        sha256: &str,
        install_path: &Path,
        stage: impl FnOnce(&str) -> ServiceResult<PathBuf>,
    ) -> Result<QueuedUpdate> {
        if !self.automatic {
            return Err(UpdateQueueError::Stale);
        }
        let queued = self.queue.stage_with(
            expected_stamp,
            sha256,
            Some(install_path),
            Staging::Automatic(self.owned.as_ref()),
            stage,
        )?;
        self.owned = Some(Approval {
            id: queued.id,
            sha256: queued.sha256.clone(),
            install_path: queued.install_path.clone(),
        });
        Ok(queued)
    }

    /// Reserve the next source check before contacting the network. Release
    /// the queue lock while building and recheck ownership on publication.
    pub fn refresh_due(&self, now: u64) -> Result<bool> {
        let Some(owned) = &self.owned else {
            return Ok(false);
        };
        if !self.queue.source_check_due(now)? {
            return Ok(false);
        }
        let _lock = self.queue.lock()?;
        if !self
            .queue
            .read()?
            .is_some_and(|(_, record)| record.pending && record.latest == *owned)
        {
            return Ok(false);
        }
        self.queue.record_check(now)?;
        Ok(true)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateQueueError {
    #[error("another process is staging or applying a Quip update")]
    Busy,
    #[error("a newer approval superseded this update request")]
    Stale,
    #[error("invalid pending update: {0}")]
    Invalid(&'static str),
    #[error("could not resolve update directories: {0}")]
    Io(#[from] io::Error),
    #[error("could not read or write the private update queue: {0}")]
    Storage(#[from] SettingsError),
    #[error(transparent)]
    Service(#[from] ServiceError),
}

type Result<T> = std::result::Result<T, UpdateQueueError>;

/// A binary in the installation's verified, digest-addressed generation store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueuedUpdate {
    pub id: CommandId,
    pub sha256: String,
    pub executable: PathBuf,
    pub install_path: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    state: PathBuf,
    config: PathBuf,
    latest: Approval,
    pending: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    id: CommandId,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install_path: Option<PathBuf>,
}

enum Staging<'a> {
    Retry,
    Explicit,
    Automatic(Option<&'a Approval>),
}

pub struct UpdateQueue {
    config: Directory,
    state: PathBuf,
}

/// Keeps the approved update current until the caller finishes its activation.
/// Dropping the claim leaves it queued for another attempt.
pub struct UpdateClaim<'a> {
    queue: &'a UpdateQueue,
    candidate: QueuedUpdate,
    before: Vec<u8>,
    _lock: Lock,
}

/// A managed daemon can start before the old updater has finished switching
/// the launcher. Observe that exact approval without taking either lock.
pub(crate) struct SourceActivation {
    queue: UpdateQueue,
    paths: RuntimePaths,
    approval: Approval,
    executable: PathBuf,
}

impl SourceActivation {
    pub(crate) fn capture(paths: &RuntimePaths, executable: &Path, revision: &str) -> Option<Self> {
        // A receipt alone also exists for the previous build. Require a
        // live source check, an active claim and this build's full revision.
        if paths.is_remote()
            || !crate::daemon_state::notice_held(paths, SOURCE_CHECK_LOCK)
            || !crate::daemon_state::notice_held(paths, LOCK)
        {
            return None;
        }
        let queue = UpdateQueue::open(paths).ok()??;
        let (_, record) = queue.read().ok()??;
        let approval = record.latest;
        if !record.pending || approval.install_path.is_none() {
            return None;
        }
        queue.verify_path(&approval.sha256, executable).ok()?;
        let receipt = format!("source-update-{}.rev", approval.sha256);
        if revision.len() != 40
            || !revision.bytes().all(|b| b.is_ascii_hexdigit())
            || queue.config.read(&receipt, 41).ok()?? != format!("{revision}\n").as_bytes()
        {
            return None;
        }
        Some(Self {
            queue,
            paths: paths.clone(),
            approval,
            executable: executable.to_owned(),
        })
    }

    pub(crate) async fn published(self) -> Option<PathBuf> {
        // The service cannot become ready until the callback returns.
        // Wait off the readiness path and leave slow or interrupted updates
        // to the next ordinary source check.
        for _ in 0..120 {
            // Sample the locks first. If publication already released them,
            // the subsequent snapshot will show the completed approval.
            let active = crate::daemon_state::notice_held(&self.paths, SOURCE_CHECK_LOCK)
                && crate::daemon_state::notice_held(&self.paths, LOCK);
            let (_, record) = self.queue.read().ok()??;
            if record.latest.id != self.approval.id || record.latest.sha256 != self.approval.sha256
            {
                return None;
            }
            if !record.pending {
                let launcher = self.approval.install_path?;
                return (fs::read_link(&launcher).ok()? == self.executable).then_some(launcher);
            }
            if !active || record.latest != self.approval {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        None
    }
}

impl UpdateQueue {
    /// Opens an installed state/configuration pair without creating directories.
    pub fn open(paths: &RuntimePaths) -> Result<Option<Self>> {
        let canonical = RuntimePaths::new(&paths.state, &paths.config)?;
        let Some(config) = Directory::open(&canonical.config)? else {
            return Ok(None);
        };
        let state = match fs::canonicalize(&canonical.state) {
            Ok(state) => state,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !state.is_dir() {
            return Err(UpdateQueueError::Invalid("state path is not a directory"));
        }
        Ok(Some(Self { config, state }))
    }

    /// Announce a source build independently of the locks that guard
    /// discovery and activation. A missing indicator never stops a build.
    pub fn announce_build(&self) -> Option<impl Drop + use<>> {
        self.config.try_lock(crate::daemon_state::BUILD_NOTICE).ok()
    }

    /// Give the running daemon a chance to yield between automatic turns.
    /// Keep this separate from the discovery and activation locks so a
    /// refresh or retry can run without withdrawing the notice.
    pub fn announce_wait(&self) -> Option<impl Drop + use<>> {
        self.config.try_lock(WAIT_NOTICE).ok()
    }

    /// A pending file on its own could outlive the updater. A lock on
    /// its own says nothing about the state directory or the approval.
    pub(crate) fn waiting_approval(paths: &RuntimePaths) -> Option<(CommandId, String)> {
        if !crate::daemon_state::notice_held(paths, WAIT_NOTICE) {
            return None;
        }
        Self::open(paths).ok()??.pending_approval().ok()?
    }

    pub fn has_pending(&self) -> Result<bool> {
        Ok(self.pending_approval()?.is_some())
    }

    /// A snapshot for the automatic wait loop. Only a claim may activate it.
    pub fn pending_approval(&self) -> Result<Option<(CommandId, String)>> {
        Ok(self.read()?.and_then(|(_, record)| {
            record
                .pending
                .then_some((record.latest.id, record.latest.sha256))
        }))
    }

    pub fn source_check_due(&self, now: u64) -> Result<bool> {
        Ok(self.next_source_check(now)?.is_zero())
    }

    /// Wait only for the unexpired part of another client's check interval.
    /// The caller must still take the lock before checking the source.
    pub fn next_source_check(&self, now: u64) -> Result<Duration> {
        let Some(previous) = self.last_check(SOURCE_CHECK_TIME)? else {
            return Ok(Duration::ZERO);
        };
        Ok(now.checked_sub(previous).map_or(Duration::ZERO, |age| {
            SOURCE_CHECK_INTERVAL.saturating_sub(Duration::from_millis(age))
        }))
    }

    fn last_check(&self, name: &str) -> Result<Option<u64>> {
        self.config
            .read(name, 64)?
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()
            .map_err(|_| UpdateQueueError::Invalid("invalid source update timestamp"))
    }

    /// Let one ordinary automatic check run early after a remote update.
    /// A local check may have run just before the update, so only other
    /// remote notices count against this limit. Keep no host or revision.
    pub fn request_remote_check(&self, now: u64) -> Result<bool> {
        let _source = self.try_lock(SOURCE_CHECK_LOCK)?;
        let _queue = self.lock()?;
        // Concurrent observers can reach this lock out of timestamp order.
        if self.has_pending()?
            || self.last_check(REMOTE_CHECK_TIME)?.is_some_and(|last| {
                Duration::from_millis(now.saturating_sub(last)) < REMOTE_CHECK_INTERVAL
            })
        {
            return Ok(false);
        }
        let due = self.source_check_due(now)?;
        self.config
            .write(REMOTE_CHECK_TIME, now.to_string().as_bytes(), || Ok(()))?;
        if !due {
            // Expire only the cooldown. Whichever updater gets the lock
            // next records the new check before contacting the source.
            self.config.remove(SOURCE_CHECK_TIME, || Ok(()))?;
        }
        Ok(true)
    }

    /// Manual checks bypass the five-minute interval. A clock adjustment
    /// backwards allows a fresh check, and a failed network request is throttled.
    pub fn begin_source_check(
        &self,
        automatic: bool,
        now: u64,
    ) -> Result<Option<SourceUpdateCheck<'_>>> {
        let lock = self.try_lock(SOURCE_CHECK_LOCK)?;
        let pending = self.has_pending()?;
        if !pending {
            if automatic && !self.source_check_due(now)? {
                return Ok(None);
            }
            self.record_check(now)?;
        }
        Ok(Some(SourceUpdateCheck {
            _lock: lock,
            queue: self,
            automatic: automatic && !pending,
            owned: None,
        }))
    }

    fn record_check(&self, now: u64) -> Result<()> {
        self.config
            .write(SOURCE_CHECK_TIME, now.to_string().as_bytes(), || Ok(()))?;
        Ok(())
    }

    /// Capture this stamp when approving a candidate, and keep it on retries.
    /// An empty queue retains the most recently approved update ID.
    pub fn stamp(&self) -> Result<Option<CommandId>> {
        let record = match self.read() {
            Ok(record) => record,
            Err(_) => {
                // Re-read under the lock if a concurrent publication changed
                // the inode opened by the unlocked snapshot.
                let _lock = self.lock()?;
                self.read()?
            }
        };
        Ok(record.map(|(_, record)| record.latest.id))
    }

    /// Stage the reviewed digest with `ServiceManager::stage_update`. A failed
    /// stage leaves any earlier candidate pending. An exact retry of the most
    /// recent digest can return its approval without changing queue state.
    pub fn stage(
        &self,
        expected_stamp: Option<CommandId>,
        sha256: &str,
        stage: impl FnOnce(&str) -> ServiceResult<PathBuf>,
    ) -> Result<QueuedUpdate> {
        self.stage_for_install(expected_stamp, sha256, None, stage)
    }

    /// Bind the candidate to its PATH entry so later attempts publish the same command.
    pub fn stage_for_install(
        &self,
        expected_stamp: Option<CommandId>,
        sha256: &str,
        install_path: Option<&Path>,
        stage: impl FnOnce(&str) -> ServiceResult<PathBuf>,
    ) -> Result<QueuedUpdate> {
        self.stage_with(expected_stamp, sha256, install_path, Staging::Retry, stage)
    }

    /// An explicit selection takes precedence over a background build.
    /// Even selecting the same binary revokes the old waiter's authority.
    pub fn stage_explicit(
        &self,
        expected_stamp: Option<CommandId>,
        sha256: &str,
        install_path: &Path,
        stage: impl FnOnce(&str) -> ServiceResult<PathBuf>,
    ) -> Result<QueuedUpdate> {
        self.stage_with(
            expected_stamp,
            sha256,
            Some(install_path),
            Staging::Explicit,
            stage,
        )
    }

    fn stage_with(
        &self,
        expected_stamp: Option<CommandId>,
        sha256: &str,
        install_path: Option<&Path>,
        policy: Staging<'_>,
        stage: impl FnOnce(&str) -> ServiceResult<PathBuf>,
    ) -> Result<QueuedUpdate> {
        validate_digest(sha256)?;
        let _lock = self.lock()?;
        let before = self.read()?;
        let current = before.as_ref().map(|(_, record)| record);
        let stale = expected_stamp != current.map(|record| record.latest.id);
        let reused = current.filter(|record| {
            matches!(policy, Staging::Retry)
                && record.latest.sha256 == sha256
                && record.latest.install_path.as_deref() == install_path
                && (record.pending || stale)
        });
        if stale && reused.is_none() {
            return Err(UpdateQueueError::Stale);
        }
        if let Staging::Automatic(owned) = policy {
            // Completing an approval keeps its ID. Check the entire pending
            // approval, including the original launcher, under the lock.
            let pending = current
                .filter(|record| record.pending)
                .map(|record| &record.latest);
            if pending != owned || owned.is_some_and(|a| a.install_path.as_deref() != install_path)
            {
                return Err(UpdateQueueError::Stale);
            }
        }
        let executable = stage(sha256)?;
        self.verify_path(sha256, &executable)?;
        let id = if let Some(reused) = reused {
            reused.latest.id
        } else {
            // A caller can supply an already-staged executable. Check again
            // before replacing any approval under the queue lock.
            let _operation = crate::service::guard_queue_write(self.config.path())?;
            let id = CommandId::new();
            self.write(
                before.as_ref().map(|(bytes, _)| bytes.as_slice()),
                Approval {
                    id,
                    sha256: sha256.to_owned(),
                    install_path: install_path.map(Path::to_owned),
                },
                true,
            )?;
            id
        };
        Ok(QueuedUpdate {
            id,
            sha256: sha256.to_owned(),
            executable,
            install_path: install_path.map(Path::to_owned),
        })
    }

    /// Claim an update after revalidating its staged bytes with
    /// `ServiceManager::staged_update`. Contention returns `Busy` immediately.
    pub fn claim(
        &self,
        verify: impl FnOnce(&str) -> ServiceResult<PathBuf>,
    ) -> Result<Option<UpdateClaim<'_>>> {
        // An unlocked read is only an empty-queue check. If publication
        // invalidates that read, inspect the current record under the lock.
        if self
            .read()
            .is_ok_and(|value| value.is_none_or(|(_, record)| !record.pending))
        {
            return Ok(None);
        }
        let lock = self.lock()?;
        let Some((before, record)) = self.read()? else {
            return Ok(None);
        };
        if !record.pending {
            return Ok(None);
        }
        let Approval {
            id,
            sha256,
            install_path,
        } = record.latest;
        let executable = verify(&sha256)?;
        self.verify_path(&sha256, &executable)?;
        Ok(Some(UpdateClaim {
            queue: self,
            candidate: QueuedUpdate {
                id,
                sha256,
                executable,
                install_path,
            },
            before,
            _lock: lock,
        }))
    }

    fn lock(&self) -> Result<Lock> {
        self.try_lock(LOCK)
    }

    fn try_lock(&self, name: &str) -> Result<Lock> {
        self.config.try_lock(name).map_err(|error| match error {
            SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
                UpdateQueueError::Busy
            }
            other => other.into(),
        })
    }

    fn read(&self) -> Result<Option<(Vec<u8>, Record)>> {
        let Some(bytes) = self.config.read(RECORD, MAX_RECORD_BYTES)? else {
            return Ok(None);
        };
        let record = self.decode(Some(&bytes))?.expect("provided queue record");
        Ok(Some((bytes, record)))
    }

    fn decode(&self, bytes: Option<&[u8]>) -> Result<Option<Record>> {
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let record: Record = serde_json::from_slice(bytes)
            .map_err(|_| UpdateQueueError::Invalid("malformed queue record"))?;
        if !(1..=VERSION).contains(&record.version)
            || record.state != self.state
            || record.config != self.config.path()
        {
            return Err(UpdateQueueError::Invalid(
                "queue version or state/configuration binding differs",
            ));
        }
        validate_digest(&record.latest.sha256)?;
        Ok(Some(record))
    }

    fn write(&self, before: Option<&[u8]>, latest: Approval, pending: bool) -> Result<()> {
        let record = Record {
            version: if latest.install_path.is_some() {
                VERSION
            } else {
                1
            },
            state: self.state.clone(),
            config: self.config.path().to_owned(),
            latest,
            pending,
        };
        let bytes = serde_json::to_vec(&record)
            .map_err(|_| UpdateQueueError::Invalid("queue record cannot be encoded"))?;
        self.write_bytes(before, &bytes)
    }

    fn write_bytes(&self, before: Option<&[u8]>, bytes: &[u8]) -> Result<()> {
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(UpdateQueueError::Invalid("queue record exceeds its limit"));
        }
        self.config.write(RECORD, bytes, || {
            if self.config.read(RECORD, MAX_RECORD_BYTES)?.as_deref() != before {
                return Err(SettingsError::Conflict);
            }
            Ok(())
        })?;
        Ok(())
    }

    fn verify_path(&self, sha256: &str, path: &Path) -> Result<()> {
        let generation = self.config.path().join("service/bin").join(sha256);
        // The service callback verifies which name belongs to this binding.
        if ![InstallationName::Quip, InstallationName::Strapon]
            .into_iter()
            .any(|name| path == generation.join(name.as_str()))
        {
            return Err(UpdateQueueError::Invalid(
                "candidate is outside the installation's generation store",
            ));
        }
        Ok(())
    }
}

// Old updaters must reject outstanding approvals they cannot interpret.
// A reservation contains the initial decision so a crash before the service
// marker can be resumed, even if the predecessor subsequently restarted.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    version: u32,
    state: PathBuf,
    config: PathBuf,
    latest: Approval,
    pending: bool,
    decision: String,
}

pub(crate) enum DrainState {
    Fresh(Option<CommandId>),
    /// A pending version-2 approval, visible only to rollback repair.
    Ordinary,
    Pending(String),
    Closed(String),
}

pub(crate) struct DrainClaim<'a> {
    _source: Lock,
    _lock: Lock,
    queue: &'a UpdateQueue,
    before: Option<Vec<u8>>,
    approval: Approval,
    pub state: DrainState,
}

impl UpdateQueue {
    /// A fresh configuration may have no service or queue. If a record
    /// exists, require its installed pair before ruling out a reservation.
    pub(crate) fn reservation_pending(paths: &RuntimePaths) -> Result<bool> {
        match fs::symlink_metadata(paths.config.join(RECORD)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        Self::open(paths)?
            .ok_or(UpdateQueueError::Stale)?
            .reserved()
    }

    /// Lock-free read for the interval after transfer and before updating
    /// the ordinary service marker. A malformed queue never grants a start.
    pub(crate) fn reserved(&self) -> Result<bool> {
        let bytes = self.config.read(RECORD, MAX_RECORD_BYTES)?;
        if let Some(bytes) = bytes.as_deref()
            && let Ok(record) = serde_json::from_slice::<Reservation>(bytes)
        {
            return match self.drain_snapshot(&record.latest, Some(bytes))? {
                DrainState::Pending(_) => Ok(true),
                _ => Err(UpdateQueueError::Stale),
            };
        }
        self.decode(bytes.as_deref()).map(|_| false)
    }

    fn drain_snapshot(&self, approval: &Approval, before: Option<&[u8]>) -> Result<DrainState> {
        if let Some(bytes) = before
            && let Ok(record) = serde_json::from_slice::<Reservation>(bytes)
        {
            if record.version == 3
                && record.pending
                && record.state == self.state
                && record.config == self.config.path()
                && record.latest == *approval
            {
                return Ok(DrainState::Pending(record.decision));
            }
            return Err(UpdateQueueError::Stale);
        }
        match self.decode(before)? {
            None => Ok(DrainState::Fresh(None)),
            Some(record) if record.pending => Err(UpdateQueueError::Stale),
            Some(record) if record.latest.id != approval.id => {
                Ok(DrainState::Fresh(Some(record.latest.id)))
            }
            Some(record) if record.version == 1 && record.latest.install_path.is_none() => {
                Ok(DrainState::Closed(record.latest.sha256))
            }
            _ => Err(UpdateQueueError::Stale),
        }
    }

    pub(crate) fn lock_drain(
        &self,
        id: CommandId,
        digest: &str,
        path: &Path,
    ) -> Result<DrainClaim<'_>> {
        validate_digest(digest)?;
        let source = self.try_lock(SOURCE_CHECK_LOCK)?;
        let lock = self.lock()?;
        let before = self.config.read(RECORD, MAX_RECORD_BYTES)?;
        let approval = Approval {
            id,
            sha256: digest.into(),
            install_path: Some(path.into()),
        };
        let state = self.drain_snapshot(&approval, before.as_deref())?;
        Ok(DrainClaim {
            _source: source,
            _lock: lock,
            queue: self,
            before,
            approval,
            state,
        })
    }

    /// Accept a version-2 queue only for explicit repair of an ordinary
    /// rollback. After transfer, retries must match the new reservation.
    pub(crate) fn lock_recovery(&self, path: &Path, ordinary: bool) -> Result<DrainClaim<'_>> {
        let source = self.try_lock(SOURCE_CHECK_LOCK)?;
        let lock = self.lock()?;
        let bytes = self
            .config
            .read(RECORD, MAX_RECORD_BYTES)?
            .ok_or(UpdateQueueError::Stale)?;
        let mut approval = match serde_json::from_slice::<Reservation>(&bytes) {
            Ok(record) => record.latest,
            Err(_) => {
                self.decode(Some(&bytes))?
                    .ok_or(UpdateQueueError::Stale)?
                    .latest
            }
        };
        validate_digest(&approval.sha256)?;
        let state = if ordinary && let Ok(record) = serde_json::from_slice::<Record>(&bytes) {
            if record.version != VERSION
                || !record.pending
                || approval.install_path.as_deref() != Some(path)
            {
                return Err(UpdateQueueError::Stale);
            }
            DrainState::Ordinary
        } else {
            approval.install_path = Some(path.to_owned());
            self.drain_snapshot(&approval, Some(&bytes))?
        };
        Ok(DrainClaim {
            _source: source,
            _lock: lock,
            queue: self,
            before: Some(bytes),
            approval,
            state,
        })
    }

    // A starting child must never try to take its installer's lock. Only
    // startup may also accept a completed reservation for its own digest.
    pub(crate) fn drain_matches(
        &self,
        id: CommandId,
        digest: &str,
        path: &Path,
        decision: &str,
        current: Option<&str>,
    ) -> Result<bool> {
        let approval = Approval {
            id,
            sha256: digest.into(),
            install_path: Some(path.into()),
        };
        let bytes = self.config.read(RECORD, MAX_RECORD_BYTES)?;
        Ok(match self.drain_snapshot(&approval, bytes.as_deref())? {
            DrainState::Pending(recorded) => recorded == decision,
            DrainState::Closed(active) => current == Some(active.as_str()),
            DrainState::Fresh(_) | DrainState::Ordinary => false,
        })
    }
}

impl DrainClaim<'_> {
    pub(crate) fn reserve(&mut self, decision: String) -> Result<()> {
        if !matches!(self.state, DrainState::Fresh(_)) {
            return Err(UpdateQueueError::Stale);
        }
        self.write_reservation(decision)
    }

    pub(crate) fn matches_approval(&self, id: CommandId, digest: &str) -> bool {
        self.approval.id == id && self.approval.sha256 == digest
    }

    /// Atomically transfer an existing drain, never release the queue between
    /// approvals. The service archive and matching old decision precede this.
    pub(crate) fn replace_drain(
        &mut self,
        id: CommandId,
        digest: &str,
        decision: String,
    ) -> Result<()> {
        if id == self.approval.id || matches!(self.state, DrainState::Fresh(_)) {
            return Err(UpdateQueueError::Stale);
        }
        validate_digest(digest)?;
        self.approval.id = id;
        self.approval.sha256 = digest.into();
        self.write_reservation(decision)
    }

    fn write_reservation(&mut self, decision: String) -> Result<()> {
        let record = Reservation {
            version: 3,
            pending: true,
            state: self.queue.state.clone(),
            config: self.queue.config.path().into(),
            latest: self.approval.clone(),
            decision,
        };
        let bytes = serde_json::to_vec(&record)
            .map_err(|_| UpdateQueueError::Invalid("cannot encode drain reservation"))?;
        self.queue.write_bytes(self.before.as_deref(), &bytes)?;
        self.before = Some(bytes);
        self.state = DrainState::Pending(record.decision);
        Ok(())
    }

    /// On cancellation advance the stamp but retain the running predecessor's
    /// digest. A source build begun against the prior stamp is now stale.
    pub(crate) fn close(&self, active: &str) -> Result<()> {
        if !matches!(self.state, DrainState::Pending(_)) {
            return Err(UpdateQueueError::Stale);
        }
        validate_digest(active)?;
        self.queue.write(
            self.before.as_deref(),
            Approval {
                id: self.approval.id,
                sha256: active.to_owned(),
                install_path: None,
            },
            false,
        )
    }
}

impl UpdateClaim<'_> {
    pub fn candidate(&self) -> &QueuedUpdate {
        &self.candidate
    }

    /// Call only after both the daemon and command on PATH have been updated.
    pub fn complete(self) -> Result<()> {
        let _operation = crate::service::guard_queue_write(self.queue.config.path())?;
        self.queue.write(
            Some(&self.before),
            Approval {
                id: self.candidate.id,
                sha256: self.candidate.sha256,
                // A rollback may restore an older CLI. Only an outstanding
                // approval needs the destination in the version-2 record.
                install_path: None,
            },
            false,
        )
    }
}

fn validate_digest(sha256: &str) -> Result<()> {
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(UpdateQueueError::Invalid(
            "expected a lowercase SHA-256 digest",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt};

    #[test]
    fn remote_notices_share_one_early_check_without_displacing_an_approval() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        for path in [&paths.state, &paths.config] {
            DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let first = UpdateQueue::open(&paths).unwrap().unwrap();
        let second = UpdateQueue::open(&paths).unwrap().unwrap();
        let now = 500_000;
        let active = first.begin_source_check(true, now).unwrap().unwrap();
        assert!(matches!(
            second.request_remote_check(now),
            Err(UpdateQueueError::Busy)
        ));
        drop(active);
        assert!(!first.source_check_due(now).unwrap());
        assert!(first.request_remote_check(now).unwrap());
        assert!(!second.request_remote_check(now).unwrap());
        assert!(!second.request_remote_check(now - 1).unwrap());
        assert!(second.begin_source_check(true, now).unwrap().is_some());
        assert!(first.begin_source_check(true, now).unwrap().is_none());
        assert!(second.begin_source_check(false, now + 1).unwrap().is_some());
        assert!(!first.request_remote_check(now + 29_999).unwrap());
        assert!(!first.source_check_due(now + 29_999).unwrap());
        let next = now + 30_000;
        assert!(second.request_remote_check(next).unwrap());
        let mut check = first.begin_source_check(true, next).unwrap().unwrap();
        let bin = first.config.path().join("service/bin");
        let launcher = root.path().join("quip");
        let staged = check
            .stage_automatic(None, &"a".repeat(64), &launcher, |hash| {
                Ok(bin.join(hash).join("quip"))
            })
            .unwrap();
        drop(check);
        assert!(!second.request_remote_check(next + 30_000).unwrap());
        assert!(!first.source_check_due(next + 30_000).unwrap());
        assert_eq!(
            first.pending_approval().unwrap(),
            Some((staged.id, staged.sha256))
        );
    }

    /// A process that another thread starts while an update is claimed holds
    /// a copy of the queue lock's open file description until the process
    /// execs. A duplicate descriptor stands in for that child's copy:
    /// dropping the claim lets the next claim in anyway.
    #[test]
    fn a_dropped_claim_frees_the_queue_while_a_starting_process_shares_its_lock() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        for path in [&paths.state, &paths.config] {
            DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let queue = UpdateQueue::open(&paths).unwrap().unwrap();
        let staged = |digest: &str| -> ServiceResult<PathBuf> {
            Ok(queue
                .config
                .path()
                .join("service/bin")
                .join(digest)
                .join("quip"))
        };
        queue.stage(None, &"a".repeat(64), staged).unwrap();
        let claim = queue.claim(staged).unwrap().unwrap();
        assert!(matches!(queue.claim(staged), Err(UpdateQueueError::Busy)));
        let shared = claim._lock.file().try_clone().unwrap();
        drop(claim);
        assert!(queue.claim(staged).unwrap().is_some());
        drop(shared);
    }
}
