use super::*;
use quip_runtime::{
    CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
};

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

fn policy_store(fixture: &Fixture, endpoint: String) -> SettingsStore {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    store
        .initialize(Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                model: "fixture-qwen".into(),
                endpoint,
                context_tokens: 65_536,
                output_tokens: 4096,
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        })
        .unwrap();
    store
}

async fn start_from_settings(fixture: &Fixture, store: &SettingsStore) -> (Daemon, Client) {
    let config = store
        .load()
        .unwrap()
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap();
    fixture.start_config(Some(config)).await
}

fn update_agents(store: &SettingsStore, edit: impl FnOnce(&mut AgentSettings)) {
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    edit(&mut settings.agents);
    store.update(&snapshot.stamp, settings).unwrap();
}

fn advertised(request: &Value, name: &str) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == name)
}

async fn assert_refused(client: &mut Client, run: RunId, name: &str) {
    let tools = invocations(client, run).await;
    let tool = tools.iter().find(|tool| tool.name == name).unwrap();
    assert_eq!(tool.state, ToolState::Settled, "{tool:?}");
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error, "{outcome:?}");
    assert!(
        outcome.content.iter().any(|part| matches!(
            part,
            ContentBlock::Text { text } if text.contains("permissions")
        )),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn settings_revoke_an_advertised_write_and_resume_restores_access() {
    let fixture = Fixture::new();
    let (provider, endpoint) = listener().await;
    let store = policy_store(&fixture, endpoint);
    let (daemon, mut client) = start_from_settings(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let (mut call, first) = request(&provider).await;
    assert!(advertised(&first, "write"));
    update_agents(&store, |agents| {
        agents.permissions = AgentPermissions::RESEARCH
    });
    let write = json!({"path":"output.txt","content":"saved after resume"});
    reply(&mut call, &tool("stale-write", "write", write.clone())).await;

    let (pending_reply, restricted) = request(&provider).await;
    assert_research_tools(&restricted);
    assert_refused(&mut client, run.id, "write").await;
    assert!(!fixture.cwd.join("output.txt").exists());
    let shell = UserShellRequest {
        id: CommandId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        command: ":".into(),
        exclude_from_context: true,
    };
    assert!(matches!(
        client.request(ClientAction::UserShell(Box::new(UserShellAction::Start(shell)))).await,
        Err(RuntimeError::Remote(ProtocolError { code: ErrorCode::InvalidRequest, message, .. }))
            if message.contains("shell")
    ));
    ask(
        &mut client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease: run.lease(),
        }))),
    )
    .await;
    let paused = finished_run(&mut client, run.id).await;
    assert_eq!(paused.state, RunState::Paused);
    drop(pending_reply);
    drop(client);
    daemon.stop().await;

    // Reconnect to the original chat and grant access after the replacement daemon started.
    let (daemon, mut client) = start_from_settings(&fixture, &store).await;
    update_agents(&store, |agents| agents.permissions = AgentPermissions::FULL);
    ask(
        &mut client,
        ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
            run_id: run.id,
            expected_epoch: paused.epoch,
        }))),
    )
    .await;
    let (mut call, resumed) = request(&provider).await;
    assert!(advertised(&resumed, "write"));
    reply(&mut call, &tool("allowed-write", "write", write)).await;
    let (mut call, _) = request(&provider).await;
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("output.txt")).unwrap(),
        "saved after resume"
    );
    say(&mut call, "Saved.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(invocations(&mut client, run.id).await.len(), 2);
    daemon.stop().await;
}

