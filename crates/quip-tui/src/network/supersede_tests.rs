//! A prompt sent in place of a paused turn waits, retrying the same
//! command, while the daemon still finishes that turn, and a refusal keeps
//! the prompt in the editor with the reason.

use super::*;

#[tokio::test]
async fn a_prompt_replacing_a_paused_turn_waits_for_it_and_keeps_the_draft_when_refused() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 3,
        };
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let first = read_request(&mut stream).await;
            let ClientAction::StartTurn(command) = &first.action else {
                panic!("expected a turn");
            };
            assert!(matches!(
                &command.command,
                Command::BeginTurn { supersede: Some(replaced), message, .. }
                    if *replaced == lease && *message == Message::text(Role::User, "start over λ")
            ));
            let sent = command.clone();
            reply_result(
                &mut stream,
                &first,
                Err(ProtocolError::new(ErrorCode::Busy, EXECUTOR_FINISHING)),
            )
            .await;
            let retry = read_request(&mut stream).await;
            assert!(
                matches!(&retry.action, ClientAction::StartTurn(command) if *command == sent),
                "the retry changed the command"
            );
            reply_result(
                &mut stream,
                &retry,
                Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    "conflict: the turn to replace has changed since it was read",
                )),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.branch = Some(branch.clone());
        worker
            .handle(Action::Submit {
                review: None,
check_goal: None,
                from_queue: None,
                session,
                branch,
                text: "start over λ".into(),
                attachments: Vec::new(),
                supersede: Some(lease),
            })
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(status))
            if status == supersede::WAITING));
        assert!(worker.pending.is_some(), "the prompt was dropped");
        worker.finish_pending().await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::Error { message, draft: Some(draft) })
                if message == "the turn to replace has changed since it was read. Your draft is preserved."
                    && draft == "start over λ"
        ));
        assert!(worker.pending.is_none() && worker.run.is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// Only the answer that names the replaced turn's finishing executor shows
/// the waiting status: another Busy answer that asks for the same command
/// again, such as the active-run limit, keeps the daemon's own text.
#[tokio::test]
async fn a_prompt_replacing_a_paused_turn_names_other_busy_answers_as_they_are() {
    submit_while_finishing(Some(RunLease {
        run_id: RunId::new(),
        epoch: 3,
    }))
    .await;
}

#[tokio::test]
async fn an_ordinary_follow_up_waits_on_the_same_connection_for_a_finishing_executor() {
    submit_while_finishing(None).await;
}

async fn submit_while_finishing(supersede: Option<RunLease>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let limit = "active-run limit reached; retry the same command ID";
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let first = read_request(&mut stream).await;
            let ClientAction::StartTurn(sent) = &first.action else {
                panic!("expected a turn");
            };
            assert!(matches!(
                &sent.command, Command::BeginTurn { supersede: lease, .. } if *lease == supersede
            ));
            let sent = sent.clone();
            reply_result(
                &mut stream,
                &first,
                Err(ProtocolError::new(ErrorCode::Busy, limit)),
            )
            .await;
            let retry = read_request(&mut stream).await;
            assert!(
                matches!(&retry.action, ClientAction::StartTurn(command) if *command == sent),
                "the retry changed the command"
            );
            reply_result(
                &mut stream,
                &retry,
                Err(ProtocolError::new(ErrorCode::Busy, EXECUTOR_FINISHING)),
            )
            .await;
            let third = read_request(&mut stream).await;
            assert!(matches!(&third.action, ClientAction::StartTurn(command) if *command == sent));
            reply_result(
                &mut stream,
                &third,
                Err(ProtocolError::new(ErrorCode::Busy, limit)),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.branch = Some(branch.clone());
        worker
            .handle(Action::Submit {
                review: None,
                check_goal: None,
                from_queue: None,
                session,
                branch,
                text: "start over".into(),
                attachments: Vec::new(),
                supersede,
            })
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(status))
            if status != supersede::WAITING && status.contains(limit)));
        assert!(worker.pending.is_some(), "the prompt was dropped");
        worker.finish_pending().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(status))
            if status == supersede::WAITING));
        assert!(worker.pending.is_some(), "the prompt was dropped");
        worker.finish_pending().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(status))
            if status != supersede::WAITING && status.contains(limit)));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// An attached chat can have a waiting goal and no unfinished turn. The
