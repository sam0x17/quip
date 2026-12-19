//! The Quip service's model install jobs, for `/model`'s install screens
//! and the footer (model-install MIA6a).
//!
//! The app asks for the jobs once a chat is open and each time `/model`
//! opens. While a job runs the worker reads them again once a second, and
//! at every tick (four times a second) while a progress screen shows; while
//! none runs it reads them every half minute, so a job another terminal or
//! `quip model install` starts reaches the footer, and at once on a new
//! connection, which may reach a new service. Each read names the revision
//! of the last answer, which the service answers `unchanged` cheaply.
//!
//! The worker polls the jobs at every tick, whether or not the chat's own
//! refresh reached the service, since the jobs say for themselves what an
//! outage means for them: a followed job's screen says the download
//! continues when the service is back, and says it again when the service
//! goes from restarting to stopped.
//!
//! An install goes on the worker's connection with its command ID. A
//! service that is restarting, or draining to restart, gets the same
//! request again every second until it answers, for as long as `quip model
//! install` waits for it, and the screen says so meanwhile. Each install
//! waits on its own, so one sent from a screen kept in the background is
//! not lost when another starts. An install forgotten after it was sent
//! may have started a job all the same: the service's answer, or the first
//! list that shows a job it made, is stopped. A stop can take the service
//! up to ten seconds, so it goes on a connection of its own. A resume of a
//! paused job answers at once, on the worker's connection. A paused screen
//! still checks once a second for a resume or cancel from another client.
//! A service from before model jobs refuses the requests as
//! unread, and one from before pausing refuses a resume so, which are
//! states the app shows, never errors.

use super::*;
use quip_runtime::daemon_state::DaemonTransition;
use tokio::task::JoinSet;

/// How often a running job is read while a progress screen shows: at most
/// five times a second.
const FAST: Duration = Duration::from_millis(200);
/// How often a running job is read for the footer and `/model`.
const SLOW: Duration = Duration::from_secs(1);
/// How often the jobs are read while none runs, for a job another client
/// starts.
const IDLE: Duration = Duration::from_secs(30);
/// How long an install waits for a service that is away, as `quip model
/// install` waits for a restart.
const RESTART_WAIT: Duration = Duration::from_secs(120);
/// How long the service may take to answer an install.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a stop may take: the service waits up to ten seconds for the
/// job to stop and save its files.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
/// How many answered installs the worker remembers, so forgetting one the
/// service already answered stops its job.
const ANSWERED: usize = 8;

/// What the app asks of the model jobs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelJobs {
    /// Read the jobs, as when a chat or `/model` opens.
    Check,
    /// Whether a progress screen shows, which reads a running job faster.
    Watch(bool),
    /// Start an install, or get the job a model already has.
    /// A retry names the previous job and its reviewed location.
    Install(ModelInstallRequest, Option<(ModelJobId, PathBuf)>),
    /// Stop a job; its files are kept.
    Cancel(ModelJobId),
    /// Put a paused job back in the queue.
    Resume(ModelJobId),
    /// Read a plan, or apply exactly the plan approved by the user.
    PreviewRemoval { request: CommandId, model: String },
    ConfirmRemoval {
        request: CommandId,
        model: String,
        revision: String,
    },
    /// The user stopped an install before the service answered it: it is
    /// not sent again, and a job it started all the same is stopped.
    Forget(CommandId),
}

