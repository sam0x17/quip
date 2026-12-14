//! Capacity requests over the daemon socket. The probe transition itself
//! runs against the managed-engine fixtures inside the crate
//! (`engine::controller::probe::tests`).

use quip_runtime::{Client, RuntimeError, RuntimePaths, serve};
use quip_types::*;
use std::{
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::oneshot,
};

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("local daemon operation must finish within ten seconds")
}

/// A journal-only daemon in a private directory whose paths hold spaces.
async fn journal_daemon(
    root: &tempfile::TempDir,
) -> (
    RuntimePaths,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<quip_runtime::Result<()>>,
    Client,
) {
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.path().join("state dir");
    let config = root.path().join("config dir");
    for path in [&state, &config] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let paths = RuntimePaths::new(state, config).unwrap();
    let (shutdown, receiver) = oneshot::channel();
    let task = tokio::spawn(serve(paths.clone(), async {
        let _ = receiver.await;
    }));
    let client = bounded(async {
        loop {
            match Client::connect(&paths).await {
                Ok(client) => break client,
                Err(RuntimeError::Io(error))
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) => {}
                Err(error) => panic!("cannot connect to the test daemon: {error}"),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    (paths, shutdown, task, client)
}

fn short_root() -> tempfile::TempDir {
    // A short root keeps the socket path within macOS's limit.
    tempfile::Builder::new()
        .prefix("quip-capacity-")
        .tempdir_in("/tmp")
        .unwrap()
}

/// Without a daemon-owned engine there is no capacity to measure: status
/// says so and a start is refused with the reason.
#[tokio::test]
async fn a_daemon_without_a_managed_engine_answers_capacity_requests() {
    let root = short_root();
    let (_paths, shutdown, task, mut client) = journal_daemon(&root).await;
    let ServerResult::Capacity(status) =
        bounded(client.request(ClientAction::Capacity(Box::new(CapacityCommand::Status))))
            .await
            .unwrap()
    else {
        panic!("expected capacity status");
    };
    assert_eq!(
        *status,
        CapacityStatus {
            backend: EngineBackend::None,
            probe_model: None,
            current: None,
            run: None,
            work: None,
            other_health: Default::default(),
            health: None,
            auto_probe: Default::default(),
        }
    );
    let refused = bounded(client.request(ClientAction::Capacity(Box::new(
        CapacityCommand::Start(CapacityProbeRequest::default()),
    ))))
    .await
    .unwrap_err();
    let RuntimeError::Remote(error) = refused else {
        panic!("expected a protocol error, got {refused:?}");
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(
        error.message.contains("no daemon-owned inference engine"),
        "{error:?}"
    );
    drop(client);
    shutdown.send(()).unwrap();
    bounded(task).await.unwrap().unwrap();
}

/// A daemon that cannot decode a capacity request, as one from before
/// capacity requests cannot, answers it with a decodable error that names
/// the request and suggests a restart, and keeps the connection.
#[tokio::test]
async fn an_undecodable_capacity_request_gets_a_decodable_answer() {
    let root = short_root();
    let (paths, shutdown, task, client) = journal_daemon(&root).await;
    let stream = bounded(UnixStream::connect(paths.socket())).await.unwrap();
    let mut stream = BufReader::new(stream);
    let request_id = CommandId::new();
    let frame = serde_json::json!({
        "version": PROTOCOL_VERSION,
        "request_id": request_id,
        "action": {"type": "capacity", "data": {"type": "recalibrate"}},
    });
    let mut bytes = serde_json::to_vec(&frame).unwrap();
    bytes.push(b'\n');
    stream.get_mut().write_all(&bytes).await.unwrap();
    let mut line = Vec::new();
    bounded(stream.read_until(b'\n', &mut line)).await.unwrap();
    let response: ServerResponse = serde_json::from_slice(&line).unwrap();
    assert_eq!(response.request_id, request_id);
    let error = response.result.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("quip restart"), "{}", error.message);

    // The connection still serves capacity status.
    let request_id = CommandId::new();
    let mut bytes = serde_json::to_vec(&ClientRequest {
        version: PROTOCOL_VERSION,
        request_id,
        action: ClientAction::Capacity(Box::new(CapacityCommand::Status)),
    })
    .unwrap();
    bytes.push(b'\n');
    stream.get_mut().write_all(&bytes).await.unwrap();
    let mut line = Vec::new();
    bounded(stream.read_until(b'\n', &mut line)).await.unwrap();
    let response: ServerResponse = serde_json::from_slice(&line).unwrap();
    assert!(matches!(response.result, Ok(ServerResult::Capacity(_))));
    drop((stream, client));
    shutdown.send(()).unwrap();
    bounded(task).await.unwrap().unwrap();
}
