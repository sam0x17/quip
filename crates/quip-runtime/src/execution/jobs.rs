//! Detached shell jobs. A `bash` call that has run for a while hands its
//! running command to the [`JobMonitor`] once mail that needs a reply waits
//! for its chat, and settles with a provisional result, so the turn can read
//! that mail. The monitor reports the command's end to the chat as status
//! mail, which wakes it like any other.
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
    BackgroundJob, JobFuture, JobHost,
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

struct Tracked {
    kill: Cancellation,
    by_user: Arc<AtomicBool>,
    release: Cancellation,
    task: Option<JoinHandle<()>>,
}

/// Owns the daemon's running jobs: the commands detached calls handed over,
/// and those a restart re-attached by their recorded process identity.
pub(crate) struct JobMonitor {
    journal: JournalHandle,
    config: JobConfig,
    /// Wakes the agent scheduler, which starts the turn an exit notice wakes.
    signal: Arc<Notify>,
    jobs: StdMutex<HashMap<JobId, Tracked>>,
    stopping: AtomicBool,
}

impl JobMonitor {
    pub(super) fn new(journal: JournalHandle, config: JobConfig, signal: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            journal,
            config,
            signal,
            jobs: StdMutex::new(HashMap::new()),
            stopping: AtomicBool::new(false),
        })
    }

    /// The job host of one run's tool calls.
    pub(super) fn host(self: &Arc<Self>, session: SessionId, run: RunId) -> Arc<dyn JobHost> {
        Arc::new(RunJobs {
            monitor: self.clone(),
            session,
            run,
        })
    }

    /// Re-attach the jobs a previous daemon left running, by process
    /// identity. A job whose process no longer runs is lost: its outcome is
    /// unknown, and its chat hears so.
    pub(super) async fn recover(self: &Arc<Self>) -> Result<()> {
        let jobs = self
            .journal
            .call(|store| store.running_jobs(None))
            .await
            .map_err(runtime_error)?;
        for job in jobs {
            let reason = match process::liveness(&job.process) {
                Liveness::Running => {
                    self.reattach(job);
                    continue;
                }
                Liveness::Exited | Liveness::Reused => {
                    "its process ended while Quip was stopped".to_owned()
                }
                Liveness::Rebooted => "the computer restarted".to_owned(),
                Liveness::Unknown(error) => format!("its process could not be inspected ({error})"),
            };
            // Tracked until its end is recorded, as a running job is.
            self.track(job.id, move |_, release, _, monitor| async move {
                monitor
                    .report(job.id, JobEnding::Lost { reason }, &release)
                    .await;
            });
        }
        Ok(())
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
            if !killing || tokio::time::Instant::now() >= deadline {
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
        job: BackgroundJob,
    ) -> std::result::Result<String, BackgroundJob> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(job);
        }
        let id = JobId::new();
        let now = crate::now_ms();
        let remaining = job.remaining();
        let process = job.identity().clone();
        let new = NewJob {
            id,
            session_id: session,
            run_id: run,
            tool_id: ToolInvocationId::new(),
            command: job.command().to_owned(),
            process: process.clone(),
            started_at: now.saturating_sub((job.timeout() - remaining).as_millis() as u64),
            timeout_at: now.saturating_add(remaining.as_millis() as u64),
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
        self.track(id, |kill, release, by_user, monitor| async move {
            let handle = tokio::runtime::Handle::current();
            // A job's whole life runs on a blocking thread: its cleanup
            // blocks while it inspects and signals the process group.
            let released = release.clone();
            let end =
                tokio::task::spawn_blocking(move || handle.block_on(job.finish(kill, released)))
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
        });
        Ok(id.to_string())
    }

    /// Watch a job a previous daemon started, which this daemon cannot
    /// wait for: poll its liveness until it ends, its timeout passes, or it
    /// is killed. Its exit code and output are not observable.
    fn reattach(self: &Arc<Self>, job: JobRecord) {
        let poll = self.config.poll;
        self.track(job.id, move |kill, release, by_user, monitor| async move {
            let stop = |timed_out: bool, killed: bool| {
                let process = job.process.clone();
                async move {
                    let killed_now = process::kill_group(&process).is_ok_and(|sent| sent);
                    for _ in 0..100 {
                        if process::liveness(&process) != Liveness::Running {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    JobEnding::Exited {
                        exit_code: None,
                        timed_out,
                        killed,
                        by_user: by_user.load(Ordering::SeqCst),
                        tail: String::new(),
                        output: None,
                        notes: if killed_now || process::liveness(&process) != Liveness::Running {
                            Vec::new()
                        } else {
                            vec!["Its process group could not be signaled.".into()]
                        },
                    }
                }
            };
            let ending = loop {
                tokio::select! {
                    () = release.cancelled() => return,
                    () = kill.cancelled() => break stop(false, true).await,
                    () = tokio::time::sleep(poll) => {}
                }
                if crate::now_ms() >= job.timeout_at {
                    break stop(true, false).await;
                }
                match process::liveness(&job.process) {
                    Liveness::Running | Liveness::Unknown(_) => {}
                    Liveness::Exited | Liveness::Reused | Liveness::Rebooted => {
                        break JobEnding::Exited {
                            exit_code: None,
                            timed_out: false,
                            killed: false,
                            by_user: false,
                            tail: String::new(),
                            output: None,
                            notes: Vec::new(),
                        };
                    }
                }
            };
            monitor.report(job.id, ending, &release).await;
        });
    }

    fn track<F, Fut>(self: &Arc<Self>, id: JobId, watch: F)
    where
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
                kill,
                by_user,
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
            self.signal.notify_one();
        }
    }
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

/// The job host of one run: a long `bash` call of the run detaches once
/// mail that needs a reply waits for its chat.
struct RunJobs {
    monitor: Arc<JobMonitor>,
    session: SessionId,
    run: RunId,
}

impl JobHost for RunJobs {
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
        Box::pin(self.monitor.adopt(self.session, self.run, job))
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
