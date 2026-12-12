//! The Quip service's model install jobs, for `/model`'s install screens
//! and the footer (model-install MIA6a).
//!
//! The app asks for the jobs once a chat is open and each time `/model`
//! opens. While a job runs the worker reads them again once a second, and
//! at every tick (four times a second) while a progress screen shows; each
//! read names the revision of the last answer, which the service answers
//! `unchanged` cheaply. While no job runs nothing is read, except once on a
//! new connection, which may reach a new service.
//!
//! An install goes on the worker's connection with its command ID. A
//! service that is restarting, or draining to restart, gets the same
//! request again every second until it answers, for as long as `quip model
//! install` waits for it, and the screen says so meanwhile. A stop can take
//! the service up to ten seconds, so it goes on a connection of its own. A
//! service from before model jobs refuses the requests as unread, which is
//! a state the app shows, never an error.

use super::*;
use quip_types::models::{older_build_state, older_service_state};
use tokio::task::JoinSet;

/// How often a running job is read while a progress screen shows: at most
/// five times a second.
const FAST: Duration = Duration::from_millis(200);
/// How often a running job is read for the footer and `/model`.
const SLOW: Duration = Duration::from_secs(1);
/// How long an install waits for a service that is away, as `quip model
/// install` waits for a restart.
const RESTART_WAIT: Duration = Duration::from_secs(120);
/// How long the service may take to answer an install.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a stop may take: the service waits up to ten seconds for the
/// job to stop and save its files.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);

/// What the app asks of the model jobs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelJobs {
    /// Read the jobs, as when a chat or `/model` opens.
    Check,
    /// Whether a progress screen shows, which reads a running job faster.
    Watch(bool),
    /// Start an install, or get the job a model already has.
    Install(ModelInstallRequest),
    /// Stop a job; its files are kept.
    Cancel(ModelJobId),
    /// Stop sending an install the service has not answered yet.
    Forget(CommandId),
}

/// What became of the model jobs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ModelJobsUpdate {
    /// Every job the service keeps, newest first.
    Jobs(Vec<ModelJob>),
    /// The job an install or a stop answered with.
    Job(Box<ModelJob>),
    /// The service cannot read model requests, as one older than model
    /// installs, or than this quip, cannot: the state to show, and whether
    /// the user's install asked.
    Older { state: String, requested: bool },
    /// The service is away while an install waits for it or a job is
    /// followed: what the screen says meanwhile. `None` once it answers.
    Away(Option<String>),
    /// The service refused an install, or did not come back for it: why.
    InstallFailed(String),
    /// A stop did not reach the service: why.
    CancelFailed(String),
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
    /// The install the service has not answered yet.
    pending: Option<Pending>,
    /// The app was told the service is away.
    away: bool,
    cancels: JoinSet<()>,
}

struct Pending {
    request: ModelInstallRequest,
    /// When the app asked for it.
    since: Instant,
    /// When it was last sent.
    sent: Option<Instant>,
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
        if self.older || !self.follow {
            return None;
        }
        Some(if self.fast { FAST } else { SLOW })
    }

    /// Whether a read is due at `now`.
    fn due(&self, now: Instant) -> bool {
        self.interval().is_some_and(|interval| {
            self.checked
                .is_none_or(|at| now.saturating_duration_since(at) >= interval)
        })
    }
}

/// Whether a job in `phase` still runs: not finished, and not in a phase a
/// later service added, which this client cannot follow.
fn running(phase: ModelJobPhase) -> bool {
    !phase.is_finished() && phase != ModelJobPhase::Unknown
}