/// first prompt must use the same route as one typed after the first poll.
#[tokio::test]
async fn enter_before_the_first_goal_card_resolves_the_target_before_sending() {
    use GoalStatusKind::{Blocked, Complete, Paused, Running, Waiting};
    use QueuedInputKind::{FollowUp, Steering};
    for (status, kind, queue) in [
        (Some(Waiting), Steering, true),
        (Some(Waiting), FollowUp, true),
        (Some(Running), Steering, true),
        (Some(Paused), FollowUp, true),
        (Some(Blocked), Steering, false),
        (Some(Complete), FollowUp, false),
        (None, Steering, false),
    ] {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let goal = GoalId::new();
        let daemon = SharedDaemon::default();
        daemon.lock().unwrap().goal = status.map(|status| GoalCard {
            id: Some(goal),
            objective: "Check the build".into(),
            status,
            blocked_on: None,
        });
        let mut seen = serve_directory(listener, daemon);
        let mut client = worker(paths);
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());

        // The fixture refuses the mutation. Only its address and input
        // matter here, and no fallback to a second command is allowed.
        let session_id = chat.id;
        let branch_id = branch.id;
        client
            .handle(Action::Submit {
                review: None,
                check_goal: Some(kind),
                session: chat,
                branch,
                text: "consider this".into(),
                attachments: Vec::new(),
                from_queue: None,
                supersede: None,
            })
            .await
            .unwrap();

        let calls = drain_seen(&mut seen);
        assert!(
            matches!(calls.first(), Some(ClientAction::GetGoalCard {session_id: id}) if *id == session_id)
        );
        assert_eq!(calls.len(), 2);
        if queue {
            let ClientAction::Execute(request) = &calls[1] else {
                panic!("expected a queued message")
            };
            assert!(matches!(&request.command, Command::QueueGoalInput {
                session_id: chat, branch_id: branch, goal_id, input
            } if *chat == session_id && *branch == branch_id && *goal_id == goal
                && input.kind == kind && input.text.complete() == Some("consider this")));
        } else {
            assert!(matches!(&calls[1], ClientAction::StartTurn(request)
                if matches!(&request.command, Command::BeginTurn { expected_revision: 2, message, .. }
                    if *message == Message::text(Role::User, "consider this"))));
        }
    }
}

#[tokio::test]
async fn enter_before_the_first_goal_card_retries_a_drop_and_keeps_the_draft_on_refusal() {
    let (_directory, paths, listener) = fixture();
    let (chat, branch) = session();
    let daemon = SharedDaemon::default();
    daemon.lock().unwrap().disconnect =
        Some(|request| matches!(request, ClientAction::GetGoalCard { .. }));
    daemon.lock().unwrap().failures.push((
        |request| matches!(request, ClientAction::GetGoalCard { .. }),
        ProtocolError::new(ErrorCode::Conflict, "chat changed"),
    ));
    let mut seen = serve_directory(listener, daemon);
    let mut client = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    client.updates = updates;
    client.attached = Some(chat.clone());
    client.branch = Some(branch.clone());
    client
        .handle(Action::Submit {
            review: None,
            check_goal: Some(QueuedInputKind::FollowUp),
            session: chat,
            branch,
            text: "keep this".into(),
            attachments: Vec::new(),
            from_queue: None,
            supersede: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        drain_seen(&mut seen).as_slice(),
        [ClientAction::GetGoalCard { .. }]
    ));
    assert!(client.pending.is_some());
    assert!(
        !drain(&mut rx)
            .iter()
            .any(|update| matches!(update, Update::Error { .. }))
    );
    client.finish_pending().await.unwrap();
    assert!(matches!(
        drain_seen(&mut seen).as_slice(),
        [ClientAction::GetGoalCard { .. }]
    ));
    assert!(client.pending.is_none());
    assert!(drain(&mut rx).iter().any(
        |update| matches!(update, Update::Error { draft: Some(draft), .. } if draft == "keep this")
    ));
}

