//! The daemon's model install jobs (model-install MIA2; design sections
//! 2.6, 4.1 and 4.2 for curated models).
//!
//! A job downloads one curated model from Hugging Face, verifies it and
//! writes its receipt, the way `quip model download` does, with the same
//! destination, lock and receipt code ([`storage`]). It runs in the daemon,
//! so it keeps going when the client that started it goes away, and its
//! record under `<state>/model-registry/jobs` lets a restarted daemon resume
//! it from the verified partial files, never downloading a file twice. One
//! model downloads at a time; later requests wait as `queued`. A user may
//! pause a job (MIA2b): it keeps its files, gives the download slot to the
//! next job, stays paused across restarts and continues only when resumed.
//!
//! Daemon jobs download from Hugging Face only, through the plain
//! [`Downloader`]. A failure the in-terminal download may get around by
//! continuing from the Pirate Face mirror ends the job as `needs_terminal`,
//! whose next step is that download: the daemon cannot show the mirror's
//! privacy notice or take its answer, so it never uses the mirror. CI fails
//! if daemon code names the mirror's module or its fetch.
//!
//! The service never writes the settings. A job takes the model's location
//! saved when it runs, so a client that wants another directory saves it
//! first, as `quip model download --destination` does, and a location the
//! user changed while the job waited is the one it uses. Retrying from a
//! result in the picker also requires the original reviewed location.
//!
//! Clients reach the service through [`quip_types::ClientAction::Models`]
//! and poll it. A removal runs through the engine controller to exclude
//! competing transitions and new routes.

mod disk;
mod records;
pub mod remove;
mod source;
pub mod storage;
#[cfg(test)]
mod tests;

pub use disk::{DownloadSpace, download_space};
pub use records::{JOB_SCHEMA_VERSION, jobs_directory, read_jobs};

use crate::{
    RuntimePaths, now_ms,
    settings::{SettingsError, SettingsStore},
};
use disk::{DiskSpace, RECHECK_BYTES, Shortfall, SystemDisk, shortfall};
use quip_models::download::{
    DownloadCancellation, DownloadError, DownloadOptions, DownloadProgress, Downloader,
    FallbackReason,
};
use quip_types::{
    ErrorCode, ModelCommand, ModelFailureKind, ModelInstallRequest, ModelJob, ModelJobFailure,
    ModelJobId, ModelJobList, ModelJobPhase, ModelJobProgress, ModelReply, ProtocolError,
    SHUTDOWN_ADMISSION_CLOSED, ServerResult, models::human_bytes,
};
use records::{JobRecord, JobStore, MAX_COMMAND_IDS};
use source::{CatalogSource, ModelPlan, ModelSource, PlanError};
use std::{
    any::Any,
    hash::{BuildHasher, RandomState},
    io,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, Semaphore, watch};

/// Read the curated inventory under the daemon's config directory. The
/// reader runs on a dedicated thread and must not change the installation.
pub type CatalogReader = fn(&std::path::Path) -> Option<quip_types::models::ModelCatalog>;

/// Leave time to return a busy state within the client's two-second wait.
const CATALOG_WAIT: Duration = Duration::from_millis(1500);

/// How long a job waits before it asks again for a model lock another Quip
/// process holds.
const LOCK_RETRY: Duration = Duration::from_secs(30);
/// How often a running download's progress is written to its record.
const SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// How long a cancel waits for a running job to stop before answering.
const CANCEL_WAIT: Duration = Duration::from_secs(10);
/// How long a stopping daemon waits for a running job to checkpoint. It
/// stops its engine meanwhile, and the service manager kills a daemon that
/// takes more than 30 seconds to exit, so this stays well under that. A job
/// that does not stop in time resumes from its verified files.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);
/// Finished jobs kept for `quip model jobs`; older ones are removed.
const KEPT_FINISHED_JOBS: usize = 32;

/// A managed engine picks up verified installations between requests.
fn installed_next_step(model: &str) -> String {
    use quip_models::catalog::{MUSE_FAMILY, NANO_FAMILY, catalog_entry};
    if catalog_entry(model).is_some_and(|entry| matches!(entry.family, MUSE_FAMILY | NANO_FAMILY)) {
        let setup = if cfg!(target_os = "linux") {
            "quip setup --linux-candidate"
        } else {
            "quip setup"
        };
        return format!(
            "Choose {model} in /model. If your managed engine is too old to list it, run `{setup} --model {model}` on the engine host to upgrade and select it as the default."
        );
    }
    "With a managed engine, choose the model in /model for this chat or in /settings on the \
     Model row to change the default. Once the engine lists the model, chats without their \
     own model use it on the next turn. The first request may wait for other chats to finish \
     using the engine."
        .into()
}

/// What the service downloads from, and how. Production uses the catalog,
/// `statvfs` and the downloader's defaults (four workers per download).
pub(crate) struct ModelEnvironment {
    pub(crate) catalog: Option<CatalogReader>,
    pub(crate) source: Arc<dyn ModelSource>,
    pub(crate) disk: Arc<dyn DiskSpace>,
    pub(crate) download: DownloadOptions,
    pub(crate) lock_retry: Duration,
    /// Bytes written between free-space checks during a download.
    pub(crate) recheck_bytes: u64,
}

impl ModelEnvironment {
    pub(crate) fn system() -> Self {
        Self {
            catalog: None,
            source: Arc::new(CatalogSource),
            disk: Arc::new(SystemDisk),
            download: DownloadOptions::default(),
            lock_retry: LOCK_RETRY,
            recheck_bytes: RECHECK_BYTES,
        }
    }
}

/// The daemon's model jobs. Clones share one service.
#[derive(Clone)]
pub(crate) struct ModelService(Arc<Inner>);

struct Inner {
    config: PathBuf,
    environment: ModelEnvironment,
    catalog_reads: Arc<Semaphore>,
    /// The jobs directory, or why it cannot be used; installs are refused
    /// then, since their jobs would not survive a restart.
    store: Result<Arc<JobStore>, String>,
    state: Mutex<State>,
    /// A removal checks for existing jobs and holds off new ones until it
    /// has finished deregistering the model.
    changes: tokio::sync::Mutex<()>,
    /// Held while a record is written, so the newest state of a job is
    /// written last.
    saving: Mutex<()>,
    /// Wakes the worker for a new job or a cancel.
    wake: Notify,
    /// The revision, for clients that wait for a change.
    changed: watch::Sender<u64>,
    /// Counts the models installed, so the engine serves them.
    installed: watch::Sender<u64>,
    /// Cancelled when the daemon stops.
    stopping: DownloadCancellation,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct State {
    /// Oldest first.
    jobs: Vec<Entry>,
    /// Random for each daemon start and added to every revision, so a
    /// revision from an earlier daemon does not match one of this daemon's.
    salt: u64,
    counter: u64,
    /// The job the worker has claimed. It is claimed together with its
    /// choice, so a cancel never misses a job about to start.
    running: Option<Running>,
}

struct Entry {
    record: JobRecord,
    /// Whether a restart would restore a pause if the next write fails.
    saved_pause: bool,
    /// A queued job waits until then for a lock another process holds.
    retry_at: Option<Instant>,
    /// Why the last write of the record failed, while it has.
    unsaved: Option<String>,
    /// How often this service has resumed the job, so a pause that is
    /// still settling leaves a later resume alone.
    resumes: u64,
}

impl Entry {
    fn new(record: JobRecord) -> Self {
        Self {
            saved_pause: record.job.phase == ModelJobPhase::Paused,
            record,
            retry_at: None,
            unsaved: None,
            resumes: 0,
        }
    }
}

struct Running {
    id: ModelJobId,
    token: DownloadCancellation,
    /// Why the token was cancelled; the first reason wins.
    stop: Option<Stop>,
}

#[derive(Clone, Copy, Debug)]
enum Stop {
    User,
    /// A user paused the job.
    Pause,
    Daemon,
    Disk(Shortfall),
}

/// What a user's stop asks of a job that has not finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Halt {
    Cancel,
    Pause,
}

