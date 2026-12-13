//! One-shot clients attach to daemon-owned turns. Dropping this client detaches.

mod status;

use crate::diagnostics::Failure;
use crate::exit::ExitCode;
use quip_runtime::chat_setup::{self, Diagnostic, PreparedSetup};
use quip_runtime::daemon_state::{
    DaemonTransition, DaemonWait, connect_once, is_connection_dropped, is_daemon_absent,
    is_draining,
};
use quip_runtime::prompt::UserPrompt;
use quip_runtime::rpc::JsonStream;
use quip_runtime::turn::{self, BlobChunks};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::*;
use status::{State, StatusLines};
use std::{
    error::Error,
    fmt,
    io::{self, IsTerminal, Write},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

pub use quip_runtime::turn::SessionSelection;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const PAGE_SIZE: u32 = 128;
/// How long print mode waits for the chat's project trust, which can wait
/// for a new chat's baseline and hash its folder's files.
const TRUST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Text,
    /// Quip's versioned --json records.
    Native,
    /// The session header and session events of --mode json.
    Session,
}

pub struct PrintOptions {
    pub selection: SessionSelection,
    pub prompt: UserPrompt,
    pub format: Format,
    /// Report waits on stderr even when it is not a terminal.
    pub verbose: bool,
    /// The model and tool flags, applied to the selected chat before the
    /// turn.
    pub setup: PreparedSetup,
}

#[derive(Debug)]
pub struct PrintExitError {
    state: Option<RunState>,
    reason: Option<String>,
    user_interrupt: bool,
    detached: bool,
}

impl PrintExitError {
    pub fn exit_code(&self) -> ExitCode {
        if self.user_interrupt {
            return ExitCode::CtrlC;
        }
        match self.state {
            Some(RunState::Completed) => ExitCode::Ok,
            Some(RunState::Paused) => ExitCode::Usage,
            Some(RunState::Blocked) => ExitCode::Blocked,
            Some(RunState::Interrupted) => ExitCode::Interrupted,
            Some(RunState::Cancelled) => ExitCode::Cancelled,
            Some(RunState::Running | RunState::Waiting) | None => ExitCode::Error,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(state: Option<RunState>, user_interrupt: bool) -> Self {
        Self {
            state,
            reason: None,
            user_interrupt,
            detached: false,
        }
    }

    fn from_run(run: &Run, user_interrupt: bool, detached: bool) -> Self {
        Self {
            state: Some(run.state),
            reason: run.reason.clone(),
            user_interrupt,
            detached,
        }
    }
}

impl fmt::Display for PrintExitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // An unusable provider names its code and guidance (EP §6.11).
        if !self.detached
            && let Some(unavailable) = self.reason.as_deref().and_then(ProviderUnavailable::parse)
        {
            write!(f, "provider unavailable ({})", unavailable.code)?;
            if !unavailable.guidance.is_empty() {
                write!(f, ": {}", unavailable.guidance)?;
            }
            return Ok(());
        }
        if self.detached {
            f.write_str("print client detached after interruption; the daemon retains the run and any pending cleanup")?;
        } else if let Some(state) = self.state {
            write!(f, "run ended in {state:?} state")?;
        } else {
            f.write_str("print client interrupted")?;
        }
        if let Some(reason) = &self.reason {
            write!(f, ": {reason}")?;
        }
        Ok(())
    }
}

impl Error for PrintExitError {}

