//! The newest page while the client shows it (performance design R-P3): a
//! refresh after a commit reads only the nodes after the page's newest and
//! sends the page a full read would return.

use super::summaries::{
    Step, active_run, attached_worker, drain, finished, get_branch, get_session, mailbox,
    queued_inputs, read_branch, refused, serve, step,
};
use super::*;

/// User messages on `branch` after `after`, each with one of `texts`.
fn chain(branch: &Branch, after: Option<NodeId>, texts: &[String]) -> Vec<ConversationNode> {
    let mut parent = after;
    texts
        .iter()
        .map(|text| {
            let node = ConversationNode {
                step_ms: None,
                id: NodeId::new(),
                parent,
                session_id: branch.session_id,
                branch_id: branch.id,
                created_at: 1,
                payload: NodePayload::Message(Message::text(Role::User, text.clone())),
            };
            parent = Some(node.id);
            node
        })
        .collect()
}

fn texts(count: usize, label: &str) -> Vec<String> {
    (0..count).map(|index| format!("{label} {index}")).collect()
}

fn newest(nodes: &[ConversationNode]) -> NodeId {
    nodes.last().expect("a node").id
}

/// The read of the nodes after `after` on `branch`, answered with `nodes`
/// (oldest first) or `reply`'s error.
fn read_after(
    branch: BranchId,
    after: NodeId,
    nodes: Result<Vec<ConversationNode>, ErrorCode>,
) -> Step {
    step(move |action| {
        assert!(
            matches!(
                action,
                ClientAction::ReadBranchAfter { branch_id, after: asked, limit: 100 }
                    if *branch_id == branch && *asked == after
            ),
            "expected the nodes after {after:?}, got {action:?}"
        );
        match nodes {
            Ok(nodes) => Ok(ServerResult::Nodes(nodes.into_iter().rev().collect())),
            Err(code) => refused(code),
        }
    })
}

/// The windows the worker sent, oldest node first, as their node IDs.
fn windows(updates: &[Update]) -> Vec<Vec<NodeId>> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Error { message, .. } => panic!("unexpected error: {message}"),
            Update::History {
                nodes,
                older: false,
                ..
            } => Some(nodes.iter().map(|node| node.id).collect()),
            _ => None,
        })
        .collect()
}

fn ids(nodes: &[ConversationNode]) -> Vec<NodeId> {
    nodes.iter().map(|node| node.id).collect()
}

/// Serves `steps` on the worker's one connection.
fn daemon(listener: UnixListener, steps: Vec<Step>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        serve(&mut stream, steps).await;
        finished(stream).await;
    })
}