/// The state a refusal from a service older than this client stands for,
/// naming `model` in its next step. `None` for any other error.
fn older(error: &TuiError, model: Option<&str>) -> Option<String> {
    let TuiError::Runtime(RuntimeError::Remote(error)) = error else {
        return None;
    };
    if !quip_runtime::refused_unread(error) || quip_runtime::refused_as_older(error) {
        return None;
    }
    Some(match error.code {
        ErrorCode::VersionMismatch => older_build_state(model),
        _ => older_service_state(model),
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
            ModelJobs::Install(request) => {
                self.model_jobs.asked = true;
                let since = match &self.model_jobs.pending {
                    Some(pending) if pending.request.command_id == request.command_id => {
                        pending.since
                    }
                    _ => Instant::now(),
                };
                self.model_jobs.pending = Some(Pending {
                    request,
                    since,
                    sent: None,
                });
                self.send_install().await;
            }
            ModelJobs::Cancel(job) => self.cancel_model_job(job),
            ModelJobs::Forget(command_id) => {
                if self
                    .model_jobs
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.request.command_id == command_id)
                {
                    self.model_jobs.pending = None;
                }
            }
        }
    }

    /// Send an install the service has not answered again, once a second,
    /// or read the jobs when a read is due.
    pub(super) async fn poll_model_jobs(&mut self) {
        while self.model_jobs.cancels.try_join_next().is_some() {}
        if let Some(pending) = &self.model_jobs.pending {
            if pending.sent.is_none_or(|at| at.elapsed() >= SLOW) {
                self.send_install().await;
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
                if let ModelReply::Jobs(list) = *reply {
                    self.model_jobs.revision = Some(list.revision);
                    self.model_jobs.follow = list.jobs.iter().any(|job| running(job.phase));
                    self.emit(Update::ModelJobs(ModelJobsUpdate::Jobs(list.jobs)))
                        .await;
                }
            }
            // A background read says nothing of an answer it cannot use.
            Ok(_) => self.model_jobs.reconnected = false,
            Err(error) => {
                if let Some(state) = older(&error, None) {
                    self.model_jobs.reconnected = false;
                    self.model_jobs.older = true;
                    self.model_jobs.follow = false;
                    self.emit(Update::ModelJobs(ModelJobsUpdate::Older {
                        state,
                        requested: false,
                    }))
                    .await;
                } else if self.away(&error).await.is_some() && self.model_jobs.follow {
                    // While the service is away the connection's own row
                    // says so; a followed job's screen says what that
                    // means for the download.
                    let state = self.away_state("the download continues");
                    self.model_jobs_away(state).await;
                }
            }
        }
    }

    /// Ask the service for the pending install and report the answer. A
    /// service that is away gets it again from [`Self::poll_model_jobs`]
    /// until [`RESTART_WAIT`] has passed.
    async fn send_install(&mut self) {
        let Some(pending) = &mut self.model_jobs.pending else {
            return;
        };
        pending.sent = Some(Instant::now());
        let (request, since) = (pending.request.clone(), pending.since);
        let answer = self
            .ask_within(
                ClientAction::Models(Box::new(ModelCommand::Install(request.clone()))),
                INSTALL_TIMEOUT,
            )
            .await;
        let model = &request.model;
        let update = match answer {
            Ok(ServerResult::Models(reply)) => {
                self.model_jobs.pending = None;
                self.model_jobs_back().await;
                match *reply {
                    ModelReply::Job(job) => {
                        self.model_jobs.follow |= running(job.phase);
                        // The list read next names this job too.
                        self.model_jobs.revision = None;
                        ModelJobsUpdate::Job(job)
                    }
                    _ => ModelJobsUpdate::InstallFailed(unreadable_answer()),
                }
            }
            Ok(_) => {
                self.model_jobs.pending = None;
                ModelJobsUpdate::InstallFailed(unreadable_answer())
            }
            Err(error) => {
                let remote = matches!(error, TuiError::Runtime(RuntimeError::Remote(_)));
                if let Some(state) = older(&error, Some(model)) {
                    self.model_jobs.pending = None;
                    self.model_jobs.older = true;
                    ModelJobsUpdate::Older {
                        state,
                        requested: true,
                    }
                } else if self.away(&error).await.is_some() || !remote {
                    // Gone, draining, dropped or too slow: the same command
                    // ID goes again, and a service that took it answers
                    // with its job.
                    if since.elapsed() >= RESTART_WAIT {
                        self.model_jobs.pending = None;
                        ModelJobsUpdate::InstallFailed(format!(
                            "The Quip service did not come back, so nothing installs {model}. \
                             Start it with quip start and install the model again, or run quip \
                             model download {model} in a terminal to download it there."
                        ))
                    } else {
                        let state = self.away_state("the install starts");
                        self.model_jobs.away = true;
                        ModelJobsUpdate::Away(Some(state))
                    }
                } else {
                    self.model_jobs.pending = None;
                    ModelJobsUpdate::InstallFailed(match &error {
                        TuiError::Runtime(RuntimeError::Remote(error)) => refusal(error),
                        error => error.to_string(),
                    })
                }
            }
        };
        self.emit(Update::ModelJobs(update)).await;
    }

    /// Stop `job` on a connection of its own; the job it ends in, or why
    /// it did not stop, arrives as an update.
    fn cancel_model_job(&mut self, job: ModelJobId) {
        while self.model_jobs.cancels.try_join_next().is_some() {}
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        // The stopped job is read once it has stopped.
        self.model_jobs.follow = true;
        self.model_jobs.cancels.spawn(async move {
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
                    ModelReply::Job(job) => ModelJobsUpdate::Job(job),
                    _ => ModelJobsUpdate::CancelFailed(unreadable_answer()),
                },
                Ok(_) => ModelJobsUpdate::CancelFailed(unreadable_answer()),
                Err(error) => ModelJobsUpdate::CancelFailed(match away_from_tui(&paths, &error) {
                    Some(_) => "The Quip service is away, so the download did not stop; it \
                                continues when the service is back. Esc and Yes stop it then."
                        .into(),
                    None => format!(
                        "The download did not stop: {}. Esc and Yes try again.",
                        match &error {
                            TuiError::Runtime(RuntimeError::Remote(error)) => refusal(error),
                            error => error.to_string(),
                        }
                        .trim_end_matches('.')
                    ),
                }),
            };
            let _ = updates.send(Update::ModelJobs(update)).await;
        });
    }

    /// What a screen waiting for the service says: `what` happens when it
    /// is back, or once it starts again when nothing is starting it.
    fn away_state(&self, what: &str) -> String {
        if self.link.coming_back() {
            format!("The Quip service is restarting; {what} when it is back.")
        } else {
            format!("The Quip service is not running; {what} when it starts again (quip start).")
        }
    }

    async fn model_jobs_away(&mut self, state: String) {
        self.model_jobs.away = true;
        self.emit(Update::ModelJobs(ModelJobsUpdate::Away(Some(state))))
            .await;
    }

    /// The service answered: a screen that said it was away stops saying so.
    async fn model_jobs_back(&mut self) {
        if std::mem::take(&mut self.model_jobs.away) {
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
