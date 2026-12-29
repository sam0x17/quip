//! The worker delivers the newest window first, counts whole chats on a
//! separate connection and extends the counts from incremental windows.

use super::summaries::{
    Reply, Step, active_run, attached_worker, drain, finished, get_session, queued_inputs,
    read_branch, refused, serve, step,
};
use super::*;
use quip_types::{ImportedMetadata, UsageCursor};

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        generation: None,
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
            matches!(action, ClientAction::GetSessionStats { session_id, aggregate_only: true } if *session_id == session),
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

fn cursor(through: u64) -> UsageCursor {
    UsageCursor {
        through,
        imports: 0,
    }
}

fn activity(
    session: &Session,
    after: Option<UsageCursor>,
    cursor: UsageCursor,
    recount: bool,
) -> Step {
    let session = session.clone();
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetSessionActivity { session_id, branch_id, after: seen, checkout: false }
            if *session_id == session.id && *branch_id == session.active_branch && *seen == after),
            "{action:?}"
        );
        Ok(ServerResult::SessionActivity {
            checkout: None,
            session,
            cursor,
            recount,
        })
    })
}

fn baseline(session: &Session) -> Step {
    activity(session, None, cursor(10), false)
}

fn verified(session: &Session) -> Step {
    activity(session, Some(cursor(10)), cursor(10), false)
}

fn unsupported(after: Option<UsageCursor>) -> Step {
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetSessionActivity { after: seen, .. } if *seen == after),
            "{action:?}"
        );
        refused(ErrorCode::InvalidRequest)
    })
}

/// The totals the worker sent, in order.
fn totals(updates: &[Update]) -> Vec<(SessionId, Option<TokenUsage>)> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Error { message, .. } => panic!("unexpected error: {message}"),
            Update::Totals {
                session_id, usage, ..
            } => Some((*session_id, usage.clone())),
            _ => None,
        })
        .collect()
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
async fn an_attach_shows_history_before_requesting_the_whole_chats_totals() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(&branch, None, &[usage(100, 10, 60, 0)]);
        let attach = {
            let (session, branch, nodes) = (session.clone(), branch.clone(), nodes.clone());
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
            // Reattaching drops the unfinished first count.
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
            assert_eq!(
                sent + 1,
                shown,
                "the previous count clears when the chat opens"
            );
            assert_eq!(totals(&updates), [(id, None)]);
        }
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The previous chat keeps its totals until the next attach succeeds.
#[tokio::test]
async fn another_chats_totals_wait_for_its_attach_to_succeed() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let nodes = replies(&branch, None, &[usage(100, 10, 60, 0)]);
        let until_runs = {
            let (session, branch, nodes) = (session.clone(), branch.clone(), nodes.clone());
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
        assert_eq!(totals(&updates), [(id, None)]);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// Drive just the worker's background read. Its connection must close
/// after these steps, without sending a second unrelated request.
async fn complete(worker: &mut Worker, listener: &UnixListener, steps: Vec<Step>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        };
        let (result, ()) = tokio::join!(worker.totals.reading(), server);
        worker.finish_totals(result).await;
    })
    .await
    .unwrap();
}

async fn foreground(
    worker: &mut Worker,
    listener: &UnixListener,
) -> BufReader<tokio::net::UnixStream> {
    let (client, socket) = tokio::join!(Client::connect(&worker.paths), listener.accept());
    worker.client = Some(client.unwrap());
    BufReader::new(socket.unwrap().0)
}

async fn metadata(
    worker: &mut Worker,
    stream: &mut BufReader<tokio::net::UnixStream>,
    session: &Session,
    steps: Vec<Step>,
) {
    let (response, ()) = tokio::join!(worker.refresh_session(session.id), serve(stream, steps));
    assert_eq!(response.unwrap(), *session);
}

