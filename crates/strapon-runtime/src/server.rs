use crate::{
    ExecutionConfig,
    execution::{Control, Supervisor, protocol, store_error},
    journal::{Job, JournalHandle},
    live::LivePreviews,
};
use crate::{Result, RuntimeError, RuntimePaths, StateGuard, framing, now_ms};
use base64::Engine;
use std::{
    future::Future,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use strapon_store::{BlobStore, Store};
use strapon_types::*;
use tokio::{
    io::BufReader,
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
};

struct SocketFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}
impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.path)
            && meta.file_type().is_socket()
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Runs the persistent journal service with inference disabled.
pub async fn serve(paths: RuntimePaths, shutdown: impl Future<Output = ()>) -> Result<()> {
    serve_with_worker_start(paths, shutdown, || {}).await
}

/// Runs a daemon that owns accepted turns independently of attached clients.
pub async fn serve_with_executor(
    paths: RuntimePaths,
    config: ExecutionConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    serve_inner(paths, Some(config), shutdown, || {}).await
}

async fn serve_with_worker_start(
    paths: RuntimePaths,
    shutdown: impl Future<Output = ()>,
    worker_start: impl FnOnce() + Send + 'static,
) -> Result<()> {
    serve_inner(paths, None, shutdown, worker_start).await
}

async fn serve_inner(
    paths: RuntimePaths,
    execution: Option<ExecutionConfig>,
    shutdown: impl Future<Output = ()>,
    worker_start: impl FnOnce() + Send + 'static,
) -> Result<()> {
    let guard = StateGuard::acquire(&paths)?;
    let paths = guard.paths.clone();
    let socket_path = guard.paths.socket();
    if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
        if !meta.file_type().is_socket() || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(RuntimeError::State(
                "socket path belongs to another resource".into(),
            ));
        }
        match tokio::time::timeout(
            Duration::from_millis(250),
            UnixStream::connect(&socket_path),
        )
        .await
        {
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                std::fs::remove_file(&socket_path)?
            }
            _ => {
                return Err(RuntimeError::State(
                    "a live or unresponsive endpoint already occupies the socket".into(),
                ));
            }
        }
    }
    let database = guard.paths.database();
    let (sender, mut receiver) = mpsc::channel::<Job>(64);
    let journal = JournalHandle(sender);
    let (ready_tx, ready_rx) = oneshot::channel();
    let worker = std::thread::Builder::new()
        .name("strapon-journal".into())
        .spawn(move || {
            // The worker owns the lock even if its async supervisor is aborted
            // or dropped. Declare this before the store so it drops last.
            let _guard = guard;
            worker_start();
            let store = Store::open(&database).and_then(|mut store| {
                store.recover_interrupted(now_ms())?;
                Ok(store)
            });
            let mut store = match store {
                Ok(store) => {
                    let _ = ready_tx.send(Ok(()));
                    store
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                    return;
                }
            };
            while let Some(work) = receiver.blocking_recv() {
                work(&mut store);
            }
        })?;

    // Join on orderly shutdown and errors. Cancellation may detach the thread,
    // but the worker retains the state lock until its store has closed.
    let outcome = async {
        ready_rx
            .await
            .map_err(|_| RuntimeError::WorkerStopped)?
            .map_err(RuntimeError::State)?;
        let mut supervisor = execution.map(|config| Supervisor::new(config, &paths, journal.clone())).transpose()?;
        let blobs = Arc::new(BlobStore::open(paths.state.join("blobs")).map_err(|error| RuntimeError::State(error.to_string()))?);
        let blob_admission = Arc::new(tokio::sync::Semaphore::new(4));
        let (control_sender, mut controls) = mpsc::channel::<Control>(64);
        let listener = UnixListener::bind(&socket_path)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
        let meta = std::fs::symlink_metadata(&socket_path)?;
        let _socket_file = SocketFile {
            path: socket_path,
            dev: meta.dev(),
            ino: meta.ino(),
        };
        let mut clients = JoinSet::new();
        tokio::pin!(shutdown);
        let loop_result = loop {
            tokio::select! {
                () = &mut shutdown => break Ok(()),
                Some(control) = controls.recv(), if supervisor.is_some() => {
                    if let Some(supervisor) = &mut supervisor { supervisor.handle(control).await; }
                },
                Some(completion) = async { supervisor.as_mut().expect("enabled supervisor").next_completion().await },
                    if supervisor.as_ref().is_some_and(Supervisor::has_tasks) => {
                        if let Err(error) = supervisor.as_mut().expect("enabled supervisor").finished(completion).await { break Err(error); }
                    },
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                accepted = listener.accept(), if clients.len() < 64 => {
                    let (stream, _) = match accepted { Ok(accepted) => accepted, Err(error) => break Err(error.into()) };
                    let journal = journal.clone();
                    let control = supervisor.as_ref().map(|_| control_sender.clone());
                    let previews = supervisor.as_ref().map(|supervisor| supervisor.previews.clone());
                    let blobs = blobs.clone();
                    let blob_admission = blob_admission.clone();
                    clients.spawn(async move { let _ = connection(stream, journal, control, previews, blobs, blob_admission).await; });
                }
            }
        };
        clients.abort_all();
        while clients.join_next().await.is_some() {}
        if let Some(supervisor) = &mut supervisor { supervisor.shutdown(&mut controls).await?; }
        loop_result
    }
    .await;
    drop(journal);
    tokio::task::spawn_blocking(move || worker.join())
        .await
        .map_err(|_| RuntimeError::WorkerStopped)?
        .map_err(|_| RuntimeError::WorkerStopped)?;
    outcome
}

