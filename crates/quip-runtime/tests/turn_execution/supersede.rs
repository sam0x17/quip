//! A new user turn that replaces a stopped one. A pause lets the client take
//! queued input back for editing. After a block, undelivered input goes to
//! the model ahead of the new message.
use super::*;

fn text_of(request: &Value) -> String {
    serde_json::to_string(&request["messages"]).unwrap()
}

/// The stopped turn can still occupy its executor slot. Retry the same
/// command until the daemon releases that slot.
async fn replace_turn(client: &mut Client, replace: &CommandRequest) -> CommandOutcome {
    bounded(async {
        loop {
            match client
                .request(ClientAction::StartTurn(Box::new(replace.clone())))
                .await
            {
                Ok(response) => break command(response),
                Err(RuntimeError::Remote(error))
                    if error.code == ErrorCode::Busy
                        && error.message.contains("retry the same command ID") => {}
                Err(error) => panic!("the replacing turn was refused: {error}"),
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

async fn queued(client: &mut Client, session: &Session) -> Vec<QueuedInputPreview> {
    let ServerResult::QueuedInputs(inputs) = ask(
        client,
        ClientAction::GetQueuedInputs {
            session_id: session.id,
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the queue");
    };
    inputs
}

#[tokio::test]
async fn replacing_a_blocked_turn_delivers_its_follow_up_before_the_new_message_once() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let original = "Review the migration plan.";
    let follow_up = "Check the rollback steps too.";
    let fresh = "Start with the database changes.";
    let run = settings::turn(&mut client, &session, original).await;
    let (mut first, _) = request(&listener).await;
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::FollowUp,
        follow_up,
    )
    .await;
    // With retries disabled the failed request blocks the turn before its
    // follow-up can be delivered at a normal turn boundary.
    goals::unavailable(&mut first).await;
    let blocked = finished_run(&mut client, run.id).await;
    assert_eq!(blocked.state, RunState::Blocked, "{:?}", blocked.reason);
    let pending = queued(&mut client, &session).await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].preview, follow_up);

    let replace = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: environment::context_revision(&mut client, &session).await,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, fresh),
        from_queue: None,
        supersede: Some(blocked.lease()),
    });
    let accepted = replace_turn(&mut client, &replace).await;
    let replacing = receipt_run(&accepted);
    assert_ne!(replacing.id, run.id);
    assert_eq!(
        get_run(&mut client, run.id).await.state,
        RunState::Cancelled
    );
    let (mut second, body) = request(&listener).await;
    let users: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(users.len(), 3, "{users:?}");
    let text = text_of(&body);
    for (user, expected) in users.iter().zip([original, follow_up, fresh]) {
        assert!(user["content"].to_string().contains(expected), "{user}");
        assert_eq!(text.matches(expected).count(), 1, "{text}");
    }
    assert!(queued(&mut client, &session).await.is_empty());
    reply(&mut second, &settings::stop()).await;
    let completed = finished_run(&mut client, replacing.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert_eq!(replace_turn(&mut client, &replace).await, accepted);
    assert!(queued(&mut client, &session).await.is_empty());
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop(client);
    daemon.stop().await;
}

