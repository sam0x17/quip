//! The footer's token totals (performance design R-P8): the worker reads
//! the chat's statistics before it shows a chat and when the active branch
//! changes, between its reads of the branch and of the newest window, adds
//! what later windows add, and reads them again when a window does not reach
//! back to the last node counted.

use super::summaries::{
    Reply, Step, active_run, attached_worker, drain, finished, get_session, mailbox, queued_inputs,
    read_branch, read_newer, refused, serve, step,
};
use super::*;
use quip_types::{ImportedMetadata, SHUTDOWN_ADMISSION_CLOSED};

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
    }
}

fn node(branch: &Branch, parent: Option<NodeId>, payload: NodePayload) -> ConversationNode {
    ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        parent,
        session_id: branch.session_id,
        branch_id: branch.id,
        created_at: 1,
        payload,
    }
}

fn reply(usage: TokenUsage) -> NodePayload {
    NodePayload::Message(Message {
        usage: Some(usage),
        ..Message::text(Role::Assistant, "reply")
    })
}

/// Replies on `branch` that follow `after`, one with each of `usages`.
fn replies(branch: &Branch, after: Option<NodeId>, usages: &[TokenUsage]) -> Vec<ConversationNode> {
    let mut parent = after;
    usages
        .iter()
        .map(|usage| {
            let node = node(branch, parent, reply(usage.clone()));
            parent = Some(node.id);
            node
        })
        .collect()
}

fn head(nodes: &[ConversationNode]) -> Option<NodeId> {
    nodes.last().map(|node| node.id)
}

/// The read of `branch`, ending at `head`, at `revision`.
fn branch_at(branch: &Branch, head: Option<NodeId>, revision: Revision) -> Step {
    let branch = Branch {
        head,
        context_revision: revision,
        ..branch.clone()
    };
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetBranch { branch_id } if *branch_id == branch.id),
            "{action:?}"
        );
        Ok(ServerResult::Branch(branch))
    })
}

/// The read of `session`'s statistics, answered with `reply`.
fn stats(session: SessionId, reply: Reply) -> Step {
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetSessionStats { session_id } if *session_id == session),
            "expected the chat's statistics, got {action:?}"
        );
        reply
    })
}

fn counting(usage: TokenUsage) -> Reply {
    Ok(ServerResult::SessionStats(SessionStats {
        usage,
        ..SessionStats::default()
    }))
}

/// The totals the worker sent, in order.
fn totals(updates: &[Update]) -> Vec<(SessionId, Option<TokenUsage>)> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Error { message, .. } => panic!("unexpected error: {message}"),
            Update::Totals { session_id, usage } => Some((*session_id, usage.clone())),
            _ => None,
        })
        .collect()
}

/// A shown chat whose totals were not read yet.
fn uncounted_worker(
    paths: RuntimePaths,
    session: &Session,
    branch: &Branch,
) -> (Worker, mpsc::Receiver<Update>) {
    let (mut worker, rx) = attached_worker(paths, session, branch);
    worker.totals = Default::default();
    (worker, rx)
}

