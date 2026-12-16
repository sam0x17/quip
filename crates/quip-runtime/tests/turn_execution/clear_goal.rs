//! A held goal and an ordinary chat can have independent child waits.

use super::*;

/// Leave the child generating until the ordinary turn has registered its
/// wait and ended. This keeps the result from racing the registration.
async fn cold_read(
    client: &mut Client,
    listener: &TcpListener,
    root: &Session,
) -> (AgentId, TcpStream, AgentWait) {
    let chat = start_turn(client, root).await;
    let (mut call, _) = request(listener).await;
    let spawn = json!({"objective":"Review the fixture independently.", "workspace":"research"});
    reply(&mut call, &tool("review", "agent_spawn", spawn)).await;
    let ((mut call, _), (child_call, _)) = parent_and_child(listener).await;
    let child = list(client, root.id).await.pop().unwrap();
    assert_eq!(child.parent_goal, None);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: Some(3600),
    };
    reply(&mut call, &tool("wait", "agent_wait", json!(wait))).await;
    assert_eq!(
        finished_run(client, chat.id).await.state,
        RunState::Completed
    );
    let registration = invocations(client, chat.id)
        .await
        .into_iter()
        .find(|tool| tool.name == "agent_wait")
        .unwrap();
    assert_eq!(registration.state, ToolState::Settled);
    let result = registration.outcome.unwrap();
    assert!(!result.is_error);
    assert_eq!(result.structured_content["waiting"], true);
    assert_eq!(result.structured_content["dependency"], json!(wait));
    (child.id, child_call, wait)
}