/// What became of the model jobs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ModelJobsUpdate {
    /// Every job the service keeps, newest first.
    Jobs(Vec<ModelJob>),
    /// The worker's answer to this specific install or retry.
    InstallJob(CommandId, Box<ModelJob>),
    /// The answer to a control on an already identified job.
    Job(Box<ModelJob>),
    /// The service cannot read model requests, as one older than model
    /// installs, or than this quip, cannot. A rejected install also settles
    /// the other commands already waiting at the worker.
    Older {
        state: String,
        rejected: Vec<CommandId>,
    },
    /// The service is away while an install waits for it or a job is
    /// followed: what the screen says meanwhile. `None` once it answers.
    Away(Option<String>),
    /// Why this install failed or timed out.
    InstallFailed {
        command_id: CommandId,
        reason: String,
    },
    /// A stop did not reach the service: why, and whether that was because
    /// the service is away, which its next answer ends.
    CancelFailed {
        job: ModelJobId,
        reason: String,
        away: bool,
    },
    /// A resume did not reach the service, or it cannot resume jobs: why,
    /// and whether the service is away, which its next answer ends.
    ResumeFailed {
        job: ModelJobId,
        reason: String,
        away: bool,
    },
}

/// The model jobs this terminal reads and follows.
#[derive(Default)]
pub(super) struct Poll {
    /// The last answer had a job that is not finished.
    follow: bool,
    /// A progress screen shows.
    fast: bool,
    /// When the service last answered a read, however it answered.
    checked: Option<Instant>,
    /// The revision of the last list, which the next read names.
    revision: Option<u64>,
    /// The app reads the jobs, so a new connection reads them again.
    asked: bool,
    /// A new connection since the last answer.
    reconnected: bool,
    /// The service on this connection cannot read model requests.
    older: bool,
    /// The installs the service has not answered yet, oldest first.
    pending: Vec<Pending>,
    /// Installs forgotten after they were sent, whose job, if the service
    /// made one, is stopped once a list shows it.
    forgotten: Vec<Forgotten>,
    /// The newest installs the service answered, and their jobs.
    answered: VecDeque<(CommandId, ModelJobId)>,
    /// What the app was last told of the service being away.
    away: Option<String>,
    /// Cancels and removals run on separate connections.
    controls: JoinSet<()>,
}

struct Pending {
    request: ModelInstallRequest,
    retry: Option<(ModelJobId, PathBuf)>,
    /// When the app asked for it.
    since: Instant,
    /// When it was last sent.
    sent: Option<Instant>,
    /// When it was first sent, in Unix milliseconds: a job the service made
    /// for it is no older.
    first_sent_ms: Option<u64>,
}

struct Forgotten {
    model: String,
    /// When the install was first sent, in Unix milliseconds.
    sent_ms: u64,
    /// When it was last sent: a list read after the service had time to
    /// answer it, with no job of the model made since, settles it.
    sent: Instant,
}

impl Poll {
    /// A new connection, which may reach another service: one the app read
    /// before is read again, and an older service's refusal is forgotten.
    pub(super) fn reconnected(&mut self) {
        self.reconnected = self.asked;
        self.older = false;
        self.revision = None;
    }

    /// How long after the last read the next one is due, or `None` while
    /// nothing needs reading.
    pub(super) fn interval(&self) -> Option<Duration> {
        if self.reconnected {
            return Some(Duration::ZERO);
        }
        if self.older {
            return None;
        }
        if self.follow {
            return Some(if self.fast { FAST } else { SLOW });
        }
        if self.fast || !self.forgotten.is_empty() {
            return Some(SLOW);
        }
        self.asked.then_some(IDLE)
    }

    /// Whether a read is due at `now`.
    fn due(&self, now: Instant) -> bool {
        self.interval().is_some_and(|interval| {
            self.checked
                .is_none_or(|at| now.saturating_duration_since(at) >= interval)
        })
    }

    /// The jobs in `jobs` that forgotten installs made, to stop: a running
    /// job of a forgotten install's model made after it was first sent. An
    /// install the service had time to answer without making one is
    /// settled.
    pub(super) fn forgotten_jobs(&mut self, jobs: &[ModelJob]) -> Vec<ModelJobId> {
        let mut stop = Vec::new();
        for install in std::mem::take(&mut self.forgotten) {
            let made: Vec<ModelJobId> = jobs
                .iter()
                .filter(|job| {
                    job.model == install.model
                        && running(job.phase)
                        && job.created_at >= install.sent_ms
                })
                .map(|job| job.id)
                .collect();
            if !made.is_empty() {
                stop.extend(made);
            } else if install.sent.elapsed() < INSTALL_TIMEOUT {
                self.forgotten.push(install);
            }
        }
        stop
    }