impl Halt {
    fn stop(self) -> Stop {
        match self {
            Self::Cancel => Stop::User,
            Self::Pause => Stop::Pause,
        }
    }

    fn phase(self) -> ModelJobPhase {
        match self {
            Self::Cancel => ModelJobPhase::Cancelled,
            Self::Pause => ModelJobPhase::Paused,
        }
    }

    fn outcome(self) -> Outcome {
        match self {
            Self::Cancel => Outcome::Cancelled,
            Self::Pause => Outcome::Paused,
        }
    }

    /// The command's name, as `quip model` spells it.
    fn command(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Pause => "pause",
        }
    }
}

impl State {
    fn revision(&self) -> u64 {
        self.salt.wrapping_add(self.counter)
    }

    /// The service appends jobs in creation order. Keep that order on disk
    /// too, even across a clock adjustment or two jobs in one millisecond.
    fn next_created_at(&self) -> u64 {
        let last = self
            .jobs
            .last()
            .map_or(0, |entry| entry.record.job.created_at);
        now_ms().max(last.saturating_add(1))
    }

    /// Resolve the job the user reviewed while admitting the retry. A
    /// removal or another attempt can supersede an open results screen.
    fn retry_destination(
        &self,
        model: &str,
        previous: ModelJobId,
        reviewed: &std::path::Path,
    ) -> Result<PathBuf, ProtocolError> {
        self.jobs
            .iter()
            .rev()
            .map(|entry| &entry.record.job)
            .find(|job| job.model == model)
            .filter(|job| job.id == previous)
            // A legacy pause may predate this result on the wall clock.
            // Never attach a reviewed retry to a different unfinished job.
            .filter(|_| !self.jobs.iter().any(|entry| {
                let job = &entry.record.job;
                job.model == model && !finished(job.phase)
            }))
            .filter(|job| match job.phase {
                ModelJobPhase::Cancelled | ModelJobPhase::NeedsTerminal => true,
                ModelJobPhase::Failed => job.failure.as_ref().is_some_and(|failure| failure.resumable),
                _ => false,
            })
            .and_then(|job| job.destination.clone())
            .filter(|path| path.is_absolute() && path.as_path() == reviewed)
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Conflict,
                    "This install result is no longer current. Reopen /model to review the location.",
                )
            })
    }

    fn entry(&self, id: ModelJobId) -> Option<&Entry> {
        self.jobs.iter().find(|entry| entry.record.job.id == id)
    }

    fn entry_mut(&mut self, id: ModelJobId) -> Option<&mut Entry> {
        self.jobs.iter_mut().find(|entry| entry.record.job.id == id)
    }

    /// Resolve the job ahead when reporting the queue. A pause, cancel or
    /// resume can change it without a write to the waiting job's record.
    fn snapshot(&self, entry: &Entry) -> ModelJob {
        let mut job = entry.record.job.clone();
        if job.phase != ModelJobPhase::Queued || entry.retry_at.is_some() {
            return job;
        }
        // The worker keeps its slot even when an older job resumes.
        // A job waiting for another process's lock holds no slot.
        let ahead = self
            .running
            .iter()
            .filter_map(|running| self.entry(running.id))
            .chain(&self.jobs)
            .find(|entry| {
                let phase = entry.record.job.phase;
                !finished(phase)
                    && phase != ModelJobPhase::Paused
                    && (phase != ModelJobPhase::Queued || entry.retry_at.is_none())
            });
        if let Some(ahead) = ahead
            && ahead.record.job.id != job.id
        {
            job.message = format!(
                "Waiting for {} to finish; one model downloads at a time.",
                ahead.record.job.name
            );
        }
        job
    }
}

/// How one run of a job ended.
enum Outcome {
    Installed(PathBuf),
    /// Another process holds the model's lock or its directory.
    Busy,
    Failed {
        failure: ModelJobFailure,
        message: String,
        next_step: Option<String>,
    },
    /// Hugging Face failed in a way the in-terminal download may get
    /// around: the sentence says how it failed, and `transient` whether it
    /// may well work later, as after a dropped connection or a server error.
    NeedsTerminal {
        reason: String,
        transient: bool,
    },
    Cancelled,
    /// A user paused it; it continues only when resumed.
    Paused,
    /// The daemon stopped; the job continues at its next start.
    Interrupted,
}

fn failed(
    kind: ModelFailureKind,
    resumable: bool,
    message: String,
    next_step: Option<String>,
) -> Outcome {
    Outcome::Failed {
        failure: ModelJobFailure {
            kind,
            resumable,
            needed_bytes: None,
            free_bytes: None,
        },
        message,
        next_step,
    }
}

fn disk_failure(name: &str, model: &str, place: &str, short: Shortfall) -> Outcome {
    let missing = human_bytes(short.needed.saturating_sub(short.free));
    Outcome::Failed {
        failure: ModelJobFailure {
            kind: ModelFailureKind::DiskSpace,
            resumable: true,
            needed_bytes: Some(short.needed),
            free_bytes: Some(short.free),
        },
        message: format!(
            "Not enough disk space for {name}: it needs {missing} more free in {place} ({} \
             needed with the safety margin, {} free).",
            human_bytes(short.needed),
            human_bytes(short.free)
        ),
        next_step: Some(format!(
            "Free {missing} there and run quip model install {model} again, which continues \
             from the files already downloaded; quip model download {model} downloads in this \
             terminal without the safety margin."
        )),
    }
}

enum Next {
    /// Run this job, claimed already, with this token.
    Run(ModelJobId, DownloadCancellation),
    At(Instant),
    Idle,
}

/// Run `operation` on a blocking thread; `None` if it panicked.
async fn blocking<T: Send + 'static>(operation: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(operation).await.ok()
}

fn stopped_unexpectedly() -> Outcome {
    failed(
        ModelFailureKind::Unknown,
        true,
        "The job stopped unexpectedly inside the Quip service.".into(),
        Some("Run the same quip model install command again to continue.".into()),
    )
}

