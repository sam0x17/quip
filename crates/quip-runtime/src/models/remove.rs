//! Curated model removal and recovery. Only verified files in a marked
//! store belong to Quip. The marker lives in the downloader's metadata
//! directory so an older verifier still sees the exact pinned inventory.

mod doctor;
pub use doctor::{StoreCheck, inspect};

use super::{
    Entry, JOB_SCHEMA_VERSION, JobRecord, ModelService, blocking, lock,
    storage::{Installation, existing_location, platform_weights},
};
use crate::{
    RuntimePaths,
    capacity::{MAX_CAPACITY_REPORT_BYTES, full_profile_files, profile_file_stem, read_candidate},
    engine::weight_removal::{self, Retirement},
    migration::LegacySource,
    settings::{ModelStorage, Settings, SettingsError, SettingsStore, filesystem::Directory},
};
use quip_models::catalog::{CatalogEntry, MODEL_CATALOG, catalog_entry};
use quip_models::download::{ArtifactManifest, lock_destination};
use quip_types::{
    ErrorCode, ModelJob, ModelJobId, ModelJobPhase, ModelJobProgress, ModelReply, ProtocolError,
    models::{RemovalPreview, human_bytes},
};
use std::{
    collections::BTreeSet,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const MARKER: &str = ".quip-store";
const STAGING: &str = ".quip-download";
const TRASH: &str = ".quip-trash";
const SYNC_WARNING: &str =
    " The service could not sync this change to disk. Check quip model list after restart.";

type RemovalResult<T> = Result<T, ProtocolError>;

fn busy(reason: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorCode::Busy, reason.into())
}

fn storage_error(error: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Conflict,
        format!("Cannot safely remove the model: {error}. Run quip doctor."),
    )
}

fn settings(store: &SettingsStore) -> Result<Settings, SettingsError> {
    match store.load() {
        Ok(snapshot) => Ok(snapshot.settings),
        Err(SettingsError::Missing) => Ok(Settings::default()),
        Err(error) => Err(error),
    }
}

/// A location override may have been adopted from an earlier install.
/// Only the model's own directory directly under the configured root can
/// acquire a marker. Neither a directory link nor a legacy alias suffices.
fn store_path(config: &Path, storage: &ModelStorage, id: &str) -> Option<PathBuf> {
    let nominal = ModelStorage {
        directory: storage.directory.clone(),
        ..Default::default()
    }
    .destination(config, id)
    .ok()?;
    if storage.destination(config, id).ok()? != nominal
        || !fs::symlink_metadata(nominal.parent()?).ok()?.is_dir()
        || !fs::symlink_metadata(&nominal).ok()?.is_dir()
    {
        return None;
    }
    let canonical = nominal.canonicalize().ok()?;
    if canonical != nominal
        || LegacySource::from_environment(None, None)
            .ok()?
            .model_candidates()
            .ok()?
            .iter()
            .any(|model| model.canonical_directory == canonical)
    {
        return None;
    }
    Some(canonical)
}

/// Bind a marker to the config and store, even if a directory is later
/// copied or its name is reused. Never repair or overwrite an alien marker.
fn marker(config: &Path, directory: &Directory) -> io::Result<Vec<u8>> {
    let metadata = directory.descriptor().metadata()?;
    Ok(serde_json::to_vec(&(
        1,
        config.canonicalize()?,
        directory.path(),
        metadata.dev(),
        metadata.ino(),
    ))?)
}

/// Mark a curated store after a successful verification, while its
/// download lock is held. An unowned or unreadable store is always kept.
pub fn adopt_verified(config: &Path, model: &str) {
    let Ok(store) = SettingsStore::open(config) else {
        return;
    };
    let Ok(settings) = settings(&store) else {
        return;
    };
    adopt(config, &settings.model_storage, model);
}

fn adopt(config: &Path, storage: &ModelStorage, model: &str) {
    let Some(path) = store_path(config, storage, model) else {
        return;
    };
    let Ok(Some(weights)) = Directory::open(&path) else {
        return;
    };
    if platform_weights::verified_model_path(config, model, &path)
        .ok()
        .as_ref()
        != Some(&path)
    {
        return;
    }
    let Ok(metadata) = Directory::create(&path.join(STAGING)) else {
        return;
    };
    if let Ok(None) = metadata.read(MARKER, 16384)
        && let Ok(bytes) = marker(config, &weights)
    {
        let _ = metadata.write(MARKER, &bytes, || {
            if metadata.read(MARKER, 16384)?.is_some() {
                return Err(SettingsError::Conflict);
            }
            Ok(())
        });
    }
}