#[tokio::test]
async fn an_off_branch_append_replaces_the_count_without_holding_a_reader_between_polls() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.totals = Default::default();
        let nodes = replies(&branch, None, &[usage(1, 0, 0, 0), usage(2, 0, 0, 0)]);
        let first = head(&nodes[..1]);
        worker.update_totals(&branch, &nodes[..1]).await;
        complete(
            &mut worker,
            &listener,
            vec![
                baseline(&session),
                stats(id, counting(usage(1, 0, 0, 0))),
                branch_at(&branch, first, 2),
                verified(&session),
            ],
        )
        .await;
        assert_eq!(
            totals(&drain(&mut rx)),
            [(id, None), (id, Some(usage(1, 0, 0, 0)))]
        );

        let mut stream = foreground(&mut worker, &listener).await;
        metadata(&mut worker, &mut stream, &session, vec![verified(&session)]).await;
        // The timestamp, branch and head are all unchanged.
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![activity(&session, Some(cursor(10)), cursor(17), true)],
        )
        .await;
        // Further ticks use ordinary metadata while the count is pending.
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![get_session(&session)],
        )
        .await;
        assert!(totals(&drain(&mut rx)).is_empty());

        // The page advanced after the count's branch check but before
        // the result reached the client. Extend it by the active reply once.
        worker.update_totals(&branch, &nodes).await;
        worker
            .window
            .keep(window::Change::Replace(window::Shown::new(
                branch.id,
                nodes.clone(),
            )));
        complete(
            &mut worker,
            &listener,
            vec![
                activity(&session, None, cursor(17), false),
                stats(id, counting(usage(101, 0, 0, 0))),
                branch_at(&branch, first, 2),
                activity(&session, Some(cursor(17)), cursor(19), false),
            ],
        )
        .await;
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(103, 0, 0, 0)))]);
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![activity(&session, Some(cursor(19)), cursor(22), false)],
        )
        .await;
        worker.update_totals(&branch, &nodes).await;
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![activity(&session, Some(cursor(22)), cursor(22), false)],
        )
        .await;
        assert!(totals(&drain(&mut rx)).is_empty());
        drop(worker);
        finished(stream).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_revision_only_import_during_a_count_discards_the_racing_result() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    worker.update_totals(&branch, &[]).await;
    let imported = UsageCursor {
        imports: 1,
        ..cursor(10)
    };
    let final_usage = usage(77, 8, 0, 0);
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(usage(1, 0, 0, 0))),
            branch_at(&branch, None, 1),
            activity(&session, Some(cursor(10)), imported, true),
            stats(id, counting(final_usage.clone())),
            branch_at(&branch, None, 1),
            activity(&session, Some(imported), imported, false),
        ],
    )
    .await;
    assert_eq!(
        totals(&drain(&mut rx)),
        [(id, None), (id, Some(final_usage))]
    );
}

#[tokio::test]
async fn a_branch_switch_inside_the_reader_never_publishes_the_previous_count() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    worker.update_totals(&branch, &[]).await;
    let changed = Session {
        active_branch: BranchId::new(),
        ..session.clone()
    };
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(usage(1, 0, 0, 0))),
            branch_at(&branch, None, 1),
            step(move |action| {
                assert!(matches!(
                    action,
                    ClientAction::GetSessionActivity { after: Some(_), .. }
                ));
                Ok(ServerResult::SessionActivity {
                    checkout: None,
                    session: changed,
                    cursor: cursor(10),
                    recount: false,
                })
            }),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
}

