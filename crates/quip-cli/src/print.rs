//! One-shot clients attach to daemon-owned turns. Dropping this client detaches.

use crate::diagnostics::Failure;
use crate::exit::ExitCode;
use quip_runtime::chat_setup::{self, PreparedSetup};
use quip_runtime::prompt::UserPrompt;
use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths};
use quip_types::*;
use std::{
    error::Error,
    fmt,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const PAGE_SIZE: u32 = 128;

pub enum SessionSelection {
    New { cwd: PathBuf, ephemeral: bool },
    Existing(SessionId),
    Continue { cwd: PathBuf },
}

pub struct PrintOptions {
    pub selection: SessionSelection,
    pub prompt: UserPrompt,
    pub json: bool,
    /// The model flags, applied to the selected chat before the turn.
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
    let mut client = tokio::select! {
        result = crate::exit::connect(&paths) => result?,
        _ = interrupts.recv() => return Err(before_turn_interrupt()),
    };
    let (session, ephemeral) = tokio::select! {
        result = select_session(&mut client, &paths, options.selection) => result?,
        _ = interrupts.recv() => return Err(before_turn_interrupt()),
    };
    // Pi has no stored directory for an in-memory chat.
    if !ephemeral {
        match directory(&session) {
            Directory::Stored {
                stale_override: false,
            } => {}
            // Pi runs a chat in its stored directory whenever that exists,
            // so the override an earlier "Continue in" left is cleared, as
            // the terminal client clears it when it attaches.
            Directory::Stored {
                stale_override: true,
            } => tokio::select! {
                result = clear_override(&mut client, &session) => result?,
                _ = interrupts.recv() => return Err(before_turn_interrupt()),
            },
            // Pi cannot record such a choice, so this case has no Pi text.
            Directory::Override(cwd_override) => eprintln!(
                "Using working directory {} (stored directory is missing)",
                crate::terminal_safe(cwd_override)
            ),
            Directory::Missing => return Err(missing_directory(&paths, &session)),
        }
    }
    tokio::select! {
        result = apply_setup(&mut client, session.id, &options.setup) => result?,
        _ = interrupts.recv() => return Err(before_turn_interrupt()),
    };
    let private_scope = ephemeral.then_some(session.id);
    let run_id = RunId::new();
    let command = tokio::select! {
        result = prepare_turn(&mut client, &session, run_id, options.prompt) => result?,
        _ = interrupts.recv() => return Err(before_turn_interrupt()),
    };
    let command_id = command.id;
    let inspect = if ephemeral {
        format!("quip resume {}", session.id)
    } else {
        format!("quip run show {run_id}")
    };
    let response = tokio::select! {
        result = request(&mut client, ClientAction::StartTurn(Box::new(command))) => result?,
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
        header_pending: options.json,
    };
    let mut output = Output::new()?;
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
            result = monitor(&mut client, &mut progress, &mut output, options.json) => {
                result.map_err(|error| observation_error(error, user_interrupt))?;
                break;
            }
        }
    }
    tokio::select! {
        result = finish(&mut client, &progress, &mut output, options.json, user_interrupt) => result.map_err(|error| observation_error(error, user_interrupt))?,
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

/// Where print mode runs a persistent chat. Pi runs a chat in its stored
/// directory and stops print mode when that no longer exists. A chat that the
/// terminal client continued in another directory runs in that override
/// while the stored directory is missing.
#[derive(Debug, PartialEq, Eq)]
enum Directory<'a> {
    /// The stored directory exists; an override is left from a time when it
    /// did not.
    Stored { stale_override: bool },
    /// The stored directory is missing and this override exists.
    Override(&'a str),
    /// Neither the stored directory nor an override exists.
    Missing,
}

/// Where `session` runs, by Pi's `existsSync` test of its stored directory.
fn directory(session: &Session) -> Directory<'_> {
    let cwd_override = session
        .binding
        .as_ref()
        .and_then(|binding| binding.cwd_override.as_deref());
    if Path::new(&session.cwd).exists() {
        return Directory::Stored {
            stale_override: cwd_override.is_some(),
        };
    }
    match cwd_override.filter(|cwd_override| Path::new(cwd_override).exists()) {
        Some(cwd_override) => Directory::Override(cwd_override),
        None => Directory::Missing,
    }
}

/// Pi's error for a chat whose stored directory no longer exists. The
/// session file line names the journal, as `/session` does.
fn missing_directory(paths: &RuntimePaths, session: &Session) -> Box<dyn Error> {
    match crate::process_cwd() {
        Ok(cwd) => Box::new(Failure::new(format!(
            "Stored session working directory does not exist: {}\nSession file: {}\nCurrent working directory: {}",
            session.cwd,
            paths.database().display(),
            cwd.display()
        ))),
        Err(error) => error,
    }
}