struct Owned {
    weights: Directory,
    metadata: Directory,
}

impl Owned {
    fn open(config: &Path, storage: &ModelStorage, model: &str) -> Option<Self> {
        let path = store_path(config, storage, model)?;
        let weights = Directory::open(&path).ok()??;
        let metadata = Directory::open(&path.join(STAGING)).ok()??;
        if metadata.read(MARKER, 16384).ok()?? != marker(config, &weights).ok()? {
            return None;
        }
        Some(Self { weights, metadata })
    }

    fn trash(&self, id: &str) -> io::Result<Directory> {
        let root = self
            .weights
            .path()
            .parent()
            .ok_or_else(|| io::Error::other("missing model root"))?;
        let trash = Directory::create(&root.join(TRASH)).map_err(io::Error::other)?;
        let directory = Directory::create(&trash.path().join(id)).map_err(io::Error::other)?;
        if directory.descriptor().metadata()?.dev() != self.weights.descriptor().metadata()?.dev() {
            return Err(io::Error::other(
                "the model and its trash are on different filesystems",
            ));
        }
        Ok(directory)
    }
}

fn installation(config: &Path, entry: &CatalogEntry, path: &Path) -> RemovalResult<Installation> {
    super::storage::installation(config, entry, path).ok_or_else(|| {
        ProtocolError::new(
            ErrorCode::NotFound,
            format!(
                "{} has no verified installation. Run quip model list.",
                entry.id
            ),
        )
    })
}