#[tokio::test]
async fn a_goal_ownership_conflict_keeps_the_daemons_goal_advice() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let advice = "This chat has an active goal. Use /goal resume to continue.";
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let request = read_request(&mut stream).await;
        reply_result(
            &mut stream,
            &request,
            Err(ProtocolError::new(
                ErrorCode::Conflict,
                format!("conflict: {advice}"),
            )),
        )
        .await;
    });
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(session.clone());
    worker.branch = Some(branch.clone());
    worker
        .handle(Action::Submit {
            review: None,
            check_goal: None,
            from_queue: None,
            session,
            branch,
            text: "new prompt".into(),
            attachments: Vec::new(),
            supersede: Some(RunLease {
                run_id: RunId::new(),
                epoch: 2,
            }),
        })
        .await
        .unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(Update::Error {message, draft: Some(text)})
        if message == advice && text == "new prompt")
    );
    assert!(worker.pending.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn a_refused_run_resume_offers_chat_and_goal_resume_without_manual_steps() {
    let (_directory, paths, listener) = fixture();
    let (chat, branch) = session();
    let server = tokio::spawn(async move {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let request = read_request(&mut stream).await;
        let ClientAction::ResumeTurn(sent) = &request.action else {
            panic!("expected a resume");
        };
        reply_result(
            &mut stream,
            &request,
            Err(ProtocolError::new(ErrorCode::Busy, EXECUTOR_FINISHING)),
        )
        .await;
        let request = read_request(&mut stream).await;
        assert!(matches!(&request.action, ClientAction::ResumeTurn(retried) if retried == sent));
        reply_result(
            &mut stream,
            &request,
            Err(ProtocolError::new(
                ErrorCode::Conflict,
                "conflict: unknown tool outcomes require reconciliation before resume",
            )),
        )
        .await;
    });
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(chat);
    worker.branch = Some(branch);
    worker.goal_card = Some(Some(GoalCard {
        id: Some(GoalId::new()),
        objective: "Resume later".into(),
        status: GoalStatusKind::Blocked,
        blocked_on: None,
    }));
    worker.pending = Some(Pending {
        action: ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
            run_id: RunId::new(),
            expected_epoch: 2,
        }))),
        after: After::RunControl,
    });
    worker.finish_pending().await.unwrap();
    assert!(matches!(rx.try_recv(), Ok(Update::Status(message))
        if message == "Waiting for the previous turn to stop before resuming…"));
    assert!(worker.pending.is_some());
    worker.finish_pending().await.unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(Update::Error { message, draft: None })
        if message.contains("Send a new message") && message.contains("/goal resume")
            && !message.contains("reconcile"))
    );
    assert!(worker.pending.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn queued_draft_reuses_frozen_body_and_blobs_and_retries_the_exact_turn() {
    // Even with the original CLI prefix still in memory, the frozen
    // expansion already contains it. A literal slash stays literal.
    let prefix = "initial data\n";
    for (original, frozen, typed, expand, expected) in [
        (
            "initial data\n/review note",
            Some("initial data\nfrozen"),
            "initial data\n/review note",
            false,
            "initial data\nfrozen",
        ),
        ("/review note", None, "/review note", false, "/review note"),
        ("note", None, "/review note", false, "/review note"),
        ("note", None, "!echo note", false, "!echo note"),
        (
            "/review note",
            Some("frozen"),
            "/review note again",
            true,
            "fresh",
        ),
    ] {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let session_id = chat.id;
        let branch_id = branch.id;
        let draft = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 2,
        };
        let file = Attachment::text("note".into(), "snapshot".into());
        let item = file.item.clone();
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let read = read_request(&mut stream).await;
            assert!(matches!(read.action, ClientAction::GetQueuedDraft {
                session_id: owner, branch_id: target, draft: selected,
            } if owner == session_id && target == branch_id && selected == draft));
            let saved = QueuedInput {
                id: draft.input_id,
                kind: QueuedInputKind::Steering,
                text: original.into(),
                expanded: frozen.map(Into::into),
                attachments: vec![item.clone()],
            };
            reply(&mut stream, &read, ServerResult::QueuedDraft(Some(saved))).await;
            if expand {
                reply_to_template(&mut stream, session_id, typed, expected).await;
            }
            let first = read_request(&mut stream).await;
            let ClientAction::StartTurn(command) = &first.action else {
                panic!("expected a turn without a new file upload or template lookup")
            };
            let mut body = Message::text(Role::User, expected);
            body.content.push(item.block());
            assert!(matches!(&command.command, Command::BeginTurn {
                message, from_queue: Some(selected), supersede: Some(stopped), ..
            } if message == &body && *selected == draft && *stopped == lease));
            reply_result(
                &mut stream,
                &first,
                Err(ProtocolError::new(ErrorCode::Busy, EXECUTOR_FINISHING)),
            )
            .await;
            let retry = read_request(&mut stream).await;
            assert!(
                matches!(&retry.action, ClientAction::StartTurn(repeated) if repeated == command)
            );
            reply_result(
                &mut stream,
                &retry,
                Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    "the queued message changed",
                )),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        worker.branch = Some(branch.clone());
        worker.launch_prefix = Some((session_id, prefix.into()));
        worker
            .handle(Action::Submit {
                review: None,
                check_goal: None,
                session: chat,
                branch,
                text: typed.into(),
                attachments: if original.starts_with(prefix) {
                    Vec::new()
                } else {
                    vec![Attachment::stored(file.item)]
                },
                from_queue: Some(QueuedText::Borrowed(draft)),
                supersede: Some(lease),
            })
            .await
            .unwrap();
        assert!(matches!(rx.try_recv(), Ok(Update::Status(_))));
        worker.finish_pending().await.unwrap();
        assert!(
            matches!(rx.try_recv(), Ok(Update::Error { draft: Some(text), .. }) if text == typed)
        );
        assert!(worker.pending.is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn queued_draft_that_disappeared_or_changed_never_starts_a_turn() {
    let (_directory, paths, listener) = fixture();
    let (chat, branch) = session();
    let draft = QueuedDraftId {
        goal_id: GoalId::new(),
        input_id: NodeId::new(),
    };
    let server = tokio::spawn(async move {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let other = QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::Steering,
            text: "other message".into(),
            expanded: None,
            attachments: Vec::new(),
        };
        let original = QueuedInput {
            id: draft.input_id,
            kind: QueuedInputKind::Steering,
            text: "keep edits".into(),
            expanded: None,
            attachments: vec![Attachment::text("edits".into(), "old file".into()).item],
        };
        for item in [None, Some(other), Some(original)] {
            let read = read_request(&mut stream).await;
            assert!(
                matches!(read.action, ClientAction::GetQueuedDraft { draft: selected, .. } if selected == draft)
            );
            reply(&mut stream, &read, ServerResult::QueuedDraft(item)).await;
        }
    });
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(chat.clone());
    worker.branch = Some(branch.clone());
    for attachments in [
        Vec::new(),
        Vec::new(),
        vec![Attachment::text("edits".into(), "changed file".into())],
    ] {
        worker
            .handle(Action::Submit {
                review: None,
                check_goal: None,
                session: chat.clone(),
                branch: branch.clone(),
                text: "keep edits".into(),
                attachments,
                from_queue: Some(QueuedText::Borrowed(draft)),
                supersede: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(rx.try_recv(), Ok(Update::Error { message, draft: Some(text) })
            if text == "keep edits" && message.contains("queued message"))
        );
        assert!(worker.pending.is_none());
    }
    server.await.unwrap();
}