#[test]
fn each_node_adds_what_the_session_statistics_count_for_it() {
    let (_, branch) = session();
    let native = usage(100, 10, 60, 20);
    let message = |role, usage: &TokenUsage| {
        node(
            &branch,
            None,
            NodePayload::Message(Message {
                usage: Some(usage.clone()),
                ..Message::text(role, "text")
            }),
        )
    };
    let interrupted = |kind: &str, usage: &TokenUsage| {
        node(
            &branch,
            None,
            NodePayload::InterruptedAssistant {
                run_id: RunId::new(),
                content: Vec::new(),
                model: None,
                usage: Some(usage.clone()),
                reason: "stopped".into(),
                partial_response: serde_json::json!({ "kind": kind }),
                failure: None,
            },
        )
    };
    // Replies and tool results count; a native prompt holds its cache.
    assert_eq!(
        totals::counted(&message(Role::Assistant, &native)),
        Some(native.clone())
    );
    assert_eq!(
        totals::counted(&message(Role::Tool, &native)),
        Some(native.clone())
    );
    assert_eq!(totals::counted(&message(Role::User, &native)), None);
    // A stream cut short can report its cache before its prompt.
    assert_eq!(
        totals::counted(&interrupted("stream", &usage(0, 3, 50, 0))),
        Some(usage(50, 3, 50, 0))
    );
    // An interruption that only records an uncertain tool call counts
    // nothing.
    assert_eq!(
        totals::counted(&interrupted("tool_uncertainty", &native)),
        None
    );
    // An imported entry keeps its cache beside the prompt.
    let imported = node(
        &branch,
        None,
        NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage(39, 6, 8, 3))),
    );
    assert_eq!(totals::counted(&imported), Some(usage(50, 6, 8, 3)));
    // So do Claude and Codex replies, whole or interrupted.
    let external = usage(14, 41, 4_096, 322);
    let from = |model: &str| {
        node(
            &branch,
            None,
            NodePayload::Message(Message {
                model: Some(model.into()),
                usage: Some(external.clone()),
                ..Message::text(Role::Assistant, "text")
            }),
        )
    };
    let whole = usage(4_432, 41, 4_096, 322);
    assert_eq!(
        totals::counted(&from("claude/claude-opus-5-5")),
        Some(whole.clone())
    );
    assert_eq!(totals::counted(&from("codex/gpt-5.5")), Some(whole.clone()));
    assert_eq!(
        totals::counted(&from("local-qwen4")),
        Some(usage(4_418, 41, 4_096, 322))
    );
    let mut cut = interrupted("stream", &external);
    if let NodePayload::InterruptedAssistant { model, .. } = &mut cut.payload {
        *model = Some("claude/claude-opus-5-5".into());
    }
    assert_eq!(totals::counted(&cut), Some(whole));
    let mut sum = usage(1, 1, 1, 1);
    totals::add(&mut sum, &usage(u64::MAX, 2, 3, 4));
    assert_eq!(sum, usage(u64::MAX, 3, 4, 5));
}

