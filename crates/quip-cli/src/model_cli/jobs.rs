//! `quip model install`, `quip model jobs`, `quip model cancel`, `quip model
//! pause` and `quip model resume`: the Quip service's model install jobs
//! (model-install MIA2 and MIA2b).
//!
//! `install` asks the service to download and verify a curated model, then
//! follows the job by polling it, with the download progress display on a
//! terminal. Ctrl-C stops following and leaves the job running. A service
//! that is restarting, or draining to restart, is waited for and asked
//! again with the same request. Without a service the model downloads in
//! this terminal, as `quip model download` does, unless `--detach` asked
//! for the background. A service from before model jobs answers with a
//! refusal it could not read the request, shown as the state that it is
//! older. The service never writes the settings, so `--destination` is
//! saved here first, as `quip model download --destination` saves it. An
//! install that gets back a paused job resumes it, since the command asks
//! for the model; a job paused while it is followed ends the following with
//! how to resume it. A service with model jobs but from before pausing
//! refuses `pause` and `resume` unread, shown as the state that it is older.

use super::{
    ModelAction, ModelDownload, ModelInstall, ModelJobTarget, ModelListing,
    inventory::{JobSource, ServiceJobs},
    model_name,
};
use crate::{
    asset_download::ProgressDisplay,
    exit::{CliExit, ExitCode, connect_error, is_no_daemon},
    probe_cli::{Clock, CtrlC, Interrupts, SystemClock},
};
use quip_models::{
    catalog::{CatalogEntry, catalog_entry},
    download::DownloadProgress,
};
use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    daemon_state::{DaemonTransition, daemon_transition, is_connection_dropped, is_draining},
    models::read_jobs,
    refused_as_older, refused_unread,
};
use quip_types::{
    ClientAction, CommandId, ErrorCode, ModelCommand, ModelFailureKind, ModelInstallRequest,
    ModelJob, ModelJobList, ModelJobPhase, ModelReply, ProtocolError, ServerResult,
    models::{older_build_state, older_pause_state, older_service_state},
};
use std::{
    error::Error,
    future::Future,
    io::{self, Write},
    time::Duration,
};

mod monitor;
pub(crate) use monitor::monitor;
#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// How often a followed job is asked for.
const POLL: Duration = Duration::from_millis(500);
/// How long a follower waits for a service its manager is starting again.
const RESTART_WAIT: Duration = Duration::from_secs(120);
/// How long it waits for a service nothing is known to start again.
const GONE_WAIT: Duration = Duration::from_secs(10);
/// How long the command asks a running service which job holds a model's
/// lock before it says only that another process does.
const HOLDER_WAIT: Duration = Duration::from_secs(5);
/// How long `quip status` waits for the jobs, as for its other reads.
const STATUS_WAIT: Duration = Duration::from_secs(2);
/// How long `quip model list` and `available` wait for the jobs before
/// they read the recorded ones.
const LISTING_WAIT: Duration = Duration::from_secs(5);
/// How long one request may wait for its answer. A cancel takes the
/// service up to ten seconds; a service that answers nothing for longer is
/// treated as one that is restarting.
const REQUEST_WAIT: Duration = Duration::from_secs(15);

const RESTARTING: &str = "The Quip service is restarting; the download continues when it is back.";
const RESTARTING_BEFORE_START: &str =
    "The Quip service is restarting; the install starts when it is back.";
const BACK: &str = "The Quip service is back.";

/// Run `quip model install`, `jobs` or `cancel`.
pub(crate) async fn run(paths: &RuntimePaths, action: &ModelAction) -> Result<()> {
    match action {
        ModelAction::Install(args) => install(paths, args).await,
        ModelAction::Jobs(listing) => jobs(paths, listing).await,
        ModelAction::Cancel(args) => cancel(paths, args).await,
        ModelAction::Pause(args) => pause(paths, args).await,
        ModelAction::Resume(args) => resume(paths, args).await,
        ModelAction::Remove(args) => remove(&mut Service::new(paths), args).await,
        ModelAction::Download(_)
        | ModelAction::List(_)
        | ModelAction::Available(_)
        | ModelAction::Verify(_) => {
            unreachable!("handled without the service")
        }
    }
}

async fn remove(service: &mut impl JobService, args: &super::ModelRemoval) -> Result<()> {
    if quip_models::catalog::catalog_entry(&args.model).is_none() {
        return Err(CliExit::new(
            ExitCode::NotFound,
            "Unknown model. Run quip model list to see installed models.",
        )
        .into());
    }
    let command = ModelCommand::Remove {
        model: args.model.clone(),
        keep_files: args.keep_files,
    };
    match service.request(command).await {
        Ok(reply @ ModelReply::Removed { .. }) => {
            let ModelReply::Removed { model, message, .. } = &reply else { unreachable!() };
            if *model != args.model {
                return Err("the Quip service answered for another model".into());
            }
            if args.json {
                println!("{}", serde_json::to_string(&reply)?);
            } else {
                println!("{}", crate::terminal_safe(message));
            }
            Ok(())
        }
        Ok(_) => Err("the Quip service did not answer with a removal result".into()),
        Err(Unanswered::Refused(error)) if refused_unread(&error) => Err(CliExit::new(
            ExitCode::Blocked,
            "This Quip service cannot remove models. Run quip restart after updating Quip.",
        ).into()),
        Err(Unanswered::Refused(error)) => Err(refusal(error, None)),
        Err(Unanswered::Failed(error)) => Err(error),
        Err(Unanswered::Gone { .. }) => Err(CliExit::new(
            ExitCode::Unreachable,
            "The Quip service is unavailable. Removal requires a running service. Check quip model list before retrying.",
        ).into()),
    }
}

