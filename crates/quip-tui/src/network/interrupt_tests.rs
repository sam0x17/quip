//! The take after Escape paused a turn: a queue the daemon refuses, as one
//! too large for the editor, stays queued with a status that says so and
//! why, while Alt+Up's take keeps the daemon's text, and a queue that fits
//! comes back for the editor.

use super::*;

/// A fake daemon that answers one take with `result` for its command ID,
/// and the update the worker emits for it.
async fn take(
    after_pause: bool,
    result: impl FnOnce(CommandId) -> Result<ServerResult, ProtocolError> + Send + 'static,
) -> Update {
    taken_from(after_pause, result).await.1
}

/// The branch [`take`] takes from, and the update.
async fn taken_from(
    after_pause: bool,
    result: impl FnOnce(CommandId) -> Result<ServerResult, ProtocolError> + Send + 'static,
) -> (BranchId, Update) {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let after_pause = after_pause.then(|| RunLease {
        run_id: RunId::new(),
        epoch: 3,
    });
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let request = read_request(&mut stream).await;
        let ClientAction::Execute(command) = &request.action else {
            panic!("expected a command");
        };
        match after_pause {
            Some(expected) => assert!(matches!(
                command.command,
                Command::TakePausedInputs { lease, max_bytes: 40, .. } if lease == expected
            )),
            None => assert!(matches!(
                command.command,
                Command::TakeQueuedInputs { max_bytes: 40, .. }
            )),
        }
        let answer = result(command.id);
        reply_result(&mut stream, &request, answer).await;
    });
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker
        .handle(Action::TakeQueuedInputs {
            session_id: session.id,
            branch_id: branch.id,
            max_bytes: 40,
            after_pause,
        })
        .await
        .unwrap();
    assert!(worker.pending.is_none(), "the take is still pending");
    server.await.unwrap();
    (branch.id, rx.recv().await.unwrap())
}

#[tokio::test]
async fn a_refused_take_after_a_pause_says_the_queue_stays_queued_and_why() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let refusal = |_| {
            Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!("invalid operation: {QUEUED_INPUTS_TOO_LARGE}"),
            ))
        };
        let too_large = "Queued messages stay queued: \
            the queued messages exceed the remaining editor space.";
        assert_eq!(interrupt::stays_queued(QUEUED_INPUTS_TOO_LARGE), too_large);
        assert!(matches!(
            take(true, refusal).await,
            Update::Error { message, draft: None } if message == too_large
        ));
        // Alt+Up keeps the daemon's text.
        assert!(matches!(
            take(false, refusal).await,
            Update::Error { message, draft: None }
                if !message.starts_with("Queued messages stay queued")
                    && message.contains(QUEUED_INPUTS_TOO_LARGE)
        ));
        // Any other refusal after a pause leaves the queue too, and says why
        // with the daemon's text, which keeps one full stop.
        assert!(matches!(
            take(true, |_| Err(ProtocolError::new(
                ErrorCode::Conflict,
                "conflict: branch belongs to another session.",
            )))
            .await,
            Update::Error { message, draft: None }
                if message == "Queued messages stay queued: branch belongs to another session."
        ));
        let input = QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::Steering,
            text: "steer one".into(),
            expanded: None,
            attachments: Vec::new(),
        };
        let taken = vec![input.clone()];
        let receipt = move |command_id| {
            Ok(ServerResult::Command(Box::new(CommandOutcome {
                command_id,
                first_event: 1,
                last_event: 1,
                result: CommandResult::TakenInputs(taken),
            })))
        };
        let (branch, update) = taken_from(true, receipt).await;
        assert!(matches!(
            update,
            Update::RestoredAfterPause { branch_id, items }
                if branch_id == branch && items == vec![input]
        ));
    })
    .await
    .unwrap();
}