#[tokio::test]
async fn repeated_transient_failures_back_off_then_recover_on_an_idle_tick() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.totals = Default::default();
        worker.update_totals(&branch, &[]).await;
        complete(
            &mut worker,
            &listener,
            vec![
                baseline(&session),
                stats(id, counting(usage(1, 0, 0, 0))),
                branch_at(&branch, None, 1),
                verified(&session),
            ],
        )
        .await;
        let mut stream = foreground(&mut worker, &listener).await;
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![activity(&session, Some(cursor(10)), cursor(50), true)],
        )
        .await;
        assert_eq!(
            totals(&drain(&mut rx)),
            [(id, None), (id, Some(usage(1, 0, 0, 0)))]
        );
        let busy = || {
            vec![
                activity(&session, None, cursor(50), false),
                stats(id, refused(ErrorCode::Busy)),
            ]
        };
        worker.run = Some(running_run(&session));
        complete(&mut worker, &listener, busy()).await;
        // The first miss must release the stale total. The window can
        // keep advancing through a long run before an idle retry is due.
        assert!(matches!(drain(&mut rx).as_slice(), [
            Update::Totals { session_id, usage: None, counting: false }
        ] if *session_id == id));
        let nodes = replies(
            &branch,
            None,
            &[usage(2, 0, 0, 0), usage(3, 0, 0, 0), usage(4, 0, 0, 0)],
        );
        worker.update_totals(&branch, &nodes[..1]).await;
        worker.retry_idle_totals(id, branch.id).await;
        worker.run.as_mut().unwrap().state = RunState::Waiting;
        worker.update_totals(&branch, &nodes[..2]).await;
        worker.retry_idle_totals(id, branch.id).await;
        assert!(totals(&drain(&mut rx)).is_empty());
        tokio::select! {
            _ = listener.accept() => panic!("retry during a run"),
            _ = worker.totals.reading() => panic!("unexpected reader"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {},
        }
        worker.run = None;
        worker.retry_idle_totals(id, branch.id).await;
        complete(&mut worker, &listener, busy()).await;
        assert!(totals(&drain(&mut rx)).is_empty());
        worker.retry_idle_totals(id, branch.id).await;
        tokio::select! {
            _ = listener.accept() => panic!("early retry"),
            _ = worker.totals.reading() => panic!("unexpected reader"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {},
        }
        worker
            .retry_idle_totals_at(id, branch.id, Instant::now() + Duration::from_secs(60))
            .await;
        complete(
            &mut worker,
            &listener,
            vec![
                activity(&session, None, cursor(50), false),
                stats(id, counting(usage(8, 0, 0, 0))),
                branch_at(&branch, head(&nodes[..2]), 3),
                activity(&session, Some(cursor(50)), cursor(50), false),
            ],
        )
        .await;
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(8, 0, 0, 0)))]);
        worker.update_totals(&branch, &nodes).await;
        worker.update_totals(&branch, &nodes).await;
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(12, 0, 0, 0)))]);
        drop(worker);
        finished(stream).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_reconnect_preserves_checked_activity_or_recounts_after_an_older_daemon() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.totals = Default::default();
        worker.update_totals(&branch, &[]).await;
        complete(
            &mut worker,
            &listener,
            vec![
                activity(&session, None, cursor(50), false),
                stats(id, counting(usage(3, 0, 0, 0))),
                branch_at(&branch, None, 1),
                activity(&session, Some(cursor(50)), cursor(50), false),
            ],
        )
        .await;
        drain(&mut rx);
        let mut stream = foreground(&mut worker, &listener).await;
        // A lost poll leaves the last cursor intact for a reconnect.
        let drop_reply = async move {
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GetSessionActivity { after: Some(seen), .. } if seen == cursor(50)));
            drop(stream);
        };
        let (failed, ()) = tokio::join!(worker.refresh_session(id), drop_reply);
        assert!(failed.is_err());
        assert!(worker.client.is_none());
        // A reconnect to an older daemon disables this poll. Both reads
        // still use the same new foreground socket.
        let connect = async |steps| {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            stream
        };
        let (mut stream, reply) = tokio::join!(
            connect(vec![unsupported(Some(cursor(50))), get_session(&session)]),
            worker.refresh_session(id)
        );
        assert_eq!(reply.unwrap(), session);
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![get_session(&session)],
        )
        .await;
        worker.client = None;
        finished(stream).await;

        // An unrelated request reconnects to a newer daemon. An append
        // on a different branch did not move the active head. The first
        // cursor says nothing about that gap, even with recount false.
        let (mut stream, reply) = tokio::join!(
            connect(vec![branch_at(&branch, None, 1)]),
            worker.branch(branch.id)
        );
        assert_eq!(reply.unwrap().id, branch.id);
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![activity(&session, None, cursor(77), false)],
        )
        .await;
        complete(
            &mut worker,
            &listener,
            vec![
                activity(&session, None, cursor(77), false),
                stats(id, counting(usage(9, 0, 0, 0))),
                branch_at(&branch, None, 1),
                activity(&session, Some(cursor(77)), cursor(77), false),
            ],
        )
        .await;
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(9, 0, 0, 0)))]);
        metadata(
            &mut worker,
            &mut stream,
            &session,
            vec![activity(&session, Some(cursor(77)), cursor(78), false)],
        )
        .await;
        drop(worker);
        finished(stream).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn new_replies_extend_the_totals_and_a_gap_reads_the_whole_chat_again() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    let mut nodes = replies(&branch, None, &[usage(100, 10, 60, 0)]);
    worker.update_totals(&branch, &nodes).await;
    assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
    let chat = usage(900, 40, 500, 10);
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(chat.clone())),
            branch_at(&branch, head(&nodes), 2),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, Some(chat))]);
    nodes.extend(replies(&branch, head(&nodes), &[usage(200, 5, 150, 0)]));
    worker.update_totals(&branch, &nodes).await;
    worker.update_totals(&branch, &nodes).await;
    assert_eq!(
        totals(&drain(&mut rx)),
        [(id, Some(usage(1100, 45, 650, 10)))]
    );
    let later = replies(&branch, Some(NodeId::new()), &[usage(300, 30, 0, 0)]);
    worker.update_totals(&branch, &later).await;
    assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
    let whole = usage(5_000, 400, 0, 0);
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(whole.clone())),
            branch_at(&branch, head(&later), 3),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, Some(whole))]);
}