impl ModelService {
    /// Changes each time a model is installed.
    pub(crate) fn installs(&self) -> watch::Receiver<u64> {
        self.0.installed.subscribe()
    }

    /// Load the jobs under `paths.state`, put those a stopped daemon left
    /// unfinished back in the queue, and start the worker.
    pub(crate) async fn start(paths: &RuntimePaths, environment: ModelEnvironment) -> Self {
        let state_directory = paths.state.clone();
        let loaded = blocking(move || {
            JobStore::open(&state_directory).map(|store| {
                let (records, problems) = store.load();
                (store, records, problems)
            })
        })
        .await;
        let (store, mut records) = match loaded {
            Some(Ok((store, records, problems))) => {
                for problem in problems {
                    eprintln!("quip: model jobs: {problem}");
                }
                (Ok(Arc::new(store)), records)
            }
            Some(Err(error)) => {
                let reason = format!("the jobs directory cannot be used: {error}");
                eprintln!("quip: model jobs: {reason}");
                (Err(reason), Vec::new())
            }
            None => (
                Err("the jobs directory could not be read".into()),
                Vec::new(),
            ),
        };
        records.sort_by_key(|record| record.job.created_at);
        let now = now_ms();
        let mut changed = Vec::new();
        // A rollback can skip a guarded retry and start a second
        // download. Wall time cannot tell which one came first. In
        // that case cancel the retry and keep an ordinary job paused.
        let mut open = std::collections::HashSet::new();
        let mut unfinished = std::collections::HashMap::new();
        for record in &records {
            let job = &record.job;
            if !finished(job.phase) && !open.insert(&job.model) {
                unfinished.insert(job.model.clone(), false);
            }
        }
        for record in records.iter_mut().rev() {
            let job = &mut record.job;
            if finished(job.phase) {
                unfinished.entry(job.model.clone()).or_insert(false);
                continue;
            }
            let later = unfinished.get(&job.model).copied();
            let replaced =
                later == Some(true) || (later.is_some() && record.retry_destination.is_some());
            if !replaced {
                unfinished.insert(job.model.clone(), true);
            }
            if replaced {
                record.retry_destination = None;
                job.phase = ModelJobPhase::Cancelled;
                job.message = "A newer install replaced this download.".into();
            } else if later.is_some() {
                // An older service used wall time. A clock correction
                // can place a valid pause before a finished job.
                if job.phase == ModelJobPhase::Paused {
                    continue;
                }
                job.phase = ModelJobPhase::Paused;
                job.message = "Install order is uncertain. Resume or cancel this download.".into();
            } else if matches!(
                job.phase,
                ModelJobPhase::Queued
                    | ModelJobPhase::Checking
                    | ModelJobPhase::Downloading
                    | ModelJobPhase::Verifying
            ) {
                job.phase = ModelJobPhase::Queued;
                job.message = "Resuming after the Quip service restarted.".into();
            } else {
                continue;
            }
            job.next_step = None;
            job.progress.bytes_per_second = 0;
            job.progress.eta_seconds = None;
            job.updated_at = now.max(job.updated_at);
            changed.push(job.id);
        }
        // A revision is only compared for equality, so any number that
        // differs between two starts in the same second will do.
        let salt = RandomState::new().hash_one((now, std::process::id()));
        let service = Self(Arc::new(Inner {
            config: paths.config.clone(),
            environment,
            catalog_reads: Arc::new(Semaphore::new(1)),
            store,
            changes: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                jobs: records.into_iter().map(Entry::new).collect(),
                salt,
                counter: 0,
                running: None,
            }),
            saving: Mutex::new(()),
            wake: Notify::new(),
            changed: watch::Sender::new(salt),
            installed: watch::Sender::new(0),
            stopping: DownloadCancellation::new(),
            worker: Mutex::new(None),
        }));
        for id in changed {
            let _ = service.save(id).await;
        }
        let worker = tokio::spawn(service.clone().work());
        *lock(&service.0.worker) = Some(worker);
        service
    }

    /// A mounted model store can stall indefinitely. The detached reader
    /// keeps the one permit even after the caller times out. It holds no
    /// job locks, client data or daemon ownership.
    async fn inventory(&self) -> Result<ModelReply, ProtocolError> {
        let read = self.0.environment.catalog.ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::InvalidRequest,
                "the daemon cannot read this request (model inventory unavailable)",
            )
        })?;
        let config = self.0.config.clone();
        let cancellation = quip_tools::native::Cancellation::new();
        let work =
            crate::preparation::readonly(self.0.catalog_reads.clone(), &cancellation, move |_| {
                Ok(read(&config).map(Box::new))
            });
        match tokio::time::timeout(CATALOG_WAIT, work).await {
            Ok(Ok(Some(catalog))) => Ok(ModelReply::Inventory(catalog)),
            Ok(Err(_)) => Err(ProtocolError::new(
                ErrorCode::Internal,
                "Could not check downloaded models. Reopen /model to retry.",
            )),
            Ok(Ok(None)) | Err(_) => Err(ProtocolError::new(
                ErrorCode::Busy,
                "Checking downloaded models took too long. Reopen /model to retry.",
            )),
        }
    }

    /// Answer a client's request.
    pub(crate) async fn handle(
        &self,
        command: ModelCommand,
    ) -> Result<ServerResult, ProtocolError> {
        let reply = match command {
            ModelCommand::Inventory => self.inventory().await?,
            ModelCommand::Jobs { since_revision } => {
                let state = self.state();
                let revision = state.revision();
                if since_revision == Some(revision) {
                    ModelReply::Unchanged { revision }
                } else {
                    ModelReply::Jobs(ModelJobList {
                        revision,
                        jobs: state
                            .jobs
                            .iter()
                            .rev()
                            .map(|entry| state.snapshot(entry))
                            .collect(),
                    })
                }
            }
            ModelCommand::Job { job } => {
                ModelReply::Job(Box::new(self.job(job).ok_or_else(|| not_found(job))?))
            }
            ModelCommand::InstallOrigin(request) => {
                let job = self.install_origin(&request).await.ok_or_else(|| {
                    ProtocolError::new(
                        ErrorCode::NotFound,
                        "Could not confirm which install this request started.",
                    )
                })?;
                ModelReply::Job(Box::new(job))
            }
            ModelCommand::Install(request) => {
                ModelReply::Job(Box::new(self.install(request, None).await?))
            }
            ModelCommand::RetryInstall {
                request,
                job,
                destination,
            } => ModelReply::Job(Box::new(
                self.install(request, Some((job, destination))).await?,
            )),
            ModelCommand::Cancel { job } => {
                ModelReply::Job(Box::new(self.halt(job, Halt::Cancel).await?))
            }
            ModelCommand::Pause { job } => {
                ModelReply::Job(Box::new(self.halt(job, Halt::Pause).await?))
            }
            ModelCommand::Resume { job } => ModelReply::Job(Box::new(self.resume(job).await?)),
            ModelCommand::Remove { .. }
            | ModelCommand::PreviewRemoval { .. }
            | ModelCommand::ConfirmRemoval { .. } => {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "Model removal requires the engine controller.",
                ));
            }
        };
        Ok(ServerResult::Models(Box::new(reply)))
    }

    /// Stop the worker. A running job checkpoints its partial files and is
    /// left queued, so the next daemon resumes it. Waits at most
    /// [`SHUTDOWN_WAIT`]; the daemon stops its engine meanwhile.
    pub(crate) async fn shutdown(&self) {
        if let Some(running) = &mut self.state().running {
            running.stop.get_or_insert(Stop::Daemon);
        }
        self.0.stopping.cancel();
        let worker = lock(&self.0.worker).take();
        if let Some(worker) = worker {
            let _ = tokio::time::timeout(SHUTDOWN_WAIT, worker).await;
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }

    fn job(&self, id: ModelJobId) -> Option<ModelJob> {
        let state = self.state();
        state.entry(id).map(|entry| state.snapshot(entry))
    }

    /// Change a job, stamp it and move the revision on.
    fn update(&self, id: ModelJobId, change: impl FnOnce(&mut Entry)) -> Option<ModelJob> {
        self.update_if(id, |_| true, change)
    }

    /// [`Self::update`] when `current` holds for the job, under the same
    /// lock; `None` when it does not.
    fn update_if(
        &self,
        id: ModelJobId,
        current: impl FnOnce(&Entry) -> bool,
        change: impl FnOnce(&mut Entry),
    ) -> Option<ModelJob> {
        let mut state = self.state();
        let entry = state.entry_mut(id).filter(|entry| current(entry))?;
        change(entry);
        if entry.record.job.phase.is_finished() {
            entry.record.retry_destination = None;
        }
        entry.record.job.updated_at = now_ms().max(entry.record.job.updated_at);
        let job = entry.record.job.clone();
        state.counter += 1;
        self.0.changed.send_replace(state.revision());
        Some(job)
    }

    /// Write the job's newest state to its record. A failure is reported
    /// on the daemon's standard error, kept in the job's entry until a
    /// later write succeeds, and returned.
    async fn save(&self, id: ModelJobId) -> Result<(), String> {
        let store = match &self.0.store {
            Ok(store) => Arc::clone(store),
            Err(reason) => return Err(reason.clone()),
        };
        let service = self.clone();
        let result = blocking(move || {
            let _saving = lock(&service.0.saving);
            let Some(record) = service.state().entry(id).map(|entry| entry.record.clone()) else {
                return Ok(());
            };
            // The I/O error alone: the record is not a settings file.
            let result = store.save(&record).map_err(|error| match error {
                SettingsError::Io(error) => error.to_string(),
                error => error.to_string(),
            });
            // Under the write lock, so the outcome of the last write stays.
            if let Some(entry) = service.state().entry_mut(id) {
                if result.is_ok() {
                    entry.saved_pause = record.job.phase == ModelJobPhase::Paused;
                }
                entry.unsaved = result.as_ref().err().cloned();
            }
            result
        })
        .await
        .unwrap_or_else(|| Err("the write stopped unexpectedly".into()));
        if let Err(reason) = &result {
            eprintln!("quip: could not save model job {id}: {reason}");
        }
        result
    }

    /// An install inserts its job before saving it and withdraws it on
    /// failure. Wait for that decision before returning a job to a client
    /// that lost the reply and may now want to stop it.
    async fn install_origin(&self, request: &ModelInstallRequest) -> Option<ModelJob> {
        let _changes = self.0.changes.lock().await;
        let state = self.state();
        let mut matches = state
            .jobs
            .iter()
            .filter(|entry| entry.record.command_ids.contains(&request.command_id));
        let entry = matches.next()?;
        // Joining appends an ID. Once full, the list may have evicted
        // the creator, so even the oldest remaining ID proves nothing.
        let ids = &entry.record.command_ids;
        if matches.next().is_some()
            || entry.record.job.model != request.model
            || ids.len() >= MAX_COMMAND_IDS
            || ids.first() != Some(&request.command_id)
        {
            return None;
        }
        Some(state.snapshot(entry))
    }

    async fn install(
        &self,
        request: ModelInstallRequest,
        retry: Option<(ModelJobId, PathBuf)>,
    ) -> Result<ModelJob, ProtocolError> {
        let _changes = self.0.changes.lock().await;
        if self.0.stopping.is_cancelled() {
            // Worded as the daemon's own drain refusal, so a client waits
            // for the next daemon and sends the same request to it.
            return Err(ProtocolError::new(
                ErrorCode::Busy,
                format!("{SHUTDOWN_ADMISSION_CLOSED}; the Quip service is stopping"),
            ));
        }
        if let Err(reason) = &self.0.store {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                format!("the Quip service cannot keep model jobs: {reason}"),
            ));
        }
        let plan = self
            .0
            .environment
            .source
            .plan(&request.model)
            .map_err(|error| match error {
                PlanError::UnknownModel => ProtocolError::new(
                    ErrorCode::NotFound,
                    format!(
                        "{} is not a curated model; quip model available lists them",
                        request.model
                    ),
                ),
                PlanError::Unsupported(reason) => {
                    ProtocolError::new(ErrorCode::InvalidRequest, reason)
                }
            })?;
        let retry_destination = {
            let state = self.state();
            if let Some(entry) = state
                .jobs
                .iter()
                .find(|entry| entry.record.command_ids.contains(&request.command_id))
            {
                return Ok(state.snapshot(entry));
            }
            retry
                .as_ref()
                .map(|(job, destination)| {
                    state.retry_destination(&request.model, *job, destination)
                })
                .transpose()?
        };
        if let Some((previous, _)) = retry {
            // The worker publishes its final phase before saving it. A
            // failed write may leave a runnable job on disk. Checkpoint
            // it under the save lock before admitting a retry, so even
            // an older service cannot resume it at a new location.
            self.save(previous).await.map_err(|reason| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    format!("The previous install result could not be saved: {reason}"),
                )
            })?;
        }
        let (id, existing) = {
            let mut state = self.state();
            if let Some(entry) = state.jobs.iter_mut().rev().find(|entry| {
                entry.record.job.model == request.model && !finished(entry.record.job.phase)
            }) {
                let ids = &mut entry.record.command_ids;
                // A missing list in a recovered record is not evidence
                // that the first client to rejoin created this download.
                if ids.is_empty() {
                    return Err(ProtocolError::new(
                        ErrorCode::Internal,
                        format!(
                            "Cannot join model job {} because its original request is missing. \
                             Use `quip model jobs` to check the existing download.",
                            entry.record.job.id
                        ),
                    ));
                }
                ids.push(request.command_id);
                if ids.len() > MAX_COMMAND_IDS {
                    ids.remove(0);
                }
                (entry.record.job.id, true)
            } else {
                let now = state.next_created_at();
                let job = ModelJob {
                    id: ModelJobId::new(),
                    model: request.model.clone(),
                    name: plan.name.clone(),
                    phase: ModelJobPhase::Queued,
                    message: "Starting.".into(),
                    next_step: None,
                    failure: None,
                    progress: ModelJobProgress {
                        total_bytes: plan.manifest.total_bytes(),
                        total_files: plan.manifest.artifacts().len() as u32,
                        ..ModelJobProgress::default()
                    },
                    destination: None,
                    created_at: now,
                    updated_at: now,
                };
                let id = job.id;
                let mut record = JobRecord::new(job, request.command_id);
                record.retry_destination = retry_destination;
                state.jobs.push(Entry::new(record));
                state.counter += 1;
                self.0.changed.send_replace(state.revision());
                (id, false)
            }
        };
        let saved = self.save(id).await;
        if let Err(reason) = saved
            && !existing
        {
            // A job whose record cannot be written would not survive a
            // restart, so it does not start.
            let mut state = self.state();
            state.jobs.retain(|entry| entry.record.job.id != id);
            state.counter += 1;
            self.0.changed.send_replace(state.revision());
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                format!("the model job could not be saved: {reason}"),
            ));
        }
        self.0.wake.notify_one();
        self.prune().await;
        self.job(id).ok_or_else(|| not_found(id))
    }

    /// Cancel or pause job `id`, as `halt` says, and answer with the job
    /// once the worker has stopped it and written its record, or as it is
    /// after [`CANCEL_WAIT`]. A cancel ends a paused job too; a job that
    /// has finished, or is paused already for a pause, is answered as it
    /// is, and so is one resumed after the pause began, since the later
    /// request stands.
    async fn halt(&self, id: ModelJobId, halt: Halt) -> Result<ModelJob, ProtocolError> {
        let deadline = tokio::time::Instant::now() + CANCEL_WAIT;
        // The job's resumes as a pause began.
        let mut began = None;
        let resumed = |state: &State, began: Option<u64>| {
            began.is_some_and(|began| state.entry(id).is_some_and(|entry| entry.resumes != began))
        };
        loop {
            let mut changes = self.0.changed.subscribe();
            let running = {
                let mut state = self.state();
                let entry = state.entry_mut(id).ok_or_else(|| not_found(id))?;
                let phase = entry.record.job.phase;
                if finished(phase) || (halt == Halt::Pause && phase == ModelJobPhase::Paused) {
                    break;
                }
                if halt == Halt::Pause {
                    began.get_or_insert(entry.resumes);
                }
                if resumed(&state, began) {
                    break;
                }
                match &mut state.running {
                    Some(running) if running.id == id => {
                        running.stop.get_or_insert(halt.stop());
                        running.token.cancel();
                        true
                    }
                    _ => {
                        // Settled at once, under the lock, so the worker
                        // cannot start it meanwhile.
                        let entry = state.entry_mut(id).expect("found above");
                        entry.record.job.phase = halt.phase();
                        false
                    }
                }
            };
            if !running {
                self.finish(id, halt.outcome(), Some(halt.phase())).await;
                break;
            }
            // The worker settles it and writes its record before it lets
            // the job go; a run that ends queued, as one whose lock was
            // busy, is settled here on the next pass. A run after a resume
            // is not this pause's to stop.
            let settled = tokio::time::timeout_at(deadline, async {
                loop {
                    let settling = {
                        let state = self.state();
                        state
                            .running
                            .as_ref()
                            .is_some_and(|running| running.id == id)
                            && !resumed(&state, began)
                    };
                    if !settling || changes.changed().await.is_err() {
                        return;
                    }
                }
            })
            .await;
            if settled.is_err() {
                break;
            }
        }
        self.0.wake.notify_one();
        let mut job = self.job(id).ok_or_else(|| not_found(id))?;
        if let Some(reason) = self.write_again(id).await
            && job.phase == halt.phase()
        {
            // Said in this answer only: the job itself is stopped.
            let command = halt.command();
            let saved_pause = self
                .state()
                .entry(id)
                .is_some_and(|entry| entry.saved_pause);
            let (then, does) = match halt {
                Halt::Cancel if saved_pause => ("stays paused", "ends"),
                Halt::Cancel => ("starts again", "stops"),
                Halt::Pause => ("continues", "pauses"),
            };
            let note = format!(
                "The {command} could not be written to the job's record ({reason}), so the job \
                 {then} if the Quip service restarts; quip model {command} {id} {does} it then."
            );
            job.next_step = Some(match job.next_step.take() {
                Some(step) => format!("{note} {step}"),
                None => note,
            });
        }
        Ok(job)
    }

    /// Put the paused job `id` back in the queue. It keeps its place by age,
    /// so it runs before newer jobs once the running one stops. A job in
    /// another phase is answered as it is.
    async fn resume(&self, id: ModelJobId) -> Result<ModelJob, ProtocolError> {
        let resumed = {
            let mut state = self.state();
            let phase = state
                .entry(id)
                .ok_or_else(|| not_found(id))?
                .record
                .job
                .phase;
            if phase == ModelJobPhase::Paused {
                let entry = state.entry_mut(id).expect("found above");
                entry.retry_at = None;
                entry.resumes += 1;
                let job = &mut entry.record.job;
                job.phase = ModelJobPhase::Queued;
                job.message = "Resuming.".into();
                job.next_step = None;
                job.updated_at = now_ms().max(job.updated_at);
                state.counter += 1;
                self.0.changed.send_replace(state.revision());
            }
            phase == ModelJobPhase::Paused
        };
        if resumed {
            let _ = self.save(id).await;
            self.0.wake.notify_one();
        }
        self.job(id).ok_or_else(|| not_found(id))
    }

    /// Write job `id` again when its last write failed, and say why it
    /// still fails.
    async fn write_again(&self, id: ModelJobId) -> Option<String> {
        let unsaved = self
            .state()
            .entry(id)
            .is_some_and(|entry| entry.unsaved.is_some());
        if !unsaved {
            return None;
        }
        self.save(id).await.err()
    }

    /// Remove the oldest finished jobs beyond [`KEPT_FINISHED_JOBS`].
    async fn prune(&self) {
        let removed: Vec<ModelJobId> = {
            let mut state = self.state();
            // Only phases this build knows to be final: a phase from a later
            // build, such as one a rollback left behind, is not this
            // build's to remove.
            let finished_jobs: Vec<ModelJobId> = state
                .jobs
                .iter()
                .filter(|entry| entry.record.job.phase.is_finished())
                .map(|entry| entry.record.job.id)
                .collect();
            let excess = finished_jobs.len().saturating_sub(KEPT_FINISHED_JOBS);
            let removed = finished_jobs[..excess].to_vec();
            if !removed.is_empty() {
                state
                    .jobs
                    .retain(|entry| !removed.contains(&entry.record.job.id));
                state.counter += 1;
                self.0.changed.send_replace(state.revision());
            }
            removed
        };
        if let (false, Ok(store)) = (removed.is_empty(), &self.0.store) {
            let store = Arc::clone(store);
            let service = self.clone();
            blocking(move || {
                let _saving = lock(&service.0.saving);
                for id in removed {
                    if let Err(error) = store.remove(id) {
                        eprintln!("quip: could not remove model job {id}: {error}");
                    }
                }
            })
            .await;
        }
    }

    async fn work(self) {
        loop {
            if self.0.stopping.is_cancelled() {
                return;
            }
            let wait = match self.next() {
                Next::Run(id, token) => {
                    self.run(id, token).await;
                    continue;
                }
                Next::At(deadline) => Some(deadline),
                Next::Idle => None,
            };
            tokio::select! {
                () = self.0.stopping.cancelled() => return,
                () = self.0.wake.notified() => {}
                () = async {
                    match wait {
                        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }

    /// The oldest queued job that may start now, claimed as the running
    /// one under the same lock, or when the next one may start.
    fn next(&self) -> Next {
        let mut state = self.state();
        if state.running.is_some() {
            return Next::Idle;
        }
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        let mut ready = None;
        for entry in &state.jobs {
            if entry.record.job.phase != ModelJobPhase::Queued {
                continue;
            }
            match entry.retry_at {
                Some(at) if at > now => {
                    earliest = Some(earliest.map_or(at, |earliest| earliest.min(at)));
                }
                _ => {
                    ready = Some(entry.record.job.id);
                    break;
                }
            }
        }
        if let Some(id) = ready {
            let token = self.0.stopping.child_token();
            state.running = Some(Running {
                id,
                token: token.clone(),
                stop: None,
            });
            return Next::Run(id, token);
        }
        earliest.map_or(Next::Idle, Next::At)
    }

    /// Run job `id`, which [`Self::next`] claimed with `token`.
    async fn run(&self, id: ModelJobId, token: DownloadCancellation) {
        let outcome = self.attempt(id, &token).await;
        self.finish(id, outcome, None).await;
        {
            let mut state = self.state();
            state.running = None;
            // A cancel waiting for this run looks again.
            self.0.changed.send_replace(state.revision());
        }
        self.prune().await;
    }

    /// Why the running job's token was cancelled, as its outcome.
    fn stopped(&self, name: &str, model: &str, place: &str) -> Outcome {
        let stop = self
            .state()
            .running
            .as_ref()
            .and_then(|running| running.stop);
        match stop {
            Some(Stop::User) => Outcome::Cancelled,
            Some(Stop::Pause) => Outcome::Paused,
            Some(Stop::Disk(short)) => disk_failure(name, model, place, short),
            Some(Stop::Daemon) | None => Outcome::Interrupted,
        }
    }

    /// Stop the running job `id` for `stop`, unless it has a reason already.
    fn stop_running(&self, id: ModelJobId, stop: Stop) {
        if let Some(running) = &mut self.state().running
            && running.id == id
        {
            running.stop.get_or_insert(stop);
            running.token.cancel();
        }
    }

    fn record_progress(&self, id: ModelJobId, sample: DownloadProgress, verifying: bool) {
        self.update(id, |entry| {
            let progress = &mut entry.record.job.progress;
            progress.total_bytes = sample.total_bytes;
            progress.total_files = sample.total_files as u32;
            if verifying {
                progress.present_bytes = sample.total_bytes;
                progress.verified_bytes = sample.available_bytes;
            } else {
                progress.present_bytes = sample.available_bytes;
                progress.verified_bytes = sample.verified_bytes;
                progress.verified_files = sample.verified_files as u32;
            }
            progress.bytes_per_second = if sample.bytes_per_second.is_finite() {
                sample.bytes_per_second.max(0.0) as u64
            } else {
                0
            };
            progress.eta_seconds = sample.eta.map(|eta| eta.as_secs());
        });
    }

    /// One run of a job: lock, place, check, download and verify.
    async fn attempt(&self, id: ModelJobId, token: &DownloadCancellation) -> Outcome {
        let Some((model, name, expected)) = self.state().entry(id).map(|entry| {
            (
                entry.record.job.model.clone(),
                entry.record.job.name.clone(),
                entry.record.retry_destination.clone(),
            )
        }) else {
            return Outcome::Cancelled;
        };
        // A cancel, or the daemon stopping, as the job was claimed.
        if token.is_cancelled() {
            return self.stopped(&name, &model, "");
        }
        let environment = &self.0.environment;
        let plan = match environment.source.plan(&model) {
            Ok(plan) => Arc::new(plan),
            Err(PlanError::UnknownModel) => {
                return failed(
                    ModelFailureKind::Unsupported,
                    false,
                    format!("{model} is not a curated model in this build of Quip."),
                    None,
                );
            }
            Err(PlanError::Unsupported(reason)) => {
                return failed(ModelFailureKind::Unsupported, false, reason, None);
            }
        };
        let name = plan.name.clone();
        self.update(id, |entry| {
            let job = &mut entry.record.job;
            job.phase = ModelJobPhase::Checking;
            job.message = format!("Checking {name}'s files and the free disk space.");
            job.next_step = None;
            job.failure = None;
        });
        let _ = self.save(id).await;

        // The lock `quip model download` takes, held to the end of the run,
        // and the location saved now.
        let config = self.0.config.clone();
        let placed = {
            let (plan, config) = (Arc::clone(&plan), config.clone());
            blocking(move || take_directory(&config, &plan, expected.as_deref())).await
        };
        let (_lock, destination) = match placed {
            Some(Ok(placed)) => placed,
            Some(Err(Placement::Busy)) => return Outcome::Busy,
            Some(Err(Placement::Changed)) => {
                return failed(
                    ModelFailureKind::Storage,
                    false,
                    "The download location changed or is unavailable.".into(),
                    Some(format!(
                        "Review the location and free space with /model install {model}."
                    )),
                );
            }
            Some(Err(Placement::Unusable(reason))) => {
                return failed(
                    ModelFailureKind::Storage,
                    true,
                    format!("The directory for {name} cannot be used: {reason}."),
                    Some("quip doctor shows what to fix; then install the model again.".into()),
                );
            }
            None => return stopped_unexpectedly(),
        };
        let place = destination.display().to_string();
        self.update(id, |entry| {
            entry.record.job.destination = Some(destination.clone());
        });

        let source = Arc::clone(&environment.source);
        let verified = {
            let (config, model, destination) = (config.clone(), model.clone(), destination.clone());
            blocking(move || source.verified(&config, &model, &destination)).await
        };
        let Some(verified) = verified else {
            return stopped_unexpectedly();
        };
        if let Some(installed) = verified {
            self.update(id, |entry| {
                let job = &mut entry.record.job;
                job.name = installed.name;
                job.progress.total_bytes = installed.manifest.total_bytes();
                job.progress.total_files = installed.manifest.artifacts().len() as u32;
            });
            return Outcome::Installed(installed.location);
        }
        if let Err(error) = storage::check_default_download(&config, plan.entry, &destination) {
            return failed(ModelFailureKind::Storage, false, error.to_string(), None);
        }

        // Disk preflight: what the download still writes, plus the margin.
        let preflight = {
            let (plan, destination, token) =
                (Arc::clone(&plan), destination.clone(), token.clone());
            let disk = Arc::clone(&environment.disk);
            blocking(move || {
                let needed = plan.manifest.additional_disk_bytes(&destination, &token)?;
                let present = plan.manifest.present_bytes(&destination).unwrap_or(0);
                Ok::<_, DownloadError>((needed, present, disk.space(&destination)))
            })
            .await
        };
        let (needed, present, space) = match preflight {
            Some(Ok(checked)) => checked,
            Some(Err(DownloadError::Busy)) => return Outcome::Busy,
            Some(Err(DownloadError::Cancelled)) => return self.stopped(&name, &model, &place),
            Some(Err(error)) => {
                return self.download_failure(&name, &model, &place, &error).await;
            }
            None => return stopped_unexpectedly(),
        };
        let space = match space {
            Ok(space) => space,
            Err(error) => {
                return failed(
                    ModelFailureKind::Storage,
                    true,
                    format!("The free disk space in {place} cannot be read: {error}."),
                    None,
                );
            }
        };
        if let Some(short) = shortfall(needed, space) {
            return disk_failure(&name, &model, &place, short);
        }

        self.update(id, |entry| {
            let job = &mut entry.record.job;
            job.phase = ModelJobPhase::Downloading;
            job.message = format!("Downloading {name} from Hugging Face.");
            job.progress.present_bytes = present;
        });
        let _ = self.save(id).await;
        let downloader = match Downloader::new(environment.download.clone()) {
            Ok(downloader) => downloader,
            Err(error) => return self.download_failure(&name, &model, &place, &error).await,
        };
        let mut checked_at = present;
        let on_progress = {
            let (service, disk, destination) = (
                self.clone(),
                Arc::clone(&environment.disk),
                destination.clone(),
            );
            let recheck = environment.recheck_bytes;
            // One recheck at a time: a stalled volume does not pile them up.
            let checking = Arc::new(std::sync::atomic::AtomicBool::new(false));
            move |sample: DownloadProgress| {
                service.record_progress(id, sample, false);
                if sample.available_bytes >= checked_at.saturating_add(recheck)
                    && !checking.swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    checked_at = sample.available_bytes;
                    let remaining = sample.total_bytes.saturating_sub(sample.available_bytes);
                    // `statvfs` can stall on a network volume, so it runs
                    // on a blocking thread, not the runtime's.
                    let (service, disk, destination, checking) = (
                        service.clone(),
                        Arc::clone(&disk),
                        destination.clone(),
                        Arc::clone(&checking),
                    );
                    tokio::task::spawn_blocking(move || {
                        if let Ok(space) = disk.space(&destination)
                            && let Some(short) = shortfall(remaining, space)
                        {
                            service.stop_running(id, Stop::Disk(short));
                        }
                        checking.store(false, std::sync::atomic::Ordering::Release);
                    });
                }
            }
        };
        let download = downloader.download(&plan.manifest, &destination, token, on_progress);
        tokio::pin!(download);
        let mut saving =
            tokio::time::interval_at(tokio::time::Instant::now() + SAVE_INTERVAL, SAVE_INTERVAL);
        let downloaded = loop {
            tokio::select! {
                result = &mut download => break result,
                _ = saving.tick() => { let _ = self.save(id).await; }
            }
        };
        if let Err(error) = downloaded {
            if token.is_cancelled() {
                return self.stopped(&name, &model, &place);
            }
            return self.download_failure(&name, &model, &place, &error).await;
        }

        self.update(id, |entry| {
            let job = &mut entry.record.job;
            job.phase = ModelJobPhase::Verifying;
            job.message = format!("Verifying {name}'s files against their pinned SHA-256.");
            job.progress.verified_bytes = 0;
            job.progress.bytes_per_second = 0;
            job.progress.eta_seconds = None;
        });
        let _ = self.save(id).await;
        let verified = {
            let source = Arc::clone(&environment.source);
            let (service, token) = (self.clone(), token.clone());
            let (model, destination) = (model.clone(), destination.clone());
            blocking(move || {
                source.verify(&config, &model, &destination, &token, &mut |sample| {
                    service.record_progress(id, sample, true);
                })
            })
            .await
        };
        match verified {
            Some(Ok(location)) => Outcome::Installed(location),
            _ if token.is_cancelled() => self.stopped(&name, &model, &place),
            Some(Err(reason)) => failed(
                ModelFailureKind::Verification,
                false,
                format!("{name}'s files in {place} did not verify: {reason}."),
                Some(format!(
                    "Run quip model install {model} again to download the files that differ."
                )),
            ),
            None => stopped_unexpectedly(),
        }
    }

    /// The outcome of a download that failed for `error`.
    async fn download_failure(
        &self,
        name: &str,
        model: &str,
        place: &str,
        error: &DownloadError,
    ) -> Outcome {
        if let Some(reason) = error.fallback_reason() {
            let transient = matches!(
                reason,
                FallbackReason::Unreachable { .. } | FallbackReason::ServerError { .. }
            );
            return Outcome::NeedsTerminal {
                reason: format!("Hugging Face {reason}."),
                transient,
            };
        }
        if matches!(error, DownloadError::Busy) {
            return Outcome::Busy;
        }
        if storage_full(error) {
            // `statvfs` can stall on a network volume: off the runtime.
            let (disk, directory) = (Arc::clone(&self.0.environment.disk), PathBuf::from(place));
            let free = blocking(move || disk.space(&directory))
                .await
                .and_then(Result::ok)
                .map_or(0, |space| space.free);
            let short = Shortfall { needed: 0, free };
            return Outcome::Failed {
                failure: ModelJobFailure {
                    kind: ModelFailureKind::DiskSpace,
                    resumable: true,
                    needed_bytes: None,
                    free_bytes: Some(short.free),
                },
                message: format!(
                    "The disk holding {place} filled up while {name} downloaded ({} free).",
                    human_bytes(short.free)
                ),
                next_step: Some(format!(
                    "Free space there and run quip model install {model} again; the files \
                     already downloaded are kept."
                )),
            };
        }
        if error.is_integrity_failure() {
            return failed(
                ModelFailureKind::Integrity,
                true,
                format!(
                    "A file of {name} from Hugging Face did not match its pinned size or SHA-256, \
                     so it was discarded: {error}."
                ),
                Some(format!(
                    "Run quip model install {model} again later; the files that verified are \
                     kept."
                )),
            );
        }
        failed(
            ModelFailureKind::Download,
            true,
            format!("Downloading {name} failed: {error}."),
            Some(format!(
                "Run quip model install {model} again; the files already downloaded are kept."
            )),
        )
    }

    /// Settle job `id` with `outcome`, and write it. `halted` is the phase
    /// a cancel or pause gave a job that was not running, which a request
    /// may change before the job is settled; the worker's own run passes
    /// `None`.
    async fn finish(&self, id: ModelJobId, outcome: Outcome, halted: Option<ModelJobPhase>) {
        let Some(job) = self.job(id) else {
            return;
        };
        let (model, name) = (job.model.clone(), job.name.clone());
        let lock_retry = self.0.environment.lock_retry;
        match outcome {
            Outcome::Installed(location) => {
                self.update(id, |entry| {
                    let job = &mut entry.record.job;
                    job.phase = ModelJobPhase::Installed;
                    job.message = format!("{name} is installed in {}.", location.display());
                    job.next_step = Some(installed_next_step(&model));
                    job.failure = None;
                    job.destination = Some(location);
                    let progress = &mut job.progress;
                    progress.present_bytes = progress.total_bytes;
                    progress.verified_bytes = progress.total_bytes;
                    progress.verified_files = progress.total_files;
                    progress.bytes_per_second = 0;
                    progress.eta_seconds = Some(0);
                });
                self.0.installed.send_modify(|count| *count += 1);
            }
            Outcome::Busy => {
                let seconds = lock_retry.as_secs().max(1);
                self.update(id, |entry| {
                    entry.retry_at = Some(Instant::now() + lock_retry);
                    let job = &mut entry.record.job;
                    job.phase = ModelJobPhase::Queued;
                    job.message = format!(
                        "Another Quip process is downloading {name}; the service tries again \
                         every {seconds} s."
                    );
                    job.progress.bytes_per_second = 0;
                    job.progress.eta_seconds = None;
                });
            }
            Outcome::Failed {
                failure,
                message,
                next_step,
            } => {
                self.update(id, |entry| {
                    let job = &mut entry.record.job;
                    job.phase = ModelJobPhase::Failed;
                    job.message = message;
                    job.next_step = next_step;
                    job.failure = Some(failure);
                    job.progress.bytes_per_second = 0;
                    job.progress.eta_seconds = None;
                });
            }
            Outcome::NeedsTerminal { reason, transient } => {
                self.update(id, |entry| {
                    let job = &mut entry.record.job;
                    job.phase = ModelJobPhase::NeedsTerminal;
                    job.message = format!(
                        "{reason} The Quip service downloads models from Hugging Face only."
                    );
                    // A dropped connection or a server error may well pass,
                    // so the service is worth asking again.
                    let later = if transient {
                        format!("Run quip model install {model} again later, or download")
                    } else {
                        "Download".to_owned()
                    };
                    job.next_step = Some(format!(
                        "{later} in this terminal with quip model download {model}, which can \
                         continue from the Pirate Face mirror after a privacy notice; the files \
                         already downloaded are kept."
                    ));
                    job.failure = Some(ModelJobFailure {
                        kind: ModelFailureKind::Source,
                        resumable: true,
                        needed_bytes: None,
                        free_bytes: None,
                    });
                    job.progress.bytes_per_second = 0;
                    job.progress.eta_seconds = None;
                });
            }
            outcome @ (Outcome::Cancelled | Outcome::Paused) => {
                let paused = matches!(outcome, Outcome::Paused);
                let source = Arc::clone(&self.0.environment.source);
                let destination = job.destination.clone();
                let present = blocking(move || {
                    let destination = destination?;
                    let plan = source.plan(&model).ok()?;
                    plan.manifest.present_bytes(&destination).ok()
                })
                .await
                .flatten();
                let settle = |entry: &mut Entry| {
                    entry.retry_at = None;
                    let job = &mut entry.record.job;
                    job.phase = if paused {
                        ModelJobPhase::Paused
                    } else {
                        ModelJobPhase::Cancelled
                    };
                    if let Some(present) = present {
                        job.progress.present_bytes = present;
                    }
                    let kept = job.progress.present_bytes;
                    let said = if paused { "Paused" } else { "Cancelled" };
                    job.message = match (&job.destination, kept) {
                        (Some(place), 1..) => format!(
                            "{said}. {} of {name} is kept in {}.",
                            human_bytes(kept),
                            place.display()
                        ),
                        _ => format!("{said}."),
                    };
                    let model = &job.model;
                    job.next_step = if paused {
                        Some(format!(
                            "quip model resume {model} continues it{}; quip model cancel {model} \
                             ends it.",
                            if kept > 0 {
                                " from the files already downloaded"
                            } else {
                                ""
                            }
                        ))
                    } else {
                        (kept > 0).then(|| {
                            format!(
                                "quip model install {model} continues from the files already \
                                 downloaded."
                            )
                        })
                    };
                    job.failure = None;
                    job.progress.bytes_per_second = 0;
                    job.progress.eta_seconds = None;
                };
                // A request that moved a halted job on while its files were
                // counted stands, as a resume of a queued job a pause has
                // just halted; it wrote the job itself.
                let current =
                    |entry: &Entry| halted.is_none_or(|phase| entry.record.job.phase == phase);
                if self.update_if(id, current, settle).is_none() {
                    return;
                }
            }
            Outcome::Interrupted => {
                self.update(id, |entry| {
                    let job = &mut entry.record.job;
                    job.phase = ModelJobPhase::Queued;
                    job.message = "The Quip service stopped during this job; it continues when \
                                   the service starts again."
                        .into();
                    job.progress.bytes_per_second = 0;
                    job.progress.eta_seconds = None;
                });
            }
        }
        let _ = self.save(id).await;
    }
}

/// Why a job cannot take its model's directory.
enum Placement {
    /// Another process holds the model's lock.
    Busy,
    Changed,
    Unusable(String),
}

/// Take the model's lock and choose its directory as `quip model download`
/// does without `--destination`: the location saved in the settings now, or
/// the default. Nothing is written to the settings. Blocking.
fn take_directory(
    config: &std::path::Path,
    plan: &ModelPlan,
    expected: Option<&std::path::Path>,
) -> Result<(Box<dyn Any + Send>, PathBuf), Placement> {
    let store =
        SettingsStore::open(config).map_err(|error| Placement::Unusable(error.to_string()))?;
    let lock: Box<dyn Any + Send> = match store.lock_model_download(plan.entry.id) {
        Ok(lock) => Box::new(lock),
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
            return Err(Placement::Busy);
        }
        Err(error) => return Err(Placement::Unusable(error.to_string())),
    };
    let (destination, _) = storage::resolve_destination(&store, config, plan.entry, None, expected)
        .map_err(|error| match error {
            storage::StorageError::Changed => Placement::Changed,
            error => Placement::Unusable(error.to_string()),
        })?;
    Ok((lock, destination))
}

/// Whether a job in `phase` will not run again. A phase from a later daemon
/// counts as finished, so this one leaves it alone: it neither runs nor
/// cancels it, and a new install of its model starts another job. Pruning
/// removes only the phases this build knows are final. A paused job has
/// not finished.
fn finished(phase: ModelJobPhase) -> bool {
    phase.is_finished() || phase == ModelJobPhase::Unknown
}

/// Whether a download failed because the disk is full.
fn storage_full(error: &DownloadError) -> bool {
    match error {
        DownloadError::Io(error) => {
            error.kind() == io::ErrorKind::StorageFull
                || error.raw_os_error() == Some(rustix::io::Errno::NOSPC.raw_os_error())
        }
        DownloadError::Artifact { source, .. } => storage_full(source),
        _ => false,
    }
}

fn not_found(id: ModelJobId) -> ProtocolError {
    ProtocolError::new(ErrorCode::NotFound, format!("no model job {id}"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