    /// Make the waiting installs `by` older, as if they had been asked for
    /// and last sent that much earlier.
    #[cfg(test)]
    pub(super) fn age_pending(&mut self, by: Duration) {
        for pending in &mut self.pending {
            pending.since = pending.since.checked_sub(by).unwrap_or(pending.since);
            pending.sent = pending.sent.map(|at| at.checked_sub(by).unwrap_or(at));
        }
    }
}

/// Whether a job in `phase` still runs: not finished, and not in a phase a
/// later service added, which this client cannot follow.
fn running(phase: ModelJobPhase) -> bool {
    !phase.is_finished() && phase != ModelJobPhase::Unknown
}

/// Whether a job in `phase` changes by itself: it runs and is not paused.
fn active(phase: ModelJobPhase) -> bool {
    running(phase) && phase != ModelJobPhase::Paused
}

/// What the app says of a service older than model installs. `/model`'s
/// own line names the command that downloads in a terminal, so this names
/// only the restart that lets `/model` install.
pub(crate) fn older_service_note() -> String {
    "This Quip service is older than model installs; it updates at its next restart. Run quip \
     restart to install from /model."
        .into()
}

/// What the app says of a service that runs model jobs but cannot resume
/// one, since it is older than pausing.
pub(crate) fn older_pause_note() -> String {
    "This Quip service is older than pausing model installs; it updates at its next restart. Run \
     quip restart, then resume the install from /model."
        .into()
}

/// What the app says of a service whose build is older than this quip's,
/// which may well have model installs.
pub(crate) fn older_build_note() -> String {
    "This Quip service is older than this quip; it updates at its next restart. Run quip restart \
     to install from /model."
        .into()
}

/// The state a refusal from a service older than this client stands for.
/// `None` for any other error.
fn older(error: &TuiError) -> Option<String> {
    let TuiError::Runtime(RuntimeError::Remote(error)) = error else {
        return None;
    };
    if !quip_runtime::refused_unread(error) || quip_runtime::refused_as_older(error) {
        return None;
    }
    Some(match error.code {
        ErrorCode::VersionMismatch => older_build_note(),
        _ => older_service_note(),
    })
}

impl Worker {
    pub(super) async fn model_jobs(&mut self, request: ModelJobs) {
        match request {
            ModelJobs::Check => {
                self.model_jobs.asked = true;
                self.read_model_jobs().await;
            }
            ModelJobs::Watch(fast) => self.model_jobs.fast = fast,
            ModelJobs::Install(request, retry) => {
                self.model_jobs.asked = true;
                let command_id = request.command_id;
                // One install per model waits: a new one for the same model
                // gets the job the earlier one would have.
                let pending = &mut self.model_jobs.pending;
                let since = match pending.iter().position(|pending| {
                    pending.request.command_id == command_id
                        || pending.request.model == request.model
                }) {
                    Some(index) => {
                        let earlier = pending.remove(index);
                        if earlier.request.command_id == command_id {
                            earlier.since
                        } else {
                            Instant::now()
                        }
                    }
                    None => Instant::now(),
                };
                pending.push(Pending {
                    request,
                    retry,
                    since,
                    sent: None,
                    first_sent_ms: None,
                });
                self.send_install(command_id).await;
            }
            ModelJobs::Cancel(job) => self.cancel_model_job(job),
            ModelJobs::Resume(job) => self.resume_model_job(job).await,
            ModelJobs::PreviewRemoval { request, model } => {
                self.remove_model(request, ModelCommand::PreviewRemoval { model });
            }
            ModelJobs::ConfirmRemoval {
                request,
                model,
                revision,
            } => {
                self.remove_model(request, ModelCommand::ConfirmRemoval { model, revision });
            }
            ModelJobs::Forget(command_id) => self.forget_install(command_id),
        }
    }