#[tokio::test]
async fn a_reply_during_the_scan_is_counted_exactly_once() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    let nodes = replies(
        &branch,
        None,
        &[usage(1, 0, 0, 0), usage(10, 0, 0, 0), usage(100, 0, 0, 0)],
    );
    worker.update_totals(&branch, &nodes[..1]).await;
    drain(&mut rx);
    let end = head(&nodes[..2]);
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(usage(1, 0, 0, 0))),
            branch_at(&branch, end, 3),
            verified(&session),
            stats(id, counting(usage(11, 0, 0, 0))),
            branch_at(&branch, end, 3),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(11, 0, 0, 0)))]);
    worker.update_totals(&branch, &nodes).await;
    assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(111, 0, 0, 0)))]);
}

#[tokio::test]
async fn a_busy_chat_limits_each_count_to_two_scans_and_never_publishes_an_unstable_total() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    worker.update_totals(&branch, &[]).await;
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(usage(1, 0, 0, 0))),
            branch_at(&branch, Some(NodeId::new()), 3),
            verified(&session),
            stats(id, counting(usage(2, 0, 0, 0))),
            branch_at(&branch, Some(NodeId::new()), 4),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
    // Once the run stops, another refresh makes one final reading.
    worker.retry_idle_totals(id, branch.id).await;
    let chat = usage(3, 0, 0, 0);
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(chat.clone())),
            branch_at(&branch, None, 5),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, Some(chat))]);
}

#[tokio::test]
async fn another_active_branch_closes_the_previous_read_and_rebinds_the_temporary_chat() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    worker.update_totals(&branch, &[]).await;
    let mut old = tokio::select! {
        socket = listener.accept() => BufReader::new(socket.unwrap().0),
        _ = worker.totals.reading() => panic!("no statistics yet"),
    };
    tokio::select! {
        request = read_request(&mut old) => assert!(matches!(request.action, ClientAction::GetSessionActivity { after: None, .. })),
        _ = worker.totals.reading() => panic!("no answer yet"),
    }
    worker.private_scope = Some(id);
    let other = Branch {
        id: BranchId::new(),
        ..branch
    };
    let session = Session {
        active_branch: other.id,
        ..session
    };
    worker.update_totals(&other, &[]).await;
    tokio::time::timeout(Duration::from_secs(2), finished(old))
        .await
        .unwrap();
    let bound = session.clone();
    let chat = usage(107, 11, 0, 0);
    complete(
        &mut worker,
        &listener,
        vec![
            step(move |action| {
                assert!(
                    matches!(action, ClientAction::BindSession { session_id } if *session_id == id)
                );
                Ok(ServerResult::BoundSession {
                    session: bound,
                    ephemeral: true,
                })
            }),
            baseline(&session),
            stats(id, counting(chat.clone())),
            branch_at(&other, None, 2),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, None), (id, Some(chat))]);
}

#[tokio::test]
async fn unavailable_statistics_leave_the_client_counting_only_the_window() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    worker.update_totals(&branch, &[]).await;
    complete(
        &mut worker,
        &listener,
        vec![baseline(&session), stats(id, refused(ErrorCode::Internal))],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
    worker
        .update_totals(&branch, &replies(&branch, None, &[usage(2, 1, 0, 0)]))
        .await;
    assert!(totals(&drain(&mut rx)).is_empty());
}

fn with_model(usage: TokenUsage) -> SessionStats {
    SessionStats {
        by_model: vec![quip_types::ModelUsage {
            model: Some("fixture".into()),
            usage: usage.clone(),
            ..Default::default()
        }],
        usage,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_explicit_report_keeps_the_model_breakdown() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, _rx) = attached_worker(paths, &session, &branch);
    worker.handle(Action::SessionStats(id)).await.unwrap();
    let expected = with_model(usage(107, 11, 0, 0));
    let serve = async {
        let mut reader = BufReader::new(listener.accept().await.unwrap().0);
        let request = read_request(&mut reader).await;
        assert!(
            matches!(request.action, ClientAction::GetSessionStats { session_id, aggregate_only: false } if session_id == id)
        );
        super::reply(
            &mut reader,
            &request,
            ServerResult::SessionStats(expected.clone()),
        )
        .await;
        finished(reader).await;
    };
    let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(worker.report.reading(), serve)
    })
    .await
    .unwrap();
    assert!(matches!(report, Update::SessionStats { session_id, stats }
        if session_id == id && stats == expected));
}

