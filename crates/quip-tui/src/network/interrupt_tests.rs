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
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let request = read_request(&mut stream).await;
        let ClientAction::Execute(command) = &request.action else {
            panic!("expected a command");
        };
        assert!(matches!(
            command.command,
            Command::TakeQueuedInputs { max_bytes: 40, .. }
        ));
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