#[tokio::test]
async fn attaching_sends_the_whole_chats_totals_before_the_chat() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(&branch, None, &[usage(100, 10, 60, 0)]);
        let chat = usage(900, 40, 500, 10);
        let attach = {
            let (session, branch, nodes, chat) =
                (session.clone(), branch.clone(), nodes.clone(), chat.clone());
            move || {
                vec![
                    {
                        let session = session.clone();
                        step(move |action| {
                            assert!(matches!(action, ClientAction::BindSession { .. }));
                            Ok(ServerResult::BoundSession {
                                session,
                                ephemeral: false,
                            })
                        })
                    },
                    step(move |action| {
                        assert!(matches!(action, ClientAction::GetProjectTrust { .. }));
                        Ok(quiet_trust(id))
                    }),
                    branch_at(&branch, head(&nodes), 2),
                    stats(id, counting(chat.clone())),
                    read_branch(&nodes),
                    active_run(None),
                    step(move |action| {
                        assert!(matches!(action, ClientAction::GetChatModels { .. }));
                        Ok(ServerResult::ChatModels(launch_chat_models(id, 3)))
                    }),
                    queued_inputs(),
                ]
            }
        };
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, attach()).await;
            // Shown again, as after the picker: the client may have
            // forgotten them, so they are read and sent again.
            serve(&mut stream, attach()).await;
            finished(stream).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        for _ in 0..2 {
            worker.attach(id).await.unwrap();
            let updates = drain(&mut rx);
            let sent = updates
                .iter()
                .position(|update| matches!(update, Update::Totals { .. }))
                .expect("the totals");
            let shown = updates
                .iter()
                .position(|update| matches!(update, Update::Attached { .. }))
                .expect("the chat");
            assert_eq!(sent + 1, shown, "the totals come right before the chat");
            assert_eq!(totals(&updates), [(id, Some(chat.clone()))]);
        }
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The client keeps one chat's totals, so another chat's wait for the steps
/// of its attach that can fail: an attach that fails after its reading
/// sends none, and the one that succeeds sends them with the chat.
#[tokio::test]
async fn another_chats_totals_wait_for_its_attach_to_succeed() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(&branch, None, &[usage(100, 10, 60, 0)]);
        let chat = usage(900, 40, 500, 10);
        let until_runs = {
            let (session, branch, nodes, chat) =
                (session.clone(), branch.clone(), nodes.clone(), chat.clone());
            move || {
                vec![
                    {
                        let session = session.clone();
                        step(move |action| {
                            assert!(matches!(action, ClientAction::BindSession { .. }));
                            Ok(ServerResult::BoundSession {
                                session,
                                ephemeral: false,
                            })
                        })
                    },
                    step(move |action| {
                        assert!(matches!(action, ClientAction::GetProjectTrust { .. }));
                        Ok(quiet_trust(id))
                    }),
                    branch_at(&branch, head(&nodes), 2),
                    stats(id, counting(chat.clone())),
                    read_branch(&nodes),
                ]
            }
        };
        let mut failing = until_runs();
        failing.push(step(|action| {
            assert!(matches!(action, ClientAction::GetActiveRun { .. }));
            refused(ErrorCode::Internal)
        }));
        let mut succeeding = until_runs();
        succeeding.extend([
            active_run(None),
            step(move |action| {
                assert!(matches!(action, ClientAction::GetChatModels { .. }));
                Ok(ServerResult::ChatModels(launch_chat_models(id, 3)))
            }),
            queued_inputs(),
        ]);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, failing).await;
            serve(&mut stream, succeeding).await;
            finished(stream).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        assert!(worker.attach(id).await.is_err());
        let updates = drain(&mut rx);
        assert!(
            !updates
                .iter()
                .any(|update| matches!(update, Update::Totals { .. } | Update::Attached { .. })),
            "the failed attach sent the totals or the chat"
        );
        // Nor does the worker take the page it read as shown.
        assert_eq!(worker.window.newest(branch.id), None);
        worker.attach(id).await.unwrap();
        assert_eq!(worker.window.newest(branch.id), head(&nodes));
        let updates = drain(&mut rx);
        let sent = updates
            .iter()
            .position(|update| matches!(update, Update::Totals { .. }))
            .expect("the totals");
        assert!(matches!(updates[sent + 1], Update::Attached { .. }));
        assert_eq!(totals(&updates), [(id, Some(chat))]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn new_replies_extend_the_totals_without_reading_the_chat_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let first = replies(
            &branch,
            None,
            &[usage(100, 10, 60, 0), usage(150, 20, 100, 0)],
        );
        let mut second = first.clone();
        second.extend(replies(&branch, head(&first), &[usage(200, 5, 150, 0)]));
        let chat = usage(900, 40, 500, 10);
        let steps = vec![
            get_session(&session),
            branch_at(&branch, head(&first), 2),
            stats(id, counting(chat.clone())),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // One more reply: the window still holds the last node counted.
            get_session(&session),
            branch_at(&branch, head(&second), 3),
            read_newer(&second),
            active_run(None),
            mailbox(),
            // Nothing new reads nothing and sends nothing.
            get_session(&session),
            branch_at(&branch, head(&second), 3),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(chat))]);
        worker.refresh().await.unwrap();
        assert_eq!(
            totals(&drain(&mut rx)),
            [(id, Some(usage(1_100, 45, 650, 10)))]
        );
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), []);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_window_past_the_last_node_counted_reads_the_chat_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let first = replies(&branch, None, &[usage(100, 10, 0, 0)]);
        // More arrived than one window holds: the window starts after a
        // node the client never read.
        let later = replies(&branch, Some(NodeId::new()), &[usage(300, 30, 0, 0)]);
        let steps = vec![
            get_session(&session),
            branch_at(&branch, head(&first), 2),
            stats(id, counting(usage(100, 10, 0, 0))),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            get_session(&session),
            branch_at(&branch, head(&later), 3),
            read_newer(&later),
            stats(id, counting(usage(5_000, 400, 0, 0))),
            branch_at(&branch, head(&later), 3),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        drain(&mut rx);
        worker.refresh().await.unwrap();
        assert_eq!(
            totals(&drain(&mut rx)),
            [(id, Some(usage(5_000, 400, 0, 0)))]
        );
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// A chat that grew between the read of its branch and the read of its
/// window is read once more, followed by its branch, whose end the reading
/// counts up to; later windows count from there.
#[tokio::test]
async fn a_chat_that_grows_while_it_is_counted_is_read_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(
            &branch,
            None,
            &[usage(1, 0, 0, 0), usage(10, 0, 0, 0), usage(100, 0, 0, 0)],
        );
        let at = |count: usize| head(&nodes[..count]);
        let steps = vec![
            get_session(&session),
            branch_at(&branch, at(1), 2),
            stats(id, counting(usage(1, 0, 0, 0))),
            // A reply landed after the statistics.
            read_branch(&nodes[..2]),
            stats(id, counting(usage(11, 0, 0, 0))),
            branch_at(&branch, at(2), 3),
            active_run(None),
            queued_inputs(),
            mailbox(),
            get_session(&session),
            branch_at(&branch, at(3), 4),
            read_newer(&nodes),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(11, 0, 0, 0)))]);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(111, 0, 0, 0)))]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// Each reading scans the whole chat on the daemon's journal worker, which
