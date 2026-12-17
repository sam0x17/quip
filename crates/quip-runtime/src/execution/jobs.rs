//! Detached shell jobs. A `bash` call that has run for a while hands its
//! running command to the [`JobMonitor`] once mail that needs a reply waits
//! for its chat, and settles with a provisional result, so the turn can read
//! that mail. The monitor reports the command's end to the chat as status
//! mail, which wakes it like any other.
//!
//! A detached command's output goes to a spool file through a spooler
//! process, so a daemon restart, which every update makes, neither closes
//! the command's output nor loses it: the next daemon re-attaches the job
//! and reads its output from the spool.
//!
//! Generation preemption and the skipping of prepared calls (the old M9) are
//! deliberately not implemented. Quip never cancels a model stream or a
//! started call to deliver mail: a stream is bounded by its output limit and
//! other tools by their timeouts, and mail reaches the turn at its next
//! boundary. `bash` is the one call long enough for that wait to matter, and
//! it detaches instead of being stopped. Revisit only if live use shows that
//! stream latency matters.

use super::*;
use quip_store::{JobEnding, JobLimits, NewJob, Store};
use quip_tools::{
    ArtifactSink, BackgroundJob, JOB_TAIL_BYTES, JobEnd, JobFuture, JobHost, Spool, SpooledJob,
    SpooledOutput,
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
    /// How long a `bash` call runs before mail that needs a reply detaches it.
    pub detach_after: Duration,
    /// How often a long call looks for such mail, and a job that a restart
    /// re-attached checks whether it still runs.
    pub poll: Duration,
    pub limits: JobLimits,
}