#[tokio::test]
async fn live_spawn_limits_and_workspace_preserve_a_childs_permission_ceiling() {
    let fixture = Fixture::new();
    let (provider, endpoint) = listener().await;
    let store = policy_store(&fixture, endpoint);
    let (daemon, mut client) = start_from_settings(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    update_agents(&store, |agents| {
        agents.default_workspace = AgentWorkspaceChoice::Research;
        agents.max_fan_out = std::num::NonZeroU16::MIN;
        agents.max_depth = std::num::NonZeroU16::MIN;
    });
    let spawn = |session_id| AgentControlRequest {
        id: CommandId::new(),
        session_id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            objective: "Inspect the fixture".into(),
            model: None,
            name: None,
            permissions: None,
            workspace: None,
        })),
    };
    let AgentCommandResult::Agent(child) = control(&mut client, &spawn(parent.id)).await.result
    else {
        panic!("expected child");
    };
    assert_eq!(child.workspace, AgentWorkspace::Research);
    assert_eq!(child.permissions, AgentPermissions::RESEARCH);
    let (mut call, first) = request(&provider).await;
    assert_research_tools(&first);
    let run = active_run(&mut client, child.id).await;
    for (session, reason) in [
        (parent.id, "you already have 1 active agent (limit 1)"),
        (child.id, "depth limit 1"),
    ] {
        let error = client
            .request(ClientAction::AgentCommand(Box::new(spawn(session))))
            .await
            .unwrap_err();
        assert!(
            matches!(error, RuntimeError::Remote(ref refusal) if refusal.message.contains(reason)),
            "{error}"
        );
    }

    reply(
        &mut call,
        &tool(
            "too-deep",
            "agent_spawn",
            json!({"objective":"Inspect the fixture"}),
        ),
    )
    .await;
    let (mut call, rejected) = request(&provider).await;
    assert!(rejected["messages"].to_string().contains("depth limit"));
    assert!(list(&mut client, child.id).await.is_empty());
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert!(tools[0].outcome.as_ref().unwrap().is_error);

    let secret = "child read marker";
    fs::write(fixture.cwd.join("private.txt"), secret).unwrap();
    update_agents(&store, |agents| {
        agents.permissions.files = AgentFileAccess::None;
        agents.permissions.shell = false;
    });
    reply(
        &mut call,
        &tool("stale-read", "read", json!({"path":"private.txt"})),
    )
    .await;
    let (mut call, restricted) = request(&provider).await;
    assert!(!advertised(&restricted, "read"));
    assert!(!restricted["messages"].to_string().contains(secret));
    assert_refused(&mut client, run.id, "read").await;
    update_agents(&store, |agents| agents.permissions = AgentPermissions::FULL);
    reply(
        &mut call,
        &tool(
            "above-child-ceiling",
            "write",
            json!({"path":"child.txt","content":"surprise"}),
        ),
    )
    .await;
    let (mut call, restored) = request(&provider).await;
    assert_research_tools(&restored);
    assert_refused(&mut client, run.id, "write").await;
    assert!(!fixture.cwd.join("child.txt").exists());
    say(&mut call, "Finished.").await;
    child_at(&mut client, child.id, AgentState::Complete).await;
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

/// The text of the run's latest tool call, settled as a known refusal.
async fn known_refusal(client: &mut Client, run: RunId) -> String {
    let tools = invocations(client, run).await;
    let tool = tools.last().unwrap();
    assert_eq!(tool.state, ToolState::Settled, "{tool:?}");
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error, "{outcome:?}");
    assert_ne!(outcome.structured_content["outcome_unknown"], true);
    let [ContentBlock::Text { text }] = &outcome.content[..] else {
        panic!("expected one text block: {outcome:?}");
    };
    text.clone()
}

fn single_slot_config(endpoint: &str) -> ExecutionConfig {
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = 1;
    config
}

#[tokio::test]
async fn full_mailbox_refusal_reaches_the_model_as_text() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    ask(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&parent, 0))),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let run = active_run(&mut client, parent.id).await;
    reply(
        &mut call,
        &tool(
            "spawn",
            "agent_spawn",
            json!({"objective": "Find the fixture value", "workspace": "research"}),
        ),
    )
    .await;
    // The parent's next request is held while the user fills the child's
    // mailbox; one active run keeps the child from reading it meanwhile.
    let (mut call, _) = request(&listener).await;
    let child = list(&mut client, parent.id).await.pop().unwrap();
    for index in 0..256 {
        control(
            &mut client,
            &AgentControlRequest {
                id: CommandId::new(),
                session_id: parent.id,
                command: AgentUserCommand::Send(Box::new(AgentSendArgs {
                    recipient: child.id,
                    kind: MailKind::Update,
                    body: format!("Context note {index}."),
                    reply_to: None,
                    attachments: Vec::new(),
                })),
            },
        )
        .await;
    }
    reply(
        &mut call,
        &tool(
            "full",
            "agent_send",
            json!({"recipient": child.id, "kind": "update", "body": "One more note."}),
        ),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    let refusal = known_refusal(&mut client, run.id).await;
    assert_eq!(
        refusal,
        "Not sent: Agent has 256 unread messages (limit 256). They are delivered at its next turn. Send again after it reads them."
    );
    assert!(body["messages"].to_string().contains(&refusal));
    assert_eq!(mailbox(&mut client, child.id).await.accepted, 256);
    say(&mut call, "The child will read its notes first.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

#[tokio::test]
async fn spawn_over_the_fan_out_limit_is_a_refusal() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = single_slot_config(&endpoint);
    config.agents.max_fan_out = std::num::NonZeroU16::MIN;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let parent = fixture.session(&mut client).await;
    ask(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&parent, 0))),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let run = active_run(&mut client, parent.id).await;
    let spawn = json!({"objective": "Find the fixture value", "workspace": "research"});
    reply(&mut call, &tool("first", "agent_spawn", spawn.clone())).await;
    let (mut call, _) = request(&listener).await;
    reply(&mut call, &tool("second", "agent_spawn", spawn)).await;
    let (mut call, body) = request(&listener).await;
    let refusal = known_refusal(&mut client, run.id).await;
    assert_eq!(
        refusal,
        "Not started: you already have 1 active agent (limit 1)."
    );
    assert!(body["messages"].to_string().contains(&refusal));
    assert_eq!(list(&mut client, parent.id).await.len(), 1);
    say(&mut call, "One child is enough.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}