#[tokio::test]
async fn a_commit_reads_only_the_nodes_after_the_shown_page() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let first = chain(&branch, None, &texts(3, "first"));
        let new = chain(&branch, Some(newest(&first)), &texts(2, "new"));
        let steps = vec![
            // The first refresh reads the newest page in full.
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // A commit later, only the new nodes.
            get_session(&session),
            get_branch(&branch, 3),
            read_after(branch.id, newest(&first), Ok(new.clone())),
            active_run(None),
            mailbox(),
            // Nothing new reads nothing.
            get_session(&session),
            get_branch(&branch, 3),
            active_run(None),
            mailbox(),
            // A read that finds nothing after the page sends it again.
            get_session(&session),
            get_branch(&branch, 4),
            read_after(branch.id, newest(&new), Ok(Vec::new())),
            active_run(None),
            mailbox(),
        ];
        let server = daemon(listener, steps);
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), [ids(&first)]);
        worker.refresh().await.unwrap();
        let both = [ids(&first), ids(&new)].concat();
        assert_eq!(windows(&drain(&mut rx)), std::slice::from_ref(&both));
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), Vec::<Vec<NodeId>>::new());
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), [both]);
        assert_eq!(worker.window.newest(branch.id), Some(newest(&new)));
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// Over a run of commits of one node, a few, enough to push the oldest out
/// of the page, and more than a page holds, each refresh sends the page a
/// full read of the branch would return.
#[tokio::test]
async fn each_refresh_sends_the_page_a_full_read_would_return() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let mut nodes = chain(&branch, None, &texts(5, "start"));
        let mut steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&nodes),
            active_run(None),
            queued_inputs(),
            mailbox(),
        ];
        let mut pages = vec![ids(&nodes)];
        for (revision, count) in [1, 4, 60, 50, 1, 130, 2].into_iter().enumerate() {
            let shown = newest(&nodes);
            let new = chain(
                &branch,
                Some(shown),
                &texts(count, &format!("commit {revision}")),
            );
            nodes.extend(new.iter().cloned());
            // The daemon's page of the nodes after the shown one.
            let reply = new[new.len().saturating_sub(100)..].to_vec();
            steps.extend([
                get_session(&session),
                get_branch(&branch, revision as u64 + 3),
                read_after(branch.id, shown, Ok(reply)),
                active_run(None),
                mailbox(),
            ]);
            pages.push(ids(&nodes[nodes.len().saturating_sub(100)..]));
        }
        let server = daemon(listener, steps);
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        for page in pages {
            worker.refresh().await.unwrap();
            assert_eq!(windows(&drain(&mut rx)), [page]);
        }
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The page keeps the newest nodes a full read would return: at most 100,
/// and the newest that fit in 2 MiB of records.
#[tokio::test]
async fn the_page_keeps_the_newest_nodes_within_the_daemons_bounds() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let full = chain(&branch, None, &texts(100, "full"));
        let three = chain(&branch, Some(newest(&full)), &texts(3, "more"));
        // Two records of about 700 KB fit in a page; a third does not.
        let large = |label: &str| format!("{label} {}", "x".repeat(700_000));
        let big = chain(
            &branch,
            Some(newest(&three)),
            &[large("big 0"), large("big 1")],
        );
        let bigger = chain(&branch, Some(newest(&big)), &[large("big 2")]);
        let steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&full),
            active_run(None),
            queued_inputs(),
            mailbox(),
            get_session(&session),
            get_branch(&branch, 3),
            read_after(branch.id, newest(&full), Ok(three.clone())),
            active_run(None),
            mailbox(),
            get_session(&session),
            get_branch(&branch, 4),
            read_after(branch.id, newest(&three), Ok(big.clone())),
            active_run(None),
            mailbox(),
            get_session(&session),
            get_branch(&branch, 5),
            read_after(branch.id, newest(&big), Ok(bigger.clone())),
            active_run(None),
            mailbox(),
        ];
        let server = daemon(listener, steps);
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        drain(&mut rx);
        // Three more: the three oldest leave.
        worker.refresh().await.unwrap();
        let page = [ids(&full[3..]), ids(&three)].concat();
        assert_eq!(page.len(), 100);
        assert_eq!(windows(&drain(&mut rx)), [page]);
        // Two large records: everything older that fits stays.
        worker.refresh().await.unwrap();
        let window = &windows(&drain(&mut rx))[0];
        assert_eq!(window[window.len() - 2..], ids(&big));
        let bytes: usize = full[5..]
            .iter()
            .chain(&three)
            .chain(&big)
            .map(|node| serde_json::to_vec(node).unwrap().len())
            .sum();
        assert!(bytes <= quip_types::MAX_PAGE_BYTES, "{bytes}");
        assert_eq!(window, &[ids(&full[5..]), ids(&three), ids(&big)].concat());
        // A third does not fit with them: only the last two large ones stay.
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), [vec![big[1].id, bigger[0].id]]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// More nodes than a page holds arrive between two refreshes: the reply is
/// the branch's newest page, which replaces the shown one without another
/// read, and the next refresh follows it.
#[tokio::test]
async fn more_new_nodes_than_a_page_holds_replace_it() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let first = chain(&branch, None, &texts(2, "first"));
        let skipped = chain(&branch, Some(newest(&first)), &texts(1, "unread"));
        let page = chain(&branch, Some(newest(&skipped)), &texts(100, "page"));
        let next = chain(&branch, Some(newest(&page)), &texts(1, "next"));
        let steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            get_session(&session),
            get_branch(&branch, 3),
            read_after(branch.id, newest(&first), Ok(page.clone())),
            active_run(None),
            mailbox(),
            get_session(&session),
            get_branch(&branch, 4),
            read_after(branch.id, newest(&page), Ok(next.clone())),
            active_run(None),
            mailbox(),
        ];
        let server = daemon(listener, steps);
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        drain(&mut rx);
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), [ids(&page)]);
        worker.refresh().await.unwrap();
        assert_eq!(
            windows(&drain(&mut rx)),
            [[ids(&page[1..]), ids(&next)].concat()]
        );
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// A node the daemon no longer finds on the branch's path, or a daemon that
/// cannot read the request, makes the same refresh read the page in full.
#[tokio::test]
async fn a_refused_read_after_the_page_reads_it_in_full() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let first = chain(&branch, None, &texts(2, "first"));
        let other = chain(&branch, None, &texts(2, "other"));
        let third = chain(&branch, None, &texts(1, "third"));
        let steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            get_session(&session),
            get_branch(&branch, 3),
            read_after(branch.id, newest(&first), Err(ErrorCode::Conflict)),
            read_branch(&other),
            active_run(None),
            mailbox(),
            get_session(&session),
            get_branch(&branch, 4),
            read_after(branch.id, newest(&other), Err(ErrorCode::InvalidRequest)),
            read_branch(&third),
            active_run(None),
            mailbox(),
        ];
        let server = daemon(listener, steps);
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        drain(&mut rx);
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), [ids(&other)]);
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), [ids(&third)]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The worker keeps a page only once the client has it: a refresh that
/// fails after its read, or whose read fails, leaves the next refresh asking
/// after the page the client still shows.
#[tokio::test]
async fn a_failed_refresh_keeps_the_page_the_client_shows() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let first = chain(&branch, None, &texts(2, "first"));
        let new = chain(&branch, Some(newest(&first)), &texts(1, "new"));
        let after = newest(&first);
        let steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // The run's read fails before the page is sent.
            get_session(&session),
            get_branch(&branch, 3),
            read_after(branch.id, after, Ok(new.clone())),
            step(|action| {
                assert!(matches!(action, ClientAction::GetActiveRun { .. }));
                refused(ErrorCode::Internal)
            }),
            // The read itself fails.
            get_session(&session),
            get_branch(&branch, 3),
            read_after(branch.id, after, Err(ErrorCode::Busy)),
            get_session(&session),
            get_branch(&branch, 3),
            read_after(branch.id, after, Ok(new.clone())),
            active_run(None),
            mailbox(),
        ];
        let server = daemon(listener, steps);
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        drain(&mut rx);
        assert!(worker.refresh().await.is_err());
        assert_eq!(windows(&drain(&mut rx)), Vec::<Vec<NodeId>>::new());
        assert_eq!(worker.window.newest(branch.id), Some(after));
        assert!(worker.refresh().await.is_err());
        assert_eq!(worker.window.newest(branch.id), Some(after));
        worker.refresh().await.unwrap();
        assert_eq!(
            windows(&drain(&mut rx)),
            [[ids(&first), ids(&new)].concat()]
        );
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// An older page leaves the newest one, so `/latest` reads it in full, as
/// it does from the newest page too; so does another active branch.
#[tokio::test]
async fn an_older_page_latest_and_another_branch_read_the_page_in_full() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let first = chain(&branch, None, &texts(3, "first"));
        let older = chain(&branch, None, &texts(1, "older"));
        let other = Branch {
            id: BranchId::new(),
            ..branch.clone()
        };
        let switched = Session {
            active_branch: other.id,
            metadata_revision: session.metadata_revision + 1,
            ..session.clone()
        };
        let forked = chain(&other, Some(first[0].id), &texts(1, "forked"));
        let steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // `/older`: the page before the shown one.
            read_branch(&older),
            // `/latest`: the newest page in full.
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&first),
            active_run(None),
            mailbox(),
            // `/latest` from the newest page also reads it in full.
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&first),
            active_run(None),
            mailbox(),
            // Another active branch.
            get_session(&switched),
            get_branch(&other, 1),
            // The footer's totals are read for it first.
            step(|action| {
                assert!(matches!(action, ClientAction::GetSessionStats { .. }));
                refused(ErrorCode::Internal)
            }),
            read_branch(&forked),
            active_run(None),
            queued_inputs(),
            mailbox(),
        ];
        let server = daemon(listener, steps);
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        drain(&mut rx);
        worker.handle(Action::Older(first[0].id)).await.unwrap();
        assert_eq!(worker.window.newest(branch.id), None);
        drain(&mut rx);
        for _ in 0..2 {
            worker.handle(Action::Latest).await.unwrap();
            assert_eq!(windows(&drain(&mut rx)), [ids(&first)]);
        }
        worker.refresh().await.unwrap();
        assert_eq!(windows(&drain(&mut rx)), [ids(&forked)]);
        assert_eq!(worker.window.newest(other.id), Some(newest(&forked)));
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}
