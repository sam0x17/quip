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
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 3,
        };
        let limit = "active-run limit reached; retry the same command ID";
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let first = read_request(&mut stream).await;
            let ClientAction::StartTurn(sent) = &first.action else {
                panic!("expected a turn");
            };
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
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.branch = Some(branch.clone());
        worker
            .handle(Action::Submit {
                session,
                branch,
                text: "start over".into(),
                attachments: Vec::new(),
                supersede: Some(lease),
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
        server.await.unwrap();
    })
    .await
    .unwrap();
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
        assert!(matches!(request.action, ClientAction::ResumeTurn(_)));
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
    assert!(
        matches!(rx.try_recv(), Ok(Update::Error { message, draft: None })
        if message.contains("Send a new message") && message.contains("/goal resume")
            && !message.contains("reconcile"))
    );
    assert!(worker.pending.is_none());
    server.await.unwrap();
}
