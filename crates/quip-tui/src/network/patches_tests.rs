//! TX-17: patches come from a task of their own, at most two at a time, in
//! the order asked, while the worker's refresh keeps its cadence.

use super::*;
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;

const PATCH: &str = "@@ -1 +1 @@\n-old\n+new\n";

/// What the fake daemon saw.
#[derive(Default)]
struct Seen {
    /// Patch requests in the order they arrived, by connection.
    patches: Mutex<Vec<(usize, ToolInvocationId)>>,
    binds: Mutex<Vec<SessionId>>,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
    connections: AtomicUsize,
}

type Patcher = Arc<dyn Fn(ToolInvocationId) -> Result<ServerResult, ProtocolError> + Send + Sync>;

/// A daemon that answers the worker's refresh at once and patch requests
/// with `answer`, holding the one for `slow` until `release` is notified.
fn daemon(
    listener: UnixListener,
    session: Session,
    branch: Branch,
    slow: Option<ToolInvocationId>,
    release: Arc<Notify>,
    answer: Patcher,
) -> (Arc<Seen>, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(Seen::default());
    let state = seen.clone();
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let connection = state.connections.fetch_add(1, Ordering::SeqCst);
            let (seen, session, branch) = (state.clone(), session.clone(), branch.clone());
            let (release, answer) = (release.clone(), answer.clone());
            tokio::spawn(async move {
                let mut stream = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    let result = match &request.action {
                        ClientAction::GetToolPatch { tool_id, max_bytes } => {
                            assert_eq!(*max_bytes, MAX_PATCH_BYTES_FOR_TESTS);
                            seen.patches.lock().unwrap().push((connection, *tool_id));
                            let now = seen.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                            seen.most_in_flight.fetch_max(now, Ordering::SeqCst);
                            if Some(*tool_id) == slow {
                                release.notified().await;
                            } else {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            seen.in_flight.fetch_sub(1, Ordering::SeqCst);
                            answer(*tool_id)
                        }
                        ClientAction::BindSession { session_id } => {
                            seen.binds.lock().unwrap().push(*session_id);
                            Ok(ServerResult::BoundSession {
                                session: session.clone(),
                                ephemeral: true,
                            })
                        }
                        ClientAction::GetSession { .. } => {
                            Ok(ServerResult::Session(session.clone()))
                        }
                        ClientAction::GetBranch { .. } => Ok(ServerResult::Branch(branch.clone())),
                        ClientAction::GetActiveRun { .. } => Ok(ServerResult::ActiveRun(None)),
                        ClientAction::GetQueuedInputs { .. } => {
                            Ok(ServerResult::QueuedInputs(Vec::new()))
                        }
                        ClientAction::GetMailboxSummary { .. } => {
                            Ok(ServerResult::MailboxSummary(Box::default()))
                        }
                        other => panic!("unexpected request {other:?}"),
                    };
                    reply_result(&mut stream, &request, result).await;
                }
            });
        }
    });
    (seen, server)
}

const MAX_PATCH_BYTES_FOR_TESTS: u32 = super::super::patches::MAX_PATCH_BYTES;

fn patch(_: ToolInvocationId) -> Result<ServerResult, ProtocolError> {
    Ok(ServerResult::ToolPatch {
        patch: Some(PATCH.into()),
        truncated: false,
        blob: None,
        display: None,
    })
}

fn attached(
    paths: RuntimePaths,
    session: &Session,
    branch: &Branch,
) -> (Worker, mpsc::Receiver<Update>) {
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(64);
    worker.updates = updates;
    worker.attached = Some(session.clone());
    worker.branch = Some(branch.clone());
    (worker, rx)
}

/// The next `count` patch updates.
async fn patches(rx: &mut mpsc::Receiver<Update>, count: usize) -> Vec<(ToolInvocationId, bool)> {
    let mut received = Vec::new();
    while received.len() < count {
        match rx.recv().await.expect("updates") {
            Update::ToolPatch { tool_id, view, .. } => {
                received.push((tool_id, view.is_some_and(|view| !view.lines.is_empty())));
            }
            Update::Error { message, .. } => panic!("patch failures are quiet: {message}"),
            _ => {}
        }
    }
    received
}