#[tokio::test]
async fn a_slow_footer_count_leaves_the_interactive_connection_available() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.totals = Default::default();
        worker.update_totals(&branch, &[]).await;
        let mut background = tokio::select! {
            socket = listener.accept() => BufReader::new(socket.unwrap().0),
            _ = worker.totals.reading() => panic!("missing background request"),
        };
        // An older daemon still serves the original statistics requests.
        tokio::select! {
            () = serve(&mut background, vec![unsupported(None)]) => {},
            _ = worker.totals.reading() => panic!("count ended at the capability probe"),
        }
        let request = tokio::select! {
            request = read_request(&mut background) => request,
            _ = worker.totals.reading() => panic!("no response yet"),
        };
        assert!(matches!(request.action, ClientAction::GetSessionStats { session_id, aggregate_only: true } if session_id == id));
        let foreground = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, vec![branch_at(&branch, None, 1)]).await;
            stream
        };
        let (mut stream, response) = tokio::join!(foreground, worker.branch(branch.id));
        assert_eq!(response.unwrap().id, branch.id);
        assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
        let chat = usage(100,10,0,0);
        let slow = async {
            tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_millis(100)).await;
            // A daemon without the flag returns its model breakdown as usual.
            reply_result(&mut background, &request, Ok(ServerResult::SessionStats(with_model(chat.clone())))).await;
            serve(&mut background, vec![branch_at(&branch, None, 1)]).await;
            finished(background).await;
        };
        let (result, ()) = tokio::join!(worker.totals.reading(), slow);
        worker.finish_totals(result).await;
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(chat))]);
        // This foreground connection opened after the reader started.
        // Check its capabilities once even though the reader is older.
        metadata(&mut worker, &mut stream, &session, vec![unsupported(None), get_session(&session)]).await;
        metadata(&mut worker, &mut stream, &session, vec![get_session(&session)]).await;
        drop(worker);
        finished(stream).await;
    }).await.unwrap();
}

#[tokio::test]
async fn a_late_count_never_replaces_a_newer_page_after_a_gap() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
    worker.totals = Default::default();
    let old = replies(&branch, None, &[usage(1, 0, 0, 0)]);
    worker.update_totals(&branch, &old).await;
    let later = replies(&branch, Some(NodeId::new()), &[usage(300, 0, 0, 0)]);
    worker.update_totals(&branch, &later).await;
    // Even if the retained window still ends at the old node, it cannot
    // extend the late response to the current head.
    worker
        .window
        .keep(window::Change::Replace(window::Shown::new(
            branch.id,
            old.clone(),
        )));
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(usage(1, 0, 0, 0))),
            branch_at(&branch, head(&old), 1),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, None)]);
    worker.retry_idle_totals(id, branch.id).await;
    let full = usage(500, 0, 0, 0);
    complete(
        &mut worker,
        &listener,
        vec![
            baseline(&session),
            stats(id, counting(full.clone())),
            branch_at(&branch, head(&later), 3),
            verified(&session),
        ],
    )
    .await;
    assert_eq!(totals(&drain(&mut rx)), [(id, Some(full))]);
}

#[tokio::test]
async fn an_explicit_count_keeps_the_chat_connection_on_failure() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.handle(Action::SessionStats(id)).await.unwrap();
        let mut reader = tokio::select! {
            socket = listener.accept() => BufReader::new(socket.unwrap().0),
            _ = worker.report.reading() => panic!("missing report"),
        };
        let request = tokio::select! {
            request = read_request(&mut reader) => request,
            _ = worker.report.reading() => panic!("no answer yet"),
        };
        assert!(matches!(request.action, ClientAction::GetSessionStats { session_id, aggregate_only: false } if session_id == id));
        worker.handle(Action::SessionStats(id)).await.unwrap();
        let foreground = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, vec![branch_at(&branch, None, 1)]).await;
            stream
        };
        let (mut stream, response) = tokio::join!(foreground, worker.branch(branch.id));
        assert_eq!(response.unwrap().id, branch.id);
        drop(reader);
        assert!(matches!(worker.report.reading().await, Update::SessionStatsFailed(s) if s == id));
        let (_, response) = tokio::join!(
            serve(&mut stream, vec![branch_at(&branch, None, 2)]),
            worker.branch(branch.id)
        );
        assert_eq!(response.unwrap().context_revision, 2);
        assert!(drain(&mut rx).is_empty());
        drop(worker);
        finished(stream).await;
    }).await.unwrap();
}