/// The retired receipt cannot record partial exclusions. For overlapping
/// stores, offer to keep the entire manifest and commit a keep receipt.
/// Also protect a newly shared store when resuming a previous removal.
fn shared_files(
    config: &Path,
    storage: &ModelStorage,
    model: &CatalogEntry,
    weights: &Directory,
    manifest: &ArtifactManifest,
) -> io::Result<BTreeSet<String>> {
    let own = weights.descriptor().metadata()?;
    for entry in MODEL_CATALOG.iter().filter(|entry| entry.id != model.id) {
        let path = storage
            .destination(config, entry.id)
            .map_err(io::Error::other)?;
        let path = existing_location(&path)?;
        // Two paths to a bind mount can have different canonical names.
        let alias = match fs::metadata(&path) {
            Ok(other) => other.dev() == own.dev() && other.ino() == own.ino(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        if alias || path.starts_with(weights.path()) || weights.path().starts_with(&path) {
            return Ok(manifest
                .artifacts()
                .iter()
                .map(|file| file.path().to_owned())
                .collect());
        }
    }
    Ok(BTreeSet::new())
}

pub(crate) fn notice_file(model: &str) -> String {
    format!("removed-{model}.json")
}

/// Recovery never resets the list of chats already notified.
fn ensure_notice(paths: &RuntimePaths, id: &str) -> io::Result<()> {
    let state = Directory::create(&paths.state).map_err(io::Error::other)?;
    let name = notice_file(id);
    if state
        .read(&name, 65536)
        .map_err(io::Error::other)?
        .is_none()
    {
        state
            .write(&name, b"[]", || Ok(()))
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Publish before the receipt rename so a crash cannot hide a removal.
/// Both withdrawal paths return an error only before the commit point.
fn retire_with_notice<T>(
    paths: &RuntimePaths,
    id: &str,
    withdraw: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let state = Directory::create(&paths.state).map_err(io::Error::other)?;
    let name = notice_file(id);
    let previous = state.read(&name, 65536).map_err(io::Error::other)?;
    // The write can fail after the new notice became visible. Restore
    // the old one on that error too, unless a chat already updated it.
    let result = state
        .write(&name, b"[]", || Ok(()))
        .map_err(io::Error::other)
        .and_then(|()| withdraw());
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            if previous.as_deref() != Some(b"[]")
                && state
                    .read(&name, 65536)
                    .map_err(io::Error::other)?
                    .as_deref()
                    == Some(b"[]")
            {
                match previous {
                    Some(bytes) => state.write(&name, &bytes, || Ok(())),
                    None => state.remove(&name, || Ok(())),
                }
                .map_err(io::Error::other)?;
            }
            Err(error)
        }
    }
}

/// Retry only the stores that a lock kept us from checking at startup.
/// Setup holds the activation and download locks until the daemon is ready.
/// The serve loop owns retries, so shutdown never waits for a lock or timer.
pub(crate) struct Recovery {
    pending: Vec<&'static CatalogEntry>,
    remaining: u8,
    next: tokio::time::Instant,
}

impl Recovery {
    pub(crate) async fn start(paths: &RuntimePaths) -> crate::Result<Self> {
        // One pass before launching the engine and a minute of retries.
        let mut recovery = Self {
            pending: MODEL_CATALOG.iter().collect(),
            remaining: 61,
            next: tokio::time::Instant::now(),
        };
        recovery.attempt(paths).await?;
        Ok(recovery)
    }

    pub(crate) async fn wait(&self) {
        if self.pending.is_empty() || self.remaining == 0 {
            return std::future::pending().await;
        }
        tokio::time::sleep_until(self.next).await;
    }

    pub(crate) async fn attempt(&mut self, paths: &RuntimePaths) -> crate::Result<()> {
        let paths = paths.clone();
        let pending = std::mem::take(&mut self.pending);
        self.pending = blocking(move || recover_pending(&paths, pending))
            .await
            .ok_or(crate::RuntimeError::WorkerStopped)?;
        self.remaining -= 1;
        self.next = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        Ok(())
    }
}

/// Re-read the settings and receipt identities on every attempt. A change
/// during activation or a reinstall may have superseded an interrupted removal.
fn recover_pending(
    paths: &RuntimePaths,
    entries: Vec<&'static CatalogEntry>,
) -> Vec<&'static CatalogEntry> {
    let config = &paths.config;
    let Ok(store) = SettingsStore::open(config) else {
        return Vec::new();
    };
    let _activation = match store.lock_activation() {
        Ok(lock) => lock,
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
            return entries;
        }
        Err(_) => return Vec::new(),
    };
    let Ok(settings) = settings(&store) else {
        return Vec::new();
    };
    let Ok(Some(records)) = Directory::open(config) else {
        return Vec::new();
    };
    let mut pending = Vec::new();
    for entry in entries {
        let id = entry.id;
        let storage = &settings.model_storage;
        let _lock = match store.lock_model_download(id) {
            Ok(lock) => lock,
            Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                pending.push(entry);
                continue;
            }
            Err(_) => continue,
        };
        // A keep can also withdraw a legacy or unmarked installation.
        if let Ok(location) = storage.destination(config, id)
            && let Ok(location) = location.canonicalize()
            && let Err(error) = finish_keep(paths, &records, id, &location)
        {
            if error.kind() == io::ErrorKind::WouldBlock {
                pending.push(entry);
            }
            continue;
        }
        let Some(path) = store_path(config, storage, id) else {
            continue;
        };
        if recover_removal(paths, &settings, &records, entry, &path)
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        {
            pending.push(entry);
        }
        adopt(config, storage, id);
    }
    pending
}

/// Only a matching pending receipt authorizes cleanup. Leave any
/// unrecognised trash for doctor to report.
fn recover_removal(
    paths: &RuntimePaths,
    settings: &Settings,
    records: &Directory,
    entry: &CatalogEntry,
    path: &Path,
) -> io::Result<()> {
    let id = entry.id;
    let storage = &settings.model_storage;
    let Some(owned) = Owned::open(&paths.config, storage, id) else {
        return Ok(());
    };
    let Some(plan) = Retirement::resume(records, id, &owned.weights)? else {
        return Ok(());
    };
    let reinstalled = weight_removal::registered(records, id, path)?;
    if !reinstalled {
        ensure_notice(paths, id)?;
        plan.sync(records)?;
        forget_capacity(&paths.state, id)?;
        if settings.execution.managed_model() == Some(id) {
            return Ok(());
        }
    }
    let _transfer = lock_destination(path).map_err(|error| match error {
        quip_models::download::DownloadError::Busy => io::ErrorKind::WouldBlock.into(),
        other => io::Error::other(other),
    })?;
    let _exclusive = weight_removal::exclusive(&owned.weights, None)?;
    let trash = owned.trash(id)?;
    let shared = shared_files(
        &paths.config,
        storage,
        entry,
        &owned.weights,
        plan.manifest(),
    )?;
    plan.finish(records, &owned.weights, &trash, &shared)?;
    if !reinstalled {
        let _ = owned.metadata.remove(MARKER, || Ok(()));
    }
    Ok(())
}