/// Pi checks the stored directory of a chat it resumes before it resolves
/// the model flags. When those fail, print mode looks the chat up and
/// reports a missing stored directory with no usable override in their
/// place. A chat that cannot be looked up, or that could run, leaves the
/// flags' error to be reported.
pub async fn check_stored_directory(paths: &RuntimePaths, session_id: SessionId) -> Result<()> {
    let Ok(mut client) = Client::connect(paths).await else {
        return Ok(());
    };
    match bind(&mut client, session_id).await {
        Ok((session, false)) if directory(&session) == Directory::Missing => {
            Err(missing_directory(paths, &session))
        }
        _ => Ok(()),
    }
}

/// Clears the directory override of `session` and of the agent chats that
/// share it. When another client changed the chat first, the chat is read
/// again and the override cleared once more if it is still set.
async fn clear_override(client: &mut Client, session: &Session) -> Result<()> {
    let mut expected_revision = session.metadata_revision;
    let mut retried = false;
    loop {
        let command = CommandRequest::new(Command::SetSessionCwdOverride {
            session_id: session.id,
            expected_revision,
            cwd: None,
            descendants: true,
        });
        let action = ClientAction::SessionEnvironment(Box::new(command));
        match tokio::time::timeout(Duration::from_secs(30), client.request(action)).await {
            Ok(Ok(ServerResult::Command(_))) => return Ok(()),
            Ok(Ok(_)) => return Err("daemon returned the wrong directory override receipt".into()),
            Ok(Err(RuntimeError::Remote(error)))
                if error.code == ErrorCode::Conflict && !retried =>
            {
                retried = true;
                let ServerResult::Session(current) = request(
                    client,
                    ClientAction::GetSession {
                        session_id: session.id,
                    },
                )
                .await?
                else {
                    return Err("daemon returned the wrong session response".into());
                };
                match directory(&current) {
                    Directory::Stored {
                        stale_override: false,
                    } => return Ok(()),
                    Directory::Stored {
                        stale_override: true,
                    } => expected_revision = current.metadata_revision,
                    // The stored directory went away meanwhile.
                    Directory::Override(_) | Directory::Missing => {
                        return Err(RuntimeError::Remote(error).into());
                    }
                }
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {
                return Err(
                    "daemon request timed out while clearing the directory override".into(),
                );
            }
        }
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

/// Gives the chat the model and thinking level the flags chose, as one
/// revision, before its turn starts.
async fn apply_setup(
    client: &mut Client,
    session_id: SessionId,
    setup: &PreparedSetup,
) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(30),
        chat_setup::apply(client, session_id, setup, true),
    )
    .await
    .map_err(|_| "daemon request timed out while applying the model flags")??;
    Ok(())
}

async fn request(client: &mut Client, action: ClientAction) -> Result<ServerResult> {
    Ok(
        tokio::time::timeout(Duration::from_secs(30), client.request(action))
            .await
            .map_err(
                |_| "daemon request timed out; any accepted turn remains owned by the daemon",
            )??,
    )
}

/// Resolve a template against the selected session and freeze its expanded message
/// with the observed branch revision before submitting the turn.
pub(super) async fn prepare_turn(
    client: &mut Client,
    session: &Session,
    run_id: RunId,
    prompt: UserPrompt,
) -> Result<CommandRequest> {
    prompt.validate_limits()?;
    let ServerResult::Branch(branch) = request(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await?
    else {
        return Err("daemon returned the wrong branch response".into());
    };
    if branch.session_id != session.id || branch.id != session.active_branch {
        return Err("daemon returned a branch outside the selected chat".into());
    }
    let expansion = if let Some(input) = prompt
        .template_input()
        .filter(|input| quip_tui::prompt_template_name(input).is_some())
    {
        let ServerResult::ExpandedPrompt(expansion) = request(
            client,
            ClientAction::ExpandPromptTemplate {
                session_id: session.id,
                input: input.to_owned(),
            },
        )
        .await?
        else {
            return Err("daemon returned the wrong prompt expansion response".into());
        };
        if let Some(expanded) = &expansion {
            if expanded.len() > MAX_STORED_TEXT_BYTES {
                return Err("expanded prompt exceeds 4 MiB".into());
            }
            if expanded.trim().is_empty() {
                return Err("expanded prompt is empty".into());
            }
        }
        expansion
    } else {
        None
    };
    let (message, uploads) = prompt.prepare_with_text(expansion.as_deref())?;
    for upload in uploads {
        let receipt = request(client, upload.action()).await?;
        upload.check(&receipt)?;
    }
    Ok(CommandRequest::new(Command::BeginTurn {
        id: run_id,
        session_id: session.id,
        branch_id: branch.id,
        expected_revision: branch.context_revision,
        user_node_id: NodeId::new(),
        message,
        supersede: None,
    }))
}

async fn select_session(
    client: &mut Client,
    paths: &RuntimePaths,
    selection: SessionSelection,
) -> Result<(Session, bool)> {
    match selection {
        SessionSelection::New { cwd, ephemeral } => {
            let action = EnvironmentStore::create_session(&paths.state, &cwd, ephemeral)?;
            let response = request(client, action).await?;
            let ServerResult::Command(receipt) = response else {
                return Err("daemon returned the wrong session receipt".into());
            };
            let CommandResult::Session(session) = receipt.result else {
                return Err("daemon returned the wrong session result".into());
            };
            Ok((session, ephemeral))
        }
        SessionSelection::Existing(session_id) => bind(client, session_id).await,
        SessionSelection::Continue { cwd } => {
            let cwd = std::fs::canonicalize(cwd)?;
            let mut before = None;
            loop {
                let ServerResult::Sessions(sessions) = request(
                    client,
                    ClientAction::ListSessionPage {
                        before,
                        limit: PAGE_SIZE,
                    },
                )
                .await?
                else {
                    return Err("daemon returned the wrong session list".into());
                };
                for session in &sessions {
                    if !session.archived
                        && session.parent_id.is_none()
                        && std::fs::canonicalize(&session.cwd)
                            .is_ok_and(|candidate| candidate == cwd)
                    {
                        return Ok((session.clone(), false));
                    }
                }
                let Some(last) = sessions.last() else {
                    return Err("no previous chat exists for this working directory".into());
                };
                let next = SessionCursor {
                    updated_at: last.updated_at,
                    id: last.id,
                };
                if before.as_ref() == Some(&next) {
                    return Err("daemon session pagination did not advance".into());
                }
                before = Some(next);
            }
        }
    }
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
}

fn settled(state: RunState) -> bool {
    !matches!(state, RunState::Running | RunState::Waiting)
}

async fn monitor(
    client: &mut Client,
    progress: &mut Progress,
    output: &mut Output,
    json: bool,
) -> Result<()> {
    if progress.header_pending {
        progress.header_pending = false;
        output
            .json(serde_json::json!({
                "version":1,"type":"session_start","session_id":progress.session_id,
                "run_id":progress.run.id,"lease":progress.lease,
            }))
            .await?;
    }
    // A signal can interrupt a JSON write after its terminal event was already
    // applied. Reattachment must finish that attempt, even if another client has
    // since resumed this RunId with a new fencing epoch.
    if settled(progress.run.state) {
        return Ok(());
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
            progress.after = event.sequence;
            if event.session_id != progress.session_id {
                continue;
            }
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
            if json {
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
                if let Some(preview) = preview.filter(|preview| preview.lease == progress.lease) {
                    progress.preview = Some(PreviewCursor {
                        stream_id: preview.stream_id.clone(),
                        revision: preview.revision,
                    });
                    output.json(serde_json::json!({"version":1,"type":"preview","run_id":progress.run.id,"preview":preview})).await?;
                }
            }
        }
        if empty {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

pub(super) async fn bind(client: &mut Client, session_id: SessionId) -> Result<(Session, bool)> {
    match request(client, ClientAction::BindSession { session_id }).await? {
        ServerResult::BoundSession { session, ephemeral } if session.id == session_id => {
            Ok((session, ephemeral))
        }
        _ => Err("daemon returned the wrong session binding".into()),
    }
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
    if json {
        return output.json(serde_json::json!({"version":1,"type":"run_end","run_id":progress.run.id,"run":progress.run,"user_interrupt":user_interrupt})).await;
    }
    let mut wrote = false;
    let mut newline = false;
    for block in &progress.output {
        match block {
            ContentBlock::Text { text } => {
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
                let mut offset = 0;
                while offset < source.byte_length {
                    let ServerResult::BlobChunk {
                        reference,
                        offset: chunk_offset,
                        bytes,
                    } = request(
                        client,
                        ClientAction::ReadBlob {
                            reference: source.clone(),
                            offset,
                            length: MAX_BLOB_CHUNK_BYTES,
                        },
                    )
                    .await?
                    else {
                        return Err("daemon returned the wrong blob response".into());
                    };
                    if reference != *source
                        || chunk_offset != offset
                        || bytes.is_empty()
                        || bytes.len() > MAX_BLOB_CHUNK_BYTES as usize
                        || bytes.len() as u64 > source.byte_length - offset
                    {
                        return Err("daemon returned an invalid assistant-output chunk".into());
                    }
                    offset += bytes.len() as u64;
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

/// A slow pipe holds at most one queued record. A dedicated thread avoids
/// keeping Tokio's blocking pool alive indefinitely after client interruption.
struct Output(mpsc::Sender<WriteTask>);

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
        Ok(Self(sender))
    }

    async fn bytes(&mut self, bytes: Vec<u8>) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(WriteTask { bytes, reply })
            .await
            .map_err(|_| "stdout writer stopped")?;
        result.await.map_err(|_| "stdout writer stopped")??;
        Ok(())
    }

    async fn json(&mut self, value: serde_json::Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.bytes(bytes).await
    }
}
