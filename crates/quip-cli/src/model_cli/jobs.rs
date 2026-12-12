//! `quip model install`, `quip model jobs` and `quip model cancel`: the Quip
//! service's model install jobs (model-install MIA2).
//!
//! `install` asks the service to download and verify a curated model, then
//! follows the job by polling it, with the download progress display on a
//! terminal. Ctrl-C stops following and leaves the job running. Without a
//! running service the model downloads in this terminal, as `quip model
//! download` does. A service from before model jobs answers with a refusal
//! it could not read the request, shown as the state that it is older.

use super::{ModelAction, ModelCancel, ModelDownload, ModelInstall, ModelListing, model_name};
use crate::{
    asset_download::ProgressDisplay,
    exit::{CliExit, ExitCode, connect_error, is_no_daemon},
    probe_cli::{Clock, CtrlC, Interrupts, SystemClock},
};
use quip_models::{catalog::catalog_entry, download::DownloadProgress};
use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    daemon_state::{DaemonTransition, daemon_transition},
    models::read_jobs,
    refused_as_older, refused_unread,
};
use quip_types::{
    ClientAction, CommandId, ErrorCode, ModelCommand, ModelFailureKind, ModelInstallRequest,
    ModelJob, ModelJobPhase, ModelReply, ProtocolError, ServerResult, models::older_service_state,
};
use std::{
    error::Error,
    future::Future,
    io::{self, Write},
    time::Duration,
};

#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// How often a followed job is asked for.
const POLL: Duration = Duration::from_millis(500);
/// How long a follower waits for a service its manager is starting again.
const RESTART_WAIT: Duration = Duration::from_secs(120);
/// How long it waits for a service nothing is known to start again.
const GONE_WAIT: Duration = Duration::from_secs(10);

const RESTARTING: &str = "The Quip service is restarting; the download continues when it is back.";

/// Run `quip model install`, `jobs` or `cancel`.
pub(crate) async fn run(paths: &RuntimePaths, action: &ModelAction) -> Result<()> {
    match action {
        ModelAction::Install(args) => install(paths, args).await,
        ModelAction::Jobs(listing) => jobs(paths, listing).await,
        ModelAction::Cancel(args) => cancel(paths, args).await,
        ModelAction::Download(_) | ModelAction::List(_) | ModelAction::Available(_) => {
            unreachable!("handled without the service")
        }
    }
}

/// Why the service did not answer a request.
pub(crate) enum Unanswered {
    /// No Quip service answered: none runs, or it is restarting.
    /// `coming_back` when its service manager is starting it again.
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
}

impl<'a> Service<'a> {
    fn new(paths: &'a RuntimePaths) -> Self {
        Self {
            paths,
            client: None,
        }
    }

    fn gone(&self) -> Unanswered {
        Unanswered::Gone {
            coming_back: matches!(
                daemon_transition(self.paths),
                DaemonTransition::Updating { .. }
                    | DaemonTransition::Restarting
                    | DaemonTransition::Starting
            ),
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
                    Err(error) if is_no_daemon(&error) => return Err(self.gone()),
                    Err(error) => return Err(Unanswered::Failed(connect_error(self.paths, error))),
                },
            };
            match client
                .request(ClientAction::Models(Box::new(command.clone())))
                .await
            {
                Ok(ServerResult::Models(reply)) => return Ok(*reply),
                Ok(_) => {
                    return Err(Unanswered::Failed(
                        "the Quip service answered a model request with something else".into(),
                    ));
                }
                Err(RuntimeError::Remote(error)) => return Err(Unanswered::Refused(error)),
                Err(_) => self.client = None,
            }
        }
        Err(self.gone())
    }
}