/// Resume a committed withdrawal without touching the weights. If a new
/// installation won the race, it also owns the current measurements.
fn finish_keep(
    paths: &RuntimePaths,
    records: &Directory,
    id: &str,
    location: &Path,
) -> io::Result<()> {
    if !weight_removal::pending_keep(records, id, location)? {
        return Ok(());
    }
    records.descriptor().sync_all()?;
    if !weight_removal::registered(records, id, location)? {
        ensure_notice(paths, id)?;
        forget_capacity(&paths.state, id)?;
    }
    records
        .remove(&weight_removal::kept(id, location), || Ok(()))
        .map_err(io::Error::other)
}

/// Delete only this platform's model measurements, preserving probe history,
/// other models, external profiles and the record of the running generation.
fn forget_capacity(state: &Path, model: &str) -> io::Result<()> {
    let _guard = crate::capacity::ReceiptGuard::acquire(state)?;
    for (directory, names) in capacity_files(state, model)? {
        for name in names {
            directory
                .remove(&name, || Ok(()))
                .map_err(io::Error::other)?;
        }
    }
    Ok(())
}

/// Check the complete set before removing any one file.
fn capacity_files(state: &Path, model: &str) -> io::Result<Vec<(Directory, Vec<String>)>> {
    let backend = if cfg!(target_os = "linux") {
        "llama.cpp"
    } else {
        "omlx"
    };
    let Some(directory) = Directory::open(&state.join("capacity")).map_err(io::Error::other)?
    else {
        return Ok(Vec::new());
    };
    use crate::capacity::validations::{MAX_VALIDATIONS_BYTES, Stored, read_validations};

    let mut profiles = full_profile_files(&directory, backend, model)?;
    let stem = profile_file_stem(backend, model);
    if backend == "omlx" {
        profiles.extend(crate::capacity::recheck::removal_file(&directory, model));
        profiles.extend(crate::capacity::elastic::rows_check::removal_files(
            &directory, model,
        ));
    }
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    profiles.extend(crate::capacity::elastic::pair_check::removal_files(
        &directory, model,
    ));
    // Leave files a later build may own in place, even when they are
    // larger than this build's report limit. Recovery uses the same check.
    match read_validations(state, backend, model) {
        Stored::Missing | Stored::Newer(_) | Stored::Oversize | Stored::Ambiguous => {}
        Stored::Read(_) => profiles.push(format!("{stem}.validations.json")),
        Stored::Unreadable(_) => {
            let name = format!("{stem}.validations.json");
            if directory
                .read(&name, MAX_VALIDATIONS_BYTES)
                .map_err(io::Error::other)?
                .is_some()
            {
                profiles.push(name);
            }
        }
    }
    for name in [
        format!("{stem}.json"),
        format!("report-{stem}.json"),
        format!("full-report-{stem}.json"),
    ] {
        if directory
            .read(&name, MAX_CAPACITY_REPORT_BYTES)
            .map_err(io::Error::other)?
            .is_some()
        {
            profiles.push(name);
        }
    }
    let Some(candidates) =
        Directory::open(&directory.path().join("candidates")).map_err(io::Error::other)?
    else {
        return Ok(vec![(directory, profiles)]);
    };
    let mut matching = Vec::new();
    for item in fs::read_dir(candidates.path())? {
        let Ok(name) = item?.file_name().into_string() else {
            continue;
        };
        if let Some(run) = name.strip_suffix(".json")
            && let Ok(Some(candidate)) = read_candidate(state, run)
            && candidate.receipt.profile.model == model
            && candidate.receipt.profile.backend == backend
        {
            matching.push(name);
        }
    }
    Ok(vec![(directory, profiles), (candidates, matching)])
}