async fn connection(
    stream: UnixStream,
    journal: JournalHandle,
    control: Option<mpsc::Sender<Control>>,
    previews: Option<LivePreviews>,
    blobs: Arc<BlobStore>,
    blob_admission: Arc<tokio::sync::Semaphore>,
) -> Result<()> {
    if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(RuntimeError::ForeignPeer);
    }
    let mut stream = BufReader::new(stream);
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(60), framing::read_frame(&mut stream))
            .await
            .map_err(|_| RuntimeError::State("idle local client timed out".into()))??;
        let Some(frame) = frame else {
            return Ok(());
        };
        let request: ClientRequest = serde_json::from_slice(&frame)?;
        let result = if request.version != PROTOCOL_VERSION {
            Err(ProtocolError {
                code: ErrorCode::VersionMismatch,
                message: format!(
                    "protocol {} is unsupported; daemon uses {}; upgrade client/daemon together",
                    request.version, PROTOCOL_VERSION
                ),
            })
        } else if let ClientAction::GetTurnPreview { run_id, after } = &request.action {
            Ok(ServerResult::TurnPreview(previews.as_ref().and_then(
                |previews| previews.get(*run_id, after.as_ref()),
            )))
        } else if let ClientAction::ReadBlob {
            reference,
            offset,
            length,
        } = &request.action
        {
            if *length > MAX_BLOB_CHUNK_BYTES || *length == 0 {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "blob reads require a length between 1 and 65536 bytes",
                ))
            } else {
                let reference = reference.clone();
                let (offset, length) = (*offset, *length as usize);
                let blobs = blobs.clone();
                let permit = blob_admission
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| RuntimeError::WorkerStopped)?;
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let bytes = blobs
                        .read_range(&reference, offset, length)
                        .map_err(store_error)?;
                    Ok(ServerResult::BlobChunk {
                        reference,
                        offset,
                        bytes,
                    })
                })
                .await
                .map_err(|_| RuntimeError::WorkerStopped)?
            }
        } else if let ClientAction::StoreTextBlob { base64 } = &request.action {
            if base64.len() > MAX_STORED_TEXT_BYTES.div_ceil(3) * 4 {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "text upload exceeds 4 MiB",
                ))
            } else {
                let encoded = base64.clone();
                let blobs = blobs.clone();
                let owner = journal.clone();
                let permit = blob_admission
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| RuntimeError::WorkerStopped)?;
                tokio::task::spawn_blocking(move || {
                    let (_permit, _owner) = (permit, owner);
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|_| {
                            protocol(
                                ErrorCode::InvalidRequest,
                                "text upload must use standard base64",
                            )
                        })?;
                    if bytes.len() > MAX_STORED_TEXT_BYTES || std::str::from_utf8(&bytes).is_err() {
                        return Err(protocol(
                            ErrorCode::InvalidRequest,
                            "text upload must be UTF-8 and no larger than 4 MiB",
                        ));
                    }
                    let reference = blobs
                        .put(bytes.as_slice(), "text/plain", MAX_STORED_TEXT_BYTES as u64)
                        .map_err(store_error)?;
                    Ok(ServerResult::StoredBlob(reference))
                })
                .await
                .map_err(|_| RuntimeError::WorkerStopped)?
            }
        } else {
            let (reply, response) = oneshot::channel();
            if matches!(
                &request.action,
                ClientAction::StartTurn(_)
                    | ClientAction::ResumeTurn(_)
                    | ClientAction::CancelTurn(_)
            ) {
                if let Some(control) = &control {
                    match control.try_send(Control {
                        action: request.action,
                        reply,
                    }) {
                        Ok(()) => response.await.map_err(|_| RuntimeError::WorkerStopped)?,
                        Err(mpsc::error::TrySendError::Full(_)) => Err(protocol(
                            ErrorCode::Busy,
                            "execution queue is full; retry the same command ID",
                        )),
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            Err(protocol(ErrorCode::Busy, "daemon is shutting down"))
                        }
                    }
                } else {
                    Err(protocol(
                        ErrorCode::InvalidRequest,
                        "daemon has no configured inference endpoint",
                    ))
                }
            } else if control.is_some() && actor_command(&request.action) {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "actor commands belong to the executor; use start_turn, resume_turn, or cancel_turn",
                ))
            } else {
                match journal.0.try_send(Box::new(move |store| {
                    let _ = reply.send(dispatch(store, request.action).map_err(store_error));
                })) {
                    Ok(()) => response.await.map_err(|_| RuntimeError::WorkerStopped)?,
                    Err(mpsc::error::TrySendError::Full(_)) => Err(protocol(
                        ErrorCode::Busy,
                        "journal queue is full; retry the same command ID",
                    )),
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        return Err(RuntimeError::WorkerStopped);
                    }
                }
            }
        };
        let response = ServerResponse {
            version: PROTOCOL_VERSION,
            request_id: request.request_id,
            result,
        };
        tokio::time::timeout(
            Duration::from_secs(30),
            framing::write_frame(stream.get_mut(), &response),
        )
        .await
        .map_err(|_| RuntimeError::State("slow local client timed out".into()))??;
    }
}