pub async fn run(paths: RuntimePaths, options: PrintOptions) -> Result<()> {
    if options.prompt.text.trim().is_empty() && options.prompt.attachments.is_empty() {
        return Err("print mode requires a prompt or nonempty piped input".into());
    }
    options.prompt.validate_limits()?;
    let mut interrupts = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut output = Output::new()?;
    let native = options.format == Format::Native;
    let mut status = StatusLines::new(native, options.verbose, io::stderr().is_terminal());
    // An update or restart of the user service leaves no daemon for a
    // while; print mode waits for the next one, saying so.
    let mut client = tokio::select! {
        result = connect(&paths, &mut status, &mut output) => result?,
        _ = interrupts.recv() => return Err(before_turn_interrupt()),
    };
    // Print mode opens one chat, so it is the first and takes `--name`.
    // Selecting it refuses a chat whose stored directory is missing, and
    // clears an override the stored directory no longer needs, before the
    // flags change the chat.
    //
    // A daemon that drains to stop, or goes, before the turn is sent took
    // nothing this process needs to follow: the chat is selected and the
    // turn built again on the daemon that starts next. A new saved chat is
    // created by the same command, which a daemon that took it answers from
    // its receipt.
    let selection =
        turn::PreparedSelection::new(&paths, options.selection.clone(), &options.setup, true)
            .map_err(|error| selection_error(&paths, error))?;
    let run_id = RunId::new();
    let mut outage: Option<DaemonWait> = None;
    let mut warnings = Warnings::default();
    let Prepared {
        session,
        ephemeral,
        command,
        stream,
        notice,
    } = loop {
        let result = tokio::select! {
            result = select_and_prepare(&mut client, &paths, &selection, &options, run_id, &mut warnings) => Some(result),
            _ = interrupts.recv() => None,
        };
        // A saved tool selection replaced before an interrupt is told too,
        // ahead of the error.
        warnings.tell();
        let error = match result {
            Some(Ok(prepared)) => break prepared,
            Some(Err(error)) if is_outage(&error) => error,
            Some(Err(error)) => return Err(selection_error(&paths, error)),
            None => return Err(before_turn_interrupt()),
        };
        let wait = outage.get_or_insert_with(DaemonWait::default);
        client = tokio::select! {
            result = recover(&paths, wait, error, &mut status, &mut output) => result?,
            _ = interrupts.recv() => return Err(before_turn_interrupt()),
        };
    };
    if outage.take().is_some_and(|wait| wait.showed()) {
        status.report(Some(State::Reconnected), &mut output).await?;
    }
    // The upstream session format cannot record such a choice, so this case
    // has no upstream text.
    if !ephemeral && let turn::Directory::Override(cwd_override) = turn::directory(&session) {
        eprintln!(
            "Using working directory {} (stored directory is missing)",
            crate::terminal_safe(cwd_override)
        );
    }
    if let Some(notice) = notice {
        eprintln!("{notice}");
    }
    let private_scope = ephemeral.then_some(session.id);
    let command_id = command.id;
    let inspect = if ephemeral {
        format!("quip resume {}", session.id)
    } else {
        format!("quip run show {run_id}")
    };
    // While a capacity probe holds new turns, nothing is accepted, and the
    // same command goes again until the probe ends. A daemon that drains to
    // stop accepts nothing either, and one that went away may have taken
    // the command or not: the same command goes to the daemon that starts
    // next, which answers from its receipt if it was taken. An ephemeral
    // chat lives only in the daemon that stops, so it does not wait.
    let mut held = ProbeWait::default();
    let response = loop {
        let result = tokio::select! {
            result = turn::request(&mut client, ClientAction::StartTurn(Box::new(command.clone()))) => result,
            _ = interrupts.recv() => {
                let lease = RunLease { run_id, epoch: 1 };
                let result = tokio::select! {
                    result = request_pause(&paths, lease, private_scope) => result,
                    _ = interrupts.recv() => {
                        eprintln!("Turn acceptance and cancellation are unconfirmed for run {run_id} (command {command_id}); inspect `{inspect}`.");
                        return Err(before_turn_interrupt());
                    }
                };
                match result {
                    Ok(_) => eprintln!("Pause requested for possibly accepted run {run_id}; inspect `{inspect}` for cleanup status."),
                    Err(error) => eprintln!("Cancellation is unconfirmed for possibly accepted run {run_id} (command {command_id}): {error}. Inspect `{inspect}`."),
                }
                return Err(before_turn_interrupt());
            }
        };
        let error = match result {
            Ok(response) => {
                if outage.take().is_some_and(|wait| wait.showed()) {
                    status.report(Some(State::Reconnected), &mut output).await?;
                }
                break response;
            }
            Err(RuntimeError::Remote(error)) if is_probe_hold(&error) => {
                tokio::select! {
                    () = held.wait(&error) => {}
                    _ = interrupts.recv() => return Err(before_turn_interrupt()),
                }
                continue;
            }
            Err(error) if private_scope.is_none() && is_outage(&error) => error,
            Err(error) => return Err(error.into()),
        };
        let wait = outage.get_or_insert_with(DaemonWait::default);
        client = tokio::select! {
            result = recover(&paths, wait, error, &mut status, &mut output) => result?,
            _ = interrupts.recv() => {
                eprintln!("Turn acceptance is unconfirmed for run {run_id} (command {command_id}); inspect `{inspect}` once the daemon is back.");
                return Err(before_turn_interrupt());
            }
        };
    };
    let ServerResult::Command(receipt) = response else {
        return Err("daemon returned the wrong turn receipt".into());
    };
    let CommandResult::Run(run) = receipt.result else {
        return Err("daemon returned the wrong turn result".into());
    };
    let lease = run.lease();
    let mut progress = Progress {
        session_id: session.id,
        lease,
        run,
        after: receipt.first_event.saturating_sub(1),
        preview: None,
        output: Vec::new(),
        completed_barrier: None,
        completed_run: None,
        header_pending: native || stream.is_some(),
        stream,
        notices: Vec::new(),
        polled: false,
        wait: None,
    };
    let mut user_interrupt = false;
    loop {
        tokio::select! {
            biased;
            signal = interrupts.recv() => {
                if signal.is_none() {
                    return Err("interrupt signal stream closed".into());
                }
                if user_interrupt {
                    return Err(Box::new(PrintExitError::from_run(&progress.run, true, true)));
                }
                user_interrupt = true;
                // A cancelled exchange closes its socket. Use a new connection
                // and the original lease, never the epoch of a later resume.
                let pause = tokio::select! {
                    result = request_pause(&paths, lease, private_scope) => result,
                    _ = interrupts.recv() => {
                        eprintln!("Pause acknowledgement is unconfirmed for run {run_id}; inspect `{inspect}`.");
                        return Err(Box::new(PrintExitError::from_run(&progress.run, true, true)));
                    }
                };
                client = match pause {
                    Ok(bound) => bound,
                    Err(error) => {
                        eprintln!("Pause acknowledgement is unconfirmed for run {}: {error}", lease.run_id);
                        return Err(Box::new(PrintExitError::from_run(&progress.run, true, true)));
                    }
                };
                eprintln!("Pause requested for run {}; waiting for cleanup. Press Ctrl-C again to detach.", lease.run_id);
            }
            result = monitor(&mut client, &mut progress, &mut output, native, &mut status) => {
                // The daemon went away while the turn ran, as for an
                // update: follow the turn from the next daemon, from the
                // cursor already read.
                let error = match result {
                    Err(error) if private_scope.is_none() && !user_interrupt => match error.downcast::<RuntimeError>() {
                        Ok(error) if is_outage(&error) => *error,
                        Ok(error) => return Err(error as Box<dyn Error>),
                        Err(error) => return Err(error),
                    },
                    result => {
                        result.map_err(|error| observation_error(error, user_interrupt))?;
                        if progress.polled {
                            // A notice published after the last look is
                            // still shown; the daemon keeps a finished run's
                            // preview a while.
                            let last = poll_preview(&mut client, &mut progress, &mut output, native, false);
                            let _ = tokio::time::timeout(Duration::from_millis(500), last).await;
                        }
                        break;
                    }
                };
                let mut wait = DaemonWait::default();
                client = tokio::select! {
                    result = recover(&paths, &mut wait, error, &mut status, &mut output) => result?,
                    _ = interrupts.recv() => {
                        return Err(Box::new(PrintExitError::from_run(&progress.run, true, true)));
                    }
                };
                // A connection that dropped once and came straight back
                // showed no state, so there is nothing to say it ended.
                if wait.showed() {
                    status.report(Some(State::Reconnected), &mut output).await?;
                }
            }
        }
    }
    tokio::select! {
        result = finish(&mut client, &progress, &mut output, native, user_interrupt) => result.map_err(|error| observation_error(error, user_interrupt))?,
        _ = interrupts.recv() => {
            return Err(Box::new(PrintExitError::from_run(&progress.run, true, true)));
        }
    }
    if progress.run.state == RunState::Completed && !user_interrupt {
        Ok(())
    } else {
        Err(Box::new(PrintExitError::from_run(
            &progress.run,
            user_interrupt,
            false,
        )))
    }
}