/// An idle Mac engine still holds its startup plan between generations.
/// It may discover a verified store there even without a live lease.
pub(crate) struct ActiveStore {
    pub(crate) storage: ModelStorage,
    pub(crate) replacement: Option<String>,
    pub(crate) lease: Option<weight_removal::Serving>,
}

/// Direct removal is the existing noninteractive CLI operation. Interactive
/// callers must present the revision from a successful preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    Preview,
    Confirm(String),
    Direct { keep_files: bool },
}

fn preview(
    id: &str,
    location: &Path,
    receipt: [u8; 32],
    manifest: &quip_models::download::ArtifactManifest,
    owned: bool,
    shared: &BTreeSet<String>,
) -> RemovalResult<RemovalPreview> {
    use sha2::{Digest, Sha256};
    let mut kept_files = Vec::new();
    let mut removable_bytes = 0;
    for artifact in manifest.artifacts() {
        if !owned || shared.contains(artifact.path()) {
            kept_files.push(artifact.path().to_owned());
        } else {
            removable_bytes += artifact.size();
        }
    }
    let identity =
        serde_json::to_vec(&(receipt, id, location, owned, removable_bytes, &kept_files))
            .map_err(storage_error)?;
    Ok(RemovalPreview {
        model: id.into(),
        location: location.to_owned(),
        removable_bytes,
        kept_files,
        owned,
        revision: Sha256::digest(identity)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    })
}

impl ModelService {
    /// The controller owns the transition and has checked active chats.
    /// Serialize with job admission as well as downloads in other processes.
    pub(crate) async fn remove(
        &self,
        paths: &RuntimePaths,
        model: &str,
        action: Removal,
        local: Option<ActiveStore>,
    ) -> RemovalResult<ModelReply> {
        let entry = catalog_entry(model).ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::NotFound,
                "Unknown model. Run quip model list to see installed models.",
            )
        })?;
        let _changes = self
            .0
            .changes
            .try_lock()
            .map_err(|_| busy("A model install is starting. Try again shortly."))?;
        if self
            .state()
            .jobs
            .iter()
            .any(|entry| entry.record.job.model == model && !entry.record.job.phase.is_finished())
        {
            return Err(busy(format!(
                "{model} has an unfinished install. Check quip model jobs or cancel the job first."
            )));
        }
        let paths = paths.clone();
        let service = self.clone();
        let reply = blocking(move || {
            apply(&paths, entry, action, local.as_ref(), |installed| {
                service.record_verified_install(entry.id, installed)
            })
        })
        .await
        .ok_or_else(|| storage_error("the operation was interrupted"))??;
        if matches!(reply, ModelReply::Removed { .. }) {
            self.0.installed.send_modify(|count| *count += 1);
            self.prune().await;
        }
        Ok(reply)
    }

    /// Status and the picker decide what needs attention from each model's
    /// newest job. A terminal install publishes a receipt but no job. Before
    /// withdrawing that proof, record the verified installation separately
    /// so the failed attempt and its request IDs remain intact. Even if the
    /// withdrawal fails, the verification was real.
    fn record_verified_install(&self, model: &str, installed: &Installation) -> io::Result<()> {
        let location = installed.location.as_path();
        let manifest = &installed.manifest;
        let _saving = lock(&self.0.saving);
        let (failed, created_at, checkpoint) = {
            let state = self.state();
            let Some(entry) = state
                .jobs
                .iter()
                .rev()
                .find(|entry| entry.record.job.model == model)
            else {
                return Ok(());
            };
            let job = &entry.record.job;
            if !matches!(
                job.phase,
                ModelJobPhase::Failed | ModelJobPhase::NeedsTerminal
            ) || job.destination.as_deref() != Some(location)
            {
                return Ok(());
            }
            // A worker publishes its final phase before saving it. Never
            // leave an older, runnable checkpoint behind after removal.
            let checkpoint = entry.unsaved.is_some()
                || state.running.as_ref().is_some_and(|run| run.id == job.id);
            (entry.record.clone(), state.next_created_at(), checkpoint)
        };
        let store = self
            .0
            .store
            .as_ref()
            .map_err(|e| io::Error::other(e.clone()))?;
        if checkpoint {
            store.save(&failed).map_err(io::Error::other)?;
        }
        let bytes = manifest.total_bytes();
        let files = manifest.artifacts().len() as u32;
        let record = JobRecord {
            schema_version: JOB_SCHEMA_VERSION,
            command_ids: Vec::new(),
            retry_destination: None,
            job: ModelJob {
                id: ModelJobId::new(),
                model: model.into(),
                name: installed.name.clone(),
                phase: ModelJobPhase::Installed,
                message: format!(
                    "Quip verified the installation of {model} before removal. Job {} no longer needs attention.",
                    failed.job.id
                ),
                next_step: None,
                failure: None,
                progress: ModelJobProgress {
                    total_bytes: bytes,
                    present_bytes: bytes,
                    verified_bytes: bytes,
                    total_files: files,
                    verified_files: files,
                    ..Default::default()
                },
                destination: Some(location.to_owned()),
                created_at,
                updated_at: created_at,
            },
        };
        if let Err(error) = store.save(&record) {
            // A failed sync can leave the new record visible. Roll back
            // this fresh ID only, before a retry can add a second one.
            store.remove(record.job.id).map_err(io::Error::other)?;
            return Err(io::Error::other(error));
        }
        let mut state = self.state();
        state.jobs.push(Entry::new(record));
        state.counter += 1;
        self.0.changed.send_replace(state.revision());
        Ok(())
    }
}