/// Why the service did not answer a request.
pub(crate) enum Unanswered {
    /// No Quip service answered: none runs, it is restarting, or it drains
    /// to restart and took nothing. `coming_back` when its service manager
    /// is starting it again, or it drains.
    Gone {
        coming_back: bool,
    },
    /// The service refused the request; the message says why.
    Refused(ProtocolError),
    Failed(Box<dyn Error>),
}

/// The model job requests, as a follower uses them.
pub(crate) trait JobService {
    fn request(
        &mut self,
        command: ModelCommand,
    ) -> impl Future<Output = std::result::Result<ModelReply, Unanswered>>;
}

/// The Quip service at `paths`, connected on first use and again after a
/// lost connection.
struct Service<'a> {
    paths: &'a RuntimePaths,
    client: Option<Client>,
    /// How long a request waits for its answer.
    wait: Duration,
}

impl<'a> Service<'a> {
    fn new(paths: &'a RuntimePaths) -> Self {
        Self {
            paths,
            client: None,
            wait: REQUEST_WAIT,
        }
    }

    fn gone(&self, command: &ModelCommand) -> Unanswered {
        let transition = daemon_transition(self.paths);
        // Keep offline job listings available. An approved migration must
        // never send an install down the foreground download fallback.
        if transition == DaemonTransition::AwaitingActivation
            && !matches!(command, ModelCommand::Jobs { .. })
        {
            return Unanswered::Failed(
                CliExit::new(ExitCode::Unreachable, transition.advice()).into(),
            );
        }
        Unanswered::Gone {
            coming_back: matches!(
                transition,
                DaemonTransition::Updating { .. }
                    | DaemonTransition::Restarting
                    | DaemonTransition::Starting
            ),
        }
    }

    /// An explicit destination changes local settings before the install
    /// request. Check a running service first, keeping the same connection.
    /// Without a daemon the command still supports a local download.
    async fn check_destination(&mut self, model: &str) -> Result<()> {
        let mut client = match Client::connect(self.paths).await {
            Ok(client) => client,
            Err(error) if is_no_daemon(&error) => return Ok(()),
            Err(error) => return Err(connect_error(self.paths, error)),
        };
        match tokio::time::timeout(self.wait, client.check_model_binding()).await {
            Ok(Ok(())) => {
                self.client = Some(client);
                Ok(())
            }
            Ok(Err(RuntimeError::Remote(error))) => Err(refusal(error, Some(model))),
            _ => Err(CliExit::new(
                ExitCode::Unreachable,
                "The Quip service could not confirm its directories. Try again when it is ready.",
            )
            .into()),
        }
    }
}

impl JobService for Service<'_> {
    async fn request(
        &mut self,
        command: ModelCommand,
    ) -> std::result::Result<ModelReply, Unanswered> {
        // A connection the service closed, as at a restart, is opened
        // again once before the service counts as gone.
        for _ in 0..2 {
            let client = match &mut self.client {
                Some(client) => client,
                None => match Client::connect(self.paths).await {
                    Ok(client) => self.client.insert(client),
                    Err(error) if is_no_daemon(&error) => return Err(self.gone(&command)),
                    Err(error) => return Err(Unanswered::Failed(connect_error(self.paths, error))),
                },
            };
            let answer = tokio::time::timeout(
                self.wait,
                client.request(ClientAction::Models(Box::new(command.clone()))),
            )
            .await;
            let Ok(answer) = answer else {
                // A service that takes the request and answers nothing is
                // waited for as one that is restarting; the follower's
                // Ctrl-C still detaches meanwhile.
                self.client = None;
                return Err(Unanswered::Gone { coming_back: true });
            };
            match answer {
                Ok(ServerResult::Models(reply)) => return Ok(*reply),
                Ok(_) => {
                    return Err(Unanswered::Failed(
                        "the Quip service answered a model request with something else".into(),
                    ));
                }
                Err(error) => match lost(error) {
                    // Never repeat a destructive command after a lost reply.
                    Lost::Dropped if matches!(command, ModelCommand::Remove { .. }) => {
                        return Err(self.gone(&command));
                    }
                    Lost::Dropped => self.client = None,
                    Lost::Draining => {
                        self.client = None;
                        return Err(Unanswered::Gone { coming_back: true });
                    }
                    Lost::Answered(unanswered) => return Err(unanswered),
                },
            }
        }
        Err(self.gone(&command))
    }
}

/// What a request that failed on an open connection means.
pub(crate) enum Lost {
    /// The service closed the connection, as one that stops does: connect
    /// again once before it counts as gone.
    Dropped,
    /// The service drains to stop, as for an update or a restart, and took
    /// nothing: the same request goes to the service that starts next.
    Draining,
    /// The service answered, or this client could not read its answer.
    Answered(Unanswered),
}

/// How the command treats `error` from a request on an open connection.
/// Only a dropped connection or a draining service can mean the service is
/// going; an answer this client cannot read means it runs another build.
pub(crate) fn lost(error: RuntimeError) -> Lost {
    if is_draining(&error) {
        return Lost::Draining;
    }
    if is_connection_dropped(&error) {
        return Lost::Dropped;
    }
    Lost::Answered(match error {
        RuntimeError::Remote(error) => Unanswered::Refused(error),
        error @ (RuntimeError::Json(_) | RuntimeError::FrameTooLarge) => Unanswered::Failed(
            format!(
                "this quip cannot read the Quip service's answer ({error}); if Quip was \
                 updated, run quip restart so the service matches this quip"
            )
            .into(),
        ),
        error => Unanswered::Failed(Box::new(error)),
    })
}