/// The worker reports the chat's goal card once after each attach, even
/// when the chat has no goal, so Escape can tell a chat without a goal from
/// one whose card is not read yet. A daemon that serves no cards counts as
/// one without goals.
#[tokio::test]
async fn the_goal_card_is_reported_once_after_each_attach_even_without_a_goal() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let card = GoalCard {
            id: None,
            objective: "ship it".into(),
            status: GoalStatusKind::Running,
            blocked_on: None,
        };
        let unserved = || {
            Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "invalid operation: no goal cards here",
            ))
        };
        let answers = vec![
            Ok(None),
            Ok(None),
            Ok(Some(card.clone())),
            Ok(Some(card.clone())),
            unserved(),
            unserved(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for answer in answers {
                let request = read_request(&mut stream).await;
                assert!(matches!(
                    request.action,
                    ClientAction::GetGoalCard { session_id } if session_id == id
                ));
                reply_result(&mut stream, &request, answer.map(ServerResult::GoalCard)).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        let mut read = async |worker: &mut Worker, attached: bool| {
            if attached {
                // As an attach does.
                worker.goal_card = None;
            }
            worker.refresh_goal_card(id).await;
            let mut cards = Vec::new();
            while let Ok(update) = rx.try_recv() {
                if let Update::GoalCard { session_id, goal } = update {
                    assert_eq!(session_id, id);
                    cards.push(goal);
                }
            }
            cards
        };
        assert_eq!(read(&mut worker, true).await, vec![None]);
        assert_eq!(read(&mut worker, false).await, Vec::new());
        assert_eq!(read(&mut worker, false).await, vec![Some(card.clone())]);
        assert_eq!(read(&mut worker, true).await, vec![Some(card)]);
        assert_eq!(read(&mut worker, true).await, vec![None]);
        assert_eq!(read(&mut worker, false).await, Vec::new());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn idle_timer_cancellation_retries_the_same_invocation_after_a_lost_reply() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let timer = Timer {
            session_id: SessionId::new(),
            invocation: ToolInvocationId::new(),
        };
        let server = tokio::spawn(async move {
            for retry in [false, true] {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let request = read_request(&mut stream).await;
                assert!(
                    matches!(request.action, ClientAction::CancelTimer { session_id, invocation }
                    if session_id == timer.session_id && invocation == timer.invocation)
                );
                if retry {
                    reply(&mut stream, &request, ServerResult::TimerCancelled(false)).await;
                }
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.handle(Action::CancelTimer(timer)).await.unwrap();
        assert!(worker.pending.is_some());
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        loop {
            match rx.recv().await.unwrap() {
                Update::Status(_) => {}
                Update::TimerCancelled {
                    timer: target,
                    cancelled: false,
                } => {
                    assert_eq!(target, timer);
                    break;
                }
                _ => panic!("expected the original timer's status"),
            }
        }
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_lost_agent_stop_receipt_retries_only_the_original_assignments() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let id = SessionId::new();
        let child = SessionId::new();
        let server = tokio::spawn(async move {
            for retry in [false, true] {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let request = read_request(&mut stream).await;
                assert!(matches!(&request.action, ClientAction::CancelActiveAgents { session_id, assignments }
                    if *session_id == id && assignments == &[(child, 43)]));
                if retry {
                    reply(&mut stream, &request, ServerResult::ActiveAgentsCancelled(0)).await;
                }
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.handle(Action::CancelAgents { session_id: id, assignments: vec![(child, 43)] }).await.unwrap();
        assert!(worker.pending.is_some());
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        loop {
            match rx.recv().await.unwrap() {
                Update::Status(_) => {}
                Update::AgentsCancelled { session_id, assignments, count: 0 } => {
                    assert_eq!(id, session_id);
                    assert_eq!(assignments, [(child,43)]);
                    break;
                }
                _ => panic!("expected an agent cancellation receipt"),
            }
        }
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn wake_timer_poll_and_retry_leave_a_same_name_replacement_intact() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let id = SessionId::new();
        let timer = Timer { session_id: id, invocation: ToolInvocationId::new() };
        let replacement = ToolInvocationId::new();
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            for invocation in [timer.invocation, replacement] {
                let query = read_request(&mut stream).await;
                assert!(matches!(query.action, ClientAction::GetMailboxSummary { session_id, .. } if session_id == id));
                let summary = MailboxSummary {
                    wake_timers: vec![WakeTimer {
                        invocation, name: "monitor".into(), prompt: "Check".into(),
                        next_at: 840_000, every_seconds: Some(840),
                    }],
                    ..Default::default()
                };
                reply(&mut stream, &query, ServerResult::MailboxSummary(Box::new(summary))).await;
                if invocation == timer.invocation {
                    let request = read_request(&mut stream).await;
                    assert!(matches!(request.action, ClientAction::CancelWakeTimer { session_id, invocation }
                        if session_id == id && invocation == timer.invocation));
                    drop(stream);
                    stream = BufReader::new(listener.accept().await.unwrap().0);
                    let retry = read_request(&mut stream).await;
                    assert!(matches!(retry.action, ClientAction::CancelWakeTimer { session_id, invocation }
                        if session_id == id && invocation == timer.invocation));
                    reply(&mut stream, &retry, ServerResult::WakeTimerCancelled(false)).await;
                }
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.refresh_mailbox(id).await;
        assert!(matches!(rx.recv().await, Some(Update::MailboxSummary { summary: Some(m), .. })
            if m.wake_timers[0].invocation == timer.invocation));
        worker.handle(Action::CancelWakeTimer(timer)).await.unwrap();
        assert!(worker.pending.is_some());
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        worker.refresh_mailbox(id).await;
        while let Some(update) = rx.recv().await {
            if !matches!(update, Update::Status(_)) {
                assert!(matches!(update, Update::WakeTimerCancelled { timer: target, cancelled: false } if target == timer));
                break;
            }
        }
        assert!(matches!(rx.recv().await, Some(Update::MailboxSummary { summary: Some(m), .. })
            if m.wake_timers[0].invocation == replacement));
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn promotion_publishes_the_running_goal_before_removing_the_waiting_target() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let session_id = chat.id;
        let waiting = GoalId::new();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for fail in [true, false] {
                let mail = read_request(&mut stream).await;
                assert!(matches!(mail.action, ClientAction::GetMailboxSummary { session_id: id, .. } if id == session_id));
                let summary = MailboxSummary {
                    unread_count: 1,
                    ..Default::default()
                };
                reply(&mut stream, &mail, ServerResult::MailboxSummary(Box::new(summary))).await;
                let card = read_request(&mut stream).await;
                assert!(matches!(card.action, ClientAction::GetGoalCard { session_id: id } if id == session_id));
                if fail {
                    reply_result(&mut stream, &card, Err(ProtocolError::new(ErrorCode::Conflict, "retry"))).await;
                } else {
                    reply(&mut stream, &card, ServerResult::GoalCard(Some(GoalCard {
                        id: Some(waiting), objective: "New goal".into(),
                        status: GoalStatusKind::Running, blocked_on: None,
                    }))).await;
                }
            }
        });
        let mut worker = worker(paths);
        let (tx, mut rx) = mpsc::channel(8);
        worker.updates = tx;
        worker.attached = Some(chat);
        worker.mailbox = Some(Box::new(MailboxSummary {
            waiting_goal: Some(waiting),
            ..Default::default()
        }));
        worker.goal_card = Some(Some(GoalCard {
            id: Some(GoalId::new()), objective: "Older goal".into(),
            status: GoalStatusKind::Cancelled, blocked_on: None,
        }));
        worker.refresh_mailbox(session_id).await;
        assert!(matches!(drain(&mut rx).as_slice(), [Update::MailboxSummary {summary: Some(mail), ..}]
            if mail.waiting_goal == Some(waiting) && mail.unread_count == 1));
        worker.refresh_mailbox(session_id).await;
        assert!(matches!(drain(&mut rx).as_slice(), [
            Update::GoalCard {session_id: id, goal: Some(card)},
            Update::MailboxSummary {summary: Some(mail), ..},
        ] if *id == session_id && card.id == Some(waiting) && card.status == GoalStatusKind::Running
            && mail.waiting_goal.is_none() && mail.unread_count == 1));
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn unchanged_history_resolves_a_withdrawn_goal_without_extra_card_polls() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let id = chat.id;
        let waiting = GoalId::new();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for (i, head) in [Some(waiting), Some(waiting), None, None].into_iter().enumerate() {
                let mail = read_request(&mut stream).await;
                assert!(matches!(mail.action, ClientAction::GetMailboxSummary {..}));
                let summary = MailboxSummary { waiting_goal: head, ..Default::default() };
                reply(&mut stream, &mail, ServerResult::MailboxSummary(Box::new(summary))).await;
                if i == 2 {
                    let card = read_request(&mut stream).await;
                    assert!(matches!(card.action, ClientAction::GetGoalCard {session_id} if session_id == id));
                    reply(&mut stream, &card, ServerResult::GoalCard(None)).await;
                }
            }
        });
        let mut worker = worker(paths);
        let (tx, mut rx) = mpsc::channel(8);
        worker.updates = tx;
        worker.attached = Some(chat);
        worker.goal_card = Some(None);
        for _ in 0..4 { worker.refresh_mailbox(id).await; }
        assert!(matches!(drain(&mut rx).as_slice(), [
            Update::MailboxSummary {summary: Some(before), ..},
            Update::MailboxSummary {summary: Some(after), ..},
        ] if before.waiting_goal == Some(waiting) && after.waiting_goal.is_none()));
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn steering_a_just_cleared_goal_returns_the_draft_instead_of_retargeting() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let target = GoalId::new();
        let denied = ProtocolError::new(
            ErrorCode::Conflict,
            "conflict: the goal or branch changed before the input was queued",
        );
        let daemon = DirectoryDaemon {
            chats: vec![(chat.clone(), branch.clone())],
            failures: vec![(|action| matches!(action, ClientAction::Execute(_)), denied)],
            ..Default::default()
        };
        let mut seen = serve_directory(listener, SharedDaemon::new(daemon.into()));
        let mut client = worker(paths);
        let (tx, mut rx) = mpsc::channel(64);
        client.updates = tx;
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());
        client.goal_card = Some(Some(GoalCard {
            id: Some(target),
            objective: "Previous".into(),
            status: GoalStatusKind::Running,
            blocked_on: None,
        }));
        client.handle(Action::QueueInput {
            session_id: chat.id,
            branch_id: branch.id,
            literal: false,
            target: QueueTarget::Goal(target),
            kind: QueuedInputKind::Steering,
            text: "Old steering".into(),
            attachments: Vec::new(),
        }).await.unwrap();
        let actions = drain_seen(&mut seen);
        assert!(matches!(actions.first(), Some(ClientAction::Execute(request))
            if matches!(request.command, Command::QueueGoalInput { goal_id, .. } if goal_id == target)));
        assert!(!actions.iter().skip(1).any(|a| matches!(a, ClientAction::Execute(_) | ClientAction::StartTurn(_))));
        assert!(client.pending.is_none() && client.goal_card == Some(None));
        let updates = drain(&mut rx);
        assert!(updates.iter().any(|u| matches!(u, Update::GoalCard {goal: None, ..})));
        assert!(matches!(updates.last(), Some(Update::Error { message, draft: Some(draft) })
            if draft=="Old steering" && message.contains("press Enter") && !message.contains("Conflict")));
    }).await.unwrap();
}
