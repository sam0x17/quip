use crate::{Result, RuntimeError, RuntimePaths, StateGuard, framing, now_ms};
use std::{
    future::Future,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    time::Duration,
};
use strapon_store::Store;
use strapon_types::*;
use tokio::{
    io::BufReader,
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
};

struct Work {
    action: ClientAction,
    reply: oneshot::Sender<std::result::Result<ServerResult, ProtocolError>>,
}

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

/// Runs the persistent journal service until shutdown. Inference execution is a later layer.
pub async fn serve(paths: RuntimePaths, shutdown: impl Future<Output = ()>) -> Result<()> {
    serve_with_worker_start(paths, shutdown, || {}).await
}

async fn serve_with_worker_start(
    paths: RuntimePaths,
    shutdown: impl Future<Output = ()>,
    worker_start: impl FnOnce() + Send + 'static,
) -> Result<()> {
    let guard = StateGuard::acquire(&paths)?;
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
    let (sender, mut receiver) = mpsc::channel::<Work>(64);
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
                let response = dispatch(&mut store, work.action).map_err(|error| ProtocolError {
                    code: error.code(),
                    message: error.to_string(),
                });
                let _ = work.reply.send(response);
            }
        })?;

    // Join on orderly shutdown and errors. Cancellation may detach the thread,
    // but the worker retains the state lock until its store has closed.
    let outcome = async {
        ready_rx
            .await
            .map_err(|_| RuntimeError::WorkerStopped)?
            .map_err(RuntimeError::State)?;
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
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                accepted = listener.accept(), if clients.len() < 64 => {
                    let (stream, _) = accepted?;
                    let sender = sender.clone();
                    clients.spawn(async move { let _ = connection(stream, sender).await; });
                }
            }
        }
        clients.abort_all();
        while clients.join_next().await.is_some() {}
        Ok(())
    }
    .await;
    drop(sender);
    tokio::task::spawn_blocking(move || worker.join())
        .await
        .map_err(|_| RuntimeError::WorkerStopped)?
        .map_err(|_| RuntimeError::WorkerStopped)?;
    outcome
}

async fn connection(stream: UnixStream, sender: mpsc::Sender<Work>) -> Result<()> {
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
        } else {
            let (reply, response) = oneshot::channel();
            match sender.try_send(Work {
                action: request.action,
                reply,
            }) {
                Ok(()) => response.await.map_err(|_| RuntimeError::WorkerStopped)?,
                Err(mpsc::error::TrySendError::Full(_)) => Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "journal queue is full; retry the same command ID".into(),
                }),
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(RuntimeError::WorkerStopped);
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
            ServerResult::Command(Box::new(store.execute(&command, now_ms())?))
        }
        ClientAction::ListSessions { limit } => ServerResult::Sessions(store.list_sessions(limit)?),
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