/// The state that a refusal from a service older than this client stands
/// for: one that cannot read model requests is older than model installs,
/// and one that refuses this client's protocol is an older build, which may
/// well have them. `None` for any other refusal.
fn older_state(error: &ProtocolError, model: Option<&str>) -> Option<String> {
    if !refused_unread(error) || refused_as_older(error) {
        return None;
    }
    Some(match error.code {
        ErrorCode::VersionMismatch => older_build_state(model),
        _ => older_service_state(model),
    })
}

/// A refusal as the command reports it. A service older than this client
/// is a state with a next step.
fn refusal(error: ProtocolError, model: Option<&str>) -> Box<dyn Error> {
    if let Some(state) = older_state(&error, model) {
        return Box::new(CliExit::new(ExitCode::Blocked, state));
    }
    if refused_as_older(&error) {
        return Box::new(CliExit::new(ExitCode::Blocked, error.message));
    }
    let code = match error.code {
        ErrorCode::NotFound => ExitCode::NotFound,
        ErrorCode::InvalidRequest | ErrorCode::Conflict | ErrorCode::Busy => ExitCode::Blocked,
        _ => ExitCode::Error,
    };
    Box::new(CliExit::new(code, error.message))
}

/// A refusal of a pause or resume as the command reports it. The service
/// answered for its jobs already, so one that cannot read the command runs
/// model jobs but is older than pausing.
fn pause_refusal(error: ProtocolError, model: &str) -> Box<dyn Error> {
    if refused_unread(&error) && !refused_as_older(&error) {
        let state = match error.code {
            ErrorCode::VersionMismatch => older_build_state(Some(model)),
            _ => older_pause_state(),
        };
        return Box::new(CliExit::new(ExitCode::Blocked, state));
    }
    refusal(error, Some(model))
}