/// A refusal as the command reports it. A service that could not read the
/// request is older than model jobs, which is a state with a next step.
fn refusal(error: ProtocolError, model: Option<&str>) -> Box<dyn Error> {
    if refused_as_older(&error) {
        return Box::new(CliExit::new(ExitCode::Blocked, error.message));
    }
    if refused_unread(&error) {
        return Box::new(CliExit::new(ExitCode::Blocked, older_service_state(model)));
    }
    let code = match error.code {
        ErrorCode::NotFound => ExitCode::NotFound,
        ErrorCode::InvalidRequest | ErrorCode::Conflict | ErrorCode::Busy => ExitCode::Blocked,
        _ => ExitCode::Error,
    };
    Box::new(CliExit::new(code, error.message))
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
/// stops following; the job keeps running.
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
        if ends(job.phase) {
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
        match service.request(ModelCommand::Job { job: job.id }).await {
            Ok(ModelReply::Job(next)) => {
                if gone_since.take().is_some() {
                    screen.line("The Quip service is back.");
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

/// Start the job for `request`. `None` when no service is running.
pub(crate) async fn start(
    service: &mut impl JobService,
    request: &ModelInstallRequest,
) -> Result<Option<ModelJob>> {
    match service
        .request(ModelCommand::Install(request.clone()))
        .await
    {
        Ok(ModelReply::Job(job)) => Ok(Some(*job)),
        Ok(_) => Err("the Quip service answered an install with something other than a job".into()),
        Err(Unanswered::Gone { .. }) => Ok(None),
        Err(Unanswered::Refused(error)) => Err(refusal(error, Some(&request.model))),
        Err(Unanswered::Failed(error)) => Err(error),
    }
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
    let request = ModelInstallRequest {
        command_id: CommandId::new(),
        model: entry.id.into(),
        destination: destination.clone(),
    };
    let mut service = Service::new(paths);
    let Some(job) = start(&mut service, &request).await? else {
        eprintln!(
            "The Quip service is not running, so {} downloads in this terminal.",
            model_name(entry)
        );
        let download = ModelAction::Download(ModelDownload {
            model: Some(entry.id.into()),
            model_flag: None,
            destination,
        });
        return super::run(&paths.config, &download).await;
    };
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
    let followed = follow(
        &mut service,
        job,
        &mut Screen::terminal(),
        SystemClock,
        CtrlC::new(),
    )
    .await?;
    match report(&followed) {
        (ExitCode::Ok, text) => {
            println!("{text}");
            Ok(())
        }
        (code, text) => Err(CliExit::new(code, text).into()),
    }
}

/// Whether the jobs come from a running service, its records, or nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Running,
    NotRunning,
    Older,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::NotRunning => "not_running",
            Self::Older => "older",
        }
    }

    /// What the listing says about where its jobs come from.
    fn note(self) -> Option<String> {
        match self {
            Self::Running => None,
            Self::NotRunning => Some(
                "The Quip service is not running; these are the jobs it recorded, and the \
                 unfinished ones continue when it starts."
                    .into(),
            ),
            Self::Older => Some(older_service_state(None)),
        }
    }
}

/// The service's jobs, newest first, or the recorded ones when it is not
/// running.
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
        Err(Unanswered::Gone { .. }) => {
            let mut jobs = read_jobs(&paths.state)?;
            jobs.reverse();
            Ok((Source::NotRunning, jobs))
        }
        Err(Unanswered::Refused(error)) if refused_unread(&error) && !refused_as_older(&error) => {
            Ok((Source::Older, Vec::new()))
        }
        Err(Unanswered::Refused(error)) => Err(refusal(error, None)),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

async fn jobs(paths: &RuntimePaths, listing: &ModelListing) -> Result<()> {
    let (source, jobs) = listed(&mut Service::new(paths), paths).await?;
    let written = write_jobs(source, &jobs, listing.json, io::stdout().lock());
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
    source: Source,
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

/// The job `text` names: its ID, the start of one, or a model with an
/// unfinished job.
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
            .filter(|job| job.id.to_string().starts_with(text))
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

/// Cancel the job `text` names, and say how it ended.
pub(crate) async fn cancel_job(
    service: &mut impl JobService,
    paths: &RuntimePaths,
    text: &str,
) -> Result<String> {
    let (source, jobs) = listed(service, paths).await?;
    match source {
        Source::Running => {}
        Source::NotRunning => {
            return Err(CliExit::new(
                ExitCode::Unreachable,
                "The Quip service is not running, so no model job runs; a queued job continues \
                 when it starts. quip model jobs lists them.",
            )
            .into());
        }
        Source::Older => {
            return Err(CliExit::new(ExitCode::Blocked, older_service_state(None)).into());
        }
    }
    let target = resolve(&jobs, text)?;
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

async fn cancel(paths: &RuntimePaths, args: &ModelCancel) -> Result<()> {
    let text = cancel_job(&mut Service::new(paths), paths, &args.job).await?;
    println!("{text}");
    Ok(())
}
