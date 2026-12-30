//! Detached shell jobs. A `bash` call that has run for a while hands its
//! running command to the [`JobMonitor`] when the user steers the turn or
//! mail needs a reply. A provisional result lets the turn read the input.
//! The monitor reports the command's end to the chat as status mail,
//! which wakes it like any other.
//!
//! A detached command's output goes to a spool file through a spooler
//! process, so a daemon restart, which every update makes, neither closes
//! the command's output nor loses it: the next daemon re-attaches the job
//! and reads its output from the spool. A watch needs its original filter
//! to deliver new lines. Recovery stops it and reports the interruption.
//!
//! Generation preemption and the skipping of prepared calls (the old M9) are
//! deliberately not implemented. Quip never cancels a model stream or a
//! started call to deliver mail: a stream is bounded by its output limit and
//! other tools by their timeouts, and mail reaches the turn at its next
//! boundary. `bash` is the one call long enough for that wait to matter, and
//! it detaches instead of being stopped. Revisit only if live use shows that
//! stream latency matters.

mod events;
mod preview;

use super::*;
use quip_agent::redact::SecretRedactor;
use quip_store::{JobAdmission, JobEnding, JobLimits, NewJob, Store};
use quip_tools::{
    ActiveJob, ArtifactSink, BackgroundJob, JOB_TAIL_BYTES, JobEnd, JobFuture, JobHost, Spool,
    SpooledJob, SpooledOutput,
    process::{self, Liveness},
};
use std::{
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle};

/// When a long `bash` call detaches and how many jobs may run. These are
/// constants, not settings; tests override them here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobConfig {
    /// Let short commands finish inline before detaching for agent mail.
    pub detach_after: Duration,
    /// How often to retry a failed journal read or check a recovered job.
    pub poll: Duration,
    pub limits: JobLimits,
}

impl Default for JobConfig {
    fn default() -> Self {
        Self {
            detach_after: Duration::from_secs(1),
            poll: Duration::from_millis(500),
            limits: JobLimits::default(),
        }
    }
}

/// How long a kill waits for its job's end before answering.
const KILL_WAIT: Duration = Duration::from_secs(10);
/// The first and the longest wait before recording a job's end again after
/// the journal refused it.
const RECORD_RETRY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(5));

/// Where a job runs, for the shared-workspace rule: a running job keeps its
/// directory as busy as the run that started it did.
#[derive(Clone, Debug)]
pub(super) struct JobPlace {
    pub(super) directory: PathBuf,
    /// The job's chat is a shared child that writes.
    pub(super) shared_writer: Option<Arc<SharedWriter>>,
}

struct LiveJob {
    preview: Option<Arc<preview::Preview>>,
    place: JobPlace,
    started_at: TimestampMs,
    monitor: bool,
    no_timeout: bool,
}

struct Tracked {
    session: SessionId,
    /// `None` for a job whose end is being reported, which holds nothing.
    live: Option<LiveJob>,
    kill: Cancellation,
    by_user: Arc<AtomicBool>,
    stop_failed: bool,
    release: Cancellation,
    task: Option<JoinHandle<()>>,
}

/// A detached command, watched until it ends.
enum Detached {
    /// Its output goes to a spool file.
    Spooled(Box<SpooledJob>),
    /// Its spool could not be started, so this daemon reads its pipe, which
    /// closes when the daemon stops.
    Piped(Box<BackgroundJob>),
}

impl Detached {
    async fn finish(self, kill: Cancellation, release: Cancellation) -> Option<JobEnd> {
        match self {
            Self::Spooled(job) => job.finish(kill, release).await,
            Self::Piped(job) => job.finish(kill, release).await,
        }
    }
}

/// Owns the daemon's running jobs: the commands detached calls handed over,
/// and those a restart re-attached by their recorded process identity.
pub(crate) struct JobMonitor {
    journal: JournalHandle,
    config: JobConfig,
    /// The directory of the jobs' output spools.
    spools: PathBuf,
    /// Where the output of a re-attached job is stored, and the most kept.
    artifacts: Arc<dyn ArtifactSink>,
    output_limit: u64,
    /// Wakes the agent scheduler, which starts the turn an exit notice wakes.
    signal: Arc<Notify>,
    jobs: StdMutex<HashMap<JobId, Tracked>>,
    stopping: AtomicBool,
    /// A job ended since the scheduler last asked, so work that waited for
    /// its directory may start.
    freed: AtomicBool,
    /// A sibling chat can release a family slot without committing in
    /// the waiting chat's journal stream.
    slot_freed: tokio::sync::watch::Sender<()>,
}