/// The automatic turn has released its claim, which happens after the
/// executor records its final state.
async fn settled(client: &mut Client, id: RunId) -> RunOrigin {
    bounded(async {
        loop {
            let origin = run_origin(client, id).await.unwrap();
            if origin.settled_at.is_some() {
                break origin;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

async fn no_pending_input(client: &mut Client, root: &Session) -> MailboxCursor {
    let cursor = mailbox(client, root.id).await;
    assert!(cursor.accepted > 0);
    assert_eq!(cursor.accepted, cursor.consumed);
    let ServerResult::QueuedInputs(items) = ask(
        client,
        ClientAction::GetQueuedInputs {
            session_id: root.id,
            branch_id: root.active_branch,
        },
    )
    .await
    else {
        panic!("expected pending messages")
    };
    assert!(items.is_empty());
    cursor
}

async fn runs(client: &mut Client, id: SessionId) -> Vec<Run> {
    let ServerResult::Runs(runs) = ask(
        client,
        ClientAction::ListRuns {
            session_id: Some(id),
            after: None,
            limit: 100,
        },
    )
    .await
    else {
        panic!("expected run history")
    };
    runs
}

const NEXT_OBJECTIVE: &str = "Summarize the independent review.";

fn new_goal_request(root: SessionId, lease: Option<RunLease>) -> GoalRequest {
    let spec = GoalSpec {
        objective: NEXT_OBJECTIVE.into(),
        criteria: vec![],
    };
    GoalRequest {
        id: CommandId::new(),
        session_id: root,
        command: match lease {
            None => GoalUserCommand::Create { spec },
            Some(lease) => GoalUserCommand::CreateAfterChat { spec, lease },
        },
    }
}

/// The first subsequent provider request must belong to the new goal.
async fn fresh_goal(
    client: &mut Client,
    listener: &TcpListener,
    root: SessionId,
    lease: Option<RunLease>,
) {
    let next = new_goal_request(root, lease);
    let goal = GoalId(next.id.0);
    goals::submit(client, &next).await;
    let (mut call, body) = request(listener).await;
    assert!(!from_child(&body));
    assert!(body["messages"].to_string().contains(NEXT_OBJECTIVE));
    let current = goals::view(client, root, goal).await;
    assert_eq!(
        current.record.checkpoint.attempt.unwrap().lease,
        active_run(client, root).await.lease()
    );
    say(&mut call, &goals::completion(RESULT, &[])).await;
    goals::await_status(client, root, goal, GoalStatusKind::Complete).await;
    root_is_idle(client, listener, root).await;
}

#[tokio::test]
async fn clearing_a_blocked_goal_does_not_repeat_a_finished_cold_read() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let config = concurrent_config(&endpoint);
    let (daemon, mut client) = fixture.start_config(Some(config.clone())).await;
    let root = fixture.session(&mut client).await;
    let first = goals::create(root.id);
    let goal = GoalId(first.id.0);
    goals::submit(&mut client, &first).await;
    for _ in 0..3 {
        let (mut call, _) = request(&listener).await;
        say(&mut call, "Still reviewing.").await;
    }
    goals::await_status(&mut client, root.id, goal, GoalStatusKind::Blocked).await;

    let (child, mut child_call, _) = cold_read(&mut client, &listener, &root).await;
    say(&mut child_call, RESULT).await;
    let finished = child_at(&mut client, child, AgentState::Complete).await;
    assert_eq!(finished.result.as_ref().unwrap().summary, RESULT);
    let (call, body) = request(&listener).await;
    let report = newest_mail(&mut client, root.id).await.item.mail;
    assert_eq!((report.from, report.kind), (child, MailKind::Status));
    assert!(report.body.contains(RESULT));
    assert_model_mail(&body, &report.body, AgentMailOrigin::System);
    let answer = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &answer).await;
    let origin = settled(&mut client, answer.id).await;
    assert_eq!(origin.kind, AgentTurnKind::Answer);
    assert_eq!(origin.sender, Some(child));
    let cursor = no_pending_input(&mut client, &root).await;
    assert_eq!(cursor.read, cursor.accepted);
    let held = goals::view(&mut client, root.id, goal).await.record;
    assert_eq!(held.checkpoint.status, GoalStatusKind::Blocked);
    assert!(held.checkpoint.attempt.is_none());
    let before = runs(&mut client, root.id).await;
    let child_runs = runs(&mut client, child).await;
    assert_eq!(child_runs.len(), 1);

    let clear = GoalRequest {
        id: CommandId::new(),
        session_id: root.id,
        command: GoalUserCommand::Cancel {
            target: GoalTarget {
                id: goal,
                revision: held.revision,
            },
        },
    };
    let receipt = goals::submit(&mut client, &clear).await;
    let cancelled =
        goals::await_status(&mut client, root.id, goal, GoalStatusKind::Cancelled).await;
    assert_eq!(cancelled.record.slot, GoalSlot::History);
    root_is_idle(&mut client, &listener, root.id).await;
    assert_eq!(runs(&mut client, root.id).await, before);
    assert_eq!(runs(&mut client, child).await, child_runs);
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    assert_eq!(goals::submit(&mut client, &clear).await, receipt);
    root_is_idle(&mut client, &listener, root.id).await;
    assert_eq!(runs(&mut client, root.id).await, before);
    assert_eq!(no_pending_input(&mut client, &root).await, cursor);
    fresh_goal(&mut client, &listener, root.id, None).await;
    assert_eq!(runs(&mut client, child).await, child_runs);
    assert_eq!(answers::agent(&mut client, child).await, finished);
    daemon.stop().await;
}

/// The child has finished, but the automatic turn was paused before it
/// could acknowledge the report. Only that exact pause can be replaced.
#[tokio::test]
async fn a_new_goal_can_follow_a_paused_automatic_child_wait_with_no_work_left() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let (child, mut child_call, wait) = cold_read(&mut client, &listener, &root).await;
    root_is_idle(&mut client, &listener, root.id).await;

    say(&mut child_call, RESULT).await;
    child_at(&mut client, child, AgentState::Complete).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let report = newest_mail(&mut client, root.id).await.item.mail;
    assert_eq!((report.from, report.kind), (child, MailKind::Status));
    assert!(report.body.contains(RESULT));
    assert_model_mail(&body, &report.body, AgentMailOrigin::System);
    let wake = active_run(&mut client, root.id).await;
    live::chunked(&mut call, &quip_test_support::sse::thinking("Checking.")).await;
    live::preview_matching(&mut client, wake.id, None, |p| !p.thinking.is_empty()).await;
    answers::pause_run(&mut client, &wake).await;
    let stopped = finished_run(&mut client, wake.id).await;
    assert_eq!(stopped.state, RunState::Paused);
    assert_ne!(stopped.lease(), wake.lease());
    drop(call);
    let origin = settled(&mut client, wake.id).await;
    assert_eq!(origin.kind, AgentTurnKind::Work);
    assert_eq!(origin.trigger, AgentTurnTrigger::WaitResolved { wait });
    assert!(!origin.mail_started);
    assert!(invocations(&mut client, wake.id).await.is_empty());
    let cursor = no_pending_input(&mut client, &root).await;
    assert!(cursor.read < cursor.accepted);

    let stale = new_goal_request(root.id, Some(wake.lease()));
    let response = bounded(client.request(ClientAction::GoalCommand(Box::new(stale)))).await;
    assert!(matches!(
        response,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    assert_eq!(active_run(&mut client, root.id).await, stopped);
    assert!(matches!(
        ask(
            &mut client,
            ClientAction::GetGoal {
                session_id: root.id,
                goal_id: None,
            },
        )
        .await,
        ServerResult::Goal(None)
    ));

    fresh_goal(&mut client, &listener, root.id, Some(stopped.lease())).await;
    assert_eq!(
        get_run(&mut client, wake.id).await.state,
        RunState::Cancelled
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_new_goal_cannot_replace_a_paused_user_prompt() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let run = start_turn(&mut client, &root).await;
    let (_call, _) = request(&listener).await;
    answers::pause_run(&mut client, &run).await;
    let stopped = finished_run(&mut client, run.id).await;
    assert_eq!(stopped.state, RunState::Paused);
    let next = new_goal_request(root.id, Some(stopped.lease()));
    let response = bounded(client.request(ClientAction::GoalCommand(Box::new(next)))).await;
    assert!(matches!(
        response,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    assert_eq!(active_run(&mut client, root.id).await, stopped);
    daemon.stop().await;
}
