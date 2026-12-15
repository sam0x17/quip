use super::*;
use tokio::net::UnixStream;

pub(super) type Reply = Result<ServerResult, ProtocolError>;
pub(super) type Step = Box<dyn FnOnce(&ClientAction) -> Reply + Send>;

pub(super) fn step(answer: impl FnOnce(&ClientAction) -> Reply + Send + 'static) -> Step {
    Box::new(answer)
}

pub(super) async fn serve(stream: &mut BufReader<UnixStream>, steps: Vec<Step>) {
    for step in steps {
        let request = read_request(stream).await;
        let result = step(&request.action);
        reply_result(stream, &request, result).await;
    }
}

/// The worker sends nothing more before it closes the connection.
pub(super) async fn finished(mut stream: BufReader<UnixStream>) {
    let mut line = String::new();
    assert_eq!(
        stream.read_line(&mut line).await.unwrap(),
        0,
        "unexpected request {line}"
    );
}

/// One assistant message making `calls`, followed by results for `results`.
fn nodes(branch: &Branch, calls: &[&str], results: &[&str]) -> Vec<ConversationNode> {
    let node = |message| ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        parent: None,
        session_id: branch.session_id,
        branch_id: branch.id,
        created_at: 1,
        payload: NodePayload::Message(message),
    };
    let calls = calls
        .iter()
        .map(|call_id| ContentBlock::ToolCall {
            call_id: (*call_id).into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "true"}),
            item: None,
        })
        .collect();
    let mut nodes = vec![node(Message {
        content: calls,
        ..Message::text(Role::Assistant, "")
    })];
    nodes.extend(results.iter().map(|call_id| {
        node(Message {
            tool_call_id: Some((*call_id).into()),
            ..Message::text(Role::Tool, "done")
        })
    }));
    nodes
}

fn summary(call_id: &str, state: ToolState) -> ToolSummary {
    ToolSummary {
        call_id: call_id.into(),
        tool_id: ToolInvocationId::new(),
        run_id: None,
        name: "bash".into(),
        state,
        is_error: (state == ToolState::Settled).then_some(false),
        uncertain: false,
        exit_code: (state == ToolState::Settled).then_some(0),
        wall_ms: None,
        lines: None,
        diff: None,
        created: None,
        has_patch: false,
        job: None,
    }
}

pub(super) fn get_session(session: &Session) -> Step {
    let session = session.clone();
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetSession { .. }),
            "{action:?}"
        );
        Ok(ServerResult::Session(session))
    })
}

pub(super) fn get_branch(branch: &Branch, revision: Revision) -> Step {
    let branch = Branch {
        context_revision: revision,
        ..branch.clone()
    };
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetBranch { .. }),
            "{action:?}"
        );
        Ok(ServerResult::Branch(branch))
    })
}

pub(super) fn read_branch(nodes: &[ConversationNode]) -> Step {
    let newest_first = nodes.iter().rev().cloned().collect();
    step(move |action| {
        assert!(
            matches!(action, ClientAction::ReadBranch { .. }),
            "{action:?}"
        );
        Ok(ServerResult::Nodes(newest_first))
    })
}

/// The read of the nodes after the newest one the client shows, answered
/// from `window`, the branch's newest page, as the daemon answers it: the
/// nodes after that one, newest first, or the whole page when it does not
/// hold that one.
pub(super) fn read_newer(window: &[ConversationNode]) -> Step {
    let window = window.to_vec();
    step(move |action| {
        let ClientAction::ReadBranchAfter { after, .. } = action else {
            panic!("expected the nodes after the shown page, got {action:?}");
        };
        let start = window
            .iter()
            .position(|node| node.id == *after)
            .map_or(0, |index| index + 1);
        Ok(ServerResult::Nodes(
            window[start..].iter().rev().cloned().collect(),
        ))
    })
}

pub(super) fn active_run(run: Option<Run>) -> Step {
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetActiveRun { .. }),
            "{action:?}"
        );
        Ok(ServerResult::ActiveRun(run))
    })
}

/// The last preview of a run that ended since the last poll, asked for
/// its provider notices.
pub(super) fn ended_run_preview() -> Step {
    step(|action| {
        assert!(
            matches!(action, ClientAction::GetTurnPreview { after: None, .. }),
            "{action:?}"
        );
        Ok(ServerResult::TurnPreview(None))
    })
}

pub(super) fn queued_inputs() -> Step {
    step(|action| {
        assert!(
            matches!(action, ClientAction::GetQueuedInputs { .. }),
            "{action:?}"
        );
        Ok(ServerResult::QueuedInputs(Vec::new()))
    })
}

/// The agent mail summary that ends every refresh: none waiting.
pub(super) fn mailbox() -> Step {
    step(|action| {
        assert!(
            matches!(action, ClientAction::GetMailboxSummary { .. }),
            "{action:?}"
        );
        Ok(ServerResult::MailboxSummary(Box::default()))
    })
}

fn turn_preview() -> Step {
    step(|action| {
        assert!(
            matches!(action, ClientAction::GetTurnPreview { .. }),
            "{action:?}"
        );
        Ok(ServerResult::TurnPreview(None))
    })
}