impl Default for JobConfig {
    fn default() -> Self {
        Self {
            detach_after: Duration::from_secs(10),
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
    pub(super) shared_writer: bool,
}

struct Tracked {
    session: SessionId,
    /// `None` for a job whose end is being reported, which holds nothing.
    place: Option<JobPlace>,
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
        })
    }

    /// The job host of one run's tool calls, which run in `place`.
    pub(super) fn host(
        self: &Arc<Self>,
        session: SessionId,
        run: RunId,
        place: JobPlace,
    ) -> Arc<dyn JobHost> {
        Arc::new(RunJobs {
            monitor: self.clone(),
            session,
            run,
            place,
        })
    }

    /// Whether another chat's running job holds a directory that overlaps
    /// `directory` against work of `session`: any job does against a shared
    /// child that writes, and a shared writer's job does against anything.
    pub(super) fn occupies(
        &self,
        session: SessionId,
        directory: &std::path::Path,
        shared_writer: bool,
    ) -> bool {
        let jobs = self.jobs.lock().expect("job table");
        jobs.values().any(|job| {
            job.session != session
                && job.place.as_ref().is_some_and(|place| {
                    (shared_writer || place.shared_writer)
                        && (place.directory.starts_with(directory)
                            || directory.starts_with(&place.directory))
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
                    .running_jobs(None)?
                    .into_iter()
                    .map(|job| {
                        let place = job_place(store, job.session_id)?;
                        Ok((job, place))
                    })
                    .collect::<quip_store::Result<Vec<_>>>()
            })
            .await
            .map_err(runtime_error)?;
        self.remove_stale_spools(&jobs);
        for (job, place) in jobs {
            let spooled = self.spool_path(job.id).exists();
            let reason = match process::liveness(&job.process) {
                // A transient inspection error is not evidence that a command
                // has left its workspace. Keep watching until we know.
                Liveness::Running | Liveness::Unknown(_) => {
                    self.reattach(job, place);
                    continue;
                }
                // Its output tells how it went, without its exit code.
                Liveness::Exited | Liveness::Reused if spooled => {
                    self.reattach(job, place);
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
                        .report(job.id, JobEnding::Lost { reason }, &release)
                        .await;
                },
            );
        }
        Ok(())
    }

    /// Remove the spools of jobs that are no longer running, which a daemon
    /// that stopped right after recording their ends left behind.
    fn remove_stale_spools(&self, running: &[(JobRecord, JobPlace)]) {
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
            if !running.iter().any(|(job, _)| job.id == id) {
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

    // A job that is not adopted goes back to its call once, unboxed, as the
    // `JobHost` contract has it.
    #[allow(clippy::result_large_err)]
    async fn adopt(
        self: &Arc<Self>,
        session: SessionId,
        run: RunId,
        place: JobPlace,
        mut job: BackgroundJob,
    ) -> std::result::Result<String, BackgroundJob> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(job);
        }
        let id = JobId::new();
        let now = crate::now_ms();
        let timeout_at = job.remaining().map_or(JobRecord::NO_TIMEOUT, |remaining| {
            let ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            now.saturating_add(ms).min(JobRecord::NO_TIMEOUT - 1)
        });
        let process = job.identity().clone();
        let new = NewJob {
            id,
            session_id: session,
            run_id: run,
            tool_id: ToolInvocationId::new(),
            command: job.command().to_owned(),
            process: process.clone(),
            started_at: now.saturating_sub(job.elapsed().as_millis() as u64),
            timeout_at,
        };
        let limits = self.config.limits;
        let recorded = self
            .journal
            .call(move |store| {
                // The call's own tool row is the started one bound to this
                // process.
                let Some(tool_id) = started_call(store, run, &process)? else {
                    return Ok(false);
                };
                store.record_job(&NewJob { tool_id, ..new }, limits, now)
            })
            .await;
        if !matches!(recorded, Ok(true)) {
            return Err(job);
        }
        job.keep_on_restart();
        // Spool its output, so that it outlives this daemon; failing that,
        // read its pipe here, as a call does.
        let path = self.spool_path(id);
        let job = match create_private_dir(&self.spools) {
            Ok(()) => match job.spool(&path) {
                Ok(job) => Detached::Spooled(Box::new(job)),
                Err((job, _)) => Detached::Piped(Box::new(job)),
            },
            Err(_) => Detached::Piped(Box::new(job)),
        };
        self.track(
            id,
            session,
            Some(place),
            |kill, release, by_user, monitor| async move {
                let handle = tokio::runtime::Handle::current();
                // A job's whole life runs on a blocking thread: its cleanup
                // blocks while it inspects and signals the process group.
                let released = release.clone();
                let end = tokio::task::spawn_blocking(move || {
                    handle.block_on(job.finish(kill, released))
                })
                .await;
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
                monitor.report(id, ending, &release).await;
            },
        );
        Ok(id.to_string())
    }

    /// Watch a job a previous daemon started, which this daemon cannot
    /// wait for: poll its liveness and its spool until it ends and its
    /// output is spooled, its timeout or output limit passes, or it is
    /// killed. Its exit code is not observable; its output is read from the
    /// spool, which a job from before spooling lacks.
    fn reattach(self: &Arc<Self>, job: JobRecord, place: JobPlace) {
        let poll = self.config.poll;
        let (id, session) = (job.id, job.session_id);
        let path = self.spool_path(id);
        let (artifacts, limit) = (self.artifacts.clone(), self.output_limit);
        let group = quip_tools::track_tool_job(&job.process);
        self.track(
            id,
            session,
            Some(place),
            move |kill, release, by_user, monitor| async move {
                let _group = group;
                let spool = Spool::open(&path).ok();
                let spooled = |spool: &Option<Spool>| {
                    spool
                        .as_ref()
                        .is_none_or(|spool| spool.complete().unwrap_or(true))
                };
                let ended = || matches!(
                    process::liveness(&job.process),
                    Liveness::Exited | Liveness::Reused | Liveness::Rebooted
                );
                let mut notes = Vec::new();
                let (timed_out, killed) = loop {
                    let cancelled = tokio::select! {
                        biased;
                        () = release.cancelled() => return,
                        () = kill.cancelled() => true,
                        () = tokio::time::sleep(poll) => false,
                    };
                    if ended() && spooled(&spool) {
                        break (false, false);
                    }
                    let expired = !cancelled && job.timeout_at != JobRecord::NO_TIMEOUT && crate::now_ms() >= job.timeout_at;
                    if !cancelled && !expired && !spool
                        .as_ref()
                        .is_some_and(|spool| spool.len().is_ok_and(|length| length >= limit))
                    {
                        continue;
                    }
                    // The command may have left the group since the previous
                    // daemon recorded it. A refused signal or an unconfirmed
                    // exit must never release the workspace to another writer.
                    let sent = process::kill_group(&job.process).is_ok_and(|sent| sent);
                    if !sent {
                        if let Some(tracked) = monitor.jobs.lock().expect("job table").get_mut(&id) {
                            tracked.stop_failed = true;
                        }
                        notes.push("Quip could not signal the recorded process group.".to_owned());
                    }
                    while !ended() || (!sent && !spooled(&spool)) {
                        tokio::select! {
                            () = release.cancelled() => return,
                            () = tokio::time::sleep(poll) => {}
                        }
                    }
                    if !cancelled && !expired {
                        notes.push(if sent {
                            "The command reached its output capture limit and its process group was stopped.".to_owned()
                        } else {
                            "The command reached its output capture limit.".to_owned()
                        });
                    }
                    break (sent && expired, sent && cancelled);
                };
                for _ in 0..25 {
                    if spooled(&spool) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let output = match spool {
                    Some(mut spool) => spool.output(&*artifacts, limit, JOB_TAIL_BYTES),
                    None => SpooledOutput::default(),
                };
                notes.extend(output.notes);
                let ending = JobEnding::Exited {
                    exit_code: None,
                    timed_out,
                    killed,
                    by_user: killed && by_user.load(Ordering::SeqCst),
                    tail: output.tail,
                    output: output.output,
                    notes,
                };
                monitor.report(job.id, ending, &release).await;
            },
        );
    }

    fn track<F, Fut>(
        self: &Arc<Self>,
        id: JobId,
        session: SessionId,
        place: Option<JobPlace>,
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
                place,
                kill,
                by_user,
                stop_failed: false,
                release,
                task: Some(task),
            },
        );
    }

    /// Record the job's end and tell its chat, then let the scheduler start
    /// the turn the notice wakes. The journal can refuse the record, as when
    /// its disk is full: the job then stays tracked and running, and the
    /// record is tried again until it is made or `release` is cancelled, when
    /// the next daemon finds the job's process gone and reports it.
    async fn report(&self, id: JobId, ending: JobEnding, release: &Cancellation) {
        let recorded = retry(release, RECORD_RETRY, || {
            let ending = ending.clone();
            async move {
                self.journal
                    .call(move |store| store.end_job(id, &ending, crate::now_ms()))
                    .await
                    .is_ok()
            }
        })
        .await;
        if recorded {
            let _ = std::fs::remove_file(self.spool_path(id));
            // The job holds its directory no longer; the scheduler starts
            // what waited for it, and the turn the notice wakes.
            if let Some(tracked) = self.jobs.lock().expect("job table").get_mut(&id) {
                tracked.place = None;
            }
            self.freed.store(true, Ordering::SeqCst);
            self.signal.notify_one();
        }
    }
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
        Ok(agent) => {
            matches!(agent.workspace, AgentWorkspace::Shared)
                && agent.permissions.files == AgentFileAccess::ReadWrite
        }
        Err(quip_store::StoreError::NotFound { .. }) => false,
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
/// command also detaches when mail needs a reply.
struct RunJobs {
    monitor: Arc<JobMonitor>,
    session: SessionId,
    run: RunId,
    place: JobPlace,
}

impl JobHost for RunJobs {
    fn allows_background_request(&self) -> bool {
        true
    }

    fn detach_after(&self) -> Duration {
        self.monitor.config.detach_after
    }

    fn wanted(&self) -> JobFuture<'_, ()> {
        Box::pin(async move {
            loop {
                let session = self.session;
                let pending = self
                    .monitor
                    .journal
                    .call(move |store| store.reply_needed_mail(session))
                    .await;
                if matches!(pending, Ok(true)) && !self.monitor.stopping.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(self.monitor.config.poll).await;
            }
        })
    }

    fn adopt(
        &self,
        job: BackgroundJob,
    ) -> JobFuture<'_, std::result::Result<String, BackgroundJob>> {
        Box::pin(
            self.monitor
                .adopt(self.session, self.run, self.place.clone(), job),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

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