/// What the screen shows of a followed job: each new message as a line, and
/// the download or verification progress as the download display shows it.
pub(crate) struct Screen {
    new_display: Box<dyn FnMut(&'static str, u64) -> ProgressDisplay>,
    print: Box<dyn FnMut(&str)>,
    display: Option<(&'static str, ProgressDisplay)>,
    message: Option<String>,
}

impl Screen {
    fn terminal() -> Self {
        Self {
            new_display: Box::new(ProgressDisplay::new),
            print: Box::new(|line| eprintln!("{line}")),
            display: None,
            message: None,
        }
    }

    /// A screen whose lines all go to `lines`.
    #[cfg(test)]
    pub(crate) fn captured(lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        let printed = std::sync::Arc::clone(&lines);
        Self {
            new_display: Box::new(move |label, _| {
                ProgressDisplay::captured(label, std::sync::Arc::clone(&lines))
            }),
            print: Box::new(move |line| printed.lock().unwrap().push(line.to_owned())),
            display: None,
            message: None,
        }
    }

    fn show(&mut self, job: &ModelJob) {
        let label = match job.phase {
            ModelJobPhase::Downloading => Some("Download"),
            ModelJobPhase::Verifying => Some("Verify"),
            _ => None,
        };
        if let Some(label) = label
            && self
                .display
                .as_ref()
                .is_none_or(|(shown, _)| *shown != label)
        {
            self.close(true);
            self.display = Some((label, (self.new_display)(label, job.progress.total_bytes)));
        }
        if self.message.as_deref() != Some(job.message.as_str()) {
            self.message = Some(job.message.clone());
            self.line(&job.message);
        }
        if label.is_some()
            && let Some((_, display)) = &mut self.display
        {
            display.update(sample(job));
        }
    }

    fn line(&mut self, text: &str) {
        match &mut self.display {
            Some((_, display)) => display.println(text),
            None => (self.print)(text),
        }
    }

    fn close(&mut self, success: bool) {
        if let Some((_, display)) = self.display.take() {
            display.finish(success);
        }
    }
}

/// A job's progress as a download sample.
fn sample(job: &ModelJob) -> DownloadProgress {
    let progress = job.progress;
    let verifying = job.phase == ModelJobPhase::Verifying;
    DownloadProgress {
        total_bytes: progress.total_bytes,
        available_bytes: if verifying {
            progress.verified_bytes
        } else {
            progress.present_bytes
        },
        verified_bytes: progress.verified_bytes,
        transferred_bytes: 0,
        total_files: progress.total_files as usize,
        verified_files: progress.verified_files as usize,
        bytes_per_second: progress.bytes_per_second as f64,
        eta: progress.eta_seconds.map(Duration::from_secs),
        swarm: None,
    }
}

/// How following a job ended.
#[derive(Debug)]
pub(crate) enum Followed {
    /// The job finished, or is in a phase this client does not know.
    Ended(ModelJob),
    /// Ctrl-C: the job keeps running.
    Detached(ModelJob),
    /// The service went away and did not come back in time.
    ServiceGone(ModelJob),
}

/// Whether a follower stops at `phase`.
fn ends(phase: ModelJobPhase) -> bool {
    phase.is_finished() || phase == ModelJobPhase::Unknown
}

/// Poll `job` until it ends, showing it on `screen`. The first interrupt
/// stops following, also while a request waits for its answer; the job
/// keeps running.
pub(crate) async fn follow(
    service: &mut impl JobService,
    mut job: ModelJob,
    screen: &mut Screen,
    mut clock: impl Clock,
    mut interrupts: impl Interrupts,
) -> Result<Followed> {
    screen.show(&job);
    let mut gone_since: Option<Duration> = None;
    loop {
        // A job another client paused waits for a resume, not for this.
        if ends(job.phase) || job.phase == ModelJobPhase::Paused {
            screen.close(job.phase == ModelJobPhase::Installed);
            return Ok(Followed::Ended(job));
        }
        tokio::select! {
            biased;
            () = interrupts.next() => {
                screen.close(false);
                return Ok(Followed::Detached(job));
            }
            () = clock.sleep(POLL) => {}
        }
        let answer = tokio::select! {
            biased;
            () = interrupts.next() => {
                screen.close(false);
                return Ok(Followed::Detached(job));
            }
            answer = service.request(ModelCommand::Job { job: job.id }) => answer,
        };
        match answer {
            Ok(ModelReply::Job(next)) => {
                if gone_since.take().is_some() {
                    screen.line(BACK);
                }
                job = *next;
                screen.show(&job);
            }
            Ok(_) => {
                screen.close(false);
                return Err("the Quip service answered with something other than the job".into());
            }
            Err(Unanswered::Gone { coming_back }) => {
                let now = clock.now();
                let since = match gone_since {
                    Some(since) => since,
                    None => {
                        screen.line(RESTARTING);
                        *gone_since.insert(now)
                    }
                };
                let wait = if coming_back { RESTART_WAIT } else { GONE_WAIT };
                if now.saturating_sub(since) >= wait {
                    screen.close(false);
                    return Ok(Followed::ServiceGone(job));
                }
            }
            Err(Unanswered::Refused(error)) => {
                screen.close(false);
                return Err(refusal(error, Some(&job.model)));
            }
            Err(Unanswered::Failed(error)) => {
                screen.close(false);
                return Err(error);
            }
        }
    }
}

/// The job's message and next step, one per line.
fn summary(job: &ModelJob) -> String {
    match &job.next_step {
        Some(step) => format!("{}\n{step}", job.message),
        None => job.message.clone(),
    }
}

/// The exit code of a job that ended in `job.phase`.
pub(crate) fn exit_for(job: &ModelJob) -> ExitCode {
    match job.phase {
        ModelJobPhase::Installed => ExitCode::Ok,
        // No source this command may use could serve the files.
        ModelJobPhase::NeedsTerminal => ExitCode::Unreachable,
        // It continues only when resumed.
        ModelJobPhase::Paused => ExitCode::Blocked,
        ModelJobPhase::Failed => match job.failure.as_ref().map(|failure| failure.kind) {
            Some(
                ModelFailureKind::DiskSpace
                | ModelFailureKind::Storage
                | ModelFailureKind::Unsupported,
            ) => ExitCode::Blocked,
            _ => ExitCode::Error,
        },
        _ => ExitCode::Error,
    }
}

/// How `install` reports a followed job, as text and an exit code.
pub(crate) fn report(followed: &Followed) -> (ExitCode, String) {
    match followed {
        Followed::Ended(job) if job.phase == ModelJobPhase::Unknown => (
            ExitCode::Error,
            format!(
                "Model job {} is in a state this quip does not know: {} quip model jobs shows it.",
                job.id, job.message
            ),
        ),
        Followed::Ended(job) => (exit_for(job), summary(job)),
        Followed::Detached(job) => (
            ExitCode::CtrlC,
            format!(
                "Stopped following; model job {id} keeps running in the Quip service. quip \
                 model jobs shows it, and quip model cancel {id} stops it.",
                id = job.id
            ),
        ),
        Followed::ServiceGone(job) => (
            ExitCode::Unreachable,
            format!(
                "The Quip service is not running; model job {} continues when it starts \
                 again (quip start), and quip model jobs shows it.",
                job.id
            ),
        ),
    }
}

/// How asking the service for a job went.
#[derive(Debug)]
pub(crate) enum Started {
    Job(Box<ModelJob>),
    /// No Quip service answered. `waited` when one was restarting and did
    /// not come back in time.
    NoService {
        waited: bool,
    },
}

/// Start the job for `request`. A service that is restarting, or drains
/// to restart, is a state on `screen`: the same request goes again until
/// it is back, for as long as [`follow`] waits for a restart.
pub(crate) async fn start(
    service: &mut impl JobService,
    request: &ModelInstallRequest,
    screen: &mut Screen,
    mut clock: impl Clock,
) -> Result<Started> {
    let mut gone_since: Option<Duration> = None;
    loop {
        match service
            .request(ModelCommand::Install(request.clone()))
            .await
        {
            Ok(ModelReply::Job(job)) => {
                if gone_since.is_some() {
                    screen.line(BACK);
                }
                return Ok(Started::Job(job));
            }
            Ok(_) => {
                return Err(
                    "the Quip service answered an install with something other than a job".into(),
                );
            }
            Err(Unanswered::Gone { coming_back }) => {
                let now = clock.now();
                let since = match gone_since {
                    Some(since) => since,
                    None if !coming_back => return Ok(Started::NoService { waited: false }),
                    None => {
                        screen.line(RESTARTING_BEFORE_START);
                        *gone_since.insert(now)
                    }
                };
                let wait = if coming_back { RESTART_WAIT } else { GONE_WAIT };
                if now.saturating_sub(since) >= wait {
                    return Ok(Started::NoService { waited: true });
                }
                clock.sleep(POLL).await;
            }
            Err(Unanswered::Refused(error)) => return Err(refusal(error, Some(&request.model))),
            Err(Unanswered::Failed(error)) => return Err(error),
        }
    }
}

/// Check both the command-line fallback and the terminal transfer a
/// user can accept after the service has gone away.
pub(super) fn check_terminal_install(paths: &RuntimePaths) -> std::result::Result<(), CliExit> {
    // An interrupted drain can outlive the restart wait. It may still
    // hold the approval even before publication or after a failed start.
    match quip_runtime::service::drain_pending(paths) {
        Ok(false) => Ok(()),
        Ok(true) => Err(CliExit::new(
            ExitCode::Unreachable,
            "A drained update is pending. The operator with the original approval and proof must finish it before retrying the install.",
        )),
        Err(error) => Err(CliExit::new(
            ExitCode::Unreachable,
            format!(
                "Cannot check for a drained update ({error}). Run `quip doctor` before retrying the install."
            ),
        )),
    }
}

/// What `install` does when no service answered: download in this
/// terminal, or with `--detach`, which asked for the background, stop
/// with the state. The text says why.
pub(crate) fn without_service(
    paths: &RuntimePaths,
    waited: bool,
    detach: bool,
    entry: &CatalogEntry,
) -> std::result::Result<String, CliExit> {
    check_terminal_install(paths)?;
    let why = if waited {
        "The Quip service did not come back"
    } else {
        "No Quip service is running"
    };
    let (name, id) = (model_name(entry), entry.id);
    if detach {
        return Err(CliExit::new(
            ExitCode::Unreachable,
            format!(
                "{why}, so nothing can install {name} in the background; start it with quip \
                 start, or run quip model download {id} to download in this terminal."
            ),
        ));
    }
    Ok(format!("{why}, so {name} downloads in this terminal."))
}

async fn install(paths: &RuntimePaths, args: &ModelInstall) -> Result<()> {
    let Some(entry) = catalog_entry(&args.model) else {
        return Err(CliExit::new(
            ExitCode::NotFound,
            format!(
                "{} is not a curated model; quip model available lists them",
                args.model
            ),
        )
        .into());
    };
    let destination = args
        .destination
        .as_deref()
        .map(super::absolute)
        .transpose()?;
    let mut service = Service::new(paths);
    if let Some(destination) = &destination {
        service.check_destination(entry.id).await?;
        super::save_location(paths, entry, destination).await?;
    }
    let request = ModelInstallRequest {
        command_id: CommandId::new(),
        model: entry.id.into(),
    };
    let mut screen = Screen::terminal();
    let mut job = match start(&mut service, &request, &mut screen, SystemClock).await? {
        Started::Job(job) => *job,
        Started::NoService { waited } => {
            eprintln!("{}", without_service(paths, waited, args.detach, entry)?);
            let download = ModelAction::Download(ModelDownload {
                model: Some(entry.id.into()),
                model_flag: None,
                destination,
            });
            return super::run(&paths.config, Some(paths), Some(&download), false).await;
        }
    };
    if job.phase == ModelJobPhase::Paused {
        // The command asks for the model, so its paused job continues.
        eprintln!("Model job {} was paused; resuming it.", job.id);
        job = resume_for_install(&mut service, &job).await?;
    }
    if args.detach {
        println!(
            "Model job {id} is installing {name} in the Quip service.\nquip model jobs shows \
             it, and quip model cancel {id} stops it.",
            id = job.id,
            name = job.name
        );
        return Ok(());
    }
    eprintln!(
        "Model job {} installs {} in the Quip service; Ctrl-C stops following it, not the job.",
        job.id, job.name
    );
    let followed = follow(&mut service, job, &mut screen, SystemClock, CtrlC::new()).await?;
    match report(&followed) {
        (ExitCode::Ok, text) => {
            println!("{text}");
            Ok(())
        }
        (code, text) => Err(CliExit::new(code, text).into()),
    }
}

/// Whether the jobs come from a running service, its records, or nowhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Running,
    NotRunning,
    /// A timeout or a service transition left only the recorded jobs.
    Unanswered,
    /// The service is older than this client; the state says how.
    Older(String),
}

impl Source {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::NotRunning => "not_running",
            Self::Unanswered => "unanswered",
            Self::Older(_) => "older",
        }
    }

    /// What the listing says about where its jobs come from.
    fn note(&self) -> Option<String> {
        match self {
            Self::Running => None,
            Self::Unanswered => Some(
                "The Quip service did not answer in time. These are the jobs it recorded.".into(),
            ),
            Self::NotRunning => Some(
                "The Quip service is not running; these are the jobs it recorded, and the \
                 unfinished ones continue when it starts, a paused one once it is resumed."
                    .into(),
            ),
            Self::Older(state) => Some(state.clone()),
        }
    }
}