/// The terminal's Escape and Enter over the wire: pause, take the queued
/// input, then a turn that replaces the paused one. The daemon answers Busy
/// while the paused turn's executor is still finishing, and the same command
/// then cancels that turn with the reason and runs the new one, with the
/// queue empty and the partial answer kept in history but not sent to the
/// model.
#[tokio::test]
async fn a_new_turn_replaces_a_paused_one_once_its_executor_finishes() {
    let (listener, endpoint) = listener().await;
    let (sent, response_started) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&listener).await;
        let body = delta(json!({"content":"Partial answer"}), Value::Null);
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
        stream
            .write_all(format!("{:x}\r\n{body}\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        sent.send(()).unwrap();
        let mut byte = [0];
        match bounded(stream.read(&mut byte)).await {
            Ok(0) => {}
            Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
            result => panic!("the pause must close the inference stream: {result:?}"),
        }
        let (mut stream, second) = request(&listener).await;
        reply(
            &mut stream,
            &(delta(json!({"content":"Started over."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first, second]
    })));
    let fixture = Fixture::new();
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    // The active-run limit is checked first; with a free slot, the paused
    // turn's executor is the only reason to wait.
    config.max_active_runs = 2;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    bounded(response_started).await.unwrap();
    command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
                session_id: session.id,
                branch_id: session.active_branch,
                lease: run.lease(),
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::FollowUp,
                    text: "queued thought".into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }))),
        )
        .await,
    );
    // The pause will fence the turn to its next epoch, which the new turn
    // names. While the turn's executor works, the daemon asks for a retry.
    let replace = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: 1,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "start over"),
        from_queue: None,
        supersede: Some(RunLease {
            run_id: run.id,
            epoch: run.epoch + 1,
        }),
    });
    let busy = bounded(client.request(ClientAction::StartTurn(Box::new(replace.clone())))).await;
    assert!(
        matches!(&busy, Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy
            && error.message == EXECUTOR_FINISHING),
        "{busy:?}"
    );
    // A lease no later than the executor's can never match, as after another
    // client resumed the turn, so it is refused at once instead of waiting
    // for as long as that executor runs.
    let mut stale = replace.clone();
    stale.id = CommandId::new();
    if let Command::BeginTurn { supersede, .. } = &mut stale.command {
        *supersede = Some(run.lease());
    }
    let refused = bounded(client.request(ClientAction::StartTurn(Box::new(stale)))).await;
    assert!(
        matches!(&refused, Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Conflict
            && error.message == "the turn to replace has changed since it was read"),
        "{refused:?}"
    );
    assert_eq!(get_run(&mut client, run.id).await.state, RunState::Running);

    command(
        ask(
            &mut client,
            ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
                lease: run.lease(),
            }))),
        )
        .await,
    );
    let paused = finished_run(&mut client, run.id).await;
    assert_eq!(paused.state, RunState::Paused, "{:?}", paused.reason);
    assert_eq!(
        paused.lease(),
        RunLease {
            run_id: run.id,
            epoch: run.epoch + 1,
        }
    );
    let taken = command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::TakePausedInputs {
                lease: run.lease(),
                session_id: session.id,
                branch_id: session.active_branch,
                max_bytes: 4096,
            }))),
        )
        .await,
    );
    let CommandResult::TakenInputs(items) = taken.result else {
        panic!("expected the taken inputs, got {:?}", taken.result);
    };
    assert_eq!(
        items
            .iter()
            .map(|item| item.text.complete().unwrap())
            .collect::<Vec<_>>(),
        ["queued thought"]
    );
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    let revision = branch.context_revision;
    let mut replace = replace;
    if let Command::BeginTurn {
        expected_revision, ..
    } = &mut replace.command
    {
        *expected_revision = revision;
    }

    let accepted = replace_turn(&mut client, &replace).await;
    let replacing = receipt_run(&accepted);
    assert_ne!(replacing.id, run.id);
    let ended = get_run(&mut client, run.id).await;
    assert_eq!(ended.state, RunState::Cancelled);
    assert_eq!(
        ended.reason.as_deref(),
        Some("interrupted by the user; superseded by a new turn")
    );
    let completed = finished_run(&mut client, replacing.id).await;
    assert_eq!(
        completed.state,
        RunState::Completed,
        "{:?}",
        completed.reason
    );
    assert!(queued(&mut client, &session).await.is_empty());

    let nodes = history(&mut client, session.active_branch).await;
    assert!(
        nodes
            .iter()
            .any(|node| matches!(node.payload, NodePayload::InterruptedAssistant { .. }))
    );
    assert!(matches!(
        &nodes[nodes.len() - 2].payload,
        NodePayload::Message(message) if message.role == Role::User && message.content == [ContentBlock::text("start over")]
    ));
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 2);
    let second = text_of(&requests[1]);
    assert!(second.contains("start over"), "{second}");
    assert!(!second.contains("queued thought"), "{second}");
    // The interrupted output stays in history but not in the model's
    // context, as the reference agent skips an aborted response.
    assert!(!second.contains("Partial answer"), "{second}");
    // A retry after the turn finished returns its receipt.
    assert_eq!(
        command(ask(&mut client, ClientAction::StartTurn(Box::new(replace))).await),
        accepted
    );
    drop(client);
    daemon.stop().await;
}