async fn owner(
    paths: RuntimePaths,
    listener: &UnixListener,
    session: &Session,
    branch: &Branch,
) -> (
    Worker,
    mpsc::Receiver<Update>,
    BufReader<tokio::net::UnixStream>,
) {
    let (mut worker, rx) = attached_worker(paths, session, branch);
    worker.client = Some(Client::connect(&worker.paths).await.unwrap());
    worker.anonymous = Some(session.id);
    worker.private_scope = Some(session.id);
    worker.totals = Default::default();
    let stream = BufReader::new(listener.accept().await.unwrap().0);
    (worker, rx, stream)
}

fn anonymous_poll(id: SessionId, result: Reply) -> Step {
    step(move |action| {
        assert!(
            matches!(action, ClientAction::PollAnonymousStats {session_id} if *session_id == id),
            "{action:?}"
        );
        result
    })
}

#[tokio::test]
async fn slow_anonymous_totals_leave_steering_on_the_owner_and_extend_copied_history_once() {
    owner_while_counting(Duration::ZERO).await;
}

#[tokio::test]
#[ignore = "real-time check with a count beyond the former 30-second deadline"]
async fn anonymous_chat_survives_past_the_old_statistics_deadline() {
    owner_while_counting(Duration::from_millis(250)).await;
}