/// Whether `error` says the daemon is gone or going: none listens, it
/// drains to stop, or it dropped the connection.
pub(crate) fn is_outage(error: &RuntimeError) -> bool {
    is_daemon_absent(error) || is_draining(error) || is_connection_dropped(error)
}

/// Where a launch step that runs before print mode's own connection, such
/// as the `--session` lookup, reports the daemon states it waits through:
/// as print mode reports its own, on stderr at a terminal or with
/// `--verbose`, and as `status` records in JSON mode, which then come
/// before every other record.
pub(crate) struct LaunchStatus(StatusLines);

impl LaunchStatus {
    pub(crate) fn new(json: bool, verbose: bool) -> Self {
        Self(StatusLines::new(json, verbose, io::stderr().is_terminal()))
    }

    /// No daemon answers, and its user service is doing `transition`.
    pub(crate) fn waiting(&mut self, transition: DaemonTransition) -> io::Result<()> {
        self.0.report_now(State::Daemon(transition))
    }

    /// A daemon answers again.
    pub(crate) fn reconnected(&mut self) -> io::Result<()> {
        self.0.report_now(State::Reconnected)
    }
}

/// Connects to the daemon, waiting while the user service updates,
/// restarts or starts it, and reporting each state it waits through. Once
/// the wait runs out, the error says what to do.
async fn connect(
    paths: &RuntimePaths,
    status: &mut StatusLines,
    output: &mut Output,
) -> Result<Client> {
    let error = match connect_once(paths).await {
        Ok(client) => return Ok(client),
        Err(error) if is_daemon_absent(&error) => error,
        Err(error) => return Err(crate::exit::connect_error(paths, error)),
    };
    let mut wait = DaemonWait::default();
    let client = recover(paths, &mut wait, error, status, output).await?;
    status.report(Some(State::Reconnected), output).await?;
    Ok(client)
}