    /// Stop sending the install `command_id`. One the service may have
    /// taken is stopped: at once when it answered with its job, else once a
    /// list shows a job it made.
    fn forget_install(&mut self, command_id: CommandId) {
        let jobs = &mut self.model_jobs;
        if let Some(index) = jobs
            .pending
            .iter()
            .position(|pending| pending.request.command_id == command_id)
        {
            let pending = jobs.pending.remove(index);
            if let (Some(sent_ms), Some(sent)) = (pending.first_sent_ms, pending.sent) {
                jobs.forgotten.push(Forgotten {
                    model: pending.request.model,
                    sent_ms,
                    sent,
                });
            }
            return;
        }
        let answered = jobs
            .answered
            .iter()
            .find(|(id, _)| *id == command_id)
            .map(|(_, job)| *job);
        if let Some(job) = answered {
            self.cancel_model_job(job);
        }
    }

    /// Send the installs the service has not answered again, once a second
    /// each, or read the jobs when a read is due. The tick calls this
    /// whether or not the chat's refresh reached the service.
    pub(super) async fn poll_model_jobs(&mut self) {
        while self.model_jobs.controls.try_join_next().is_some() {}
        if !self.model_jobs.pending.is_empty() {
            let due: Vec<CommandId> = self
                .model_jobs
                .pending
                .iter()
                .filter(|pending| pending.sent.is_none_or(|at| at.elapsed() >= SLOW))
                .map(|pending| pending.request.command_id)
                .collect();
            for command_id in due {
                self.send_install(command_id).await;
            }
            return;
        }
        if self.model_jobs.due(Instant::now()) {
            self.read_model_jobs().await;
        }
    }

    async fn read_model_jobs(&mut self) {
        let since_revision = self.model_jobs.revision;
        let answer = self
            .ask(ClientAction::Models(Box::new(ModelCommand::Jobs {
                since_revision,
            })))
            .await;
        self.model_jobs.checked = Some(Instant::now());
        match answer {
            Ok(ServerResult::Models(reply)) => {
                self.model_jobs.reconnected = false;
                self.model_jobs.older = false;
                self.model_jobs_back().await;
                match *reply {
                    ModelReply::Jobs(list) => {
                        self.model_jobs.revision = Some(list.revision);
                        self.model_jobs.follow = list.jobs.iter().any(|job| active(job.phase));
                        let stop = self.model_jobs.forgotten_jobs(&list.jobs);
                        self.emit(Update::ModelJobs(ModelJobsUpdate::Jobs(list.jobs)))
                            .await;
                        for job in stop {
                            self.cancel_model_job(job);
                        }
                    }
                    // Nothing changed since the last list, which showed no
                    // job a forgotten install made.
                    ModelReply::Unchanged { .. } => {
                        self.model_jobs.forgotten_jobs(&[]);
                    }
                    ModelReply::Inventory(_)
                    | ModelReply::Job(_)
                    | ModelReply::Removed { .. }
                    | ModelReply::RemovalPreview(_) => {}
                }
            }
            // A background read says nothing of an answer it cannot use.
            Ok(_) => self.model_jobs.reconnected = false,
            Err(error) => {
                if let Some(state) = older(&error) {
                    self.model_jobs.reconnected = false;
                    self.model_jobs.older = true;
                    self.model_jobs.follow = false;
                    self.emit(Update::ModelJobs(ModelJobsUpdate::Older {
                        state,
                        rejected: Vec::new(),
                    }))
                    .await;
                } else if self.away(&error).await.is_some() {
                    // While the service is away the connection's own row
                    // says so; a followed job's screen and footer say what
                    // that means for the download.
                    if self.model_jobs.follow {
                        let state = self.away_state("the download continues");
                        self.model_jobs_away(state).await;
                    }
                } else if matches!(error, TuiError::Runtime(RuntimeError::Remote(_))) {
                    // The service answered, if with a refusal: a new
                    // connection is read again only at the usual pace.
                    self.model_jobs.reconnected = false;
                }
            }
        }
    }

