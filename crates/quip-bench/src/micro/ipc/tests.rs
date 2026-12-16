//! The requests `attach` and `polls` put on the wire, against the lists
//! `quip-tui`'s `Worker::attach` and `Worker::refresh` send.

use super::*;
use crate::micro::Scale;
use std::sync::Mutex;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

/// Each request's action type with the connection it arrived on, numbered
/// in the order the connections were accepted.
type Log = Arc<Mutex<Vec<(usize, String)>>>;

/// A socket that forwards every connection to the daemon, line by line, and
/// logs the action of each request.
struct Relay {
    paths: RuntimePaths,
    log: Log,
    _dirs: RuntimeDirs,
}

impl Relay {
    fn start(runtime: &Runtime, daemon: &Daemon) -> Self {
        let dirs = RuntimeDirs::new("relay");
        let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
        let upstream = daemon.paths.socket();
        let listener = runtime.block_on(async { UnixListener::bind(paths.socket()) });
        let listener = listener.unwrap();
        let log = Log::default();
        let recorded = log.clone();
        runtime.spawn(async move {
            let mut connection = 0;
            loop {
                let (client, _) = listener.accept().await.unwrap();
                let daemon = UnixStream::connect(&upstream).await.unwrap();
                let (client_read, mut client_write) = client.into_split();
                let (daemon_read, mut daemon_write) = daemon.into_split();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(client_read).lines();
                    while let Some(line) = lines.next_line().await.unwrap() {
                        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let action = request["action"]["type"].as_str().unwrap().to_owned();
                        recorded.lock().unwrap().push((connection, action));
                        daemon_write.write_all(line.as_bytes()).await.unwrap();
                        daemon_write.write_all(b"\n").await.unwrap();
                    }
                });
                tokio::spawn(async move {
                    let mut daemon_read = daemon_read;
                    let _ = tokio::io::copy(&mut daemon_read, &mut client_write).await;
                });
                connection += 1;
            }
        });
        Self {
            paths,
            log,
            _dirs: dirs,
        }
    }

    /// The actions logged since the last call, by connection.
    fn take(&self) -> Vec<(usize, String)> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

fn actions(connection: usize, names: &[&str]) -> Vec<(usize, String)> {
    names
        .iter()
        .map(|name| (connection, (*name).to_owned()))
        .collect()
}

#[test]
fn attaches_and_polls_send_what_the_tui_sends() {
    let context = Context::new(Scale::Test).unwrap();
    let fixture = context.fixture(Profile::Long).unwrap();
    let target = fixture.manifest.target.clone();
    let daemon = Daemon::start(&fixture).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let relay = Relay::start(&runtime, &daemon);
    let (session, branch) = (target.session_id, target.branch_id);

    runtime.block_on(attach(&relay.paths, session));
    let mut sent = relay.take();
    // The listing runs beside the queued input, so only each connection's
    // own order is fixed.
    sent.sort_by_key(|(connection, _)| *connection);
    let mut expected = actions(
        0,
        &[
            "bind_session",
            "get_branch",
            "read_branch",
            "get_active_run",
            "get_chat_models",
            "get_session_resources",
            "get_queued_inputs",
        ],
    );
    // The fixture's target is a top-level chat, so no `get_agent`.
    expected.extend(actions(1, &["list_extension_commands"]));
    assert_eq!(sent, expected);

    let mut clients = vec![runtime.block_on(Client::connect(&relay.paths)).unwrap()];
    for (poll, round) in [
        (
            Poll::Idle,
            &[
                "get_session_activity",
                "get_branch",
                "get_active_run",
                "get_mailbox_summary",
            ][..],
        ),
        (
            Poll::Working,
            &[
                "get_session_activity",
                "get_branch",
                "get_active_run",
                "get_queued_inputs",
                "get_turn_preview",
                "get_mailbox_summary",
            ][..],
        ),
    ] {
        polls(&runtime, &mut clients, 2, poll, session, branch);
        assert_eq!(
            relay.take(),
            actions(2, &[round, round].concat()),
            "{poll:?}"
        );
    }
}

#[test]
fn the_large_page_case_reads_its_measured_bytes_over_the_socket() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (daemon, branch, bytes) = near_limit(&runtime).unwrap();
    let mut client = daemon.connect(&runtime).unwrap();
    let page = runtime.block_on(read_page(&mut client, branch, None));
    let length = serde_json::to_vec(&page).unwrap().len();
    assert_eq!(length as u64, bytes);
    assert_eq!(page.len(), 16);
    assert!(
        (quip_types::MAX_PAGE_BYTES - 16 * 1024..=quip_types::MAX_PAGE_BYTES).contains(&length)
    );
}
