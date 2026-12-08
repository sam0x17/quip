use super::*;

const QUESTION: &str = "Which fixture value should I report?";
const ANSWER: &str = "Report the fixture value 42.";
const RESULT: &str = "The confirmed fixture value is 42.";

async fn list(client: &mut Client, parent_id: SessionId) -> Vec<AgentRecord> {
    let ServerResult::Agents(children) = ask(
        client,
        ClientAction::ListAgents {
            parent_id,
            after: None,
            limit: 10,
        },
    )
    .await
    else {
        panic!("expected direct children");
    };
    children
}

async fn inbox(client: &mut Client, session_id: SessionId) -> Vec<AgentInboxItem> {
    let ServerResult::AgentInbox(items) = ask(
        client,
        ClientAction::ReadAgentInbox {
            session_id,
            after: 0,
            limit: 10,
        },
    )
    .await
    else {
        panic!("expected typed mailbox");
    };
    items
}

async fn mailbox(client: &mut Client, session_id: SessionId) -> MailboxCursor {
    let ServerResult::Mailbox(cursor) = ask(client, ClientAction::GetMailbox { session_id }).await
    else {
        panic!("expected mailbox cursor");
    };
    cursor
}

async fn child_at(client: &mut Client, child: AgentId, expected: AgentState) -> AgentRecord {
    let mut last = None;
    let result = timeout(Duration::from_secs(4), async {
        loop {
            let ServerResult::Agent(record) =
                ask(client, ClientAction::GetAgent { agent_id: child }).await
            else {
                panic!("expected child");
            };
            if record.state == expected {
                return *record;
            }
            assert!(
                !record.state.is_terminal(),
                "unexpected child status: {record:?}"
            );
            last = Some(record.state);
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    result
        .unwrap_or_else(|_| panic!("child {child} should reach {expected:?}, last state {last:?}"))
}

async fn active_run(client: &mut Client, session_id: SessionId) -> Run {
    let ServerResult::ActiveRun(Some(run)) =
        ask(client, ClientAction::GetActiveRun { session_id }).await
    else {
        panic!("expected a live turn for {session_id}");
    };
    run
}

async fn control(client: &mut Client, request: &AgentControlRequest) -> AgentOutcome {
    let ServerResult::AgentCommand(outcome) = ask(
        client,
        ClientAction::AgentCommand(Box::new(request.clone())),
    )
    .await
    else {
        panic!("expected coordinated command receipt");
    };
    *outcome
}

async fn say(stream: &mut TcpStream, message: &str) {
    reply(
        stream,
        &(delta(json!({"content":message}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
}

fn assert_model_mail(request: &Value, body: &str, origin: AgentMailOrigin) {
    let messages = request["messages"].as_array().unwrap();
    let containing = messages
        .iter()
        .filter(|message| {
            message
                .get("content")
                .is_some_and(|content| content.to_string().contains(body))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        containing.len(),
        1,
        "{body} must appear once in the model context"
    );
    let envelope = containing[0];
    assert_eq!(envelope["role"], "tool");
    let call_id = envelope["tool_call_id"].as_str().unwrap();
    assert!(messages.iter().any(|message| {
        message["role"] == "assistant"
            && message["tool_calls"].as_array().is_some_and(|calls| {
                calls.iter().any(|call| {
                    call["id"] == call_id && call["function"]["name"] == "quip_agent_mail"
                })
            })
    }));
    let content = envelope["content"].as_str().unwrap();
    let (_, json) = content.split_once('\n').expect("mail has a JSON envelope");
    let items: Vec<AgentInboxItem> = serde_json::from_str(json).unwrap();
    let item = items
        .iter()
        .find(|item| item.item.mail.body == body)
        .unwrap();
    assert_eq!(item.context.as_ref().unwrap().origin, origin);
}

fn assert_research_tools(request: &Value) {
    let definitions = request["tools"].as_array().unwrap();
    let names: Vec<_> = definitions
        .iter()
        .filter_map(|def| def["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"read"), "{names:?}");
    assert!(names.contains(&"agent_send"), "{names:?}");
    for name in ["write", "edit", "bash", "git_integrate", "git_worktree"] {
        assert!(
            !names.contains(&name),
            "research scope leaked {name}: {names:?}"
        );
    }
}

async fn ask_parent(stream: &mut TcpStream, parent: SessionId) {
    reply(
        stream,
        &tool(
            "question",
            "agent_send",
            json!({
                "recipient": parent, "kind": "question", "body": QUESTION,
            }),
        ),
    )
    .await;
}

async fn wait_for_answer(stream: &mut TcpStream, correlation: MailId) {
    reply(
        stream,
        &tool(
            "answer-wait",
            "agent_wait",
            json!({
                "kind": "answer", "correlation_id": correlation,
            }),
        ),
    )
    .await;
}

async fn wait_for_child(stream: &mut TcpStream, child: AgentId, id: &str) {
    reply(
        stream,
        &tool(
            id,
            "agent_wait",
            json!({"kind": "child", "agent_id": child}),
        ),
    )
    .await;
}

#[tokio::test]
async fn one_slot_yields_between_parent_and_child_without_reinjecting_mail() {
    coordinated_exchange(false).await;
}

#[tokio::test]
async fn waiting_goal_wakes_to_answer_a_child_and_then_verifies_its_result() {
    coordinated_exchange(true).await;
}

async fn coordinated_exchange(with_goal: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    // Fixture::start allows one active run and uses a single inference slot.
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let goal_id = if with_goal {
        let id = CommandId::new();
        ask(
            &mut client,
            ClientAction::GoalCommand(Box::new(GoalRequest {
                id,
                session_id: parent.id,
                command: GoalUserCommand::Create {
                    spec: GoalSpec {
                        objective: "Verify the delegated fixture value.".into(),
                        criteria: vec!["Confirm the result in the final report.".into()],
                    },
                },
            })),
        )
        .await;
        Some(GoalId(id.0))
    } else {
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&parent, 0))),
        )
        .await;
        None
    };
    drop(client);

    let (mut call, _) = request(&listener).await;
    let mut client = Client::connect(&fixture.paths).await.unwrap();
    let first_run = active_run(&mut client, parent.id).await;
    reply(
        &mut call,
        &tool(
            "spawn",
            "agent_spawn",
            json!({
                "objective": "Find the fixture value", "workspace": "research",
            }),
        ),
    )
    .await;
    let (mut call, response) = request(&listener).await;
    let children = list(&mut client, parent.id).await;
    assert_eq!(children.len(), 1);
    let child = &children[0];
    assert_eq!(child.state, AgentState::Pending);
    assert_eq!(child.parent_id, parent.id);
    assert_eq!(child.root_id, parent.id);
    assert_eq!(child.workspace, AgentWorkspace::Research);
    assert_eq!(child.parent_goal, goal_id);
    assert!(
        response["messages"]
            .to_string()
            .contains(&child.id.to_string())
    );
    wait_for_child(&mut call, child.id, "first-child-wait").await;

    let (mut call, body) = request(&listener).await;
    assert_research_tools(&body);
    assert!(
        body["messages"]
            .to_string()
            .contains("Find the fixture value")
    );
    assert_eq!(
        finished_run(&mut client, first_run.id).await.state,
        RunState::Completed
    );
    if let Some(goal_id) = goal_id {
        let ServerResult::Goal(Some(goal)) = ask(
            &mut client,
            ClientAction::GetGoal {
                session_id: parent.id,
                goal_id: Some(goal_id),
            },
        )
        .await
        else {
            panic!("expected waiting goal");
        };
        assert_eq!(goal.record.checkpoint.status, GoalStatusKind::Waiting);
        assert!(goal.record.checkpoint.attempt.is_none());
        assert_eq!(goal.work_items[0].consecutive_unchanged, 0);
    }
    let first_child_run = active_run(&mut client, child.id).await;
    ask_parent(&mut call, parent.id).await;
    let (mut call, _) = request(&listener).await;
    let messages = inbox(&mut client, parent.id).await;
    assert_eq!(messages.len(), 1);
    let question = &messages[0];
    let context = question.context.as_ref().unwrap();
    assert_eq!(question.item.mail.from, child.id);
    assert_eq!(question.item.mail.kind, MailKind::Question);
    assert_eq!(context.origin, AgentMailOrigin::Agent);
    assert_eq!(context.id, context.correlation_id);
    wait_for_answer(&mut call, context.correlation_id).await;

    let (mut call, body) = request(&listener).await;
    assert_eq!(
        finished_run(&mut client, first_child_run.id).await.state,
        RunState::Completed
    );
    child_at(&mut client, child.id, AgentState::Waiting).await;
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    reply(
        &mut call,
        &tool(
            "answer",
            "agent_send",
            json!({
                "recipient": child.id, "kind": "answer", "body": ANSWER,
                "reply_to": context.id,
            }),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    wait_for_child(&mut call, child.id, "second-child-wait").await;

    let (mut call, body) = request(&listener).await;
    assert_research_tools(&body);
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    say(&mut call, RESULT).await;
    let (mut call, body) = request(&listener).await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, RESULT);
    assert!(body["messages"].to_string().contains(&child.id.to_string()));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let last_run = active_run(&mut client, parent.id).await;
    reply(
        &mut call,
        &tool("result", "agent_result", json!({"agent_id":child.id})),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(body["messages"].to_string().contains(RESULT));
    if let Some(goal_id) = goal_id {
        say(
            &mut call,
            &format!(
                "Verified the delegated result.\n```quip-goal\n{}\n```",
                json!({
                    "revision": 1,
                    "criteria": {"1": {"assessment": RESULT, "checks": []}},
                })
            ),
        )
        .await;
        bounded(async {
            loop {
                let ServerResult::Goal(Some(goal)) = ask(
                    &mut client,
                    ClientAction::GetGoal {
                        session_id: parent.id,
                        goal_id: Some(goal_id),
                    },
                )
                .await
                else {
                    panic!("expected goal");
                };
                if goal.record.checkpoint.status == GoalStatusKind::Complete {
                    assert_eq!(goal.record.slot, GoalSlot::History);
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    } else {
        say(&mut call, "Verified the delegated result.").await;
    }
    assert_eq!(
        finished_run(&mut client, last_run.id).await.state,
        RunState::Completed
    );
    for id in [parent.id, child.id] {
        let cursor = mailbox(&mut client, id).await;
        assert_eq!(
            (cursor.accepted, cursor.delivered, cursor.consumed),
            (1, 1, 1)
        );
    }
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn paused_child_keeps_answer_across_restart_and_consumes_a_replayed_command_once() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            name: None,
            objective: "Ask the parent for the fixture value.".into(),
            model: None,
            workspace: Some(AgentWorkspaceChoice::Research),
            permissions: None,
        })),
    };
    let receipt = control(&mut client, &spawn).await;
    let AgentCommandResult::Agent(child) = receipt.result else {
        panic!("expected a child receipt");
    };
    let (mut call, _) = request(&listener).await;
    ask_parent(&mut call, parent.id).await;
    let (mut call, _) = request(&listener).await;
    let question = inbox(&mut client, parent.id).await.pop().unwrap();
    let correlation = question.context.unwrap().correlation_id;
    wait_for_answer(&mut call, correlation).await;

    let (mut call, body) = request(&listener).await;
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let parent_run = active_run(&mut client, parent.id).await;
    say(&mut call, "I will wait for a human to provide the answer.").await;
    assert_eq!(
        finished_run(&mut client, parent_run.id).await.state,
        RunState::Completed
    );
    let waiting = child_at(&mut client, child.id, AgentState::Waiting).await;
    let pause = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Pause {
            agent_id: child.id,
            expected_revision: waiting.revision,
        },
    };
    control(&mut client, &pause).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused).await,
        paused
    );
    let answer = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Send(Box::new(AgentSendArgs {
            recipient: child.id,
            kind: MailKind::Answer,
            body: ANSWER.into(),
            reply_to: Some(correlation),
            attachments: Vec::new(),
        })),
    };
    let receipt = control(&mut client, &answer).await;
    assert_eq!(control(&mut client, &answer).await, receipt);
    let AgentCommandResult::Mail(answer) = receipt.result else {
        panic!("expected a typed mail receipt");
    };
    assert_eq!(answer.context.origin, AgentMailOrigin::User);
    assert_eq!(answer.context.correlation_id, correlation);
    assert_eq!(inbox(&mut client, child.id).await.len(), 1);
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!(
        (cursor.accepted, cursor.delivered, cursor.consumed),
        (1, 0, 0)
    );
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );

    let resume = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Resume {
            agent_id: child.id,
            expected_revision: paused.revision,
        },
    };
    control(&mut client, &resume).await;
    let (mut call, body) = request(&listener).await;
    assert_model_mail(&body, ANSWER, AgentMailOrigin::User);
    say(&mut call, RESULT).await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, RESULT);
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!(
        (cursor.accepted, cursor.delivered, cursor.consumed),
        (1, 1, 1)
    );
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn cancelling_a_running_child_cancels_its_queued_descendant_before_restart() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            name: None,
            objective: "Delegate the local fixture inspection.".into(),
            model: None,
            workspace: Some(AgentWorkspaceChoice::Research),
            permissions: None,
        })),
    };
    let AgentCommandResult::Agent(child) = control(&mut client, &spawn).await.result else {
        panic!("expected a child receipt");
    };
    let (mut call, _) = request(&listener).await;
    let running = child_at(&mut client, child.id, AgentState::Running).await;
    let active = active_run(&mut client, child.id).await;
    reply(
        &mut call,
        &tool(
            "grandchild",
            "agent_spawn",
            json!({
                "objective":"Inspect the fixture", "workspace":"research",
            }),
        ),
    )
    .await;
    let (pending_reply, _) = request(&listener).await;
    let descendants = list(&mut client, child.id).await;
    assert_eq!(descendants.len(), 1);
    let grandchild = &descendants[0];
    assert_eq!(grandchild.depth, 2);
    assert_eq!(grandchild.state, AgentState::Pending);

    let cancel = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Cancel {
            agent_id: child.id,
            expected_revision: running.revision,
        },
    };
    let first = control(&mut client, &cancel).await;
    assert_eq!(control(&mut client, &cancel).await, first);
    let cancelled = child_at(&mut client, child.id, AgentState::Cancelled).await;
    let cancelled_grandchild = child_at(&mut client, grandchild.id, AgentState::Cancelled).await;
    assert_eq!(
        cancelled_grandchild.reason.as_deref(),
        Some("ancestor cancelled")
    );
    // Keep the provider response unresolved while the daemon settles the cancellation.
    let stopped = finished_run(&mut client, active.id).await;
    assert!(matches!(
        stopped.state,
        RunState::Cancelled | RunState::Paused
    ));
    drop(pending_reply);
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Cancelled).await,
        cancelled
    );
    assert_eq!(
        child_at(&mut client, grandchild.id, AgentState::Cancelled).await,
        cancelled_grandchild
    );
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    daemon.stop().await;
}