    /// Ask the service for the waiting install `command_id` and report the
    /// answer. A service that is away gets it again from
    /// [`Self::poll_model_jobs`] until [`RESTART_WAIT`] has passed.
    async fn send_install(&mut self, command_id: CommandId) {
        let Some(pending) = self
            .model_jobs
            .pending
            .iter_mut()
            .find(|pending| pending.request.command_id == command_id)
        else {
            return;
        };
        pending.sent = Some(Instant::now());
        pending
            .first_sent_ms
            .get_or_insert_with(|| quip_runtime::now_ms().saturating_sub(1_000));
        let (request, since) = (pending.request.clone(), pending.since);
        let model = request.model.clone();
        let retry = pending.retry.is_some();
        let command = match pending.retry.clone() {
            Some((job, destination)) => ModelCommand::RetryInstall {
                request,
                job,
                destination,
            },
            None => ModelCommand::Install(request),
        };
        let answer = self
            .ask_within(ClientAction::Models(Box::new(command)), INSTALL_TIMEOUT)
            .await;
        let settle = |poll: &mut Poll| {
            poll.pending
                .retain(|pending| pending.request.command_id != command_id);
        };
        let update = match answer {
            Ok(ServerResult::Models(reply)) => {
                settle(&mut self.model_jobs);
                self.model_jobs_back().await;
                match *reply {
                    ModelReply::Job(job) if job.model == model => {
                        // A fresh install now owns this model's job. An older
                        // unanswered Stop must not guess that the new job is its own.
                        self.model_jobs.forgotten.retain(|old| old.model != model);
                        self.model_jobs.follow |= active(job.phase);
                        // The list read next names this job too.
                        self.model_jobs.revision = None;
                        let answered = &mut self.model_jobs.answered;
                        answered.push_back((command_id, job.id));
                        if answered.len() > ANSWERED {
                            answered.pop_front();
                        }
                        ModelJobsUpdate::InstallJob(command_id, job)
                    }
                    _ => ModelJobsUpdate::InstallFailed {
                        command_id,
                        reason: unreadable_answer(),
                    },
                }
            }
            Ok(_) => {
                settle(&mut self.model_jobs);
                ModelJobsUpdate::InstallFailed {
                    command_id,
                    reason: unreadable_answer(),
                }
            }
            Err(error) => {
                let remote = matches!(error, TuiError::Runtime(RuntimeError::Remote(_)));
                if retry && older(&error).is_some() {
                    settle(&mut self.model_jobs);
                    ModelJobsUpdate::InstallFailed {
                        command_id,
                        reason: "This Quip service cannot check the previous download location. Run quip restart and reopen /model.".into(),
                    }
                } else if let Some(state) = older(&error) {
                    // No install of this service's can go through.
                    let rejected = self
                        .model_jobs
                        .pending
                        .drain(..)
                        .map(|pending| pending.request.command_id)
                        .collect();
                    self.model_jobs.older = true;
                    ModelJobsUpdate::Older { state, rejected }
                } else if self.away(&error).await.is_some() || !remote {
                    // Gone, draining, dropped or too slow: the same command
                    // ID goes again, and a service that took it answers
                    // with its job.
                    if since.elapsed() >= RESTART_WAIT {
                        settle(&mut self.model_jobs);
                        let reason = if let Some(view) = self.link.connection()
                            && view.transition == DaemonTransition::AwaitingActivation
                        {
                            format!("{} Check /model after activation.", view.away(""))
                        } else {
                            format!(
                                "The Quip service did not come back, so nothing installs \
                                 {model}. Start it with quip start, then install the model \
                                 again from /model, or run quip model download {model} in \
                                 another terminal to download it there."
                            )
                        };
                        ModelJobsUpdate::InstallFailed { command_id, reason }
                    } else {
                        let state = self.away_state("the install starts");
                        self.model_jobs_away(state).await;
                        return;
                    }
                } else {
                    settle(&mut self.model_jobs);
                    ModelJobsUpdate::InstallFailed {
                        command_id,
                        reason: match &error {
                            TuiError::Runtime(RuntimeError::Remote(error)) => refusal(error),
                            error => error.to_string(),
                        },
                    }
                }
            }
        };
        self.emit(Update::ModelJobs(update)).await;
    }