/// serves nothing else meanwhile, so a chat that keeps growing is read at
/// most twice: the second reading stands with the branch's end after it,
/// missing what was appended in between, and later windows count from
/// that end.
#[tokio::test]
async fn a_chat_that_keeps_growing_is_read_at_most_twice() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(&branch, None, &vec![usage(1, 0, 0, 0); 6]);
        let at = |count: usize| head(&nodes[..count]);
        let steps = vec![
            get_session(&session),
            branch_at(&branch, at(1), 2),
            stats(id, counting(usage(1, 0, 0, 0))),
            read_branch(&nodes[..2]),
            // The second reading counts two replies; a third landed before
            // the branch was read.
            stats(id, counting(usage(2, 0, 0, 0))),
            branch_at(&branch, at(3), 3),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // The next window counts from the end that reading stood with.
            get_session(&session),
            branch_at(&branch, at(6), 4),
            read_newer(&nodes),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(2, 0, 0, 0)))]);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(5, 0, 0, 0)))]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn another_active_branch_reads_the_chat_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let first = replies(&branch, None, &[usage(100, 10, 0, 0)]);
        let other = Branch {
            id: BranchId::new(),
            ..branch.clone()
        };
        let switched = Session {
            active_branch: other.id,
            metadata_revision: session.metadata_revision + 1,
            ..session.clone()
        };
        let on_other = replies(&other, head(&first), &[usage(7, 1, 0, 0)]);
        let steps = vec![
            get_session(&session),
            branch_at(&branch, head(&first), 2),
            stats(id, counting(usage(100, 10, 0, 0))),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            get_session(&switched),
            branch_at(&other, head(&on_other), 1),
            stats(id, counting(usage(107, 11, 0, 0))),
            read_branch(&on_other),
            active_run(None),
            queued_inputs(),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        drain(&mut rx);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(107, 11, 0, 0)))]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// Statistics the daemon refuses leave the footer counting what the
/// client reads, with no error, and are not asked for again until the chat
/// or branch changes.
#[tokio::test]
async fn totals_the_daemon_cannot_count_are_not_asked_for_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let first = replies(&branch, None, &[usage(100, 10, 0, 0)]);
        let mut second = first.clone();
        second.extend(replies(&branch, head(&first), &[usage(1, 1, 0, 0)]));
        let steps = vec![
            get_session(&session),
            branch_at(&branch, head(&first), 2),
            stats(id, refused(ErrorCode::Internal)),
            read_branch(&first),
            active_run(None),
            queued_inputs(),
            mailbox(),
            get_session(&session),
            branch_at(&branch, head(&second), 3),
            read_newer(&second),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), []);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// A daemon draining to stop fails the refresh as its other refusals do,
/// and the next refresh reads the statistics again.
#[tokio::test]
async fn a_stopping_daemon_leaves_the_totals_to_read_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(&branch, None, &[usage(100, 10, 0, 0)]);
        let steps = vec![
            get_session(&session),
            branch_at(&branch, head(&nodes), 2),
            stats(
                id,
                Err(ProtocolError::new(
                    ErrorCode::Busy,
                    SHUTDOWN_ADMISSION_CLOSED,
                )),
            ),
            get_session(&session),
            branch_at(&branch, head(&nodes), 2),
            stats(id, counting(usage(100, 10, 0, 0))),
            read_branch(&nodes),
            active_run(None),
            queued_inputs(),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        assert!(worker.refresh().await.is_err());
        assert_eq!(totals(&drain(&mut rx)), []);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(100, 10, 0, 0)))]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The statistics of a large chat whose journal is not cached take longer
/// than the worker's usual two seconds for a request; the refresh waits for
/// them instead of failing and closing the connection.
#[tokio::test]
async fn a_slow_reading_is_waited_for() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(&branch, None, &[usage(100, 10, 0, 0)]);
        let before = vec![get_session(&session), branch_at(&branch, head(&nodes), 2)];
        let after = vec![
            read_branch(&nodes),
            active_run(None),
            queued_inputs(),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, before).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(
                request.action,
                ClientAction::GetSessionStats { session_id } if session_id == id
            ));
            tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_millis(200)).await;
            reply_result(&mut stream, &request, counting(usage(100, 10, 0, 0))).await;
            serve(&mut stream, after).await;
            finished(stream).await;
        });
        let (mut worker, mut rx) = uncounted_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(100, 10, 0, 0)))]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}