/// Expect a summaries request for exactly `expected`, newest call first.
pub(super) fn summaries(expected: &[&str], reply: Reply) -> Step {
    let expected = expected
        .iter()
        .map(|call_id| (*call_id).to_owned())
        .collect::<Vec<_>>();
    step(move |action| {
        let ClientAction::GetToolSummaries { call_ids, .. } = action else {
            panic!("expected a summaries request, got {action:?}");
        };
        assert_eq!(call_ids, &expected);
        reply
    })
}

pub(super) fn answer(summaries: Vec<ToolSummary>, more: &[&str]) -> Reply {
    Ok(ServerResult::ToolSummaries {
        summaries,
        more: more.iter().map(|call_id| (*call_id).to_owned()).collect(),
    })
}

pub(super) fn refused(code: ErrorCode) -> Reply {
    Err(ProtocolError {
        code,
        message: "refused".into(),
        detail: None,
    })
}

pub(super) fn drain(rx: &mut mpsc::Receiver<Update>) -> Vec<Update> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn history_summaries(updates: &[Update]) -> Vec<ToolSummary> {
    let histories = updates
        .iter()
        .filter_map(|update| match update {
            Update::History { summaries, .. } => Some(summaries.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(histories.len(), 1, "one history update");
    histories.into_iter().next().unwrap()
}

fn changed_summaries(updates: &[Update]) -> Option<Vec<ToolSummary>> {
    assert!(
        !updates
            .iter()
            .any(|update| matches!(update, Update::Error { .. })),
        "summary failures are not errors"
    );
    updates.iter().find_map(|update| match update {
        Update::ToolSummaries(summaries) => Some(summaries.clone()),
        _ => None,
    })
}

pub(super) fn attached_worker(
    paths: RuntimePaths,
    session: &Session,
    branch: &Branch,
) -> (Worker, mpsc::Receiver<Update>) {
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(64);
    worker.updates = updates;
    worker.attached = Some(session.clone());
    worker.branch = Some(Branch {
        context_revision: 1,
        ..branch.clone()
    });
    // Shown with totals the daemon did not count, so refreshes read no
    // statistics.
    worker.totals = totals::Totals::uncounted(session.id, branch.id);
    (worker, rx)
}

#[tokio::test]
async fn history_carries_its_calls_facts_and_a_refresh_asks_again_about_unsettled_calls() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let nodes = nodes(&branch, &["a", "b"], &["a"]);
        let run = Run {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        };
        let settled_a = summary("a", ToolState::Settled);
        let started_b = summary("b", ToolState::Started);
        let settled_b = summary("b", ToolState::Settled);
        let unchanged = || {
            vec![
                get_session(&session),
                get_branch(&branch, 2),
                active_run(Some(run.clone())),
                queued_inputs(),
                turn_preview(),
            ]
        };
        let mut steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&nodes),
            summaries(
                &["b", "a"],
                answer(vec![started_b.clone(), settled_a.clone()], &[]),
            ),
            active_run(Some(run.clone())),
            queued_inputs(),
            turn_preview(),
            mailbox(),
        ];
        // A refresh within the second asks nothing.
        steps.extend(unchanged());
        steps.push(mailbox());
        // Later, only the unsettled call is asked about again.
        steps.extend(unchanged());
        steps.push(summaries(&["b"], answer(vec![settled_b.clone()], &[])));
        steps.push(mailbox());
        // A settled call is final.
        steps.extend(unchanged());
        steps.push(mailbox());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        let updates = drain(&mut rx);
        assert_eq!(
            history_summaries(&updates),
            [settled_a.clone(), started_b.clone()]
        );
        assert_eq!(changed_summaries(&updates), None);

        worker.refresh().await.unwrap();
        assert_eq!(changed_summaries(&drain(&mut rx)), None);

        worker.tool_summaries.ask_again_now();
        worker.refresh().await.unwrap();
        assert_eq!(changed_summaries(&drain(&mut rx)), Some(vec![settled_b]));

        worker.tool_summaries.ask_again_now();
        worker.refresh().await.unwrap();
        assert_eq!(changed_summaries(&drain(&mut rx)), None);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn busy_and_size_cut_calls_are_asked_again_on_a_later_refresh() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let nodes = nodes(&branch, &["a", "b", "c"], &["a", "b", "c"]);
        let settled_a = summary("a", ToolState::Settled);
        let settled_c = summary("c", ToolState::Settled);
        let unchanged = || {
            vec![
                get_session(&session),
                get_branch(&branch, 2),
                active_run(None),
            ]
        };
        let mut steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&nodes),
            summaries(&["c", "b", "a"], refused(ErrorCode::Busy)),
            active_run(None),
            queued_inputs(),
            mailbox(),
        ];
        steps.extend(unchanged());
        // `b` has no invocation; `a` did not fit.
        steps.push(summaries(
            &["c", "b", "a"],
            answer(vec![settled_c.clone()], &["a"]),
        ));
        steps.push(mailbox());
        steps.extend(unchanged());
        steps.push(summaries(&["a"], answer(vec![settled_a.clone()], &[])));
        steps.push(mailbox());
        steps.extend(unchanged());
        steps.push(mailbox());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        let updates = drain(&mut rx);
        assert!(history_summaries(&updates).is_empty());
        assert_eq!(changed_summaries(&updates), None);
        for expected in [Some(vec![settled_c]), Some(vec![settled_a]), None] {
            worker.tool_summaries.ask_again_now();
            worker.refresh().await.unwrap();
            assert_eq!(changed_summaries(&drain(&mut rx)), expected);
        }
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_older_daemon_turns_summaries_off_until_the_worker_reconnects() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let nodes = nodes(&branch, &["a"], &[]);
        let first = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&nodes),
            summaries(&["a"], refused(ErrorCode::InvalidRequest)),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // New history on the same connection asks nothing more.
            get_session(&session),
            get_branch(&branch, 3),
            read_newer(&nodes),
            active_run(None),
            mailbox(),
        ];
        let second = vec![
            get_session(&session),
            get_branch(&branch, 4),
            read_newer(&nodes),
            summaries(&["a"], answer(Vec::new(), &[])),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            for steps in [first, second] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                serve(&mut stream, steps).await;
                finished(stream).await;
            }
        });

        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        let updates = drain(&mut rx);
        assert!(history_summaries(&updates).is_empty());
        assert_eq!(changed_summaries(&updates), None);

        worker.tool_summaries.ask_again_now();
        worker.refresh().await.unwrap();
        let updates = drain(&mut rx);
        assert!(history_summaries(&updates).is_empty());
        assert_eq!(changed_summaries(&updates), None);

        // A new connection may reach a newer daemon.
        worker.client = None;
        worker.refresh().await.unwrap();
        assert!(history_summaries(&drain(&mut rx)).is_empty());
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_older_page_carries_its_own_calls_facts() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let page = nodes(&branch, &["old"], &["old"]);
        let settled = summary("old", ToolState::Settled);
        let steps = vec![
            read_branch(&page),
            summaries(&["old"], answer(vec![settled.clone()], &[])),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.handle(Action::Older(NodeId::new())).await.unwrap();
        let updates = drain(&mut rx);
        assert!(matches!(
            updates.as_slice(),
            [Update::History { older: true, summaries, .. }] if summaries == &[settled]
        ));
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The executor records a call only when it starts it, so a call that waits
/// behind another has no invocation when its message is first painted. Its
/// result can follow within the second before a refresh asks again, and the
/// call is then asked about with the history that answers it, so its facts
/// arrive with that history instead of never.
#[tokio::test]
async fn a_call_asked_about_before_it_started_is_asked_again_once_answered() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let run = Run {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        };
        let started_a = summary("a", ToolState::Started);
        let settled_a = ToolSummary {
            state: ToolState::Settled,
            is_error: Some(false),
            exit_code: Some(0),
            ..started_a.clone()
        };
        let settled_b = summary("b", ToolState::Settled);
        let started_c = summary("c", ToolState::Started);
        let settled_c = ToolSummary {
            state: ToolState::Settled,
            is_error: Some(false),
            exit_code: Some(0),
            ..started_c.clone()
        };
        let running = || {
            vec![
                active_run(Some(run.clone())),
                queued_inputs(),
                turn_preview(),
                mailbox(),
            ]
        };
        // `a` runs; `b` and `c` wait behind it, not yet recorded.
        let mut steps = vec![
            get_session(&session),
            get_branch(&branch, 2),
            read_branch(&nodes(&branch, &["a", "b", "c"], &[])),
            summaries(&["c", "b", "a"], answer(vec![started_a.clone()], &[])),
        ];
        steps.extend(running());
        // Within the second, `a` and `b` are answered and `c` has started.
        // `b`, which had no invocation, is asked about again with the
        // history that answers it, as are the calls that may still change.
        steps.extend([
            get_session(&session),
            get_branch(&branch, 3),
            read_newer(&nodes(&branch, &["a", "b", "c"], &["a", "b"])),
            summaries(
                &["c", "b", "a"],
                answer(
                    vec![started_c.clone(), settled_b.clone(), settled_a.clone()],
                    &[],
                ),
            ),
        ]);
        steps.extend(running());
        // Once the run has ended, `c`'s answer arrives and it is asked
        // about once more; the settled calls are final.
        steps.extend([
            get_session(&session),
            get_branch(&branch, 4),
            read_newer(&nodes(&branch, &["a", "b", "c"], &["a", "b", "c"])),
            summaries(&["c"], answer(vec![settled_c.clone()], &[])),
            active_run(None),
            ended_run_preview(),
            queued_inputs(),
            mailbox(),
        ]);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, mut rx) = attached_worker(paths, &session, &branch);
        worker.refresh().await.unwrap();
        assert_eq!(history_summaries(&drain(&mut rx)), [started_a]);
        worker.refresh().await.unwrap();
        assert_eq!(
            history_summaries(&drain(&mut rx)),
            [settled_a.clone(), settled_b.clone(), started_c]
        );
        worker.refresh().await.unwrap();
        assert_eq!(
            history_summaries(&drain(&mut rx)),
            [settled_a, settled_b, settled_c]
        );
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}
