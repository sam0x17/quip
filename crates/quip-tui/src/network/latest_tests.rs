//! The chat `quip continue` opens (performance design R-P14): one request
//! for the newest root chat in the directory, and the chat list read page
//! by page for a daemon that cannot read that request.

use super::*;

/// A daemon with, newest first, a sub-agent's chat and a deleted chat in
/// `here`, a chat elsewhere, the chat to open and an older one in `here`.
/// Returns the worker, its updates, the requests the daemon gets and the
/// chat to open.
fn continued(
    failures: Vec<Failure>,
) -> (
    tempfile::TempDir,
    Worker,
    mpsc::Receiver<Update>,
    mpsc::UnboundedReceiver<ClientAction>,
    PathBuf,
    SessionId,
) {
    let (directory, paths, listener) = fixture();
    let here = directory.path().join("here");
    std::fs::create_dir(&here).unwrap();
    let text = canonical(&here);
    let (mut child, child_branch) = new_chat(SessionId::new(), BranchId::new(), &text, "child");
    child.parent_id = Some(SessionId::new());
    let (mut deleted, deleted_branch) =
        new_chat(SessionId::new(), BranchId::new(), &text, "deleted");
    deleted.archived = true;
    let elsewhere = new_chat(SessionId::new(), BranchId::new(), "/", "elsewhere");
    let target = new_chat(SessionId::new(), BranchId::new(), &text, "target");
    let older = new_chat(SessionId::new(), BranchId::new(), &text, "older");
    let id = target.0.id;
    let daemon = SharedDaemon::default();
    {
        let mut daemon = daemon.lock().unwrap();
        daemon.chats = vec![
            (child, child_branch),
            (deleted, deleted_branch),
            elsewhere,
            target,
            older,
        ];
        daemon.failures = failures;
    }
    let seen = serve_directory(listener, daemon);
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(64);
    worker.updates = updates;
    (directory, worker, rx, seen, here, id)
}

fn lookups(seen: &[ClientAction]) -> (Vec<String>, usize) {
    let asked = seen
        .iter()
        .filter_map(|action| match action {
            ClientAction::LatestSessionAt { cwd } => Some(cwd.clone()),
            _ => None,
        })
        .collect();
    let pages = seen
        .iter()
        .filter(|action| matches!(action, ClientAction::ListSessionPage { .. }))
        .count();
    (asked, pages)
}

/// `quip continue` asks once, with the canonical directory, and opens the
/// chat the daemon names without reading the chat list.
#[tokio::test]
async fn continue_asks_for_the_newest_root_chat_in_one_request() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, mut worker, mut updates, mut seen, here, id) = continued(Vec::new());
        worker.continue_at(here.clone()).await.unwrap();
        let updates = drain(&mut updates);
        assert_eq!(shown(&updates).map(|session| session.id), Some(id));
        let (asked, pages) = lookups(&drain_seen(&mut seen));
        assert_eq!(asked, [canonical(&here)]);
        assert_eq!(pages, 0);
    })
    .await
    .unwrap();
}

/// A daemon that cannot read the request has the chat list read page by
/// page, which finds the same chat.
#[tokio::test]
async fn continue_reads_the_chat_list_when_the_daemon_cannot_read_the_request() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let refusal = ProtocolError::new(
            ErrorCode::InvalidRequest,
            "unknown variant `latest_session_at`",
        );
        let latest: fn(&ClientAction) -> bool =
            |action| matches!(action, ClientAction::LatestSessionAt { .. });
        let (_directory, mut worker, mut updates, mut seen, here, id) =
            continued(vec![(latest, refusal)]);
        worker.continue_at(here).await.unwrap();
        let updates = drain(&mut updates);
        assert_eq!(shown(&updates).map(|session| session.id), Some(id));
        let (asked, pages) = lookups(&drain_seen(&mut seen));
        assert_eq!(asked.len(), 1);
        assert_eq!(pages, 1);
    })
    .await
    .unwrap();
}

/// Another refusal is the launch's error, as a failed page read was.
#[tokio::test]
async fn continue_reports_any_other_refusal_of_the_request() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let refusal = ProtocolError::new(ErrorCode::Internal, "database error: disk I/O error");
        let latest: fn(&ClientAction) -> bool =
            |action| matches!(action, ClientAction::LatestSessionAt { .. });
        let (_directory, mut worker, mut updates, mut seen, here, _) =
            continued(vec![(latest, refusal)]);
        let error = worker.continue_at(here).await.unwrap_err();
        assert!(error.to_string().contains("disk I/O error"), "{error}");
        assert!(shown(&drain(&mut updates)).is_none());
        assert_eq!(lookups(&drain_seen(&mut seen)).1, 0);
    })
    .await
    .unwrap();
}