/// The service's jobs, newest first, or the recorded ones when it is
/// unavailable.
pub(crate) async fn listed(
    service: &mut impl JobService,
    paths: &RuntimePaths,
) -> Result<(Source, Vec<ModelJob>)> {
    match service
        .request(ModelCommand::Jobs {
            since_revision: None,
        })
        .await
    {
        Ok(ModelReply::Jobs(list)) => Ok((Source::Running, list.jobs)),
        Ok(_) => Err("the Quip service answered with something other than its jobs".into()),
        Err(Unanswered::Gone { coming_back }) => {
            let mut jobs = read_jobs(&paths.state)?;
            jobs.reverse();
            let source = if coming_back {
                Source::Unanswered
            } else {
                Source::NotRunning
            };
            Ok((source, jobs))
        }
        Err(Unanswered::Refused(error)) => match older_state(&error, None) {
            Some(state) => Ok((Source::Older(state), Vec::new())),
            None => Err(refusal(error, None)),
        },
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// The jobs `quip model list` and `available` show beside the models (design
/// section R.4): those that have not ended, newest first, from the service
/// at `paths` when it answers, which has a running job's progress, and from
/// its records otherwise. Nothing here is an error: the listing stands
/// without them.
pub(crate) async fn listing_jobs(paths: &RuntimePaths) -> ServiceJobs {
    let mut service = Service::new(paths);
    service.wait = LISTING_WAIT;
    listing_jobs_from(&mut service, paths).await
}

async fn listing_jobs_from(service: &mut impl JobService, paths: &RuntimePaths) -> ServiceJobs {
    let recorded = || {
        // Unreadable records are no jobs; `quip model jobs` says why.
        let mut jobs = read_jobs(&paths.state).unwrap_or_default();
        jobs.reverse();
        jobs
    };
    let (source, jobs) = match service
        .request(ModelCommand::Jobs {
            since_revision: None,
        })
        .await
    {
        Ok(ModelReply::Jobs(list)) => (JobSource::Running, list.jobs),
        Ok(_) => (
            JobSource::Unanswered("it answered with something other than its jobs".into()),
            recorded(),
        ),
        Err(Unanswered::Gone { coming_back: true }) => (
            JobSource::Unanswered("it may be busy or restarting".into()),
            recorded(),
        ),
        Err(Unanswered::Gone { coming_back: false }) => (JobSource::NotRunning, recorded()),
        Err(Unanswered::Refused(error)) => match older_state(&error, None) {
            Some(_) => (JobSource::Older, Vec::new()),
            None => (JobSource::Unanswered(error.message), recorded()),
        },
        Err(Unanswered::Failed(error)) => (JobSource::Unanswered(error.to_string()), recorded()),
    };
    ServiceJobs {
        source,
        jobs: jobs.into_iter().filter(|job| !ends(job.phase)).collect(),
    }
}

async fn jobs(paths: &RuntimePaths, listing: &ModelListing) -> Result<()> {
    let (source, jobs) = listed(&mut Service::new(paths), paths).await?;
    let written = write_jobs(&source, &jobs, listing.json, io::stdout().lock());
    // A reader that hangs up early, such as `head`, is not an error.
    match written {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

/// The listing: one JSON object, or each job's line with its message and
/// next step under it. Where the jobs come from goes first, or into the
/// object.
pub(crate) fn write_jobs(
    source: &Source,
    jobs: &[ModelJob],
    json: bool,
    mut output: impl Write,
) -> io::Result<()> {
    if json {
        let mut value = serde_json::json!({ "service": source.as_str(), "jobs": jobs });
        if let Some(note) = source.note() {
            value["message"] = note.into();
        }
        serde_json::to_writer_pretty(&mut output, &value)?;
        return writeln!(output);
    }
    if let Some(note) = source.note() {
        writeln!(output, "{note}")?;
    }
    if jobs.is_empty() {
        return writeln!(output, "No model jobs.");
    }
    for job in jobs {
        writeln!(
            output,
            "{}  {}  {}  {}",
            job.id,
            job.model,
            job.phase.as_str(),
            job.progress_line()
        )?;
        writeln!(output, "    {}", job.message)?;
        if let Some(step) = &job.next_step {
            writeln!(output, "    Next: {step}")?;
        }
    }
    Ok(())
}

/// The job `text` names: its ID, a unique start or end of one of at least
/// four characters, or a model with an unfinished job. An ID starts with
/// its creation time, so jobs of the same weeks share their first
/// characters; its last ones are random.
pub(crate) fn resolve<'a>(jobs: &'a [ModelJob], text: &str) -> Result<&'a ModelJob> {
    if let Some(job) = jobs.iter().find(|job| job.id.to_string() == text) {
        return Ok(job);
    }
    if catalog_entry(text).is_some() {
        // Newest first, so the latest unfinished job of the model.
        return jobs
            .iter()
            .find(|job| job.model == text && !ends(job.phase))
            .ok_or_else(|| {
                CliExit::new(
                    ExitCode::NotFound,
                    format!("{text} has no unfinished model job; quip model jobs lists them"),
                )
                .into()
            });
    }
    let matching: Vec<&ModelJob> = if text.len() >= 4 {
        jobs.iter()
            .filter(|job| {
                let id = job.id.to_string();
                id.starts_with(text) || id.ends_with(text)
            })
            .collect()
    } else {
        Vec::new()
    };
    match matching.as_slice() {
        [job] => Ok(job),
        [] => Err(CliExit::new(
            ExitCode::NotFound,
            format!("no model job matches {text}; quip model jobs lists them"),
        )
        .into()),
        _ => Err(CliExit::new(
            ExitCode::Usage,
            format!(
                "{text} matches {} model jobs; give more of the ID",
                matching.len()
            ),
        )
        .into()),
    }
}

/// The job `text` names among the running service's jobs. Without a
/// running service the command stops with `not_running`, which says what
/// that means for it.
async fn target_job(
    service: &mut impl JobService,
    paths: &RuntimePaths,
    text: &str,
    not_running: &str,
) -> Result<ModelJob> {
    let (source, jobs) = listed(service, paths).await?;
    match source {
        Source::Running => {}
        Source::NotRunning => {
            return Err(CliExit::new(ExitCode::Unreachable, not_running).into());
        }
        Source::Unanswered => {
            return Err(CliExit::new(
                ExitCode::Unreachable,
                "The Quip service did not answer in time. Try again when it is ready.",
            )
            .into());
        }
        Source::Older(state) => return Err(CliExit::new(ExitCode::Blocked, state).into()),
    }
    Ok(resolve(&jobs, text)?.clone())
}

/// Cancel the job `text` names, and say how it ended.
pub(crate) async fn cancel_job(
    service: &mut impl JobService,
    paths: &RuntimePaths,
    text: &str,
) -> Result<String> {
    let target = target_job(
        service,
        paths,
        text,
        "The Quip service is not running, so no model job runs; a queued job continues when it \
         starts. quip model jobs lists them.",
    )
    .await?;
    if ends(target.phase) {
        return Ok(format!(
            "Model job {} had already ended: {}",
            target.id, target.message
        ));
    }
    let job = match service
        .request(ModelCommand::Cancel { job: target.id })
        .await
    {
        Ok(ModelReply::Job(job)) => *job,
        Ok(_) => {
            return Err(
                "the Quip service answered a cancel with something other than a job".into(),
            );
        }
        Err(Unanswered::Gone { .. }) => {
            return Err(CliExit::new(
                ExitCode::Unreachable,
                format!(
                    "The Quip service stopped before it answered; quip model jobs shows whether \
                     job {} was cancelled.",
                    target.id
                ),
            )
            .into());
        }
        Err(Unanswered::Refused(error)) => return Err(refusal(error, Some(&target.model))),
        Err(Unanswered::Failed(error)) => return Err(error),
    };
    Ok(match job.phase {
        ModelJobPhase::Cancelled => summary(&job),
        phase if ends(phase) => format!(
            "Model job {} ended before the cancel: {}",
            job.id,
            summary(&job)
        ),
        _ => format!(
            "Model job {} is still stopping; quip model jobs shows when it has.",
            job.id
        ),
    })
}

async fn cancel(paths: &RuntimePaths, args: &ModelJobTarget) -> Result<()> {
    let text = cancel_job(&mut Service::new(paths), paths, &args.job).await?;
    println!("{text}");
    Ok(())
}

/// Pause the job `text` names, and say where it stopped.
pub(crate) async fn pause_job(
    service: &mut impl JobService,
    paths: &RuntimePaths,
    text: &str,
) -> Result<String> {
    let target = target_job(
        service,
        paths,
        text,
        "The Quip service is not running, so no model job runs; a queued job continues when it \
         starts, and quip model pause pauses it then. quip model jobs lists them.",
    )
    .await?;
    if ends(target.phase) {
        return Ok(format!(
            "Model job {} had already ended: {}",
            target.id, target.message
        ));
    }
    if target.phase == ModelJobPhase::Paused {
        return Ok(format!(
            "Model job {} is paused already: {}",
            target.id,
            summary(&target)
        ));
    }
    let job = match service
        .request(ModelCommand::Pause { job: target.id })
        .await
    {
        Ok(ModelReply::Job(job)) => *job,
        Ok(_) => {
            return Err("the Quip service answered a pause with something other than a job".into());
        }
        Err(Unanswered::Gone { .. }) => {
            return Err(CliExit::new(
                ExitCode::Unreachable,
                format!(
                    "The Quip service stopped before it answered; quip model jobs shows whether \
                     job {} was paused.",
                    target.id
                ),
            )
            .into());
        }
        Err(Unanswered::Refused(error)) => return Err(pause_refusal(error, &target.model)),
        Err(Unanswered::Failed(error)) => return Err(error),
    };
    Ok(match job.phase {
        ModelJobPhase::Paused => summary(&job),
        phase if ends(phase) => format!(
            "Model job {} ended before the pause: {}",
            job.id,
            summary(&job)
        ),
        _ => format!(
            "Model job {} is still pausing; quip model jobs shows when it has.",
            job.id
        ),
    })
}

async fn pause(paths: &RuntimePaths, args: &ModelJobTarget) -> Result<()> {
    let text = pause_job(&mut Service::new(paths), paths, &args.job).await?;
    println!("{text}");
    Ok(())
}

/// Resume the paused job `text` names, and say what it does now.
pub(crate) async fn resume_job(
    service: &mut impl JobService,
    paths: &RuntimePaths,
    text: &str,
) -> Result<String> {
    let target = target_job(
        service,
        paths,
        text,
        "The Quip service is not running, so no model job can continue; start it with quip \
         start, then run quip model resume again. quip model jobs lists the jobs.",
    )
    .await?;
    match target.phase {
        ModelJobPhase::Paused => {}
        ModelJobPhase::Installed => {
            return Ok(format!(
                "Model job {} had already ended: {}",
                target.id, target.message
            ));
        }
        phase if ends(phase) => {
            return Err(CliExit::new(
                ExitCode::Blocked,
                format!(
                    "Model job {id} had already ended, so it cannot continue: {message} quip \
                     model install {model} starts a new job, which continues from the files \
                     already downloaded.",
                    id = target.id,
                    message = target.message.trim_end(),
                    model = target.model,
                ),
            )
            .into());
        }
        phase => {
            return Ok(format!(
                "Model job {} is not paused; it is {}: {}",
                target.id,
                phase.as_str(),
                target.message
            ));
        }
    }
    let job = match service
        .request(ModelCommand::Resume { job: target.id })
        .await
    {
        Ok(ModelReply::Job(job)) => *job,
        Ok(_) => {
            return Err(
                "the Quip service answered a resume with something other than a job".into(),
            );
        }
        Err(Unanswered::Gone { .. }) => {
            return Err(CliExit::new(
                ExitCode::Unreachable,
                format!(
                    "The Quip service stopped before it answered; quip model jobs shows whether \
                     job {} continues.",
                    target.id
                ),
            )
            .into());
        }
        Err(Unanswered::Refused(error)) => return Err(pause_refusal(error, &target.model)),
        Err(Unanswered::Failed(error)) => return Err(error),
    };
    Ok(match job.phase {
        ModelJobPhase::Paused => format!("Model job {} is still paused: {}", job.id, summary(&job)),
        _ => format!(
            "Model job {id} continues: {message}\nquip model install {model} follows it, and \
             quip model pause {model} pauses it again.",
            id = job.id,
            message = job.message,
            model = job.model,
        ),
    })
}

async fn resume(paths: &RuntimePaths, args: &ModelJobTarget) -> Result<()> {
    let text = resume_job(&mut Service::new(paths), paths, &args.job).await?;
    println!("{text}");
    Ok(())
}

/// Resume `job`, which an install got back paused.
pub(crate) async fn resume_for_install(
    service: &mut impl JobService,
    job: &ModelJob,
) -> Result<ModelJob> {
    match service.request(ModelCommand::Resume { job: job.id }).await {
        Ok(ModelReply::Job(job)) => Ok(*job),
        Ok(_) => Err("the Quip service answered a resume with something other than a job".into()),
        Err(Unanswered::Gone { .. }) => Err(CliExit::new(
            ExitCode::Unreachable,
            format!(
                "The Quip service stopped before it resumed model job {}; the job stays paused, \
                 and quip model resume {} continues it once the service is back.",
                job.id, job.model
            ),
        )
        .into()),
        Err(Unanswered::Refused(error)) => Err(pause_refusal(error, &job.model)),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// The service's job that holds `model`'s lock: one of the model's that is
/// checking, downloading or verifying. `None` when the service does not
/// answer, or no job of it holds the lock.
pub(crate) async fn installing(service: &mut impl JobService, model: &str) -> Option<ModelJob> {
    let reply = service
        .request(ModelCommand::Jobs {
            since_revision: None,
        })
        .await;
    let Ok(ModelReply::Jobs(list)) = reply else {
        return None;
    };
    list.jobs.into_iter().find(|job| {
        job.model == model
            && matches!(
                job.phase,
                ModelJobPhase::Checking | ModelJobPhase::Downloading | ModelJobPhase::Verifying
            )
    })
}

/// What a command that needs `entry`'s lock says when another process
/// holds it: the service's job when one of its jobs does, with how to
/// follow or stop it, else another Quip process. Both exit 3.
pub(crate) fn lock_held(job: Option<&ModelJob>, entry: &CatalogEntry) -> CliExit {
    let name = model_name(entry);
    let text = match job {
        Some(job) => format!(
            "The Quip service is installing {name} as model job {id} ({phase}, {progress}); quip \
             model install {model} follows it, and quip model cancel {id} stops it and keeps \
             its files.",
            id = job.id,
            phase = job.phase.as_str(),
            progress = job.progress_line(),
            model = entry.id,
        ),
        None => format!(
            "Another Quip process is downloading {name} into its directory; run this again once \
             it has finished."
        ),
    };
    CliExit::new(ExitCode::Blocked, text)
}

/// [`lock_held`] for `entry`, asking the service at `paths`, when there is
/// one, which of its jobs holds the lock.
pub(crate) async fn lock_holder(paths: Option<&RuntimePaths>, entry: &CatalogEntry) -> CliExit {
    let job = match paths {
        Some(paths) => {
            tokio::time::timeout(HOLDER_WAIT, installing(&mut Service::new(paths), entry.id))
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    lock_held(job.as_ref(), entry)
}

/// `quip status`'s Models block (design section 6.4): unfinished installs
/// and failures the user can continue, newest first.
#[derive(Debug, PartialEq)]
pub(crate) struct StatusModels {
    /// `data.models`: the revision and the jobs as the protocol sends them.
    pub(crate) value: serde_json::Value,
    /// What a terminal shows: `Models:`, then each job's model, state and
    /// progress, with why it waits or stopped and its next step.
    pub(crate) lines: Vec<String>,
}

/// Only the newest job of each model can still need attention. A later
/// attempt supersedes a failure even if that attempt was cancelled.
fn status_jobs(list: &ModelJobList) -> Vec<&ModelJob> {
    let mut seen = std::collections::HashSet::new();
    list.jobs
        .iter()
        .filter(|job| seen.insert(job.model.as_str()))
        .filter(|job| match job.phase {
            ModelJobPhase::Failed => job
                .failure
                .as_ref()
                .is_some_and(|failure| failure.resumable),
            ModelJobPhase::NeedsTerminal => true,
            phase => !ends(phase),
        })
        .collect()
}

fn check_location(job: &ModelJob) -> bool {
    matches!(
        job.phase,
        ModelJobPhase::Failed | ModelJobPhase::NeedsTerminal
    )
}

fn status_lines(jobs: &[&ModelJob]) -> Vec<String> {
    let mut lines = Vec::new();
    for job in jobs {
        lines.push(crate::terminal_safe(&format!(
            "  {}  {}  {}",
            job.model,
            job.short_state(),
            job.progress_line()
        )));
        if matches!(
            job.phase,
            ModelJobPhase::Queued
                | ModelJobPhase::Paused
                | ModelJobPhase::Failed
                | ModelJobPhase::NeedsTerminal
        ) {
            lines.push(crate::terminal_safe(&format!("    {}", job.message)));
        }
        if let Some(step) = &job.next_step {
            lines.push(crate::terminal_safe(&format!("    Next: {step}")));
        }
    }
    lines
}

fn status_block(list: ModelJobList, obsolete: impl Fn(&ModelJob) -> bool) -> Option<StatusModels> {
    let mut jobs = status_jobs(&list);
    jobs.retain(|job| !check_location(job) || !obsolete(job));
    if jobs.is_empty() {
        return None;
    }
    let mut lines = vec!["Models:".to_owned()];
    lines.extend(status_lines(&jobs));
    Some(StatusModels {
        value: serde_json::json!({ "revision": list.revision, "jobs": jobs }),
        lines,
    })
}

/// [`status_block`] for the service `client` reaches. A service that does
/// not answer in time, or from before model jobs, has no block.
pub(crate) async fn status_models(
    client: &mut Client,
    paths: &RuntimePaths,
) -> Option<StatusModels> {
    let request = client.request(ClientAction::Models(Box::new(ModelCommand::Jobs {
        since_revision: None,
    })));
    let Ok(Ok(ServerResult::Models(reply))) = tokio::time::timeout(STATUS_WAIT, request).await
    else {
        return None;
    };
    match *reply {
        ModelReply::Jobs(list) => status_block(list, |job| {
            super::inventory::obsolete_failure(&paths.config, job)
        }),
        _ => None,
    }
}