fn apply(
    paths: &RuntimePaths,
    entry: &CatalogEntry,
    action: Removal,
    local: Option<&ActiveStore>,
    record_install: impl FnOnce(&Installation) -> io::Result<()>,
) -> RemovalResult<ModelReply> {
    let id = entry.id;
    let config = &paths.config;
    let store = SettingsStore::open(config).map_err(storage_error)?;
    let _download = store.lock_model_download(id).map_err(|error| match error {
        SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => busy(format!(
            "Another Quip process is installing {id}. Wait for it to finish."
        )),
        other => storage_error(other),
    })?;
    let _activation = store
        .lock_activation()
        .map_err(|_| busy("Settings are being updated. Try again shortly."))?;
    let settings = settings(&store).map_err(storage_error)?;
    if settings.execution.managed_model() == Some(id) {
        return Err(busy(format!(
            "{id} is the default model. Choose another default first."
        )));
    }
    let storage = &settings.model_storage;
    let path = storage.destination(config, id).map_err(storage_error)?;
    // Compare under the activation lock, before retiring either receipt.
    // Otherwise a launch could rediscover the old copy after removing the new one.
    if let Some(active) = local {
        for model in std::iter::once(id).chain(active.replacement.as_deref()) {
            let planned = active
                .storage
                .destination(config, model)
                .map_err(storage_error)?;
            if planned != storage.destination(config, model).map_err(storage_error)? {
                return Err(busy(format!(
                    "The location of {model} changed. Restart the Quip daemon before removing {id}."
                )));
            }
        }
    }
    let lease = local.and_then(|active| active.lease.as_ref());
    let installed = installation(config, entry, &path)?;
    let location = installed.location.as_path();
    let manifest = &installed.manifest;
    let records = Directory::open(config)
        .map_err(storage_error)?
        .ok_or_else(|| storage_error("missing model receipts"))?;
    let owned = Owned::open(config, storage, id).filter(|owned| owned.weights.path() == location);
    // Recompute under the download and activation locks, before touching
    // prior removals, the receipt, the capacity record or the active route.
    let keep = matches!(action, Removal::Direct { keep_files: true });
    let shared = if !keep && let Some(owned) = &owned {
        shared_files(config, storage, entry, &owned.weights, manifest).map_err(storage_error)?
    } else {
        BTreeSet::new()
    };
    if !matches!(action, Removal::Direct { .. }) {
        let receipt =
            weight_removal::receipt_digest(&records, id, location).map_err(storage_error)?;
        let plan = preview(id, location, receipt, manifest, owned.is_some(), &shared)?;
        if action == Removal::Preview {
            return Ok(ModelReply::RemovalPreview(Box::new(plan)));
        }
        if action != Removal::Confirm(plan.revision) {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                format!("The installation of {id} changed. Review /model remove {id} again."),
            ));
        }
    }
    // Reinstalling before the daemon starts can leave an old keep record.
    finish_keep(paths, &records, id, location).map_err(storage_error)?;
    let (removed_bytes, detail) = if !keep
        && shared.is_empty()
        && let Some(owned) = &owned
    {
        let _transfer = lock_destination(location).map_err(|error| match error {
            quip_models::download::DownloadError::Busy => {
                busy("Another transfer is using the model directory. Try again when it finishes.")
            }
            other => storage_error(other),
        })?;
        let _exclusive = weight_removal::exclusive(&owned.weights, lease).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                busy(format!(
                    "Another engine is using {id}. Stop that engine or keep the files."
                ))
            } else {
                storage_error(error)
            }
        })?;
        if shared_files(config, storage, entry, &owned.weights, manifest).map_err(storage_error)?
            != shared
        {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                format!("The files shared by {id} changed. Review /model remove {id} again."),
            ));
        }
        let trash = owned.trash(id).map_err(storage_error)?;
        // A reinstall may have published a fresh receipt while cleanup
        // was blocked. With that receipt still live, finish only the old
        // plan's verified trash before changing notices or measurements.
        if let Some(previous) =
            Retirement::resume(&records, id, &owned.weights).map_err(storage_error)?
        {
            previous
                .finish_trash(&records, &trash)
                .map_err(storage_error)?;
        }
        // Startup may skip a locked store. Publish the fallback notice
        // and checkpoint any terminal install before withdrawing proof.
        let plan = retire_with_notice(paths, id, || {
            record_install(&installed)?;
            Retirement::begin(&records, id, &owned.weights)
        })
        .map_err(storage_error)?;
        // From this point the model is withdrawn. A failed cleanup must
        // leave the plan for recovery and still notify the live controller.
        if plan.sync(&records).is_err() {
            (0, SYNC_WARNING.into())
        } else if let Ok(bytes) = forget_capacity(&paths.state, id)
            .and_then(|()| plan.finish(&records, &owned.weights, &trash, &shared))
        {
            let _ = owned.metadata.remove(MARKER, || Ok(()));
            let detail = if bytes == manifest.total_bytes() {
                String::new()
            } else {
                " Shared files were kept.".into()
            };
            (bytes, detail)
        } else {
            let detail = " Some files remain in the store or trash. Quip will retry at startup. Run quip doctor.";
            (0, detail.into())
        }
    } else {
        // If a reinstall interrupted a deletion, clean only the verified
        // trash while the fresh receipt still protects the live files.
        if Retirement::exists(&records, id, location).map_err(storage_error)? {
            let owned = owned
                .as_ref()
                .ok_or_else(|| storage_error("cannot verify prior removal"))?;
            let previous = Retirement::resume(&records, id, &owned.weights)
                .map_err(storage_error)?
                .ok_or_else(|| storage_error("missing removal record"))?;
            let _transfer = lock_destination(location).map_err(storage_error)?;
            let trash = owned.trash(id).map_err(storage_error)?;
            previous
                .finish_trash(&records, &trash)
                .map_err(storage_error)?;
        }
        capacity_files(&paths.state, id).map_err(storage_error)?;
        let durable = retire_with_notice(paths, id, || {
            record_install(&installed)?;
            weight_removal::forget(&records, id, location)
        })
        .map_err(storage_error)?;
        let mut detail = if keep {
            " Files were kept as requested.".into()
        } else if !shared.is_empty() {
            " All files were kept because the model directory is shared.".into()
        } else {
            format!(
                " Quip kept the files in {} because it could not verify ownership.",
                LegacySource::from_environment(None, None)
                    .map(|source| source.shown_path(location))
                    .unwrap_or_else(|_| location.display().to_string())
            )
        };
        if !durable {
            detail.push_str(SYNC_WARNING);
        } else if finish_keep(paths, &records, id, location).is_err() {
            detail.push_str(
                " Some measurements remain. Quip will retry at startup. Run quip doctor.",
            );
        }
        (0, detail)
    };
    Ok(ModelReply::Removed {
        model: id.into(),
        kept_files: removed_bytes < manifest.total_bytes(),
        removed_bytes,
        message: format!("Removed {id} ({}).{detail}", human_bytes(removed_bytes)),
    })
}

#[cfg(all(
    test,
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
mod tests;
