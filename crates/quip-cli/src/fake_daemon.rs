//! A daemon socket that answers each request as a test scripts it, for code
//! that talks to the daemon through a real [`quip_runtime::Client`].

use quip_runtime::RuntimePaths;
use quip_types::{
    ClientAction, ClientRequest, CommandId, DaemonIdentity, LifecycleStatus, ProtocolError,
    ServerResponse, ServerResult,
};
use std::os::unix::fs::DirBuilderExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Private state and configuration directories under `/tmp`, whose short
/// path keeps the daemon socket's within the platform's limit.
pub(crate) fn paths() -> (tempfile::TempDir, RuntimePaths) {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&paths.state)
        .unwrap();
    (root, paths)
}

/// Listen at the daemon socket of `paths` and answer each request of one
/// connection with `answer` until the client hangs up. Returns the actions
/// asked for, in order.
pub(crate) fn serve(
    paths: &RuntimePaths,
    answer: impl FnMut(&ClientAction) -> Result<ServerResult, ProtocolError> + Send + 'static,
) -> tokio::task::JoinHandle<Vec<ClientAction>> {
    serve_connections(paths, 1, answer)
}

/// Accept a known number of successive connections to the same daemon.
pub(crate) fn serve_connections(
    paths: &RuntimePaths,
    count: usize,
    mut answer: impl FnMut(&ClientAction) -> Result<ServerResult, ProtocolError> + Send + 'static,
) -> tokio::task::JoinHandle<Vec<ClientAction>> {
    let listener = tokio::net::UnixListener::bind(paths.socket()).unwrap();
    tokio::spawn(async move {
        let mut asked = Vec::new();
        for _ in 0..count {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                let response = ServerResponse {
                    version: request.version,
                    request_id: request.request_id,
                    result: answer(&request.action),
                };
                asked.push(request.action);
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                if stream.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        }
        asked
    })
}

/// A daemon for `paths` that the user service runs when `service`, and
/// otherwise one started in the foreground. It names the directories as a
/// daemon does, resolved, once they exist.
pub(crate) fn identity(paths: &RuntimePaths, service: bool) -> DaemonIdentity {
    let resolved = |path: &std::path::Path| path.canonicalize().unwrap_or_else(|_| path.into());
    DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: resolved(&paths.state),
        config_dir: resolved(&paths.config),
        executable: "/fixture/quip".into(),
        service_id: service.then(|| "dev.quip.test".into()),
    }
}

/// `identity` admitting work, as a lifecycle inspection reports it.
pub(crate) fn lifecycle(identity: DaemonIdentity) -> ServerResult {
    ServerResult::Lifecycle(LifecycleStatus {
        identity,
        generation: 1,
        admission_open: true,
        operation: None,
        settings: None,
        goals_paused_at_startup: 0,
        update_busy: false,
    })
}