    /// Stop `job` on a connection of its own; the job it ends in, or why
    /// it did not stop, arrives as an update.
    fn cancel_model_job(&mut self, job: ModelJobId) {
        while self.model_jobs.controls.try_join_next().is_some() {}
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        // The stopped job is read once it has stopped.
        self.model_jobs.follow = true;
        self.model_jobs.controls.spawn(async move {
            let answer = async {
                let mut client = connect(&paths).await?;
                tokio::time::timeout(
                    CANCEL_TIMEOUT,
                    client.request(ClientAction::Models(Box::new(ModelCommand::Cancel { job }))),
                )
                .await
                .map_err(|_| TuiError::Message("the Quip service did not answer in time".into()))?
                .map_err(TuiError::from)
            }
            .await;
            let update = match answer {
                Ok(ServerResult::Models(reply)) => match *reply {
                    ModelReply::Job(answer) if answer.id == job => ModelJobsUpdate::Job(answer),
                    _ => ModelJobsUpdate::CancelFailed {
                        job,
                        reason: unreadable_answer(),
                        away: false,
                    },
                },
                Ok(_) => ModelJobsUpdate::CancelFailed {
                    job,
                    reason: unreadable_answer(),
                    away: false,
                },
                Err(error) => match away_from_tui(&paths, &error) {
                    Some(_) => ModelJobsUpdate::CancelFailed {
                        job,
                        reason:
                            "The Quip service is away. The install will continue when it returns. \
                                 To stop it then, choose Stop and confirm with Yes."
                                .into(),
                        away: true,
                    },
                    None => ModelJobsUpdate::CancelFailed {
                        job,
                        reason: format!(
                            "The install did not stop: {}. Choose Stop, then Yes to try again.",
                            match &error {
                                TuiError::Runtime(RuntimeError::Remote(error)) => refusal(error),
                                error => error.to_string(),
                            }
                            .trim_end_matches('.')
                        ),
                        away: false,
                    },
                },
            };
            let _ = updates.send(Update::ModelJobs(update)).await;
        });
    }

    /// Use a single exchange on a fresh connection. The service can still
    /// finish a removal after a timeout, so never resend a confirmation.
    fn remove_model(&mut self, request: CommandId, command: ModelCommand) {
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        self.model_jobs.controls.spawn(async move {
            let confirming = matches!(command, ModelCommand::ConfirmRemoval { .. });
            let answer = async {
                let mut client = connect(&paths).await?;
                exchange_within(
                    &mut client,
                    ClientAction::Models(Box::new(command)),
                    Duration::from_secs(15),
                )
                .await
            }
            .await;
            let result = match answer {
                Ok(ServerResult::Models(reply)) => Ok(reply),
                Err(TuiError::Runtime(RuntimeError::Remote(error))) => {
                    if quip_runtime::refused_unread(&error)
                        && !quip_runtime::refused_as_older(&error)
                    {
                        Err(
                            "This Quip service cannot confirm model removal. Update Quip and run \
                             quip restart."
                                .into(),
                        )
                    } else {
                        Err(refusal(&error))
                    }
                }
                _ if confirming => Err(
                    "The Quip service did not confirm removal. Check quip model list before \
                     trying again."
                        .into(),
                ),
                _ => Err(
                    "The Quip service could not preview removal. Try again when the service is \
                     ready."
                        .into(),
                ),
            };
            let _ = updates.send(Update::ModelRemoval { request, result }).await;
        });
    }