fn actor_command(action: &ClientAction) -> bool {
    let ClientAction::Execute(request) = action else {
        return false;
    };
    matches!(
        &request.command,
        Command::BeginTurn { .. }
            | Command::BeginRun { .. }
            | Command::ResumeRun { .. }
            | Command::RequestRunPause { .. }
            | Command::SetRunState { .. }
            | Command::PrepareTool { .. }
            | Command::StartTool { .. }
            | Command::BindToolProcess { .. }
            | Command::SettleTool { .. }
            | Command::SettleToolAndAppend { .. }
            | Command::MarkToolUncertain { .. }
            | Command::AppendNode { lease: Some(_), .. }
            | Command::SendMail { lease: Some(_), .. }
    )
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;

fn dispatch(
    store: &mut Store,
    action: ClientAction,
) -> std::result::Result<ServerResult, strapon_store::StoreError> {
    Ok(match action {
        ClientAction::Status => ServerResult::Status {
            journal_version: JOURNAL_VERSION,
            last_event: store.last_event_sequence()?,
            daemon_pid: std::process::id(),
        },
        ClientAction::Execute(command) => {
            if matches!(command.command, Command::BeginTurn { .. }) {
                return Err(strapon_store::StoreError::Invalid(
                    "begin_turn requires start_turn execution control".into(),
                ));
            }
            ServerResult::Command(Box::new(store.execute(&command, now_ms())?))
        }
        ClientAction::StartTurn(_) | ClientAction::ResumeTurn(_) | ClientAction::CancelTurn(_) => {
            return Err(strapon_store::StoreError::Invalid(
                "execution control requires the supervisor".into(),
            ));
        }
        ClientAction::GetRun { run_id } => ServerResult::Run(store.get_run(run_id)?),
        ClientAction::GetActiveRun { session_id } => {
            ServerResult::ActiveRun(store.active_run(session_id)?)
        }
        ClientAction::ListRuns {
            session_id,
            after,
            limit,
        } => ServerResult::Runs(store.list_runs(session_id, after, limit)?),
        ClientAction::GetTool { tool_id } => ServerResult::Tool(store.get_tool(tool_id)?),
        ClientAction::ListRunTools {
            run_id,
            after,
            limit,
        } => ServerResult::Tools(store.list_run_tools(run_id, after, limit)?),
        ClientAction::ListSessions { limit } => ServerResult::Sessions(store.list_sessions(limit)?),
        ClientAction::ListSessionPage { before, limit } => {
            ServerResult::Sessions(store.list_sessions_page(before, limit)?)
        }
        ClientAction::GetTurnPreview { .. }
        | ClientAction::ReadBlob { .. }
        | ClientAction::StoreTextBlob { .. } => {
            return Err(strapon_store::StoreError::Invalid(
                "ephemeral and blob queries must bypass the journal worker".into(),
            ));
        }
        ClientAction::GetSession { session_id } => {
            ServerResult::Session(store.get_session(session_id)?)
        }
        ClientAction::GetBranch { branch_id } => ServerResult::Branch(store.get_branch(branch_id)?),
        ClientAction::ReadBranch {
            branch_id,
            before,
            limit,
        } => ServerResult::Nodes(store.read_branch(branch_id, before, limit)?),
        ClientAction::ReadEvents { after, limit } => {
            ServerResult::Events(store.read_events(after, limit)?)
        }
        ClientAction::ReadMail {
            session_id,
            after,
            limit,
        } => ServerResult::Mail(store.read_mail(session_id, after, limit)?),
        ClientAction::GetMailbox { session_id } => {
            ServerResult::Mailbox(store.mailbox_cursor(session_id)?)
        }
    })
}