impl JobMonitor {
    pub(super) fn new(
        journal: JournalHandle,
        config: JobConfig,
        signal: Arc<Notify>,
        spools: PathBuf,
        artifacts: Arc<dyn ArtifactSink>,
    ) -> Arc<Self> {
        Arc::new(Self {
            journal,
            config,
            spools,
            artifacts,
            output_limit: ToolLimits::default().max_artifact_bytes,
            signal,
            jobs: StdMutex::new(HashMap::new()),
            stopping: AtomicBool::new(false),
            freed: AtomicBool::new(false),
            slot_freed: tokio::sync::watch::channel(()).0,
        })
    }

    /// The job host of one run's tool calls, which run in `place`.
    pub(super) fn host(
        self: &Arc<Self>,
        run: &Run,
        secrets: Arc<SecretRedactor>,
        place: JobPlace,
    ) -> Option<Arc<dyn JobHost>> {
        // Keep foreground capture for the entire binding, including the
        // period before the first value arrives and after a clear.
        if secrets.has_active_binding() {
            return None;
        }
        Some(Arc::new(RunJobs {
            monitor: self.clone(),
            session: run.session_id,
            branch: run.branch_id,
            run: run.id,
            secrets,
            place,
        }))
    }

    /// A detached job can outlive its turn. Keep inspections nonblocking
    /// and ignore stale entries if a watcher panicked before cleanup.
    pub(super) fn has_live_watchers(&self) -> bool {
        self.jobs.try_lock().is_ok_and(|jobs| {
            jobs.values()
                .filter_map(|job| job.task.as_ref())
                .any(|task| !task.is_finished())
        })
    }

    /// Apply the same admission rule to detached jobs as to active runs.
    /// A chat's own background jobs never exclude it.
    pub(super) fn occupies(
        &self,
        session: SessionId,
        directory: &std::path::Path,
        mut conflicts: impl FnMut(Option<&Arc<SharedWriter>>) -> bool,
    ) -> bool {
        let jobs = self.jobs.lock().expect("job table");
        jobs.values().any(|job| {
            job.session != session
                && job.live.as_ref().is_some_and(|live| {
                    let place = &live.place;
                    (place.directory.starts_with(directory)
                        || directory.starts_with(&place.directory))
                        && conflicts(place.shared_writer.as_ref())
                })
        })
    }

    /// Whether a job ended since the last call.
    pub(super) fn take_freed(&self) -> bool {
        self.freed.swap(false, Ordering::SeqCst)
    }

    /// Where job `id`'s output is spooled.
    fn spool_path(&self, id: JobId) -> PathBuf {
        self.spools.join(format!("{id}.out"))
    }

    /// Re-attach the jobs a previous daemon left running, by process
    /// identity, and report those that ended meanwhile from their spools.
    /// A job whose process no longer runs and that has no spool is lost:
    /// its outcome is unknown, and its chat hears so.
    pub(super) async fn recover(self: &Arc<Self>) -> Result<()> {
        let jobs = self
            .journal
            .call(|store| {
                store
                    .running_jobs_for_recovery()?
                    .into_iter()
                    .map(|job| {
                        let place = job_place(store, job.session_id)?;
                        let watch = store.is_monitor_job(&job)?;
                        Ok((job, place, watch))
                    })
                    .collect::<quip_store::Result<Vec<_>>>()
            })
            .await
            .map_err(runtime_error)?;
        self.remove_stale_spools(&jobs);
        for (job, place, watch) in jobs {
            // Only definite absence identifies a job without a spool.
            let spooled = match self.spool_path(job.id).try_exists() {
                Ok(present) => present,
                Err(error) => !missing_spool(&error),
            };
            let reason = match process::job_liveness(&job.process) {
                // A transient inspection error is not evidence that a command
                // has left its workspace. Keep watching until we know.
                Liveness::Running | Liveness::Unknown(_) => {
                    self.reattach(job, place, spooled, watch);
                    continue;
                }
                // Its output tells how it went, without its exit code.
                Liveness::Exited | Liveness::Reused if spooled => {
                    self.reattach(job, place, spooled, watch);
                    continue;
                }
                Liveness::Exited | Liveness::Reused => {
                    "its process ended while Quip was stopped".to_owned()
                }
                Liveness::Rebooted => "the computer restarted".to_owned(),
            };
            // Tracked until its end is recorded, as a running job is.
            self.track(
                job.id,
                job.session_id,
                None,
                move |_, release, _, monitor| async move {
                    monitor
                        .report(job.id, JobEnding::Lost { reason }, spooled, &release)
                        .await;
                },
            );
        }
        Ok(())
    }