    /// Put the paused `job` back in the queue; the job it answers with, or
    /// why it did not resume, arrives as an update.
    async fn resume_model_job(&mut self, job: ModelJobId) {
        let answer = self
            .ask_within(
                ClientAction::Models(Box::new(ModelCommand::Resume { job })),
                INSTALL_TIMEOUT,
            )
            .await;
        let update = match answer {
            Ok(ServerResult::Models(reply)) => {
                self.model_jobs_back().await;
                match *reply {
                    ModelReply::Job(answer) if answer.id == job => {
                        self.model_jobs.follow |= active(answer.phase);
                        // The list read next names the resumed job too.
                        self.model_jobs.revision = None;
                        ModelJobsUpdate::Job(answer)
                    }
                    _ => ModelJobsUpdate::ResumeFailed {
                        job,
                        reason: unreadable_answer(),
                        away: false,
                    },
                }
            }
            Ok(_) => ModelJobsUpdate::ResumeFailed {
                job,
                reason: unreadable_answer(),
                away: false,
            },
            Err(error) => {
                let unread = matches!(&error, TuiError::Runtime(RuntimeError::Remote(error))
                    if quip_runtime::refused_unread(error)
                        && !quip_runtime::refused_as_older(error)
                        && error.code != ErrorCode::VersionMismatch);
                if unread {
                    // It reads the jobs, so it is older than pausing only.
                    ModelJobsUpdate::ResumeFailed {
                        job,
                        reason: older_pause_note(),
                        away: false,
                    }
                } else if let Some(state) = older(&error) {
                    ModelJobsUpdate::ResumeFailed {
                        job,
                        reason: state,
                        away: false,
                    }
                } else if self.away(&error).await.is_some()
                    || !matches!(error, TuiError::Runtime(RuntimeError::Remote(_)))
                {
                    ModelJobsUpdate::ResumeFailed {
                        job,
                        reason: "The Quip service is away, so the install did not resume; it \
                                 stays paused, and Resume tries again when the service is back."
                            .into(),
                        away: true,
                    }
                } else {
                    ModelJobsUpdate::ResumeFailed {
                        job,
                        reason: format!(
                            "The install did not resume: {}. Resume tries again.",
                            match &error {
                                TuiError::Runtime(RuntimeError::Remote(error)) => refusal(error),
                                error => error.to_string(),
                            }
                            .trim_end_matches('.')
                        ),
                        away: false,
                    }
                }
            }
        };
        self.emit(Update::ModelJobs(update)).await;
    }

    /// What a screen waiting for the service says: `what` happens when it
    /// is back, or once it starts again when nothing is starting it.
    fn away_state(&self, what: &str) -> String {
        if let Some(view) = self.link.connection() {
            match view.transition {
                DaemonTransition::AwaitingActivation => return view.away(""),
                DaemonTransition::Stopped | DaemonTransition::NoService if !view.draining => {
                    return format!(
                        "The Quip service is not running; {what} when it starts again (quip start)."
                    );
                }
                _ => {}
            }
        }
        format!("The Quip service is restarting; {what} when it is back.")
    }

    /// Tell the app the service is away, unless it was told just that: a
    /// service that goes from restarting to stopped is told again.
    async fn model_jobs_away(&mut self, state: String) {
        if self.model_jobs.away.as_ref() == Some(&state) {
            return;
        }
        self.model_jobs.away = Some(state.clone());
        self.emit(Update::ModelJobs(ModelJobsUpdate::Away(Some(state))))
            .await;
    }

    /// The service answered: a screen that said it was away stops saying so.
    async fn model_jobs_back(&mut self) {
        if self.model_jobs.away.take().is_some() {
            self.emit(Update::ModelJobs(ModelJobsUpdate::Away(None)))
                .await;
        }
    }
}

fn unreadable_answer() -> String {
    "The Quip service answered with something this quip cannot use; if Quip was updated, run quip \
     restart so the service matches this quip."
        .into()
}