/// Waits after `error` for a daemon to answer again, reporting each state
/// the wait passes through, and returns a new connection. The wait runs out
/// after the patience of the service's state since `wait` began, with the
/// connection error and what to do.
async fn recover(
    paths: &RuntimePaths,
    wait: &mut DaemonWait,
    mut error: RuntimeError,
    status: &mut StatusLines,
    output: &mut Output,
) -> Result<Client> {
    loop {
        let step = wait
            .failed(paths, error)
            .map_err(|unavailable| crate::exit::connect_error(paths, unavailable.into_runtime()))?;
        if let Some(state) = step.show {
            status.report(Some(State::Daemon(state)), output).await?;
        }
        tokio::time::sleep(step.delay).await;
        match connect_once(paths).await {
            Ok(client) => return Ok(client),
            Err(next) => error = next,
        }
    }
}

/// Waits between sends of a turn that a capacity probe holds, saying what
/// the probe is doing whenever that changes.
#[derive(Default)]
struct ProbeWait {
    sends: u32,
    shown: Option<String>,
}

impl ProbeWait {
    /// Show `hold` unless it was shown last, then wait 1, 2 and 4 seconds,
    /// and 5 seconds from then on.
    async fn wait(&mut self, hold: &ProtocolError) {
        let doing = hold
            .message
            .trim_end_matches("; retry the same command ID")
            .to_owned();
        if self.shown.as_ref() != Some(&doing) {
            eprintln!("quip: {doing}; the prompt is sent when it ends.");
            self.shown = Some(doing);
        }
        let seconds = match self.sends {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => 5,
        };
        self.sends = self.sends.saturating_add(1);
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
}

/// Send `action`, and again while a capacity probe holds new turns, as
/// `quip session prompt` and `quip run resume` do.
pub(super) async fn request_past_probe(
    client: &mut Client,
    action: ClientAction,
) -> std::result::Result<ServerResult, RuntimeError> {
    let mut held = ProbeWait::default();
    loop {
        match client.request(action.clone()).await {
            Err(RuntimeError::Remote(error)) if is_probe_hold(&error) => held.wait(&error).await,
            result => return result,
        }
    }
}

/// The upstream error for a chat whose stored directory `cwd` no longer exists. The
/// session file line names the journal, as `/session` does.
fn missing_directory(paths: &RuntimePaths, cwd: &str) -> Box<dyn Error> {
    match crate::process_cwd() {
        Ok(current) => Box::new(Failure::new(format!(
            "Stored session working directory does not exist: {}\nSession file: {}\nCurrent working directory: {}",
            cwd,
            paths.database().display(),
            current.display()
        ))),
        Err(error) => error,
    }
}

/// A selection's error, with the upstream text for a missing stored directory.
fn selection_error(paths: &RuntimePaths, error: RuntimeError) -> Box<dyn Error> {
    match error {
        RuntimeError::MissingStoredDirectory { cwd, .. } => missing_directory(paths, &cwd),
        error => error.into(),
    }
}

/// The stored directory of a resumed chat is checked before
/// the model flags resolve. When those fail, print mode looks the chat up and
/// reports a missing stored directory with no usable override in their
/// place. A chat that cannot be looked up, or that could run, leaves the
/// flags' error to be reported.
pub async fn check_stored_directory(paths: &RuntimePaths, session_id: SessionId) -> Result<()> {
    let Ok(mut client) = Client::connect(paths).await else {
        return Ok(());
    };
    match bind(&mut client, session_id).await {
        Ok((session, false)) if turn::directory(&session) == turn::Directory::Missing => {
            Err(missing_directory(paths, &session.cwd))
        }
        _ => Ok(()),
    }
}

fn before_turn_interrupt() -> Box<dyn Error> {
    Box::new(PrintExitError {
        state: None,
        reason: Some("client interrupted before a turn receipt was available".into()),
        user_interrupt: true,
        detached: false,
    })
}

fn observation_error(error: Box<dyn Error>, user_interrupt: bool) -> Box<dyn Error> {
    if user_interrupt {
        Box::new(PrintExitError {
            state: None,
            reason: Some(error.to_string()),
            user_interrupt: true,
            detached: true,
        })
    } else {
        error
    }
}

async fn request(client: &mut Client, action: ClientAction) -> Result<ServerResult> {
    Ok(turn::request(client, action).await?)
}

/// What print mode has before it sends the turn.
struct Prepared {
    session: Session,
    ephemeral: bool,
    command: CommandRequest,
    stream: Option<JsonStream>,
    /// The project trust notice for stderr.
    notice: Option<&'static str>,
}

/// The warnings applying the flags makes, each told on stderr once: a chat
/// selected again after the daemon went away can make one again.
#[derive(Default)]
struct Warnings {
    pending: Vec<Diagnostic>,
    told: Vec<Diagnostic>,
}

impl Warnings {
    /// Tells the pending warnings that were not told before.
    fn tell(&mut self) {
        let told = &self.told;
        self.pending.retain(|warning| !told.contains(warning));
        crate::diagnostics::print(&self.pending);
        self.told.append(&mut self.pending);
    }
}

/// Selects the chat, reads its project trust and builds its turn on
/// `client`, as one attempt that a daemon going away ends with its
/// connection error or its drain refusal.
async fn select_and_prepare(
    client: &mut Client,
    paths: &RuntimePaths,
    selection: &turn::PreparedSelection,
    options: &PrintOptions,
    run_id: RunId,
    warnings: &mut Warnings,
) -> std::result::Result<Prepared, RuntimeError> {
    let selected = turn::select_prepared(
        client,
        paths,
        selection,
        &options.setup,
        true,
        &mut warnings.pending,
    )
    .await;
    // A saved tool selection the flags replaced or the chat keeps is told on
    // stderr, which leaves stdout to the answer or the records. A selection
    // replaced before a later step failed is told too, ahead of the error.
    warnings.tell();
    let turn::SelectedSession { session, ephemeral } = selected?;
    // Project resources that will not start are named on stderr, unless
    // --approve or --no-approve decided them; stdout keeps only the answer.
    let notice = match options.setup.approve {
        Some(_) => None,
        None => tokio::time::timeout(
            TRUST_TIMEOUT,
            chat_setup::read_trust_notice(client, session.id),
        )
        .await
        .map_err(|_| {
            RuntimeError::State("daemon request timed out while reading project trust".into())
        })??,
    };
    let command = prepare_turn(client, &session, run_id, options.prompt.clone()).await?;
    let stream = if options.format == Format::Session {
        Some(JsonStream::prepare(client, &session).await?)
    } else {
        None
    };
    Ok(Prepared {
        session,
        ephemeral,
        command,
        stream,
        notice,
    })
}

/// Builds the turn as the terminal client would: a prompt naming one of its
/// built-in commands is sent as written, not expanded as a template. A
/// `/skill:` command whose skill cannot be read writes the daemon's message
/// to stderr.
pub(super) async fn prepare_turn(
    client: &mut Client,
    session: &Session,
    run_id: RunId,
    prompt: UserPrompt,
) -> std::result::Result<CommandRequest, RuntimeError> {
    turn::prepare_turn(
        client,
        session,
        run_id,
        prompt,
        quip_tui::prompt_template_name,
        |message| eprintln!("{message}"),
    )
    .await
}

struct Progress {
    session_id: SessionId,
    lease: RunLease,
    run: Run,
    after: EventSequence,
    preview: Option<PreviewCursor>,
    output: Vec<ContentBlock>,
    completed_barrier: Option<EventSequence>,
    completed_run: Option<Run>,
    header_pending: bool,
    stream: Option<JsonStream>,
    /// The provider notices already shown (CP §3.4), each once.
    notices: Vec<String>,
    /// Whether a preview was asked for while the run was running.
    polled: bool,
    /// What the run waits for before its model request, from its latest
    /// preview.
    wait: Option<TurnWait>,
}

fn settled(state: RunState) -> bool {
    !matches!(state, RunState::Running | RunState::Waiting)
}

async fn monitor(
    client: &mut Client,
    progress: &mut Progress,
    output: &mut Output,
    json: bool,
    status: &mut StatusLines,
) -> Result<()> {
    // The first interrupt cancels this future. A submitted batch belongs
    // to the writer until it acknowledges every record, including the last.
    output.flush().await?;
    if progress.header_pending {
        progress.header_pending = false;
        let header = match &progress.stream {
            Some(stream) => stream.header(),
            None => serde_json::json!({
                "version":1,"type":"session_start","session_id":progress.session_id,
                "run_id":progress.run.id,"lease":progress.lease,
            }),
        };
        output.json(header).await?;
    }
    // A signal can interrupt a JSON write after its terminal event was already
    // applied. Reattachment must finish that attempt, even if another client has
    // since resumed this RunId with a new fencing epoch.
    if settled(progress.run.state) {
        return Ok(());
    }
    if progress.stream.is_some() {
        return monitor_session(client, progress, output, status).await;
    }
    loop {
        let ServerResult::Events(events) = request(
            client,
            ClientAction::ReadEvents {
                after: progress.after,
                limit: PAGE_SIZE,
            },
        )
        .await?
        else {
            return Err("daemon returned the wrong event page".into());
        };
        let empty = events.is_empty();
        for event in events {
            if event.sequence <= progress.after {
                return Err("daemon event cursor did not advance".into());
            }
            if event.session_id != progress.session_id {
                progress.after = event.sequence;
                continue;
            }
            progress.after = event.sequence;
            match &event.event {
                Event::NodeAppended { node, .. } if node.branch_id == progress.run.branch_id => {
                    match &node.payload {
                        NodePayload::Message(message) if message.role == Role::Assistant => {
                            if message
                                .content
                                .iter()
                                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
                            {
                                progress.output.clear();
                            } else {
                                progress.output = message.content.clone();
                            }
                        }
                        NodePayload::InterruptedAssistant {
                            run_id, content, ..
                        } if *run_id == progress.run.id => progress.output = content.clone(),
                        _ => {}
                    }
                }
                Event::RunChanged(run) if run.id == progress.run.id => progress.run = run.clone(),
                _ => {}
            }
            if json {
                output.json(serde_json::json!({"version":1,"type":"event","run_id":progress.run.id,"event":event})).await?;
            }
            if settled(progress.run.state) {
                return Ok(());
            }
        }
        if let Some(barrier) = progress.completed_barrier {
            if progress.after >= barrier {
                progress.run = progress
                    .completed_run
                    .take()
                    .ok_or("missing completed run snapshot")?;
                return Ok(());
            }
            if empty {
                return Err("daemon omitted events before its completion cursor".into());
            }
        }
        if progress.completed_barrier.is_none() {
            let ServerResult::Run(run) = request(
                client,
                ClientAction::GetRun {
                    run_id: progress.run.id,
                },
            )
            .await?
            else {
                return Err("daemon returned the wrong run response".into());
            };
            if settled(run.state) {
                let ServerResult::Status { last_event, .. } =
                    request(client, ClientAction::Status).await?
                else {
                    return Err("daemon returned the wrong status response".into());
                };
                progress.completed_barrier = Some(last_event);
                if progress.after >= last_event {
                    progress.run = run;
                    return Ok(());
                }
                progress.completed_run = Some(run);
                continue;
            }
            // Previews are read in every mode: a provider notice is shown
            // whatever the output (CP §3.4).
            progress.polled = true;
            poll_preview(client, progress, output, json, true).await?;
            if status.follows_turn() {
                let state = State::of_turn(&progress.run, progress.wait);
                status.report(state, output).await?;
            }
        }
        if empty {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Read a session's preview and journal together. A separate preview poll
/// can return a later generation before its intervening tool events.
async fn monitor_session(
    client: &mut Client,
    progress: &mut Progress,
    output: &mut Output,
    status: &mut StatusLines,
) -> Result<()> {
    loop {
        let action = ClientAction::WaitEvents {
            session_id: progress.session_id,
            after: progress.after,
            limit: PAGE_SIZE,
            preview: Some(PreviewWatch {
                run_id: progress.run.id,
                after: progress.preview.clone(),
            }),
            wait_ms: 1_000,
        };
        let ServerResult::EventWait(wait) = request(client, action).await? else {
            return Err("daemon returned the wrong session event page".into());
        };
        progress.polled = true;
        for event in wait.events {
            if event.sequence <= progress.after || event.session_id != progress.session_id {
                return Err("daemon returned an invalid session event".into());
            }
            let stream = progress.stream.as_mut().expect("session output");
            let records = stream.event(client, &event).await?;
            progress.after = event.sequence;
            if let Event::RunChanged(run) = event.event
                && run.id == progress.run.id
            {
                progress.run = run;
            }
            output.records(records).await?;
            if settled(progress.run.state) {
                show_preview(wait.preview, progress, output, false, false).await?;
                return Ok(());
            }
        }
        if progress.after >= wait.session_head {
            progress.after = wait.head.max(progress.after);
            show_preview(wait.preview, progress, output, false, true).await?;
        }
        if status.follows_turn() {
            status
                .report(State::of_turn(&progress.run, progress.wait), output)
                .await?;
        }
    }
}

/// Asks for the run's live preview and keeps what the run waits for from a
/// new one: in JSON mode it is a `preview` record when `emit_preview`, and
/// in every mode each provider notice it carries is shown once, as a
/// `notice` record in JSON mode and a `Warning:` line on stderr in print
/// mode (CP §3.4).
async fn poll_preview(
    client: &mut Client,
    progress: &mut Progress,
    output: &mut Output,
    json: bool,
    emit_preview: bool,
) -> Result<()> {
    let ServerResult::TurnPreview(preview) = request(
        client,
        ClientAction::GetTurnPreview {
            run_id: progress.run.id,
            after: progress.preview.clone(),
        },
    )
    .await?
    else {
        return Err("daemon returned the wrong preview response".into());
    };
    show_preview(preview, progress, output, json, emit_preview).await
}

async fn show_preview(
    preview: Option<TurnPreview>,
    progress: &mut Progress,
    output: &mut Output,
    json: bool,
    emit_preview: bool,
) -> Result<()> {
    let Some(preview) = preview.filter(|preview| preview.lease == progress.lease) else {
        return Ok(());
    };
    progress.preview = Some(PreviewCursor {
        stream_id: preview.stream_id.clone(),
        revision: preview.revision,
    });
    progress.wait = (preview.phase == TurnPhase::WaitingForModel)
        .then_some(preview.wait)
        .flatten();
    if emit_preview && let Some(stream) = &mut progress.stream {
        output
            .records(stream.preview(&preview, progress.after))
            .await?;
    }
    if json && emit_preview {
        output.json(serde_json::json!({"version":1,"type":"preview","run_id":progress.run.id,"preview":preview})).await?;
    }
    for notice in &preview.notices {
        if progress.notices.contains(notice) {
            continue;
        }
        progress.notices.push(notice.clone());
        if json {
            output
                .json(serde_json::json!({"version":1,"type":"notice","run_id":progress.run.id,"text":notice}))
                .await?;
        } else {
            eprintln!("Warning: {notice}");
        }
    }
    Ok(())
}

pub(super) async fn bind(client: &mut Client, session_id: SessionId) -> Result<(Session, bool)> {
    Ok(turn::bind_session(client, session_id).await?)
}

async fn connect_for_pause(
    paths: &RuntimePaths,
    private_scope: Option<SessionId>,
) -> Result<Client> {
    let mut client = crate::exit::connect(paths).await?;
    if let Some(id) = private_scope
        && !bind(&mut client, id).await?.1
    {
        return Err("ephemeral session is unavailable".into());
    }
    Ok(client)
}

async fn request_pause(
    paths: &RuntimePaths,
    lease: RunLease,
    private_scope: Option<SessionId>,
) -> Result<Client> {
    let command = CommandRequest::new(Command::RequestRunPause { lease });
    let mut last_error = None;
    for _ in 0..3 {
        match connect_for_pause(paths, private_scope).await {
            Ok(mut client) => match request(
                &mut client,
                ClientAction::CancelTurn(Box::new(command.clone())),
            )
            .await
            {
                Ok(ServerResult::Command(_)) => return Ok(client),
                Ok(_) => return Err("daemon returned the wrong pause receipt".into()),
                Err(error)
                    if error.downcast_ref::<RuntimeError>().is_some_and(|error| {
                        matches!(
                            error,
                            RuntimeError::Remote(ProtocolError {
                                code: ErrorCode::Conflict,
                                ..
                            })
                        )
                    }) =>
                {
                    // Completion, a prior pause, or a later resumed epoch wins
                    // this race. Never cancel a different executor epoch.
                    return Ok(client);
                }
                Err(error) => last_error = Some(error),
            },
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| "pause request failed".into()))
}

async fn finish(
    client: &mut Client,
    progress: &Progress,
    output: &mut Output,
    json: bool,
    user_interrupt: bool,
) -> Result<()> {
    if progress.stream.is_some() {
        return Ok(());
    }
    if json {
        // A typed error before the end of a run that an unusable provider
        // blocked (EP §6.11).
        if progress.run.state == RunState::Blocked
            && let Some(unavailable) = progress
                .run
                .reason
                .as_deref()
                .and_then(ProviderUnavailable::parse)
        {
            output
                .json(serde_json::json!({
                    "version": 1,
                    "type": "error",
                    "run_id": progress.run.id,
                    "error": "provider_unavailable",
                    "code": unavailable.code,
                    "guidance": unavailable.guidance,
                }))
                .await?;
        }
        return output.json(serde_json::json!({"version":1,"type":"run_end","run_id":progress.run.id,"run":progress.run,"user_interrupt":user_interrupt})).await;
    }
    let mut wrote = false;
    let mut newline = false;
    for block in &progress.output {
        match block {
            ContentBlock::Text { text, .. } => {
                if !text.is_empty() {
                    output.bytes(text.as_bytes().to_vec()).await?;
                    wrote = true;
                    newline = text.ends_with('\n');
                }
            }
            ContentBlock::TextBlob {
                source,
                kind: TextBlobKind::Text,
                ..
            } => {
                let mut chunks = BlobChunks::new(source.clone());
                while let Some(bytes) = chunks.next(client).await? {
                    newline = bytes.last() == Some(&b'\n');
                    output.bytes(bytes).await?;
                    wrote = true;
                }
            }
            _ => {}
        }
    }
    if wrote && !newline {
        output.bytes(vec![b'\n']).await?;
    }
    Ok(())
}

struct WriteTask {
    bytes: Vec<u8>,
    reply: oneshot::Sender<io::Result<()>>,
}

/// A slow pipe holds at most one event batch. A dedicated thread avoids
/// keeping Tokio's blocking pool alive indefinitely after client interruption.
struct Output {
    sender: mpsc::Sender<WriteTask>,
    pending: Option<oneshot::Receiver<io::Result<()>>>,
}

impl Output {
    fn new() -> io::Result<Self> {
        let (sender, mut receiver) = mpsc::channel::<WriteTask>(1);
        std::thread::Builder::new()
            .name("quip-print".into())
            .spawn(move || {
                let stdout = io::stdout();
                let mut stdout = stdout.lock();
                while let Some(task) = receiver.blocking_recv() {
                    let result = stdout.write_all(&task.bytes).and_then(|()| stdout.flush());
                    let failed = result.is_err();
                    let _ = task.reply.send(result);
                    if failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            sender,
            pending: None,
        })
    }

    async fn flush(&mut self) -> Result<()> {
        if let Some(result) = &mut self.pending {
            result.await.map_err(|_| "stdout writer stopped")??;
            self.pending = None;
        }
        Ok(())
    }

    async fn bytes(&mut self, bytes: Vec<u8>) -> Result<()> {
        self.flush().await?;
        let (reply, result) = oneshot::channel();
        // Only one write may be outstanding. Submit and remember its
        // acknowledgement without a cancellation point between them.
        self.sender
            .try_send(WriteTask { bytes, reply })
            .map_err(|_| "stdout writer stopped")?;
        self.pending = Some(result);
        self.flush().await
    }

    async fn records(&mut self, records: Vec<serde_json::Value>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::new();
        for record in records {
            serde_json::to_writer(&mut bytes, &record)?;
            bytes.push(b'\n');
        }
        self.bytes(bytes).await
    }

    async fn json(&mut self, value: serde_json::Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.bytes(bytes).await
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn interrupt_during_a_stalled_write_keeps_the_whole_terminal_batch() {
        let (sender, mut receiver) = mpsc::channel(1);
        let mut output = Output {
            sender,
            pending: None,
        };
        let records = vec![json!({"type":"agent_end"}), json!({"type":"agent_settled"})];
        // As in the signal branch, drop the pending monitor future with
        // the writer holding a partial record and the run already settled.
        let task = tokio::select! {
            result = output.records(records.clone()) => panic!("early write {result:?}"),
            task = receiver.recv() => task.unwrap(),
        };
        assert!(output.pending.is_some());
        let mut lines = task.bytes.split(|byte| *byte == b'\n');
        for record in records {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(lines.next().unwrap()).unwrap(),
                record
            );
        }
        assert_eq!(lines.next(), Some(&[][..]));
        assert!(lines.next().is_none());
        task.reply.send(Ok(())).unwrap();
        output.flush().await.unwrap();
        assert!(output.pending.is_none());
        assert!(receiver.try_recv().is_err());
    }
}