async fn owner_while_counting(interval: Duration) {
    tokio::time::timeout(Duration::from_secs(10) + interval * 150, async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx, mut stream) = owner(paths, &listener, &session, &branch).await;
        let nodes = replies(
            &branch,
            Some(NodeId::new()),
            &[usage(6, 1, 0, 0), usage(7, 2, 1, 0), usage(11, 3, 0, 0)],
        );
        worker.update_totals(&branch, &nodes[..1]).await;
        worker
            .window
            .keep(window::Change::Replace(window::Shown::new(
                branch.id,
                nodes[..1].to_vec(),
            )));
        worker.handle(Action::SessionStats(id)).await.unwrap();
        worker.handle(Action::SessionStats(id)).await.unwrap();
        assert!(matches!(drain(&mut rx).as_slice(), [
            Update::Totals { session_id, usage: None, counting: true }
        ] if *session_id == id));
        // Even a single slow page can delay foreground metadata past
        // the reconnect deadline. A private owner must keep this socket.
        let delayed_poll = async {
            let query = read_request(&mut stream).await;
            assert!(matches!(query.action, ClientAction::PollAnonymousStats { session_id } if session_id == id));
            assert!(matches!(rx.recv().await, Some(Update::AnonymousWait(Some(_)))));
            reply_result(&mut stream, &query, Ok(ServerResult::Session(session.clone()))).await;
        };
        let (_, response) = tokio::join!(delayed_poll, worker.refresh_session(id));
        assert_eq!(response.unwrap().id, id);
        assert!(matches!(rx.try_recv(), Ok(Update::AnonymousWait(None))));
        // Exercise a full sequence of quarter-second polls, skipping
        // the wait between them in the fast test.
        for _ in 0..121 {
            let pending = anonymous_poll(id, Ok(ServerResult::Session(session.clone())));
            let (_, response) = tokio::join!(
                serve(&mut stream, vec![pending]),
                worker.refresh_session(id)
            );
            assert_eq!(response.unwrap().id, id);
            if !interval.is_zero() {
                tokio::time::sleep(interval).await;
            }
        }
        assert_eq!(worker.window.newest(branch.id), head(&nodes[..1]));
        let steer = SteeringRequest {
            lease: RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
            stream_id: "active".into(),
            input_id: NodeId::new(),
        };
        let expected = steer.clone();
        let delayed_steer = async {
            let query = read_request(&mut stream).await;
            assert!(matches!(&query.action, ClientAction::SteerTurn(request) if *request == expected));
            assert!(matches!(rx.recv().await, Some(Update::AnonymousWait(Some(_)))));
            reply_result(&mut stream, &query, Ok(ServerResult::SteeringRequested(true))).await;
        };
        let (_, response) = tokio::join!(delayed_steer, worker.handle(Action::SteerTurn(steer)));
        response.unwrap();
        assert!(matches!(rx.try_recv(), Ok(Update::AnonymousWait(None))));
        worker.update_totals(&branch, &nodes[..2]).await;
        worker
            .window
            .keep(window::Change::Replace(window::Shown::new(
                branch.id,
                nodes[..2].to_vec(),
            )));
        assert!(drain(&mut rx).is_empty());
        let copied = SessionStats {
            usage: usage(100, 10, 40, 0),
            ..Default::default()
        };
        let frozen = Branch {
            head: head(&nodes[..1]),
            ..branch.clone()
        };
        let ready = anonymous_poll(
            id,
            Ok(ServerResult::AnonymousSession {
                session: session.clone(),
                stats: Box::new(Ok((frozen, copied.clone()))),
            }),
        );
        let (_, response) =
            tokio::join!(serve(&mut stream, vec![ready]), worker.refresh_session(id));
        assert_eq!(response.unwrap().id, id);
        assert!(matches!(drain(&mut rx).as_slice(), [
            Update::Totals { usage: Some(total), counting: false, .. },
            Update::SessionStats { stats, .. }
        ] if *total == usage(107, 12, 41, 0) && *stats == copied));
        assert_eq!(worker.window.newest(branch.id), head(&nodes[..2]));
        worker.update_totals(&branch, &nodes).await;
        worker.update_totals(&branch, &nodes).await;
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(118, 15, 41, 0)))]);
        let ordinary = step(move |action| {
            assert!(matches!(action, ClientAction::GetSession { session_id } if *session_id == id));
            Ok(ServerResult::Session(session))
        });
        let (_, response) = tokio::join!(
            serve(&mut stream, vec![ordinary]),
            worker.refresh_session(id)
        );
        assert_eq!(response.unwrap().id, id);
        drop(worker);
        finished(stream).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_older_daemon_keeps_the_anonymous_socket_and_ends_both_pending_counts() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx, mut stream) = owner(paths, &listener, &session, &branch).await;
        worker.update_totals(&branch, &[]).await;
        worker.handle(Action::SessionStats(id)).await.unwrap();
        let fallback = step(move |action| {
            assert!(matches!(action, ClientAction::GetSession { session_id } if *session_id == id));
            Ok(ServerResult::Session(session))
        });
        let steps = vec![
            anonymous_poll(id, refused(ErrorCode::InvalidRequest)),
            fallback,
        ];
        let (_, response) = tokio::join!(serve(&mut stream, steps), worker.refresh_session(id));
        assert_eq!(response.unwrap().id, id);
        assert!(matches!(drain(&mut rx).as_slice(), [
            Update::Totals { counting: true, .. },
            Update::Totals { counting: false, usage: None, .. },
            Update::SessionStatsFailed(owner)
        ] if *owner == id));
        let (_, reply) = tokio::join!(
            serve(&mut stream, vec![branch_at(&branch, None, 2)]),
            worker.branch(branch.id)
        );
        assert_eq!(reply.unwrap().id, branch.id);
        drop(worker);
        finished(stream).await;
    })
    .await
    .unwrap();
}

fn anonymous_snapshot(session: &Session, branch: &Branch, usage: TokenUsage) -> Step {
    anonymous_poll(
        session.id,
        Ok(ServerResult::AnonymousSession {
            session: session.clone(),
            stats: Box::new(Ok((
                branch.clone(),
                SessionStats {
                    usage,
                    ..Default::default()
                },
            ))),
        }),
    )
}