    /// Remove the spools of jobs that are no longer running, which a daemon
    /// that stopped right after recording their ends left behind.
    fn remove_stale_spools(&self, running: &[(JobRecord, JobPlace, bool)]) {
        let Ok(entries) = std::fs::read_dir(&self.spools) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".out"))
                .and_then(|id| id.parse::<JobId>().ok())
            else {
                continue;
            };
            if !running.iter().any(|(job, _, _)| job.id == id) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Kill a running job. Returns false when the monitor does not run it.
    pub(super) fn kill(&self, id: JobId, by_user: bool) -> bool {
        let jobs = self.jobs.lock().expect("job table");
        let Some(tracked) = jobs.get(&id) else {
            return false;
        };
        tracked.by_user.store(by_user, Ordering::SeqCst);
        tracked.kill.cancel();
        true
    }

    /// Kill the user's job and wait, briefly, for the record of its end.
    pub(super) async fn kill_by_user(&self, id: JobId) -> Result<JobRecord> {
        let killing = self.kill(id, true);
        let deadline = tokio::time::Instant::now() + KILL_WAIT;
        loop {
            let job = self
                .journal
                .call(move |store| store.get_job(id))
                .await
                .map_err(runtime_error)?
                .ok_or_else(|| RuntimeError::State(format!("no background job {id}")))?;
            if job.state != JobState::Running {
                return Ok(job);
            }
            let failed = self
                .jobs
                .lock()
                .expect("job table")
                .get(&id)
                .is_some_and(|job| job.stop_failed);
            if !killing || failed || tokio::time::Instant::now() >= deadline {
                return Err(RuntimeError::State(format!(
                    "background job {id} is still running"
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Kill the jobs of chats that were deleted and of agents that were
    /// cancelled.
    pub(super) async fn kill_orphans(&self) -> Result<()> {
        if self.jobs.lock().expect("job table").is_empty() {
            return Ok(());
        }
        let orphans = self
            .journal
            .call(|store| store.orphaned_jobs())
            .await
            .map_err(runtime_error)?;
        for id in orphans {
            self.kill(id, false);
        }
        Ok(())
    }

    /// Leave every job running for the next daemon to re-attach, and wait
    /// until none is watched.
    pub(super) async fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let tasks = {
            let mut jobs = self.jobs.lock().expect("job table");
            jobs.values_mut()
                .filter_map(|tracked| {
                    tracked.release.cancel();
                    tracked.task.take()
                })
                .collect::<Vec<_>>()
        };
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Leave every job running without waiting, as when the daemon is
    /// dropped without an orderly stop.
    pub(super) fn release_all(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Ok(jobs) = self.jobs.lock() {
            for tracked in jobs.values() {
                tracked.release.cancel();
            }
        }
    }

    // A declined handoff gives the caller its running process back unboxed.
    #[allow(clippy::result_large_err)]
    async fn adopt(
        self: &Arc<Self>,
        session: SessionId,
        run: RunId,
        place: JobPlace,
        secrets: Arc<SecretRedactor>,
        mut job: BackgroundJob,
    ) -> std::result::Result<String, BackgroundJob> {
        // A detached job can hand raw output to a persistent spooler
        // before the tail and result filters run. This reader keeps a
        // new attachment out until the journal owns the running job.
        if self.stopping.load(Ordering::SeqCst)
            || secrets.has_active_binding()
            || secrets.has_active()
        {
            return Err(job);
        }
        let id = JobId::new();
        let now = crate::now_ms();
        let timeout_at = job.remaining().map_or(JobRecord::NO_TIMEOUT, |remaining| {
            let ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            now.saturating_add(ms).min(JobRecord::NO_TIMEOUT - 1)
        });
        let process = job.identity().clone();
        let report_each = job.report_each();
        let label = job
            .monitor()
            .map(|label| secrets.redact(label).into_owned());
        if label
            .as_ref()
            .is_some_and(|text| text.trim().is_empty() || text.len() > 120)
        {
            return Err(job);
        }
        let command = if let Some(label) = &label {
            let interval = job.every_seconds().map_or_else(
                || "stream".to_owned(),
                |seconds| format!("every {seconds}s"),
            );
            let duration = job.timeout().unwrap_or_default().as_secs();
            format!("Monitor · {interval} for {duration}s · {label}")
        } else {
            secrets.redact(job.command()).into_owned()
        };
        let started_at = now.saturating_sub(job.elapsed().as_millis() as u64);
        let limits = self.config.limits;
        // Subscribe before the transaction so a vacancy between a full
        // result and resuming the output pump cannot be missed.
        let freed = self.slot_freed.subscribe();
        let recorded = self
            .journal
            .call(move |store| {
                // The call's own tool row is the started one bound to this
                // process.
                let Some(tool_id) = started_call(store, run, &process)? else {
                    return Ok(JobAdmission::Refused);
                };
                let new = NewJob {
                    id,
                    session_id: session,
                    run_id: run,
                    tool_id,
                    command,
                    process,
                    started_at,
                    timeout_at,
                };
                store.try_record_job(&new, limits, now).or_else(|error| {
                    // A commit can lose its acknowledgement. Keep ownership
                    // only if this exact handoff is already durable. Never
                    // replay the insert or treat a refused job as detached.
                    if let Some(saved) = store.get_job(id)?
                        && saved.state == JobState::Running
                        && saved.session_id == session
                        && saved.run_id == run
                        && saved.tool_id == tool_id
                        && saved.process == new.process
                        && saved.command == new.command
                        && saved.started_at == started_at
                        && saved.timeout_at == timeout_at
                    {
                        Ok(JobAdmission::Recorded)
                    } else {
                        Err(error)
                    }
                })
            })
            .await;
        match recorded {
            Ok(JobAdmission::Recorded) => {}
            Ok(JobAdmission::Full) => return Err(job.wait_for_slot(freed)),
            Ok(JobAdmission::Refused) | Err(_) => return Err(job),
        }
        if label.is_none() {
            job.keep_on_restart();
        }
        // Spool its output, so that it outlives this daemon; failing that,
        // read its pipe here, as a call does.
        let path = self.spool_path(id);
        let mut job = match create_private_dir(&self.spools) {
            Ok(()) => match job.spool(&path) {
                Ok(job) => Detached::Spooled(Box::new(job)),
                Err((job, _)) => Detached::Piped(Box::new(job)),
            },
            Err(_) => Detached::Piped(Box::new(job)),
        };
        let spooled = matches!(job, Detached::Spooled(_));
        let live = LiveJob {
            preview: label
                .is_none()
                .then(|| preview::Preview::new(&mut job, secrets.clone())),
            place,
            started_at,
            monitor: label.is_some(),
            no_timeout: timeout_at == JobRecord::NO_TIMEOUT,
        };
        let events = match (&job, label) {
            (_, None) => None,
            (Detached::Spooled(job), Some(label)) => Some(events::Events::new(
                job.monitor_reader(),
                label,
                secrets.clone(),
                report_each,
            )),
            (Detached::Piped(_), Some(_)) => {
                // The shell still holds the grant. Return the unstarted
                // command for cleanup and settle the recorded job separately.
                let Detached::Piped(command) = job else {
                    unreachable!()
                };
                self.track(
                    id,
                    session,
                    Some(live),
                    move |_, release, _, jobs| async move {
                        let ending = JobEnding::Exited {
                            exit_code: None,
                            timed_out: false,
                            killed: true,
                            by_user: false,
                            tail: String::new(),
                            output: None,
                            notes: vec!["Monitor output was unavailable. No command ran.".into()],
                        };
                        jobs.report(id, ending, false, &release).await;
                    },
                );
                return Err(*command);
            }
        };
        self.track(
            id,
            session,
            Some(live),
            move |kill, release, by_user, monitor| async move {
                let handle = tokio::runtime::Handle::current();
                // A job's whole life runs on a blocking thread: its cleanup
                // blocks while it inspects and signals the process group.
                let released = release.clone();
                let stop = kill.clone();
                let mut task = tokio::task::spawn_blocking(move || {
                    let mut end = handle.block_on(job.finish(stop, released))?;
                    // Use the launch snapshot and refresh provider credentials
                    // before either the structured event or its body is saved.
                    let incomplete = !end.notes.is_empty();
                    filter_tail(
                        &secrets,
                        &mut end.tail,
                        end.output.is_some() || incomplete,
                        incomplete || end.killed || end.timed_out,
                    );
                    for note in &mut end.notes {
                        secrets.redact_string(note);
                    }
                    Some(end)
                });
                let end = match events {
                    Some(events) => {
                        events
                            .follow(&monitor, id, &kill, &release, &mut task)
                            .await
                    }
                    None => task.await,
                };
                let ending = match end {
                    Ok(Some(end)) => JobEnding::Exited {
                        exit_code: end.exit_code,
                        timed_out: end.timed_out,
                        killed: end.killed,
                        by_user: by_user.load(Ordering::SeqCst),
                        tail: end.tail,
                        output: end.output,
                        notes: end.notes,
                    },
                    // Released for the next daemon, which re-attaches it.
                    Ok(None) => return,
                    Err(_) => JobEnding::Lost {
                        reason: "Quip stopped watching it".into(),
                    },
                };
                monitor.report(id, ending, spooled, &release).await;
            },
        );
        Ok(id.to_string())
    }

    /// Watch a job a previous daemon started, which this daemon cannot
    /// wait for: poll its liveness and its spool until it ends and its
    /// output is spooled, its timeout or output limit passes, or it is
    /// killed. Its exit code is not observable; its output is read from the
    /// spool, which a job from before spooling lacks.
    fn reattach(self: &Arc<Self>, job: JobRecord, place: JobPlace, expected: bool, watch: bool) {
        let poll = self.config.poll;
        let (id, session) = (job.id, job.session_id);
        let path = self.spool_path(id);
        let limit = self.output_limit;
        let group = quip_tools::track_tool_job(&job.process);
        self.track(
            id,
            session,
            Some(LiveJob {
                // Never expose a recovered spool without its launch filter.
                preview: None,
                place,
                started_at: job.started_at,
                monitor: watch,
                no_timeout: job.timeout_at == JobRecord::NO_TIMEOUT,
            }),
            move |kill, release, by_user, monitor| async move {
                let _group = group;
                let mut spool = None;
                let ended = || {
                    matches!(
                        process::job_liveness(&job.process),
                        Liveness::Exited | Liveness::Reused | Liveness::Rebooted
                    )
                };
                let mut notes = Vec::new();
                if watch {
                    // The launch-time credentials were held only in memory.
                    // Stop via the usual identity checks. Never re-run a check
                    // or send the unfiltered output back as an observation.
                    notes.push("Monitoring was interrupted by a Quip restart. Start a new monitor to continue.".into());
                    kill.cancel();
                }
                let (timed_out, killed) = loop {
                    let cancelled = tokio::select! {
                        biased;
                        () = release.cancelled() => return,
                        () = kill.cancelled() => true,
                        () = tokio::time::sleep(poll) => false,
                    };
                    let drained = poll_spool(&path, &mut spool);
                    if ended() && drained {
                        break (false, false);
                    }
                    let expired = !cancelled
                        && job.timeout_at != JobRecord::NO_TIMEOUT
                        && crate::now_ms() >= job.timeout_at;
                    if !cancelled
                        && !expired
                        && !spool
                            .as_ref()
                            .is_some_and(|spool| spool.len().is_ok_and(|length| length >= limit))
                    {
                        continue;
                    }
                    // The command may have left the group since the previous
                    // daemon recorded it. A refused signal or an unconfirmed
                    // exit must never release the workspace to another writer.
                    let sent = process::kill_group(&job.process).is_ok_and(|sent| sent);
                    if !sent && !ended() {
                        notes.push("Quip could not signal the recorded process group.".to_owned());
                    }
                    // A guard outliving the first daemon clears inherited
                    // writers when the shell exits, even if its PID is gone
                    // before our signal. The spooler alone owns the output
                    // lock. A successful signal does not mean it has finished
                    // flushing, or that every writer was in that group.
                    // Tell a caller promptly if the stop cannot be confirmed,
                    // but keep watching and holding the workspace. Allow time
                    // for the guard's cleanup and the spooler's last writes.
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    let mut failed = false;
                    loop {
                        let exited = ended();
                        if exited && poll_spool(&path, &mut spool) {
                            break;
                        }
                        if !failed
                            && ((!sent && !exited) || tokio::time::Instant::now() >= deadline)
                        {
                            if let Some(tracked) =
                                monitor.jobs.lock().expect("job table").get_mut(&id)
                            {
                                tracked.stop_failed = true;
                            }
                            failed = true;
                        }
                        tokio::select! {
                            () = release.cancelled() => return,
                            () = tokio::time::sleep(poll) => {}
                        }
                    }
                    if !cancelled && !expired && sent {
                        notes.push("Quip stopped the group at the output limit.".to_owned());
                    }
                    break (sent && expired, sent && cancelled);
                };
                if spool.is_none() {
                    notes.push("The output spool was unavailable.".to_owned());
                }
                let has_spool = expected || spool.is_some();
                drop(spool);
                notes.push("Quip could not verify output capture across the restart.".to_owned());
                let ending = JobEnding::Exited {
                    exit_code: None,
                    timed_out,
                    killed,
                    by_user: killed && by_user.load(Ordering::SeqCst),
                    tail: String::new(),
                    output: None,
                    notes,
                };
                monitor.report(job.id, ending, has_spool, &release).await;
            },
        );
    }

    fn track<F, Fut>(
        self: &Arc<Self>,
        id: JobId,
        session: SessionId,
        live: Option<LiveJob>,
        watch: F,
    ) where
        F: FnOnce(Cancellation, Cancellation, Arc<AtomicBool>, Arc<Self>) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let kill = Cancellation::new();
        let release = Cancellation::new();
        let by_user = Arc::new(AtomicBool::new(false));
        let mut jobs = self.jobs.lock().expect("job table");
        if self.stopping.load(Ordering::SeqCst) {
            release.cancel();
        }
        let watched = watch(kill.clone(), release.clone(), by_user.clone(), self.clone());
        let monitor = self.clone();
        let task = tokio::spawn(async move {
            watched.await;
            monitor.jobs.lock().expect("job table").remove(&id);
        });
        jobs.insert(
            id,
            Tracked {
                session,
                live,
                kill,
                by_user,
                stop_failed: false,
                release,
                task: Some(task),
            },
        );
        // Arm the first reminder even when no other work is scheduled.
        drop(jobs);
        self.signal.notify_one();
    }

    /// Record the job's end and tell its chat, then let the scheduler start
    /// the turn the notice wakes. The journal can refuse the record, as when
    /// its disk is full: the job then stays tracked and running, and the
    /// record is tried again until it is made or `release` is cancelled, when
    /// the next daemon finds the job's process gone and reports it.
    async fn report(&self, id: JobId, ending: JobEnding, has_spool: bool, release: &Cancellation) {
        let recorded = retry(release, RECORD_RETRY, || {
            let mut ending = ending.clone();
            async move {
                // A reboot can leave a valid capture without a process.
                // A live job may also have failed to store a long capture.
                // Retry publication before deleting the only copy.
                let needs_spool = match &ending {
                    JobEnding::Lost { .. } => true,
                    JobEnding::Exited { output, notes, .. } => {
                        output.is_none() && !notes.is_empty()
                    }
                };
                let mut recovered = None;
                // A failed spool setup keeps output in the pipe. Never
                // reopen or remove a path that such a job did not own.
                if has_spool && needs_spool {
                    let path = self.spool_path(id);
                    let artifacts = self.artifacts.clone();
                    let limit = self.output_limit;
                    let Ok(Some(saved)) =
                        tokio::task::spawn_blocking(move || save_spool(&path, &*artifacts, limit))
                            .await
                    else {
                        return false;
                    };
                    match &mut ending {
                        JobEnding::Lost { .. } => recovered = saved.output,
                        JobEnding::Exited {
                            output,
                            notes,
                            exit_code,
                            ..
                        } => {
                            *output = saved.output;
                            if output.is_some() && exit_code.is_none() {
                                notes.push(
                                    "Quip withheld the output preview after restarting.".to_owned(),
                                );
                            }
                            for note in saved.notes {
                                if !notes.contains(&note) {
                                    notes.push(note);
                                }
                            }
                        }
                    }
                }
                self.journal
                    .call(move |store| {
                        let now = crate::now_ms();
                        match (ending, recovered) {
                            (JobEnding::Lost { reason }, Some(output)) => {
                                store.end_lost_job_with_output(id, reason, output, now)
                            }
                            (ending, _) => store.end_job(id, &ending, now),
                        }
                    })
                    .await
                    .is_ok()
            }
        })
        .await;
        if recorded {
            if has_spool {
                let _ = std::fs::remove_file(self.spool_path(id));
            }
            // The job holds its directory no longer; the scheduler starts
            // what waited for it, and the turn the notice wakes.
            if let Some(tracked) = self.jobs.lock().expect("job table").get_mut(&id) {
                tracked.live = None;
            }
            self.freed.store(true, Ordering::SeqCst);
            self.slot_freed.send_replace(());
            self.signal.notify_one();
        }
    }
}

fn missing_spool(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// An exhausted file descriptor table is temporary. Retry the open and
/// lock check while still polling cancellation and the original deadline.
fn poll_spool(path: &std::path::Path, spool: &mut Option<Spool>) -> bool {
    let reader = match spool {
        Some(reader) => reader,
        None => match Spool::open(path) {
            Ok(reader) => spool.insert(reader),
            Err(error) => return missing_spool(&error),
        },
    };
    reader.complete().unwrap_or(false)
}

/// Store even short captures as attachments. A restart lost the original
/// credential set, so never put raw bytes into recovered mail. A missing
/// file is normal for a piped job. Other storage failures need a retry.
fn save_spool(
    path: &std::path::Path,
    artifacts: &dyn ArtifactSink,
    limit: u64,
) -> Option<SpooledOutput> {
    let mut spool = match Spool::open(path) {
        Ok(spool) => spool,
        Err(e) if missing_spool(&e) => return Some(SpooledOutput::default()),
        Err(_) => return None,
    };
    let empty = spool.is_empty().ok()?;
    let saved = spool.output(artifacts, limit, 0);
    (empty || saved.output.is_some()).then_some(saved)
}

/// Create `directory`, readable by its owner only, unless it exists.
fn create_private_dir(directory: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
}

/// Where a job of `session` runs: the directory the session executes in,
/// which is its override when it has one, as for the run that started the
/// job, and whether it is a shared child that writes there.
fn job_place(store: &Store, session: SessionId) -> quip_store::Result<JobPlace> {
    let directory = PathBuf::from(store.get_session(session)?.effective_cwd());
    let shared_writer = match store.get_agent(session) {
        Ok(agent) => SharedWriter::for_child(&agent),
        Err(quip_store::StoreError::NotFound { .. }) => None,
        Err(error) => return Err(error),
    };
    Ok(JobPlace {
        directory,
        shared_writer,
    })
}

/// Run `attempt` until it succeeds, waiting `first` after the first failure
/// and twice as long after each next one, up to `longest`. Returns false,
/// without trying again, once `release` is cancelled.
async fn retry<F, Fut>(
    release: &Cancellation,
    (first, longest): (Duration, Duration),
    mut attempt: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut wait = first;
    loop {
        if attempt().await {
            return true;
        }
        tokio::select! {
            () = release.cancelled() => return false,
            () = tokio::time::sleep(wait) => {}
        }
        wait = (wait * 2).min(longest);
    }
}

/// The started call of `run` bound to `process`, if any.
fn started_call(
    store: &Store,
    run: RunId,
    process: &ProcessIdentity,
) -> quip_store::Result<Option<ToolInvocationId>> {
    let mut after = None;
    loop {
        let page = store.list_run_tools(run, after, 64)?;
        let Some(last) = page.last() else {
            return Ok(None);
        };
        after = Some(last.id);
        if let Some(tool) = page
            .iter()
            .find(|tool| tool.state == ToolState::Started && tool.process.as_ref() == Some(process))
        {
            return Ok(Some(tool.id));
        }
    }
}

fn runtime_error(error: quip_store::StoreError) -> RuntimeError {
    RuntimeError::State(error.to_string())
}

/// A work turn can request a background job directly. An ordinary long
/// command also detaches for steering or mail that needs a reply.
struct RunJobs {
    monitor: Arc<JobMonitor>,
    session: SessionId,
    branch: BranchId,
    run: RunId,
    secrets: Arc<SecretRedactor>,
    place: JobPlace,
}

// Replacing a short value with a long variable name can grow a preview
// beyond the original byte limit. Cut only after filtering.
fn filter_tail(secrets: &SecretRedactor, text: &mut String, cut_start: bool, cut_end: bool) {
    let filtered = secrets.redact_excerpt(text, cut_start, cut_end);
    let mut start = filtered.len().saturating_sub(JOB_TAIL_BYTES);
    while !filtered.is_char_boundary(start) {
        start += 1;
    }
    *text = filtered[start..].to_owned();
}

// An additional value may have become sensitive since the job started.
fn filtered_command(secrets: &SecretRedactor, command: &str) -> String {
    job_command_preview(&secrets.redact(command))
}

impl JobHost for RunJobs {
    fn filter_preview(&self, text: &mut String, cut_start: bool) {
        filter_tail(&self.secrets, text, cut_start, true);
    }

    fn active_job_ids(&self) -> Option<Vec<JobId>> {
        let mut ids = self
            .active_jobs()?
            .into_iter()
            .map(|job| job.id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        Some(ids)
    }

    fn active_jobs(&self) -> Option<Vec<ActiveJob>> {
        let now = crate::now_ms();
        let jobs = self.monitor.jobs.try_lock().ok()?;
        let active = jobs
            .iter()
            .filter(|(_, job)| job.session == self.session)
            .filter_map(|(&id, job)| {
                let live = job.live.as_ref()?;
                Some(ActiveJob {
                    id,
                    elapsed: Some(Duration::from_millis(now.saturating_sub(live.started_at))),
                    monitor: live.monitor,
                    no_timeout: live.no_timeout,
                })
            })
            .collect::<Vec<_>>();
        Some(active)
    }

    fn command_preview(&self, command: &str) -> String {
        filtered_command(&self.secrets, command)
    }

    fn allows_background_request(&self) -> bool {
        true
    }

    fn allows_monitor(&self) -> bool {
        true
    }

    fn detach_after(&self) -> Duration {
        self.monitor.config.detach_after
    }

    fn wanted(&self) -> JobFuture<'_, ()> {
        self.wanted_after(tokio::time::Instant::now())
    }

    fn wanted_after(&self, after: tokio::time::Instant) -> JobFuture<'_, ()> {
        Box::pin(async move {
            let session = self.session;
            let branch = self.branch;
            let run = self.run;
            let journal = &self.monitor.journal;
            // Subscribe first so a commit during the initial read cannot be
            // missed. A wake only prompts another read. The executor takes
            // the actual messages once the tool group has settled.
            let mut commits = journal.watch_commits(session);
            while !self.monitor.stopping.load(Ordering::SeqCst) {
                let check_mail = tokio::time::Instant::now() >= after;
                let pending = journal
                    .call(move |store| {
                        Ok(store.has_unanswered_steering(branch)?
                            || store.has_scheduled_wake(session, run)?
                            || (check_mail && store.reply_needed_mail(session)?))
                    })
                    .await;
                match pending {
                    Ok(true) => {
                        if !self.monitor.stopping.load(Ordering::SeqCst) {
                            return;
                        }
                        break;
                    }
                    Ok(false) => {
                        tokio::select! {
                            _ = tokio::time::sleep_until(after), if !check_mail => {}
                            update = commits.changed() => if update.is_err() { break; }
                        }
                    }
                    Err(_) => tokio::time::sleep(self.monitor.config.poll).await,
                }
            }
            // A closed journal or stopping daemon cannot take ownership.
            std::future::pending().await
        })
    }

    fn adopt(
        &self,
        job: BackgroundJob,
    ) -> JobFuture<'_, std::result::Result<String, BackgroundJob>> {
        Box::pin(self.monitor.adopt(
            self.session,
            self.run,
            self.place.clone(),
            self.secrets.clone(),
            job,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn job_list_redacts_before_shortening_the_command() {
        let value = "fixture-sensitive-value-spanning-the-cutoff";
        let secrets = SecretRedactor::new([("JOB_API_TOKEN", value)], &Default::default());
        let prefix = "é".repeat(MAX_TOOL_TARGET_CHARS - 12);
        let command = format!(" {prefix}\n\u{202e}\u{200b}{value}");
        let preview = filtered_command(&secrets, &command);
        assert!(preview.starts_with(&format!("{prefix} <redacted")));
        assert_eq!(preview.chars().count(), MAX_TOOL_TARGET_CHARS);
        assert!(preview.ends_with('…'));
        assert!(!preview.contains("fixture"));
    }

    #[test]
    fn a_temporary_open_failure_does_not_discard_a_recovered_spool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.out");
        let mut reader = None;
        assert!(poll_spool(&path, &mut reader));
        assert!(reader.is_none());
        // A self-referencing link fails open even for a privileged test.
        std::os::unix::fs::symlink("test.out", &path).unwrap();
        assert!(!poll_spool(&path, &mut reader));
        assert!(reader.is_none());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "saved bytes").unwrap();
        assert!(poll_spool(&path, &mut reader));
        assert_eq!(reader.unwrap().len().unwrap(), 11);
    }

    #[test]
    fn a_failed_attachment_save_keeps_the_spool_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("test.out");
        let blobs = BlobStore::open(dir.path().join("blobs")).unwrap();
        let artifacts = StoredArtifacts(Arc::new(blobs));
        assert!(
            save_spool(&path, &artifacts, 4096)
                .unwrap()
                .output
                .is_none()
        );
        std::fs::write(&path, "saved bytes").unwrap();
        let store = dir.path().join("blobs");
        // Block this blob's destination in the pinned store directory.
        let reference = BlobStore::in_memory()
            .put(&b"saved bytes"[..], "application/octet-stream", 4096)
            .unwrap();
        let blocked = store.join(&reference.sha256);
        std::fs::create_dir(&blocked).unwrap();
        assert!(save_spool(&path, &artifacts, 4096).is_none());
        assert_eq!(std::fs::read(&path).unwrap(), b"saved bytes");
        std::fs::remove_dir(&blocked).unwrap();
        let output = save_spool(&path, &artifacts, 4096).unwrap();
        assert!(output.tail.is_empty());
        let reference = output.output.unwrap();
        assert_eq!(
            std::fs::read(store.join(reference.sha256)).unwrap(),
            b"saved bytes"
        );
    }

    #[tokio::test]
    async fn a_refused_record_is_retried_until_it_is_made_or_released() {
        const WAITS: (Duration, Duration) = (Duration::from_millis(5), Duration::from_millis(20));
        let release = Cancellation::new();
        let attempts = AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let recorded = retry(&release, WAITS, || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            async move { attempt >= 5 }
        })
        .await;
        assert!(recorded);
        assert_eq!(attempts.load(Ordering::SeqCst), 6);
        // 5, 10, 20, 20 and 20 ms between the six attempts.
        assert!(started.elapsed() >= Duration::from_millis(75));

        // A daemon that stops gives up; the next one reports the job.
        let attempts = AtomicUsize::new(0);
        let stopping = release.clone();
        let recorded = retry(&release, WAITS, || {
            if attempts.fetch_add(1, Ordering::SeqCst) == 2 {
                stopping.cancel();
            }
            async { false }
        })
        .await;
        assert!(!recorded);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }
}