#[tokio::test]
async fn patches_are_fetched_two_at_a_time_in_order_while_the_refresh_keeps_its_cadence() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let ids = (0..30).map(|_| ToolInvocationId::new()).collect::<Vec<_>>();
        let release = Arc::new(Notify::new());
        let (seen, server) = daemon(
            listener,
            session.clone(),
            branch.clone(),
            Some(ids[0]),
            release.clone(),
            Arc::new(patch),
        );
        let (mut worker, mut rx) = attached(paths, &session, &branch);
        worker.want_patches(session.id, ids.clone(), 0);

        // The first patch is slow. The refresh does not wait for it.
        for _ in 0..4 {
            let started = std::time::Instant::now();
            worker.refresh().await.unwrap();
            assert!(
                started.elapsed() < Duration::from_millis(250),
                "{:?}",
                started.elapsed()
            );
        }
        let received = patches(&mut rx, 29).await;
        assert!(received.iter().all(|(_, drawn)| *drawn));
        assert_eq!(
            received.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ids[1..]
        );
        release.notify_one();
        assert_eq!(patches(&mut rx, 1).await, [(ids[0], true)]);

        let asked = seen.patches.lock().unwrap().clone();
        assert_eq!(asked.iter().map(|(_, id)| *id).collect::<Vec<_>>(), ids);
        assert_eq!(seen.most_in_flight.load(Ordering::SeqCst), 2);
        // Two patch connections beside the worker's own, each used again.
        assert_eq!(seen.connections.load(Ordering::SeqCst), 3);
        let patch_connections = asked
            .iter()
            .map(|(connection, _)| *connection)
            .collect::<HashSet<_>>();
        assert_eq!(patch_connections.len(), 2);
        drop(worker);
        server.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_new_list_replaces_the_queue_and_answered_patches_are_not_asked_again() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let ids = (0..6).map(|_| ToolInvocationId::new()).collect::<Vec<_>>();
        let release = Arc::new(Notify::new());
        let (seen, server) = daemon(
            listener,
            session.clone(),
            branch.clone(),
            Some(ids[0]),
            release.clone(),
            Arc::new(patch),
        );
        let (mut worker, mut rx) = attached(paths, &session, &branch);
        worker.want_patches(session.id, ids[..3].to_vec(), 0);
        assert_eq!(patches(&mut rx, 2).await.len(), 2);
        // The terminal has not yet taken the answered patches off its list.
        worker.want_patches(session.id, [&ids[..3], &ids[4..]].concat(), 0);
        assert_eq!(
            patches(&mut rx, 2)
                .await
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            ids[4..]
        );
        release.notify_one();
        patches(&mut rx, 1).await;
        let asked = seen
            .patches
            .lock()
            .unwrap()
            .iter()
            .map(|(_, id)| *id)
            .collect::<Vec<_>>();
        assert_eq!(asked, [&ids[..3], &ids[4..]].concat());
        // A list for another chat is ignored.
        worker.want_patches(SessionId::new(), vec![ids[3]], 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(seen.patches.lock().unwrap().len(), 5);
        drop(worker);
        server.abort();
    })
    .await
    .unwrap();
}

/// The watch channel keeps only the latest list. A patch the terminal took
/// in and then dropped from its cache can be listed again before the task
/// sees a list without it; the serial the terminal has seen says it is
/// wanted again, while a list sent before the terminal took it in does not.
#[tokio::test]
async fn a_patch_listed_again_after_the_terminal_took_it_in_is_fetched_again() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let ids = (0..2).map(|_| ToolInvocationId::new()).collect::<Vec<_>>();
        let (seen, server) = daemon(
            listener,
            session.clone(),
            branch.clone(),
            None,
            Arc::new(Notify::new()),
            Arc::new(patch),
        );
        let (mut worker, mut rx) = attached(paths, &session, &branch);
        worker.want_patches(session.id, ids.clone(), 0);
        let mut serials = Vec::new();
        while serials.len() < 2 {
            if let Update::ToolPatch {
                tool_id, serial, ..
            } = rx.recv().await.unwrap()
            {
                serials.push((tool_id, serial));
            }
        }
        serials.sort_by_key(|(_, serial)| *serial);
        let (first, last) = (serials[0], serials[1]);
        assert_eq!(last.1, first.1 + 1);
        // Sent before the terminal took the last answer in: not asked again.
        worker.want_patches(session.id, vec![last.0], first.1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(seen.patches.lock().unwrap().len(), 2);
        // Took both in and dropped the first again.
        worker.want_patches(session.id, vec![first.0], last.1);
        assert_eq!(patches(&mut rx, 1).await, [(first.0, true)]);
        let asked = seen
            .patches
            .lock()
            .unwrap()
            .iter()
            .map(|(_, id)| *id)
            .collect::<Vec<_>>();
        assert_eq!(asked.len(), 3);
        assert_eq!(asked[2], first.0);
        drop(worker);
        server.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_daemon_too_old_for_patches_is_asked_once_until_the_worker_reconnects() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let ids = (0..4).map(|_| ToolInvocationId::new()).collect::<Vec<_>>();
        let old = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let answer = {
            let old = old.clone();
            Arc::new(move |tool_id| {
                if old.load(Ordering::SeqCst) {
                    Err(ProtocolError {
                        code: ErrorCode::InvalidRequest,
                        message: "unknown variant `get_tool_patch`".into(),
                        detail: None,
                    })
                } else {
                    patch(tool_id)
                }
            })
        };
        let (seen, server) = daemon(
            listener,
            session.clone(),
            branch.clone(),
            None,
            Arc::new(Notify::new()),
            answer,
        );
        let (mut worker, mut rx) = attached(paths, &session, &branch);
        worker.want_patches(session.id, ids.clone(), 0);
        loop {
            match rx.recv().await.unwrap() {
                Update::ToolPatchSupport(false) => break,
                Update::ToolPatch { .. } => panic!("no patch from an old daemon"),
                _ => {}
            }
        }
        worker.want_patches(session.id, ids[1..].to_vec(), 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        // At most the two requests already in flight.
        assert!(seen.patches.lock().unwrap().len() <= 2);

        // The daemon was replaced by a newer one.
        old.store(false, Ordering::SeqCst);
        worker.patches.reconnected();
        loop {
            if let Update::ToolPatchSupport(true) = rx.recv().await.unwrap() {
                break;
            }
        }
        worker.want_patches(session.id, ids.clone(), 0);
        assert_eq!(patches(&mut rx, 4).await.len(), 4);
        drop(worker);
        server.abort();
    })
    .await
    .unwrap();
}