#[tokio::test]
async fn anonymous_report_while_viewing_older_history_tracks_the_known_head_through_latest() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx, mut stream) = owner(paths, &listener, &session, &branch).await;
        worker.input_queue = Some((branch.id, Vec::new()));
        let nodes = replies(
            &branch,
            None,
            &[
                usage(1, 0, 0, 0),
                usage(2, 0, 0, 0),
                usage(4, 0, 0, 0),
                usage(8, 0, 0, 0),
            ],
        );
        let first = Branch {
            head: head(&nodes[..2]),
            context_revision: 2,
            ..branch.clone()
        };
        let next = Branch {
            head: head(&nodes[..3]),
            context_revision: 3,
            ..branch.clone()
        };
        worker.branch = Some(first.clone());
        worker.update_totals(&first, &nodes[1..2]).await;
        let initial = anonymous_snapshot(&session, &first, usage(3, 0, 0, 0));
        let (_, result) = tokio::join!(
            serve(&mut stream, vec![initial]),
            worker.refresh_session(id)
        );
        result.unwrap();
        let (_, result) = tokio::join!(
            serve(&mut stream, vec![read_branch(&nodes[..1])]),
            worker.handle(Action::Older(nodes[1].id))
        );
        result.unwrap();
        assert!(worker.viewing_older);
        let metadata = || {
            let session = session.clone();
            step(move |action| {
                assert!(
                    matches!(action, ClientAction::GetSession { session_id } if *session_id == id)
                );
                Ok(ServerResult::Session(session))
            })
        };
        let newer = vec![
            metadata(),
            branch_at(&branch, next.head, 3),
            active_run(None),
        ];
        let (_, result) = tokio::join!(serve(&mut stream, newer), worker.refresh());
        result.unwrap();
        assert_eq!(worker.branch.as_ref(), Some(&next));
        assert!(worker.window.nodes(branch.id).is_none());
        drain(&mut rx);

        worker.handle(Action::SessionStats(id)).await.unwrap();
        // A count from a branch the owner left cannot satisfy the report.
        let other = Branch {
            id: BranchId::new(),
            ..first.clone()
        };
        let late = anonymous_snapshot(&session, &other, usage(999, 0, 0, 0));
        let (_, result) = tokio::join!(serve(&mut stream, vec![late]), worker.refresh_session(id));
        result.unwrap();
        let report = anonymous_snapshot(&session, &next, usage(7, 0, 0, 0));
        let (_, result) =
            tokio::join!(serve(&mut stream, vec![report]), worker.refresh_session(id));
        result.unwrap();
        assert!(matches!(drain(&mut rx).as_slice(), [
            Update::Totals { counting: true, .. },
            Update::Totals { counting: false, usage: Some(total), .. },
            Update::SessionStats { stats, .. }
        ] if total.input == 7 && stats.usage.input == 7));

        let latest = vec![
            metadata(),
            branch_at(&branch, head(&nodes), 4),
            read_branch(&nodes),
            active_run(None),
        ];
        let (_, result) = tokio::join!(serve(&mut stream, latest), worker.handle(Action::Latest));
        result.unwrap();
        assert_eq!(totals(&drain(&mut rx)), [(id, Some(usage(15, 0, 0, 0)))]);
        drop(worker);
        finished(stream).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn anonymous_gap_keeps_counting_until_the_idle_retry_finishes() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let (mut worker, mut rx, mut stream) = owner(paths, &listener, &session, &branch).await;
        let old = Branch {
            head: Some(NodeId::new()),
            ..branch.clone()
        };
        let nodes = replies(&branch, Some(NodeId::new()), &[usage(8, 0, 0, 0)]);
        let current = Branch {
            head: head(&nodes),
            context_revision: 4,
            ..branch.clone()
        };
        worker.branch = Some(current.clone());
        worker.update_totals(&current, &nodes).await;
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [Update::Totals { counting: true, .. }]
        ));
        let stale = || anonymous_snapshot(&session, &old, usage(1, 0, 0, 0));
        let (_, result) = tokio::join!(
            serve(&mut stream, vec![stale()]),
            worker.refresh_session(id)
        );
        result.unwrap();
        worker.run = Some(running_run(&session));
        worker.retry_idle_totals(id, branch.id).await;
        assert!(drain(&mut rx).is_empty());
        worker.run = None;
        worker.retry_idle_totals(id, branch.id).await;
        assert!(drain(&mut rx).is_empty());
        let (_, result) = tokio::join!(
            serve(&mut stream, vec![stale()]),
            worker.refresh_session(id)
        );
        result.unwrap();
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [Update::Totals {
                counting: false,
                usage: None,
                ..
            }]
        ));
        drop(worker);
        finished(stream).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn closing_the_ui_releases_an_anonymous_owner_with_no_reply() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let (mut worker, rx, mut stream) = owner(paths, &listener, &session, &branch).await;
        let stalled = async move {
            let query = read_request(&mut stream).await;
            assert!(matches!(query.action, ClientAction::GetBranch { .. }));
            drop(rx);
            finished(stream).await;
        };
        let (_, reply) = tokio::join!(stalled, worker.branch(branch.id));
        assert!(reply.is_err());
        assert!(worker.client.is_none());
    })
    .await
    .unwrap();
}