/// A patch the daemon could not read is given up at once, without taking
/// the daemon for one too old to send patches, and one that keeps meeting a
/// busy daemon is given up after a few tries. Both are asked for again after
/// the worker reconnects.
#[tokio::test]
async fn a_patch_the_daemon_cannot_send_is_given_up_until_the_worker_reconnects() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let ids = (0..3).map(|_| ToolInvocationId::new()).collect::<Vec<_>>();
        let broken = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let answer = {
            let (ids, broken) = (ids.clone(), broken.clone());
            Arc::new(move |tool_id| {
                if !broken.load(Ordering::SeqCst) || tool_id == ids[2] {
                    patch(tool_id)
                } else if tool_id == ids[0] {
                    Err(ProtocolError {
                        code: ErrorCode::Internal,
                        message: "the edit's patch could not be read: blob storage requires \
                                  private files"
                            .into(),
                        detail: None,
                    })
                } else {
                    Err(ProtocolError {
                        code: ErrorCode::Busy,
                        message: "journal is busy".into(),
                        detail: None,
                    })
                }
            })
        };
        let (seen, server) = daemon(
            listener,
            session.clone(),
            branch.clone(),
            None,
            Arc::new(Notify::new()),
            answer,
        );
        let (mut worker, mut rx) = attached(paths, &session, &branch);
        worker.want_patches(session.id, ids.clone(), 0);
        let (mut failed, mut received) = (Vec::new(), Vec::new());
        while failed.len() < 2 || received.is_empty() {
            match rx.recv().await.unwrap() {
                Update::ToolPatchFailed(tool_id) => failed.push(tool_id),
                Update::ToolPatch { tool_id, .. } => received.push(tool_id),
                Update::ToolPatchSupport(_) => panic!("the daemon can send patches"),
                _ => {}
            }
        }
        assert_eq!(failed, ids[..2]);
        assert_eq!(received, [ids[2]]);
        let asked = |id: ToolInvocationId| {
            seen.patches
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, asked)| *asked == id)
                .count()
        };
        assert_eq!(asked(ids[0]), 1);
        assert_eq!(asked(ids[1]), super::super::patches::MAX_ATTEMPTS as usize);
        // The terminal still lists them until it takes the failures in.
        worker.want_patches(session.id, ids[..2].to_vec(), 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(asked(ids[0]), 1);
        assert_eq!(asked(ids[1]), super::super::patches::MAX_ATTEMPTS as usize);

        // After a reconnection the daemon is asked again.
        broken.store(false, Ordering::SeqCst);
        worker.patches.reconnected();
        loop {
            if let Update::ToolPatchSupport(true) = rx.recv().await.unwrap() {
                break;
            }
        }
        worker.want_patches(session.id, ids[..2].to_vec(), 1);
        let mut again = patches(&mut rx, 2).await;
        again.sort_by_key(|(id, _)| ids.iter().position(|known| known == id));
        assert_eq!(again, [(ids[0], true), (ids[1], true)]);
        drop(worker);
        server.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_ephemeral_chats_patch_connections_bind_to_it_first() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let ids = (0..3).map(|_| ToolInvocationId::new()).collect::<Vec<_>>();
        let (seen, server) = daemon(
            listener,
            session.clone(),
            branch.clone(),
            None,
            Arc::new(Notify::new()),
            Arc::new(patch),
        );
        let (mut worker, mut rx) = attached(paths, &session, &branch);
        worker.private_scope = Some(session.id);
        worker.want_patches(session.id, ids.clone(), 0);
        assert_eq!(patches(&mut rx, 3).await.len(), 3);
        let binds = seen.binds.lock().unwrap().clone();
        assert!(!binds.is_empty() && binds.len() <= 2, "{binds:?}");
        assert!(binds.iter().all(|id| *id == session.id));
        drop(worker);
        server.abort();
    })
    .await
    .unwrap();
}
