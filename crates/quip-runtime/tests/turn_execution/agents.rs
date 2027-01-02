use super::*;
use quip_runtime::{
    CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
};

const QUESTION: &str = "Which fixture value should I report?";
const ANSWER: &str = "Report the fixture value 42.";
const RESULT: &str = "The confirmed fixture value is 42.";

pub(super) async fn list(client: &mut Client, parent_id: SessionId) -> Vec<AgentRecord> {
    let ServerResult::Agents(children) = ask(
        client,
        ClientAction::ListAgents {
            parent_id,
            after: None,
            limit: 10,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected direct children");
    };
    children
}

#[tokio::test]
async fn only_the_requested_first_agent_page_includes_capacity() {
    let (listener, endpoint) = listener().await;
    for execution in [true, false] {
        let fixture = Fixture::new();
        let (daemon, mut client) = if execution {
            fixture.start(&endpoint).await
        } else {
            fixture.start_config(None).await
        };
        let parent = fixture.session(&mut client).await.id;
        assert!(list(&mut client, parent).await.is_empty());
        let page = |after| ClientAction::ListAgents {
            parent_id: parent,
            after,
            limit: 9,
            visible_only: false,
            include_capacity: true,
        };
        let first = ask(&mut client, page(None)).await;
        if execution {
            let ServerResult::AgentsWithCapacity {
                agents,
                additional_agents,
            } = first
            else {
                panic!("missing first-page capacity")
            };
            assert!(agents.is_empty());
            // An unmanaged endpoint does not report running requests.
            assert_eq!(additional_agents.parallel_now, None);
            assert_eq!(
                additional_agents.including_queued,
                AgentSettings::default().root_children(1).get()
            );
        } else {
            assert!(matches!(first, ServerResult::Agents(agents) if agents.is_empty()));
        }
        let next = ask(&mut client, page(Some(AgentId::new()))).await;
        assert!(matches!(next, ServerResult::Agents(agents) if agents.is_empty()));
        drop(client);
        daemon.stop().await;
    }
    assert!(
        timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn clearing_the_bound_agent_list_survives_reconnect_without_changing_history() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent_id = fixture.session(&mut client).await.id;
    let child = spawn_research_child(&mut client, parent_id, "Report the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, RESULT).await;
    let original = child_at(&mut client, child.id, AgentState::Complete).await;
    let (call, _) = request(&listener).await;
    let run = active_run(&mut client, parent_id).await;
    acknowledge(&mut client, call, &run).await;

    let bind = |session_id| ClientAction::BindSession { session_id };
    let clear = ClientAction::ClearAgentList { parent_id };
    let visible = ClientAction::ListAgents {
        parent_id,
        after: None,
        limit: 10,
        visible_only: true,
        include_capacity: false,
    };
    let mut terminal = bounded(Client::connect(&fixture.paths)).await.unwrap();
    for session in [None, Some(child.id)] {
        if let Some(id) = session {
            ask(&mut terminal, bind(id)).await;
        }
        assert!(matches!(
            bounded(terminal.request(clear.clone())).await,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::InvalidRequest,
                ..
            }))
        ));
    }
    ask(&mut terminal, bind(parent_id)).await;
    assert!(matches!(
        ask(&mut terminal, visible.clone()).await,
        ServerResult::Agents(rows) if rows.as_slice() == std::slice::from_ref(&original)
    ));
    let ServerResult::Status { last_event, .. } = ask(&mut client, ClientAction::Status).await
    else {
        panic!("expected status");
    };
    for expected in [1, 0] {
        assert!(matches!(
            ask(&mut terminal, clear.clone()).await,
            ServerResult::AgentListCleared(count) if count == expected
        ));
    }
    drop(terminal);
    let mut terminal = bounded(Client::connect(&fixture.paths)).await.unwrap();
    ask(&mut terminal, bind(parent_id)).await;
    assert!(matches!(
        ask(&mut terminal, visible.clone()).await,
        ServerResult::Agents(rows) if rows.is_empty()
    ));
    assert_eq!(list(&mut terminal, parent_id).await, [original]);
    assert!(matches!(
        ask(&mut client, ClientAction::Status).await,
        ServerResult::Status { last_event: after, .. } if after == last_event
    ));
    root_is_idle(&mut client, &listener, parent_id).await;

    // A new assignment shows the same agent again, even after it finishes.
    user_mail(
        &mut client,
        (parent_id, child.id),
        MailKind::Redirect,
        "Check the archive too.",
    )
    .await;
    let (mut call, _) = next_child_request(&listener).await;
    assert!(matches!(
        ask(&mut terminal, clear).await,
        ServerResult::AgentListCleared(0)
    ));
    say(&mut call, "The archive value is 43.").await;
    let current = child_at(&mut client, child.id, AgentState::Complete).await;
    assert!(matches!(
        ask(&mut terminal, visible).await,
        ServerResult::Agents(rows) if rows == [current]
    ));
    daemon.stop().await;
}

async fn child_name(client: &mut Client, session_id: SessionId) -> String {
    let ServerResult::Session(session) = ask(client, ClientAction::GetSession { session_id }).await
    else {
        panic!("expected the child's chat");
    };
    assert!(!session.name.is_empty());
    session.name
}

async fn inbox(client: &mut Client, session_id: SessionId) -> Vec<AgentInboxItem> {
    let ServerResult::AgentInbox(items) = ask(
        client,
        ClientAction::ReadAgentInbox {
            session_id,
            after: 0,
            limit: 10,
            unread_only: false,
            newest_first: false,
            before: None,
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

pub(super) async fn child_at(
    client: &mut Client,
    child: AgentId,
    expected: AgentState,
) -> AgentRecord {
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

/// Whether the session has no live turn executing.
async fn client_idle(client: &mut Client, session_id: SessionId) -> bool {
    match ask(client, ClientAction::GetActiveRun { session_id }).await {
        ServerResult::ActiveRun(Some(run)) => {
            !matches!(run.state, RunState::Running | RunState::Waiting)
        }
        _ => true,
    }
}

pub(super) async fn active_run(client: &mut Client, session_id: SessionId) -> Run {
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

pub(super) async fn say(stream: &mut TcpStream, message: &str) {
    reply(
        stream,
        &(delta(json!({"content":message}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
}

/// The active task is a system instruction. Preserve exactly one
/// historical copy of the redirect in the mail tool result, too.
fn assert_model_redirect(mut request: Value, task: &str) {
    let messages = request["messages"].as_array_mut().unwrap();
    let system = messages
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].as_str().unwrap())
        .collect::<String>();
    assert_eq!(system.matches(task).count(), 1);
    assert!(system.contains(&format!("Delegated task (JSON string): {task:?}")));
    messages.retain(|m| m["role"] != "system");
    assert_model_mail(&request, task, AgentMailOrigin::User);
}

fn assert_model_mail(request: &Value, body: &str, origin: AgentMailOrigin) {
    let messages = request["messages"].as_array().unwrap();
    // The text indents each line of a body, so its lines are found one by one.
    let lines = body
        .lines()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let containing = messages
        .iter()
        .filter(|message| {
            message.get("content").is_some_and(|content| {
                let text = content
                    .as_str()
                    .map_or_else(|| content.to_string(), str::to_owned);
                lines.iter().all(|line| text.contains(line))
            })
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
    let (record, _) = mail_entries(content)
        .into_iter()
        .find(|(_, text)| text == body)
        .expect("the body is one of the messages");
    assert_eq!(
        record["context"]["origin"],
        serde_json::to_value(origin).unwrap()
    );
}

/// The messages of a format 3 mail node's text: each one's record, which
/// has no body, beside its body. An answer run's framing opens the mail and
/// the record of the batch is its last line.
fn mail_entries(content: &str) -> Vec<(Value, String)> {
    let (text, json) = content.rsplit_once('\n').expect("mail has a JSON record");
    let record: Value = serde_json::from_str(json).unwrap();
    assert_eq!(record["format"], 3, "{content}");
    // Each message is its numbered header, how to reply, then its body
    // indented by three spaces. An agent's body is data, wrapped in
    // `<untrusted-ID source="mail">` delimiters on lines of their own.
    let mut entries: Vec<Vec<&str>> = Vec::new();
    for line in text.lines() {
        if line.starts_with("You owe answers to:") {
            break;
        }
        if line.starts_with("<untrusted-") || line.starts_with("</untrusted-") {
            continue;
        }
        let numbered = line
            .split_once(". ")
            .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if numbered {
            entries.push(Vec::new());
        }
        if let Some(entry) = entries.last_mut() {
            entry.push(line);
        }
    }
    let bodies = entries.into_iter().map(|lines| {
        let mut body = lines[2..]
            .iter()
            .map(|line| line.strip_prefix("   ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        body.truncate(body.trim_end().len());
        body
    });
    let records = record["mail"].as_array().unwrap().clone();
    let bodies = bodies.collect::<Vec<_>>();
    assert_eq!(records.len(), bodies.len(), "{content}");
    records.into_iter().zip(bodies).collect()
}

fn assert_research_tools(request: &Value) {
    let definitions = request["tools"].as_array().unwrap();
    let names: Vec<_> = definitions
        .iter()
        .filter_map(|def| def["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"read"), "{names:?}");
    assert!(names.contains(&"agent_send"), "{names:?}");
    for name in [
        "write",
        "edit",
        "bash",
        "background_jobs",
        "git_integrate",
        "git_worktree",
    ] {
        assert!(
            !names.contains(&name),
            "research scope leaked {name}: {names:?}"
        );
    }
}

async fn ask_parent(stream: &mut TcpStream, parent: SessionId) {
    reply(
        stream,
        &silent_tool(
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
        &silent_tool(
            "answer-wait",
            "agent_wait",
            json!({
                "kind": "answer", "correlation_id": correlation,
            }),
        ),
    )
    .await;
}

pub(super) async fn wait_for_child(stream: &mut TcpStream, child: AgentId, id: &str) {
    reply(
        stream,
        &silent_tool(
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
        &silent_tool(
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
        &silent_tool("result", "agent_result", json!({"agent_id":child.id})),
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
    // The parent read the child's question and Quip's report of its
    // completion; the child read the answer.
    for (id, read) in [(parent.id, 2), (child.id, 1)] {
        let cursor = mailbox(&mut client, id).await;
        assert_eq!(
            (cursor.accepted, cursor.delivered, cursor.consumed),
            (read, read, read)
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

/// `name` was refused before it started, for `source`, which excluded
/// `capability`.
async fn assert_refused(
    client: &mut Client,
    run: RunId,
    name: &str,
    (capability, source): (&str, &str),
) {
    let tools = invocations(client, run).await;
    let tool = tools.iter().find(|tool| tool.name == name).unwrap();
    assert_eq!(tool.state, ToolState::Settled, "{tool:?}");
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error && outcome.not_started(), "{outcome:?}");
    assert_eq!(
        outcome.structured_content["permission_denied"],
        json!({"capability": capability, "source": source}),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn side_agent_hint_follows_live_defaults_and_chat_overrides_between_tool_calls() {
    use super::chat_models::{change, state};
    let fixture = Fixture::new();
    let (provider, endpoint) = listener().await;
    let store = policy_store(&fixture, endpoint);
    update_agents(&store, |agents| {
        agents.root_fan_out = std::num::NonZeroU16::new(3)
    });
    let (daemon, mut client) = start_from_settings(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    let mut global = true;
    let mut chat = state(&mut client, session.id).await;
    assert_eq!(chat.preferences.encourage_side_agents, None);
    for (step, enabled) in [true, false, true, false, false, true]
        .into_iter()
        .enumerate()
    {
        let (mut stream, _) = bounded(provider.accept()).await.unwrap();
        let raw = quip_test_support::http::receive(&mut stream).await;
        let body = raw.json();
        assert!(advertised(&body, "agent_spawn"));
        let text = body["messages"].to_string();
        assert_eq!(text.matches("[Quip current time ").count(), 1);
        assert_eq!(
            text.matches("[Quip capacity. ").count(),
            usize::from(enabled),
            "step {step}"
        );
        assert_eq!(text.contains("total incl queued=3"), enabled);
        assert!(!text.contains("more allowed"));
        assert!(!text.contains("parallel now="));
        assert!(!text.contains("favor independent work"));
        if enabled {
            assert!(text.contains("]\\n[Quip capacity. Runtime estimate only | extra agents | parallel=unknown | total incl queued=3]"));
        }
        // An unmanaged endpoint has no local memory ledger.
        assert!(!text.contains("generate in parallel") && !text.contains("take turns generating"));
        assert_eq!(
            chat.turn_preferences
                .as_ref()
                .unwrap()
                .default_encourage_side_agents,
            Some(global)
        );
        match step {
            0 | 3 => {
                global = !global;
                update_agents(&store, |agents| agents.encourage_side_agents = global);
                chat = state(&mut client, session.id).await;
            }
            1 | 2 | 4 => {
                let choice = match step {
                    1 => Some(true),
                    2 => Some(false),
                    _ => None,
                };
                chat = change(
                    &mut client,
                    &chat,
                    ChatModelChange::EncourageSideAgents(choice),
                )
                .await;
                assert_eq!(chat.preferences.encourage_side_agents, choice);
            }
            _ => {
                say(&mut stream, RESULT).await;
                break;
            }
        }
        reply(
            &mut stream,
            &tool(&format!("check-{step}"), "ls", json!({})),
        )
        .await;
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(list(&mut client, session.id).await.is_empty());
    drop(client);
    daemon.stop().await;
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
    assert_refused(&mut client, run.id, "write", ("file_write", "settings")).await;
    assert!(!fixture.cwd.join("output.txt").exists());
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
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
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
        &silent_tool(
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
        &silent_tool("stale-read", "read", json!({"path":"private.txt"})),
    )
    .await;
    let (mut call, restricted) = request(&provider).await;
    assert!(!advertised(&restricted, "read"));
    assert!(!restricted["messages"].to_string().contains(secret));
    assert_refused(&mut client, run.id, "read", ("file_read", "settings")).await;
    update_agents(&store, |agents| agents.permissions = AgentPermissions::FULL);
    reply(
        &mut call,
        &silent_tool(
            "above-child-ceiling",
            "write",
            json!({"path":"child.txt","content":"surprise"}),
        ),
    )
    .await;
    let (mut call, restored) = request(&provider).await;
    assert_research_tools(&restored);
    assert_refused(&mut client, run.id, "write", ("file_write", "workspace")).await;
    assert!(!fixture.cwd.join("child.txt").exists());
    say(&mut call, "Finished.").await;
    child_at(&mut client, child.id, AgentState::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn paused_child_keeps_answer_across_restart_and_consumes_a_replayed_command_once() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(unspaced_config(&endpoint))).await;
    let parent = fixture.session(&mut client).await;
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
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
            stop: false,
        },
    };
    control(&mut client, &pause).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    // The idle parent hears that the user paused its child.
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(
        body["messages"]
            .to_string()
            .contains("was paused by the user")
    );
    let woken = active_run(&mut client, parent.id).await;
    say(&mut call, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, woken.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start_config(Some(unspaced_config(&endpoint))).await;
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused).await,
        paused
    );
    let answer = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Send(Box::new(AgentSendArgs {
            recipient: Some(child.id),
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
    // The paused child reads the answer in a one-turn answer run and stays
    // paused.
    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::User);
    assert!(
        body["messages"]
            .to_string()
            .contains("You are paused by the user. Quip woke you for one turn")
    );
    say(&mut call, "Thanks; I will use it when I am resumed.").await;
    let cursor = timeout(Duration::from_secs(5), async {
        loop {
            let cursor = mailbox(&mut client, child.id).await;
            if cursor.consumed == 1 && client_idle(&mut client, child.id).await {
                return cursor;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the answer run ends");
    assert_eq!(
        (cursor.accepted, cursor.delivered, cursor.consumed),
        (1, 1, 1)
    );
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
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
    // The child resumes with the answer. The parent hears that the user
    // resumed it and that it completed, in one turn or in two.
    let (mut child_done, mut parent_told) = (false, false);
    while !(child_done && parent_told) {
        let (mut call, body) = request(&listener).await;
        let text = body["messages"].to_string();
        if from_child(&body) {
            assert!(!child_done, "the child must run once");
            // The answer it read while paused stays in its context once.
            assert_model_mail(&body, ANSWER, AgentMailOrigin::User);
            assert!(text.contains("The user resumed you."));
            say(&mut call, RESULT).await;
            child_done = true;
        } else {
            assert!(text.contains("The user resumed"), "{text}");
            parent_told = text.contains("completed its assignment");
            say(&mut call, "Noted.").await;
        }
    }
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, RESULT);
    // The answer, and Quip's note to the child that the user resumed it.
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!(
        (cursor.accepted, cursor.delivered, cursor.consumed),
        (2, 2, 2)
    );
    // The question, the copy of the answer the user sent as the parent,
    // then the pause, the resumption and the completion.
    let cursor = mailbox(&mut client, parent.id).await;
    assert_eq!((cursor.accepted, cursor.consumed), (5, 5));
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn cancelling_a_running_child_cancels_its_queued_descendant_before_restart() {
    cancel_running_child(false).await;
}

#[tokio::test]
async fn stopping_active_agents_cancels_descendants_without_waking_the_waiting_parent() {
    cancel_running_child(true).await;
}

async fn cancel_running_child(stop_active: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let objective = "Delegate the local fixture inspection.";
    let child = if stop_active {
        // A silent stop must also retire the parent's registered dependency.
        let run = start_turn(&mut client, &parent).await;
        let (mut call, _) = request(&listener).await;
        let spawn = json!({"objective": objective, "workspace": "research"});
        reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
        let (mut call, _) = request(&listener).await;
        let child = list(&mut client, parent.id).await.pop().unwrap();
        wait_for_child(&mut call, child.id, "wait-for-child").await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
        child
    } else {
        spawn_research_child(&mut client, parent.id, objective).await
    };
    let (mut call, _) = request(&listener).await;
    let running = child_at(&mut client, child.id, AgentState::Running).await;
    let active = active_run(&mut client, child.id).await;
    reply(
        &mut call,
        &silent_tool(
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

    if stop_active {
        // Use the assignment shown before the child started. Only direct
        // assignments count, and replaying the stop cancels nothing further.
        for expected in [1, 0] {
            let stop = ClientAction::CancelActiveAgents {
                session_id: parent.id,
                assignments: vec![(child.id, child.assignment_event)],
            };
            let ServerResult::ActiveAgentsCancelled(count) = ask(&mut client, stop).await else {
                panic!("expected the number of stopped agents");
            };
            assert_eq!(count, expected);
        }
    } else {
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
    }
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
    if stop_active {
        root_is_idle(&mut client, &listener, parent.id).await;
        assert!(inbox(&mut client, parent.id).await.is_empty());
    } else {
        // The individual cancel sends the idle parent one status update.
        let (mut call, body) = request(&listener).await;
        assert!(!from_child(&body));
        assert!(
            body["messages"]
                .to_string()
                .contains("was cancelled: requested cancellation")
        );
        let woken = active_run(&mut client, parent.id).await;
        say(&mut call, "Noted.").await;
        assert_eq!(
            finished_run(&mut client, woken.id).await.state,
            RunState::Completed
        );
    }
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
    root_is_idle(&mut client, &listener, parent.id).await;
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
    let [ContentBlock::Text { text, .. }] = &outcome.content[..] else {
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

/// The fixture's configuration without spacing between mail-started turns,
/// so a test can serve every turn that mail starts as soon as it starts.
fn unspaced_config(endpoint: &str) -> ExecutionConfig {
    let mut config = single_slot_config(endpoint);
    config.mail_limits.spacing_ms = 0;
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
    let note = |index| AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Send(Box::new(AgentSendArgs {
            recipient: Some(child.id),
            kind: MailKind::Update,
            body: format!("Context note {index}."),
            reply_to: None,
            attachments: Vec::new(),
        })),
    };
    let mut accepted = Vec::new();
    for index in 0..256 {
        let request = note(index);
        control(&mut client, &request).await;
        accepted.push(MailId(request.id.0));
    }
    // Hold on to the exact refused command. Its ID may be retried once
    // the recipient has consumed mail, even if that reply is then lost.
    let retry = note(256);
    let refused = bounded(client.request(ClientAction::AgentCommand(Box::new(retry.clone()))))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, RuntimeError::Remote(ref error) if error.message.contains("256 unread messages")),
        "{refused:?}"
    );
    reply(
        &mut call,
        &silent_tool(
            "full",
            "agent_send",
            json!({"recipient": child.id, "kind": "update", "body": "One more note."}),
        ),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    let refusal = known_refusal(&mut client, run.id).await;
    let name = child_name(&mut client, child.id).await;
    assert_eq!(
        refusal,
        format!(
            "Not sent: {name} has 256 unread messages (limit 256). They are delivered at its next turn. Send again after it reads them."
        )
    );
    assert!(body["messages"].to_string().contains(&refusal));
    assert_eq!(mailbox(&mut client, child.id).await.accepted, 256);
    say(&mut call, "The child will read its notes first.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    // The child has now staged a prefix. Check against the real mailbox
    // limit and read all pages, including the first receipt after saturation.
    let (_pending, body) = request(&listener).await;
    assert!(from_child(&body));
    assert!(mailbox(&mut client, child.id).await.consumed > 0);
    let delivered = control(&mut client, &retry).await;
    assert_eq!(control(&mut client, &retry).await, delivered);
    accepted.push(MailId(retry.id.0));
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!(cursor.accepted, 257);
    let mut after = 0;
    while after < cursor.accepted {
        let ServerResult::AgentInbox(items) = ask(
            &mut client,
            ClientAction::ReadAgentInbox {
                session_id: child.id,
                after,
                before: None,
                limit: 64,
                newest_first: false,
                unread_only: false,
            },
        )
        .await
        else {
            panic!("expected the child's inbox")
        };
        assert!(!items.is_empty());
        for item in items {
            assert_eq!(item.item.sequence, after + 1);
            assert_eq!(item.item.mail.id, accepted[after as usize]);
            assert_eq!(item.item.mail.body, format!("Context note {after}."));
            after += 1;
        }
    }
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
    reply(&mut call, &silent_tool("second", "agent_spawn", spawn)).await;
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

fn from_child(body: &Value) -> bool {
    body["messages"].as_array().unwrap().iter().any(|message| {
        message["role"] == "system"
            && message["content"]
                .to_string()
                .contains("You are delegated agent")
    })
}

/// Accept two concurrent provider requests and return them as (parent, child).
async fn parent_and_child(listener: &TcpListener) -> ((TcpStream, Value), (TcpStream, Value)) {
    let first = request(listener).await;
    let second = request(listener).await;
    match (from_child(&first.1), from_child(&second.1)) {
        (false, true) => (first, second),
        (true, false) => (second, first),
        other => panic!("expected one parent and one child request, got {other:?}"),
    }
}

/// Audit regression (agent comms): with concurrent runs allowed (the default
/// is 64), a parent that registered agent_wait(child) wakes on the child's
/// question and consumes it before the child can register agent_wait(answer).
/// The child's wait is then refused as a dependency cycle, the refusal is
/// treated as an uncertain mutating effect, and the child is paused behind an
/// unknown tool outcome that the CLI/TUI cannot reconcile.
#[tokio::test]
async fn audit_child_answer_wait_survives_a_parent_wait_on_that_child() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = 4;
    // Two provider requests are held open at once below.
    config.inference_slots = 2;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let parent = fixture.session(&mut client).await;
    ask(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&parent, 0))),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &tool(
            "spawn",
            "agent_spawn",
            json!({"objective": "Find the fixture value", "workspace": "research"}),
        ),
    )
    .await;
    let ((mut parent_call, _), (mut child_call, _)) = parent_and_child(&listener).await;
    let child = list(&mut client, parent.id).await.pop().unwrap();
    wait_for_child(&mut parent_call, child.id, "parent-waits-on-child").await;
    // Let the parent's wait commit before the child asks.
    bounded(async {
        loop {
            let ServerResult::ActiveRun(run) = ask(
                &mut client,
                ClientAction::GetActiveRun {
                    session_id: parent.id,
                },
            )
            .await
            else {
                panic!("expected active run response");
            };
            if run.is_none() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    ask_parent(&mut child_call, parent.id).await;
    // The parent wakes on the question while the child prepares its wait.
    let ((parent_call, parent_body), (mut child_call, _)) = parent_and_child(&listener).await;
    assert_model_mail(&parent_body, QUESTION, AgentMailOrigin::Agent);
    let question = inbox(&mut client, parent.id).await.pop().unwrap();
    let correlation = question.context.unwrap().correlation_id;
    wait_for_answer(&mut child_call, correlation).await;
    let record = bounded(async {
        loop {
            let ServerResult::Agent(record) =
                ask(&mut client, ClientAction::GetAgent { agent_id: child.id }).await
            else {
                panic!("expected child");
            };
            if matches!(record.state, AgentState::Waiting | AgentState::Paused) {
                break *record;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(
        (record.state, record.reason.as_deref()),
        (AgentState::Waiting, None),
        "the child's answer wait must not be refused as a cycle"
    );
    drop(parent_call);
    daemon.stop().await;
}

/// Design probe (agent comms): the same exchange under the shipped defaults
/// (64 active runs, ONE inference slot). The parent is claimed when the
/// child's question commits and stages (consumes) it before it waits for the
/// inference slot, so the child's later agent_wait(answer) still sees a
/// consumed question and is refused as a cycle.
#[tokio::test]
async fn audit_single_slot_child_answer_wait_after_parent_wait() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = 64;
    config.inference_slots = 1;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let parent = fixture.session(&mut client).await;
    ask(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&parent, 0))),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &tool(
            "spawn",
            "agent_spawn",
            json!({"objective": "Find the fixture value", "workspace": "research"}),
        ),
    )
    .await;
    let mut order = Vec::new();
    let mut child = None;
    let mut parent_waited = false;
    let mut child_asked = false;
    loop {
        let (mut stream, body) = request(&listener).await;
        let child_id = match child {
            Some(id) => id,
            None => {
                let id = list(&mut client, parent.id).await.pop().unwrap().id;
                child = Some(id);
                id
            }
        };
        if from_child(&body) {
            if !child_asked {
                order.push("child:ask");
                child_asked = true;
                ask_parent(&mut stream, parent.id).await;
            } else {
                order.push("child:wait-answer");
                let question = inbox(&mut client, parent.id).await.pop().unwrap();
                let correlation = question.context.unwrap().correlation_id;
                wait_for_answer(&mut stream, correlation).await;
                break;
            }
        } else if !parent_waited {
            order.push("parent:wait-child");
            parent_waited = true;
            wait_for_child(&mut stream, child_id, "parent-waits-on-child").await;
        } else {
            order.push("parent:woken");
            // Hold the parent's woken request open so it cannot answer yet;
            // with one slot the child cannot run until we release it.
            say(&mut stream, "I will answer shortly.").await;
        }
    }
    let child_id = child.unwrap();
    let record = bounded(async {
        loop {
            let ServerResult::Agent(record) =
                ask(&mut client, ClientAction::GetAgent { agent_id: child_id }).await
            else {
                panic!("expected child");
            };
            if matches!(record.state, AgentState::Waiting | AgentState::Paused) {
                break *record;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    eprintln!(
        "order={order:?} state={:?} reason={:?}",
        record.state, record.reason
    );
    assert_eq!(
        (record.state, record.reason.as_deref()),
        (AgentState::Waiting, None),
        "order {order:?}: the child's answer wait must not be refused as a cycle"
    );
    daemon.stop().await;
}

async fn spawn_research_child(
    client: &mut Client,
    parent: SessionId,
    objective: &str,
) -> AgentRecord {
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            name: None,
            objective: objective.into(),
            model: None,
            workspace: Some(AgentWorkspaceChoice::Research),
            permissions: None,
        })),
    };
    let AgentCommandResult::Agent(child) = control(client, &spawn).await.result else {
        panic!("expected a child receipt");
    };
    *child
}

async fn answer_child(stream: &mut TcpStream, child: AgentId, question: MailId) {
    reply(
        stream,
        &silent_tool(
            "answer",
            "agent_send",
            json!({
                "recipient": child, "kind": "answer", "body": ANSWER, "reply_to": question,
            }),
        ),
    )
    .await;
}

/// An answer that names only the question it replies to reaches the
/// question's sender. A send that names neither is refused with text.
#[tokio::test]
async fn an_answer_without_a_recipient_goes_to_its_question() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Ask for the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    ask_parent(&mut call, parent.id).await;
    let (mut call, _) = request(&listener).await;
    let question = inbox(&mut client, parent.id).await.pop().unwrap();
    let question = question.item.mail.id;
    wait_for_answer(&mut call, question).await;

    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let run = active_run(&mut client, parent.id).await;
    let unaddressed = json!({"kind": "update", "body": "Working on it."});
    reply(
        &mut call,
        &silent_tool("unaddressed", "agent_send", unaddressed),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    assert_eq!(
        known_refusal(&mut client, run.id).await,
        "Not sent: set recipient, or set reply_to to the message you are replying to."
    );
    // An answer that names neither answers the only open question.
    let answer = json!({"kind": "answer", "body": ANSWER});
    reply(&mut call, &silent_tool("answer", "agent_send", answer)).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Answered the child.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    let answer = inbox(&mut client, child.id).await.pop().unwrap();
    assert_eq!(
        (answer.item.mail.from, answer.item.mail.reply_to),
        (parent.id, Some(question))
    );
    say(&mut call, RESULT).await;
    child_at(&mut client, child.id, AgentState::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn ask_and_wait_with_one_active_run() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Check the fixture value.").await;
    let (mut call, body) = request(&listener).await;
    assert_research_tools(&body);
    assert!(advertised(&body, "agent_spawn"));
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("read, grep, find or ls when offered"));
    assert!(
        system.contains("ask your parent for the missing evidence with agent_send kind=question")
    );
    assert!(system.contains("return partial findings"));

    // Asking for a shell in another workspace cannot widen this assignment.
    // The child can still ask its parent for the missing evidence.
    let run = active_run(&mut client, child.id).await;
    let spawn = json!({
        "objective": "Run the fixture check.",
        "workspace": "shared",
        "permissions": {"shell": true}
    });
    reply(&mut call, &silent_tool("check", "agent_spawn", spawn)).await;
    let (mut call, body) = request(&listener).await;
    assert_research_tools(&body);
    assert_refused(&mut client, run.id, "agent_spawn", ("shell", "assignment")).await;
    assert!(list(&mut client, child.id).await.is_empty());
    ask_parent(&mut call, parent.id).await;
    let (mut call, _) = request(&listener).await;
    let question = inbox(&mut client, parent.id).await.pop().unwrap();
    let correlation = question.context.unwrap().correlation_id;
    wait_for_answer(&mut call, correlation).await;

    // The single run slot passes to the idle parent, woken by the question.
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    assert!(
        body["tools"]
            .to_string()
            .contains("kind=answer with reply_to")
    );
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Waiting)
            .await
            .reason,
        None
    );
    answer_child(&mut call, child.id, correlation).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Answered the child.").await;

    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_research_tools(&body);
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    say(&mut call, RESULT).await;
    let done = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, RESULT);
    daemon.stop().await;
}

/// A child that asks and promises to wait instead of calling agent_wait
/// waits for the answer instead of completing with its promise, and reports
/// once the answer arrives. Under concurrent runs the answer can also reach
/// the child before its turn ends, which is equally correct.
#[tokio::test]
async fn child_that_asks_without_waiting_waits_for_the_answer() {
    for configuration in S6_CONFIGS {
        child_asks_without_waiting(configuration).await;
    }
}

async fn child_asks_without_waiting(configuration: (usize, usize)) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(s6_config(&endpoint, configuration)))
        .await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(
        &mut client,
        parent.id,
        "Ask the parent for the fixture value, then report it.",
    )
    .await;
    let mut child_turns = Vec::new();
    let (mut answered, mut parent_done, mut saw_waiting) = (false, false, false);
    while !(parent_done && child_turns.last() == Some(&"report")) {
        let (mut stream, body) = request(&listener).await;
        let text = body["messages"].to_string();
        if from_child(&body) {
            if child_turns.is_empty() {
                assert!(text.contains("you do not need agent_wait"));
                child_turns.push("ask");
                ask_parent(&mut stream, parent.id).await;
            } else if text.contains(ANSWER) {
                assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
                child_turns.push("report");
                say(&mut stream, RESULT).await;
            } else {
                // A common habit: promise to wait instead of calling agent_wait.
                child_turns.push("promise");
                say(&mut stream, "I will wait for the parent's answer.").await;
            }
        } else if !answered {
            assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
            if child_turns.last() == Some(&"promise") {
                // The promise ended the child's turn without the answer.
                let waiting = child_at(&mut client, child.id, AgentState::Waiting).await;
                assert_eq!(waiting.reason.as_deref(), Some("awaiting answer"));
                assert_eq!(waiting.result, None);
                saw_waiting = true;
            }
            let question = inbox(&mut client, parent.id).await.pop().unwrap();
            answer_child(&mut stream, child.id, question.context.unwrap().id).await;
            answered = true;
        } else {
            say(&mut stream, "Answered the child.").await;
            parent_done = true;
        }
    }
    // One active run orders the exchange: the child promises and waits first.
    if configuration.0 == 1 {
        assert!(saw_waiting, "{configuration:?}");
        assert_eq!(child_turns, ["ask", "promise", "report"]);
    }
    let done = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, RESULT, "{configuration:?}");
    assert_no_unknown_effects(&mut client, &[parent.id, child.id]).await;
    daemon.stop().await;
}

/// A parent that has read a child's question and then waits on that child
/// while the child waits for the answer is refused with the call that answers.
/// Under concurrent runs the parent can register its wait before the child
/// settles; it is then woken once to answer instead. Both end with the child's
/// report.
#[tokio::test]
async fn parent_wait_on_a_child_awaiting_its_read_question_is_refused_with_text() {
    for configuration in S6_CONFIGS {
        parent_wait_after_reading(configuration).await;
    }
}

async fn parent_wait_after_reading(configuration: (usize, usize)) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(s6_config(&endpoint, configuration)))
        .await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Ask for the fixture value.").await;
    let mut child_turns = Vec::new();
    let mut parent_turns = Vec::new();
    let mut waiting_run = None;
    let mut refusal = None;
    let mut parent_done = false;
    // The child's question, kept by its ID: once the child completes, its
    // status mail follows the question in the parent's inbox.
    let mut question = None;
    while !(parent_done && child_turns.last() == Some(&"report")) {
        let (mut stream, body) = request(&listener).await;
        let text = body["messages"].to_string();
        if from_child(&body) {
            if child_turns.is_empty() {
                child_turns.push("ask");
                ask_parent(&mut stream, parent.id).await;
            } else if text.contains(ANSWER) {
                child_turns.push("report");
                say(&mut stream, RESULT).await;
            } else {
                child_turns.push("promise");
                say(&mut stream, "I will wait for the parent's answer.").await;
            }
            continue;
        }
        if parent_turns.is_empty() {
            // The parent reads the question, then tries to wait on the child.
            assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
            let [asked] = <[_; 1]>::try_from(inbox(&mut client, parent.id).await)
                .unwrap_or_else(|mail| panic!("expected only the question: {mail:?}"));
            assert_eq!(
                (asked.item.mail.kind, asked.item.mail.from),
                (MailKind::Question, child.id)
            );
            question = Some(asked.item.mail.id);
            parent_turns.push("wait");
            waiting_run = Some(active_run(&mut client, parent.id).await.id);
            wait_for_child(&mut stream, child.id, "deadlocked-wait").await;
        } else if parent_turns.contains(&"refused") || parent_turns.contains(&"woken") {
            // After answering; a registered wait wakes the parent once more
            // when the child completes.
            parent_done = parent_turns.contains(&"refused") || text.contains("The awaited child");
            parent_turns.push("close");
            say(&mut stream, "Answered the child.").await;
        } else if text.contains("Not waiting: answer question") {
            parent_turns.push("refused");
            refusal = Some(known_refusal(&mut client, waiting_run.unwrap()).await);
            answer_child(&mut stream, child.id, question.unwrap()).await;
        } else {
            assert!(text.contains("is still unanswered"), "{configuration:?}");
            parent_turns.push("woken");
            answer_child(&mut stream, child.id, question.unwrap()).await;
        }
    }
    let question = question.unwrap();
    let short = &question.to_string()[28..];
    match parent_turns.as_slice() {
        ["wait", "refused", "close"] => {
            let name = child_name(&mut client, child.id).await;
            assert_eq!(
                refusal.unwrap(),
                format!(
                    "Not waiting: answer question {short} from {name} first. {name} is waiting for your answer, so waiting for it to finish would never end. Reply with agent_send {{\"recipient\": \"{}\", \"kind\": \"answer\", \"reply_to\": \"{question}\", \"body\": \"...\"}}.",
                    child.id
                )
            );
            assert_eq!(
                finished_run(&mut client, waiting_run.unwrap()).await.state,
                RunState::Completed
            );
        }
        ["wait", "woken", "close", "close"] => assert_ne!(configuration.0, 1),
        other => panic!("{configuration:?}: unexpected parent turns {other:?}"),
    }
    assert_eq!(
        child_turns,
        ["ask", "promise", "report"],
        "{configuration:?}"
    );
    let done = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, RESULT, "{configuration:?}");
    assert_no_unknown_effects(&mut client, &[parent.id, child.id]).await;
    daemon.stop().await;
}

const GUIDANCE: &str = "Drop the old API and carry on.";

/// A child that asked is answered informally: by guidance the user types into
/// the child chat (sent from the parent's side as a redirect, as the TUI does),
/// or by the parent model's update naming the question. Once the child has read
/// the reply its wait ends, and it completes with its report.
#[tokio::test]
async fn child_completes_after_reading_an_informal_reply() {
    for typed in [true, false] {
        informal_reply(typed).await;
    }
}

async fn informal_reply(typed: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(
        &mut client,
        parent.id,
        "Ask whether to keep the old API, then report.",
    )
    .await;
    let (mut call, _) = request(&listener).await;
    ask_parent(&mut call, parent.id).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "I will wait for the parent's answer.").await;

    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let waiting = child_at(&mut client, child.id, AgentState::Waiting).await;
    assert_eq!(waiting.reason.as_deref(), Some("awaiting answer"));
    let question = inbox(&mut client, parent.id).await.pop().unwrap();
    let question = question.context.unwrap().id;
    if typed {
        let run = active_run(&mut client, parent.id).await;
        say(&mut call, "Let me check with the user.").await;
        finished_run(&mut client, run.id).await;
        control(
            &mut client,
            &AgentControlRequest {
                id: CommandId::new(),
                session_id: parent.id,
                command: AgentUserCommand::Send(Box::new(AgentSendArgs {
                    recipient: Some(child.id),
                    kind: MailKind::Redirect,
                    body: GUIDANCE.into(),
                    reply_to: None,
                    attachments: Vec::new(),
                })),
            },
        )
        .await;
    } else {
        reply(
            &mut call,
            &silent_tool(
                "informal",
                "agent_send",
                json!({
                    "recipient": child.id, "kind": "update", "reply_to": question, "body": GUIDANCE,
                }),
            ),
        )
        .await;
        let (mut call, _) = request(&listener).await;
        say(&mut call, "Told the child.").await;
    }

    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body), "typed {typed}");
    if typed {
        assert_model_redirect(body, GUIDANCE);
    } else {
        assert_model_mail(&body, GUIDANCE, AgentMailOrigin::Agent);
    }
    say(&mut call, RESULT).await;
    let done = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, RESULT, "typed {typed}");
    daemon.stop().await;
}

/// The S6 configurations: the shipped defaults (64 active runs, one inference
/// slot), one active run, and two slots that hold requests open together.
const S6_CONFIGS: [(usize, usize); 3] = [(64, 1), (1, 1), (4, 2)];

fn s6_config(endpoint: &str, (runs, slots): (usize, usize)) -> ExecutionConfig {
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.max_active_runs = runs;
    config.inference_slots = slots;
    config
}

/// No coordination call in these sessions may leave an unknown outcome.
async fn assert_no_unknown_effects(client: &mut Client, sessions: &[SessionId]) {
    for &session in sessions {
        let ServerResult::Runs(runs) = ask(
            client,
            ClientAction::ListRuns {
                session_id: Some(session),
                after: None,
                limit: 100,
            },
        )
        .await
        else {
            panic!("expected runs");
        };
        for run in runs {
            for tool in invocations(client, run.id).await {
                assert_ne!(tool.state, ToolState::OutcomeUnknown, "{tool:?}");
            }
        }
    }
}

/// A parent that waits on its child before the child asks, then reads the
/// question without answering, would wait forever with the child waiting for
/// the answer. A cycle notice wakes it with the exact call that answers, and
/// both sides then finish.
#[tokio::test]
async fn parent_waiting_on_a_child_is_notified_to_answer_its_question() {
    for configuration in S6_CONFIGS {
        parent_woken_to_answer(configuration).await;
    }
}

async fn parent_woken_to_answer(configuration: (usize, usize)) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(s6_config(&endpoint, configuration)))
        .await;
    let parent = fixture.session(&mut client).await;
    ask(
        &mut client,
        ClientAction::StartTurn(Box::new(prompt(&parent, 0))),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &tool(
            "spawn",
            "agent_spawn",
            json!({"objective": "Ask whether to keep the old API, then report.", "workspace": "research"}),
        ),
    )
    .await;
    let mut child = None;
    let (mut parent_turns, mut child_turns) = (Vec::new(), Vec::new());
    let mut notice = None;
    let mut answered = false;
    let mut parent_done = false;
    while !(parent_done && child_turns.last() == Some(&"report")) {
        let (mut stream, body) = request(&listener).await;
        let child_id = match child {
            Some(id) => id,
            None => *child.insert(list(&mut client, parent.id).await.pop().unwrap().id),
        };
        let text = body["messages"].to_string();
        if from_child(&body) {
            if child_turns.is_empty() {
                child_turns.push("ask");
                ask_parent(&mut stream, parent.id).await;
            } else if text.contains(ANSWER) {
                child_turns.push("report");
                say(&mut stream, RESULT).await;
            } else {
                child_turns.push("promise");
                say(&mut stream, "I will wait for the parent's answer.").await;
            }
        } else if parent_turns.is_empty() {
            parent_turns.push("wait");
            wait_for_child(&mut stream, child_id, "wait-before-question").await;
        } else if answered {
            parent_turns.push("close");
            parent_done = text.contains("completed its assignment");
            say(&mut stream, "Answered the child.").await;
        } else if text.contains("is still unanswered") {
            parent_turns.push("answer");
            answered = true;
            let question = inbox(&mut client, parent.id)
                .await
                .into_iter()
                .find(|item| item.item.mail.kind == MailKind::Question)
                .unwrap();
            let question = question.context.unwrap().id;
            notice = Some((question, body.clone()));
            answer_child(&mut stream, child_id, question).await;
        } else {
            // Woken by the question: read it, but do not answer yet.
            assert!(text.contains(QUESTION), "{configuration:?}");
            parent_turns.push("read");
            say(&mut stream, "I will answer shortly.").await;
        }
    }
    let child_id = child.unwrap();
    let name = child_name(&mut client, child_id).await;
    let (question, body) = notice.expect("the parent is woken to answer");
    let short = &question.to_string()[28..];
    assert!(
        body["messages"].to_string().contains(&format!(
            "Question {short} from {name} is still unanswered. {name} is waiting for your answer, and you are waiting for {name}, so neither of you would run again. Reply with agent_send {{\\\"recipient\\\": \\\"{child_id}\\\", \\\"kind\\\": \\\"answer\\\", \\\"reply_to\\\": \\\"{question}\\\", \\\"body\\\": \\\"...\\\"}}."
        )),
        "{configuration:?}: {body}"
    );
    assert_eq!(
        parent_turns,
        ["wait", "read", "answer", "close", "close"],
        "{configuration:?}"
    );
    assert_eq!(
        child_turns,
        ["ask", "promise", "report"],
        "{configuration:?}"
    );
    let done = child_at(&mut client, child_id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, RESULT, "{configuration:?}");
    assert_no_unknown_effects(&mut client, &[parent.id, child_id]).await;
    daemon.stop().await;
}

/// Send `body` as the user acting as `from`.
async fn user_mail(
    client: &mut Client,
    (from, to): (SessionId, SessionId),
    kind: MailKind,
    body: &str,
) -> AgentMailEnvelope {
    user_reply(client, (from, to), (kind, None), body).await
}

/// Send `body` as the user acting as `from`, replying to `reply_to`.
async fn user_reply(
    client: &mut Client,
    (from, to): (SessionId, SessionId),
    (kind, reply_to): (MailKind, Option<MailId>),
    body: &str,
) -> AgentMailEnvelope {
    let outcome = control(
        client,
        &AgentControlRequest {
            id: CommandId::new(),
            session_id: from,
            command: AgentUserCommand::Send(Box::new(AgentSendArgs {
                recipient: Some(to),
                kind,
                body: body.into(),
                reply_to,
                attachments: Vec::new(),
            })),
        },
    )
    .await;
    let AgentCommandResult::Mail(envelope) = outcome.result else {
        panic!("expected a mail receipt");
    };
    *envelope
}

#[tokio::test]
async fn agent_list_shows_the_selected_model_and_effort_for_a_completed_child() {
    use super::chat_models::{change, state};
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint,
            model: "primary".into(),
            additional_models: vec!["alternate".into()],
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    };
    let config = settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap();
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Check the fixture.").await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, RESULT).await;
    let (mut call, _) = request(&listener).await;
    let run = active_run(&mut client, parent.id).await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    let before = state(&mut client, child.id).await;
    let selected = change(
        &mut client,
        &before,
        ChatModelChange::Model("alternate".into()),
    )
    .await;
    change(
        &mut client,
        &selected,
        ChatModelChange::Thinking(ReasoningLevel::Low),
    )
    .await;

    reply(&mut call, &silent_tool("list", "agent_list", json!({}))).await;
    let (call, body) = request(&listener).await;
    let results = super::child_permissions::call_results(&body);
    let entries: Vec<Value> = serde_json::from_str(results.last().unwrap()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], json!(child.id));
    assert_eq!(entries[0]["model"], "alternate");
    assert_eq!(entries[0]["effort"], "low");
    assert_eq!(entries[0]["state"], "complete");
    assert_eq!(entries[0]["permissions"], json!(AgentPermissions::RESEARCH));
    assert_eq!(completed.model, "primary");
    assert_eq!(list(&mut client, parent.id).await, [completed]);
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, parent.id).await;
    daemon.stop().await;
}

/// A running child takes its newest assignment at the next request,
/// even if a previous task is already in the journal's system text.
#[tokio::test]
async fn a_live_redirect_replaces_the_delegated_task_before_the_next_request() {
    let fixture = Fixture::new();
    let override_text = "Use the global system instructions.";
    fs::write(fixture.paths.config.join("SYSTEM.md"), override_text).unwrap();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(unspaced_config(&endpoint))).await;
    let parent = fixture.session(&mut client).await;
    let original = "Inspect the first fixture.";
    let current = "Review the replacement fixture.";
    let child = spawn_research_child(&mut client, parent.id, original).await;
    let (mut call, first) = request(&listener).await;
    let system = |body: &Value| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "system")
            .map(|message| message["content"].to_string())
            .collect::<String>()
    };
    assert_eq!(system(&first).matches(original).count(), 1);
    for task in ["Inspect the second fixture.", current] {
        user_mail(&mut client, (parent.id, child.id), MailKind::Redirect, task).await;
    }
    reply(&mut call, &silent_tool("list", "agent_list", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    let updated = system(&second);
    assert_eq!(updated.matches(override_text).count(), 1);
    assert!(!updated.contains(original));
    assert!(!updated.contains("Inspect the second fixture."));
    assert_eq!(updated.matches(current).count(), 1);
    // The current task also appears once in the delivered mail, with
    // the other redirect and its original provenance.
    let mut history = second;
    history["messages"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["role"] != "system");
    assert_model_mail(&history, current, AgentMailOrigin::User);
    assert_model_mail(
        &history,
        "Inspect the second fixture.",
        AgentMailOrigin::User,
    );
    say(&mut call, RESULT).await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.objective, current);
    daemon.stop().await;
}

/// Mail is staged after the session acquires its inference slot, so mail
/// accepted while its request waits behind another session is in that request.
#[tokio::test]
async fn mail_accepted_while_queued_for_the_permit_is_in_that_request() {
    waiting_parent(false).await;
}

#[tokio::test]
async fn steering_accepted_while_waiting_for_the_model_precedes_mail_in_that_request() {
    waiting_parent(true).await;
}

async fn waiting_parent(steer: bool) {
    const NOW: &str = "Which fixture is the child reading?";
    const LATER: &str = "Afterward, check the other fixture.";
    const NOTE: &str = "Use the fixture value from the second file.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    // The shipped limits: many active runs share one inference slot.
    let (daemon, mut client) = fixture
        .start_config(Some(s6_config(&endpoint, (64, 1))))
        .await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    // The child's request holds the only slot until the test replies.
    let (mut child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    let started = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&parent, 0))),
        )
        .await,
    );
    let run = receipt_run(&started);
    bounded(async {
        loop {
            let ServerResult::TurnPreview(preview) = ask(
                &mut client,
                ClientAction::GetTurnPreview {
                    run_id: run.id,
                    after: None,
                },
            )
            .await
            else {
                panic!("expected a preview");
            };
            if preview.is_some_and(|preview| preview.phase == TurnPhase::WaitingForModel) {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    if steer {
        for (kind, text) in [
            (QueuedInputKind::FollowUp, LATER),
            (QueuedInputKind::Steering, NOW),
        ] {
            queue_modes::queue(&mut client, &parent, &run, kind, text).await;
        }
    }
    user_mail(&mut client, (child.id, parent.id), MailKind::Update, NOTE).await;
    say(&mut child_call, RESULT).await;
    let (mut call, mut body) = memory::wire(&listener).await;
    assert!(!from_child(&body));
    assert!(body["messages"].to_string().contains("Write output.txt"));
    if steer {
        let wire = body["messages"].to_string();
        assert_eq!(wire.matches(NOW).count(), 1);
        assert_eq!(
            wire.matches("The user spoke while you were working")
                .count(),
            1
        );
        assert!(!wire.contains(LATER));
        assert!(wire.find(NOW).unwrap() < wire.find(NOTE).unwrap());
    }
    quip_test_support::http::check_request_clock(&mut body);
    assert_model_mail(&body, NOTE, AgentMailOrigin::User);
    // The child's completion reaches the parent as status mail, in this
    // request or in the next.
    let mut followed_up = !steer;
    loop {
        if body["messages"].to_string().contains(LATER) {
            followed_up = true;
        }
        let reported = body["messages"]
            .to_string()
            .contains("completed its assignment");
        say(&mut call, "Noted the child's update.").await;
        if reported && followed_up {
            break;
        }
        (call, body) = request(&listener).await;
        assert!(!from_child(&body));
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let cursor = mailbox(&mut client, parent.id).await;
    assert_eq!((cursor.accepted, cursor.consumed), (2, 2));
    child_at(&mut client, child.id, AgentState::Complete).await;
    daemon.stop().await;
}

/// Serve the parent's requests with an acknowledgement until the child sends one.
async fn next_child_request(listener: &TcpListener) -> (TcpStream, Value) {
    loop {
        let (mut call, body) = request(listener).await;
        if from_child(&body) {
            return (call, body);
        }
        say(&mut call, "Noted.").await;
    }
}

/// The parent writes to its child while the child's final report streams, and
/// the child answers in the same run, after an `ls` call when `look` is set.
/// Returns the recorded result.
async fn mail_after_the_report(
    kind: MailKind,
    body: &str,
    (look, answer): (bool, &str),
) -> AgentRecord {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    let (mut call, _) = next_child_request(&listener).await;
    user_mail(&mut client, (parent.id, child.id), kind, body).await;
    say(&mut call, RESULT).await;
    let (mut call, request) = next_child_request(&listener).await;
    if kind == MailKind::Redirect {
        assert_model_redirect(request, body);
    } else {
        assert_model_mail(&request, body, AgentMailOrigin::User);
    }
    if look {
        reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
        call = next_child_request(&listener).await.0;
    }
    say(&mut call, answer).await;
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!((cursor.accepted, cursor.consumed), (1, 1));
    daemon.stop().await;
    record
}

#[tokio::test]
async fn report_survives_a_reply_to_mail_after_it() {
    // A reply may look around with read-only tools first.
    for look in [false, true] {
        let record = mail_after_the_report(
            MailKind::Question,
            "Did you check both files?",
            (look, "Yes, both files."),
        )
        .await;
        assert_eq!(record.result.unwrap().summary, RESULT, "look: {look}");
    }
}

#[tokio::test]
async fn redirect_after_the_report_replaces_it() {
    const REPORT: &str = "The archive value is 43.";
    let record = mail_after_the_report(
        MailKind::Redirect,
        "Report the archive value instead.",
        (false, REPORT),
    )
    .await;
    assert_eq!(record.result.unwrap().summary, REPORT);
}

#[tokio::test]
async fn result_mail_is_the_recorded_result() {
    const REPORT: &str = "Fixture value: 42, confirmed in both files.";
    const REOPENED: &str = "The archive value is 43.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    let (mut call, _) = next_child_request(&listener).await;
    reply(
        &mut call,
        &silent_tool(
            "result",
            "agent_send",
            json!({"recipient": parent.id, "kind": "result", "body": REPORT}),
        ),
    )
    .await;
    // The standalone result ends the turn. Don't serve a second child
    // request for an acknowledgement before checking completion.
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(record.result.unwrap().summary, REPORT);
    let mail = inbox(&mut client, parent.id).await;
    let [report, completion] = mail.as_slice() else {
        panic!("expected one result and one completion, got {mail:?}");
    };
    assert_eq!(report.item.mail.kind, MailKind::Result);
    assert_eq!(report.item.mail.body, REPORT);
    assert_eq!(
        completion.context.as_ref().unwrap().event,
        Some(MailEvent::Completed {
            summary: String::new(),
            result_mail: Some(report.item.mail.id),
        })
    );
    // A redirect reopens the child for a new assignment. Its earlier result
    // mail does not report on that one.
    user_mail(
        &mut client,
        (parent.id, child.id),
        MailKind::Redirect,
        "Report the archive value too.",
    )
    .await;
    let (mut call, _) = next_child_request(&listener).await;
    say(&mut call, REOPENED).await;
    let record = bounded(async {
        loop {
            let record = child_at(&mut client, child.id, AgentState::Complete).await;
            if record.result.as_ref().unwrap().summary != REPORT {
                break record;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(record.result.unwrap().summary, REOPENED);
    daemon.stop().await;
}

#[tokio::test]
async fn a_reported_child_answers_once_then_waits_for_its_grandchild() {
    const CHECK_IN: &str = "Is the fixture report ready?";
    const CONFIRMED: &str = "Yes. The extra check is still running.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    // Keep the grandchild's request open while the parent and child converse.
    let mut config = concurrent_config(&endpoint);
    config.inference_slots = 3;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut report_call, child_request) = request(&listener).await;
    assert!(
        !child_request["messages"]
            .to_string()
            .contains("[Quip capacity.")
    );
    assert!(
        child_request["tools"]
            .to_string()
            .contains("Rarely delegate")
    );
    assert!(
        !child_request["tools"]
            .to_string()
            .contains("to save context")
    );
    let grandchild = spawn_research_child(&mut client, child.id, "Check the archive.").await;
    let (mut extra_call, _) = request(&listener).await;
    let edge = (root.id, child.id);
    let report = json!({"recipient": root.id, "kind": "result", "body": RESULT});
    reply(&mut report_call, &send_call("report", report)).await;
    let waiting = child_at(&mut client, child.id, AgentState::Waiting).await;
    assert_eq!(waiting.reason.as_deref(), Some("awaiting delegated work"));

    let (mut root_call, body) = request(&listener).await;
    assert!(
        body["tools"]
            .to_string()
            .contains("If Quip shows parallel now > 0")
    );
    let root_run = assert_woken_by(
        &mut client,
        edge,
        &body,
        (MailKind::Result, AgentMailOrigin::Agent),
    )
    .await;
    let ask = json!({"recipient": child.id, "kind": "question", "body": CHECK_IN});
    reply(&mut root_call, &send_call("ask", ask)).await;
    let ((mut root_call, _), (mut child_call, body)) = parent_and_child(&listener).await;
    assert_model_mail(&body, CHECK_IN, AgentMailOrigin::Agent);
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    let child_run = active_run(&mut client, child.id).await;
    let origin = run_origin(&mut client, child_run.id).await.unwrap();
    assert!(
        matches!(origin.trigger, AgentTurnTrigger::Mailbox { mail: Some(id), .. } if id == question)
    );
    wait_for_answer(&mut root_call, question).await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );

    let answer = json!({"kind": "answer", "reply_to": question, "body": CONFIRMED});
    reply(&mut child_call, &send_call("reply", answer)).await;
    let waiting = child_at(&mut client, child.id, AgentState::Waiting).await;
    assert_eq!(waiting.reason.as_deref(), Some("awaiting delegated work"));
    let ended = finished_run(&mut client, child_run.id).await;
    assert_eq!(ended.state, RunState::Completed);
    assert_eq!(ended.final_response, None);
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, CONFIRMED, AgentMailOrigin::Agent);
    let resumed = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &resumed).await;
    root_is_idle(&mut client, &listener, root.id).await;

    // Only the grandchild finishing should give the child another request.
    say(&mut extra_call, "Archive checked.").await;
    child_at(&mut client, grandchild.id, AgentState::Complete).await;
    let (mut call, body) = request(&listener).await;
    let status = newest_mail(&mut client, child.id).await;
    assert_eq!(status.item.mail.from, grandchild.id);
    assert_model_mail(&body, &status.item.mail.body, AgentMailOrigin::System);
    say(&mut call, "Extra check complete.").await;
    let done = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, RESULT);
    let (call, body) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        edge,
        &body,
        (MailKind::Status, AgentMailOrigin::System),
    )
    .await;
    acknowledge(&mut client, call, &run).await;
    let mail = inbox(&mut client, root.id).await;
    let replies = mail
        .iter()
        .filter(|item| item.item.mail.reply_to == Some(question))
        .count();
    assert_eq!(replies, 1);
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

#[tokio::test]
async fn refused_result_mail_keeps_the_child_running_for_a_correction() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    let (mut call, _) = next_child_request(&listener).await;
    let run = active_run(&mut client, child.id).await;
    let missing_recipient = json!({"kind": "result", "body": RESULT});
    reply(&mut call, &send_call("unsent", missing_recipient)).await;
    let (mut call, request) = next_child_request(&listener).await;
    let refusal = known_refusal(&mut client, run.id).await;
    assert!(refusal.contains("set recipient"), "{refusal}");
    assert!(request["messages"].to_string().contains(&refusal));
    assert!(inbox(&mut client, parent.id).await.is_empty());
    assert_eq!(active_run(&mut client, child.id).await.id, run.id);
    let corrected = json!({"recipient": parent.id, "kind": "result", "body": RESULT});
    reply(&mut call, &send_call("corrected", corrected)).await;
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(record.result.unwrap().summary, RESULT);
    daemon.stop().await;
}

/// Mail can continue a run at the first wait. The second must leave
/// the parent idle until the child reports.
#[tokio::test]
async fn repeating_a_child_wait_after_an_update_yields_without_another_model_request() {
    const UPDATE: &str = "Checking the second fixture file.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Read both files.").await;
    let (mut child_call, _) = request(&listener).await;
    let run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let ServerResult::MailboxSummary(summary) = ask(
        &mut client,
        ClientAction::GetMailboxSummary {
            gent_secrets: false,
            session_id: root.id,
        },
    )
    .await
    else {
        panic!("expected the parent's activity summary");
    };
    assert_eq!(summary.active_agents[0].agent_id, child.id);
    assert_eq!(summary.active_agents[0].context_tokens, Some(65_536));
    user_mail(&mut client, (child.id, root.id), MailKind::Update, UPDATE).await;
    let wait = json!({"kind":"child", "agent_id":child.id});
    reply(&mut call, &tool("first", "agent_wait", wait)).await;
    let (mut call, body) = request(&listener).await;
    assert_model_mail(&body, UPDATE, AgentMailOrigin::User);
    assert_eq!(active_run(&mut client, root.id).await.id, run.id);
    wait_for_child(&mut call, child.id, "second").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    root_is_idle(&mut client, &listener, root.id).await;
    say(&mut child_call, RESULT).await;
    let (call, body) = request(&listener).await;
    assert!(body["messages"].to_string().contains(RESULT));
    let woken = active_run(&mut client, root.id).await;
    assert_eq!(
        run_origin(&mut client, woken.id).await.unwrap().trigger,
        AgentTurnTrigger::WaitResolved {
            wait: AgentWait::Child {
                agent_id: child.id,
                timeout_seconds: None
            },
        }
    );
    acknowledge(&mut client, call, &woken).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// The answer to a registered answer wait can reach the run that registered
/// it: the wait boundary continues the run for other mail, and the answer
/// arrives during that continuation. The run reads it and reports, and the
/// finished child is not woken again with nothing new, which would have it
/// answer its own report and record that as its result.
#[tokio::test]
async fn answer_read_during_a_continuation_starts_no_second_turn() {
    const UPDATE: &str = "The fixture files moved to fixtures/.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    let (mut call, _) = next_child_request(&listener).await;
    ask_parent(&mut call, parent.id).await;
    let (mut call, _) = next_child_request(&listener).await;
    let question = inbox(&mut client, parent.id).await.pop().unwrap();
    let question = question.context.unwrap().id;
    // An update arrives as the child registers its answer wait, so the wait
    // boundary continues the run.
    user_mail(&mut client, (parent.id, child.id), MailKind::Update, UPDATE).await;
    wait_for_answer(&mut call, question).await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, UPDATE, AgentMailOrigin::User);
    // The answer arrives while the child responds to the update.
    let answer = (MailKind::Answer, Some(question));
    user_reply(&mut client, (parent.id, child.id), answer, ANSWER).await;
    say(&mut call, "Noted the move.").await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, ANSWER, AgentMailOrigin::User);
    say(&mut call, RESULT).await;
    // The parent then reads the question. The child does not run again.
    let mut again = Vec::new();
    while let Some((mut call, body)) = request_within(&listener, Duration::from_millis(500)).await {
        if from_child(&body) {
            again.push(body["messages"].as_array().unwrap().last().cloned());
            say(&mut call, "Answered myself again.").await;
        } else {
            say(&mut call, "Noted.").await;
        }
    }
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    assert!(again.is_empty(), "the child ran again after {again:?}");
    assert_eq!(record.result.unwrap().summary, RESULT);
    daemon.stop().await;
}

/// A redirect gives a running child a new assignment once the child reads it,
/// so `result` mail the child sent before reading it no longer reports. That
/// holds for result mail sent while the redirect was already waiting, when
/// `in_flight` is set.
#[tokio::test]
async fn reading_a_redirect_retires_earlier_result_mail() {
    const REPORT: &str = "Fixture value: 42, confirmed in both files.";
    const REDIRECT: &str = "Report the archive value instead.";
    const REOPENED: &str = "The archive value is 43.";
    for in_flight in [false, true] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let parent = fixture.session(&mut client).await;
        let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
        let report = silent_tool(
            "result",
            "agent_send",
            json!({"recipient": parent.id, "kind": "result", "body": REPORT}),
        );
        let (mut call, _) = next_child_request(&listener).await;
        if in_flight {
            user_mail(
                &mut client,
                (parent.id, child.id),
                MailKind::Redirect,
                REDIRECT,
            )
            .await;
            reply(&mut call, &report).await;
        } else {
            // An update allows the same turn to continue after the result.
            // The redirect arrives while the child is reading that update.
            let update = "The archive is now available.";
            user_mail(&mut client, (parent.id, child.id), MailKind::Update, update).await;
            reply(&mut call, &report).await;
            let (next, body) = next_child_request(&listener).await;
            assert_model_mail(&body, update, AgentMailOrigin::User);
            call = next;
            user_mail(
                &mut client,
                (parent.id, child.id),
                MailKind::Redirect,
                REDIRECT,
            )
            .await;
            say(&mut call, "Done.").await;
        }
        let (mut call, body) = next_child_request(&listener).await;
        assert_model_redirect(body, REDIRECT);
        say(&mut call, REOPENED).await;
        let record = child_at(&mut client, child.id, AgentState::Complete).await;
        assert_eq!(
            record.result.unwrap().summary,
            REOPENED,
            "in flight: {in_flight}"
        );
        daemon.stop().await;
    }
}

/// A redirect that arrives while the child replies to a question is new work,
/// even when the child then uses only read-only tools.
#[tokio::test]
async fn a_redirect_read_during_a_reply_replaces_the_report() {
    const REDIRECT: &str = "Report the archive value instead.";
    const REOPENED: &str = "The archive value is 43.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    let (mut call, _) = next_child_request(&listener).await;
    let question = "Did you check both files?";
    user_mail(
        &mut client,
        (parent.id, child.id),
        MailKind::Question,
        question,
    )
    .await;
    say(&mut call, RESULT).await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, question, AgentMailOrigin::User);
    user_mail(
        &mut client,
        (parent.id, child.id),
        MailKind::Redirect,
        REDIRECT,
    )
    .await;
    reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_redirect(body, REDIRECT);
    say(&mut call, REOPENED).await;
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(record.result.unwrap().summary, REOPENED);
    daemon.stop().await;
}

/// A child asked about its report asks back while it replies, and answers
/// once it hears back. The whole exchange is a reply, so the report stays,
/// whether the child ends its turn after asking or, with `wait` set, waits
/// for the answer with agent_wait.
#[tokio::test]
async fn a_clarifying_question_inside_a_reply_keeps_the_report() {
    for wait in [false, true] {
        clarifying_question_inside_a_reply(wait).await;
    }
}

async fn clarifying_question_inside_a_reply(wait: bool) {
    const CLARIFY: &str = "Which two files do you mean?";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    let (mut call, _) = next_child_request(&listener).await;
    let question = "Did you check both files?";
    user_mail(
        &mut client,
        (parent.id, child.id),
        MailKind::Question,
        question,
    )
    .await;
    say(&mut call, RESULT).await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, question, AgentMailOrigin::User);
    let clarify = json!({"recipient": parent.id, "kind": "question", "body": CLARIFY});
    reply(&mut call, &silent_tool("clarify", "agent_send", clarify)).await;
    let (mut call, _) = next_child_request(&listener).await;
    let clarify = inbox(&mut client, parent.id).await.pop().unwrap();
    assert_eq!(clarify.item.mail.body, CLARIFY);
    let clarify = clarify.context.unwrap().id;
    let waiting = if wait {
        wait_for_answer(&mut call, clarify).await;
        None
    } else {
        say(&mut call, "I asked which files you mean.").await;
        Some("awaiting answer")
    };
    let record = child_at(&mut client, child.id, AgentState::Waiting).await;
    assert_eq!(record.reason.as_deref(), waiting);
    let answer = (MailKind::Answer, Some(clarify));
    user_reply(
        &mut client,
        (parent.id, child.id),
        answer,
        "a.txt and b.txt",
    )
    .await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, "a.txt and b.txt", AgentMailOrigin::User);
    say(&mut call, "Yes, both files.").await;
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(record.result.unwrap().summary, RESULT, "wait: {wait}");
    daemon.stop().await;
}

/// A child that asked during its work, and replied to an unrelated question
/// while it waited, carries on with that work once the answer comes. Its
/// response to the answer is its report.
#[tokio::test]
async fn an_answer_to_a_question_asked_during_work_resumes_the_work() {
    const CHECK_IN: &str = "How is it going?";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, parent.id, "Report the fixture value.").await;
    let (mut call, _) = next_child_request(&listener).await;
    ask_parent(&mut call, parent.id).await;
    let (mut call, _) = next_child_request(&listener).await;
    say(&mut call, "I asked which value to report and will wait.").await;
    child_at(&mut client, child.id, AgentState::Waiting).await;
    user_mail(
        &mut client,
        (parent.id, child.id),
        MailKind::Question,
        CHECK_IN,
    )
    .await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, CHECK_IN, AgentMailOrigin::User);
    say(&mut call, "Waiting for your answer about the value.").await;
    child_at(&mut client, child.id, AgentState::Waiting).await;
    // The parent holds the question and its copy of the check-in.
    let question = inbox(&mut client, parent.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap();
    assert_eq!(question.item.mail.body, QUESTION);
    let answer = (MailKind::Answer, question.context.map(|context| context.id));
    user_reply(&mut client, (parent.id, child.id), answer, ANSWER).await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, ANSWER, AgentMailOrigin::User);
    say(&mut call, RESULT).await;
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(record.result.unwrap().summary, RESULT);
    daemon.stop().await;
}

/// What started the run, when Quip started it.
async fn run_origin(client: &mut Client, run_id: RunId) -> Option<RunOrigin> {
    let ServerResult::RunOrigin(origin) = ask(client, ClientAction::GetRunOrigin { run_id }).await
    else {
        panic!("expected a run origin");
    };
    origin
}

/// The newest message in the session's mailbox.
async fn newest_mail(client: &mut Client, session_id: SessionId) -> AgentInboxItem {
    let accepted = mailbox(client, session_id).await.accepted;
    let ServerResult::AgentInbox(mut items) = ask(
        client,
        ClientAction::ReadAgentInbox {
            session_id,
            after: accepted - 1,
            limit: 1,
            unread_only: false,
            newest_first: false,
            before: None,
        },
    )
    .await
    else {
        panic!("expected typed mailbox");
    };
    items.pop().unwrap()
}

/// Checks that the root's request reads its newest message, of `kind` from
/// `origin` on the edge with `child`, and that this message started the
/// root's turn. Returns the woken run.
async fn assert_woken_by(
    client: &mut Client,
    (root, child): (SessionId, AgentId),
    body: &Value,
    (kind, origin): (MailKind, AgentMailOrigin),
) -> Run {
    assert!(
        !from_child(body),
        "{kind:?} from {origin:?} must wake the root"
    );
    let item = newest_mail(client, root).await;
    assert_eq!(item.item.mail.kind, kind);
    assert_eq!(item.item.mail.from, child);
    assert_model_mail(body, &item.item.mail.body, origin);
    let run = active_run(client, root).await;
    let started = run_origin(client, run.id)
        .await
        .expect("a woken run records what started it");
    assert!(started.mail_started, "{started:?}");
    assert_eq!(started.kind, AgentTurnKind::Work);
    assert_eq!(started.sender, Some(child));
    assert!(
        matches!(
            started.trigger,
            AgentTurnTrigger::Mailbox { mail: Some(id), .. } if id == item.item.mail.id
        ),
        "{started:?}"
    );
    run
}

/// Ends the root's woken turn with an acknowledgement.
async fn acknowledge(client: &mut Client, mut call: TcpStream, run: &Run) {
    say(&mut call, "Noted.").await;
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
}

/// Two run slots and two inference slots, so a child holds its request open
/// while its parent runs, without spacing between mail-started turns.
fn concurrent_config(endpoint: &str) -> ExecutionConfig {
    let mut config = s6_config(endpoint, (4, 2));
    config.mail_limits.spacing_ms = 0;
    config
}

fn send_call(id: &str, arguments: Value) -> String {
    silent_tool(id, "agent_send", arguments)
}

async fn root_is_idle(client: &mut Client, listener: &TcpListener, root: SessionId) {
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    let ServerResult::ActiveRun(None) =
        ask(client, ClientAction::GetActiveRun { session_id: root }).await
    else {
        panic!("the root must stay idle");
    };
}

/// Every kind of message a child or the user acting as it can send, and
/// Quip's status mail, starts a turn for an idle root that reads it.
#[tokio::test]
async fn every_kind_wakes_an_idle_root() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report to the parent.").await;
    let edge = (root.id, child.id);
    let (mut child_call, _) = request(&listener).await;

    // The child's model sends an update and a question; each wakes the root
    // while the child's next request is held.
    for (kind, body) in [
        (MailKind::Update, "The child read the fixture."),
        (MailKind::Question, QUESTION),
    ] {
        let arguments = json!({"recipient": root.id, "kind": kind, "body": body});
        reply(&mut child_call, &send_call("agent-mail", arguments)).await;
        let ((call, woken), (next, _)) = parent_and_child(&listener).await;
        child_call = next;
        let run = assert_woken_by(&mut client, edge, &woken, (kind, AgentMailOrigin::Agent)).await;
        acknowledge(&mut client, call, &run).await;
    }
    // The user, acting as the root, answers that question and asks one the
    // child's model answers.
    let question = newest_mail(&mut client, root.id).await.item.mail.id;
    let answer = (MailKind::Answer, Some(question));
    user_reply(&mut client, (root.id, child.id), answer, ANSWER).await;
    let asked = user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        "Which file holds the value?",
    )
    .await;
    for (kind, body, reply_to) in [
        (
            MailKind::Answer,
            "fixture.txt holds it.",
            Some(asked.item.mail.id),
        ),
        (MailKind::Result, RESULT, None),
    ] {
        // Hold the child open with real mail across its final result so
        // the root can read that result separately from completion.
        let update = "There is one more fixture to check.";
        if kind == MailKind::Result {
            user_mail(&mut client, edge, MailKind::Update, update).await;
        }
        let arguments = json!({
            "recipient": root.id, "kind": kind, "body": body, "reply_to": reply_to,
        });
        reply(&mut child_call, &send_call("agent-mail", arguments)).await;
        let ((call, woken), (next, continuation)) = parent_and_child(&listener).await;
        if kind == MailKind::Result {
            assert_model_mail(&continuation, update, AgentMailOrigin::User);
        } else {
            assert!(
                continuation["messages"]
                    .to_string()
                    .contains("The answer was accepted. Do not repeat it.")
            );
        }
        child_call = next;
        let run = assert_woken_by(&mut client, edge, &woken, (kind, AgentMailOrigin::Agent)).await;
        acknowledge(&mut client, call, &run).await;
    }

    // The user, acting as the child, sends an update, a question and an
    // answer to a question from the root.
    let asked = user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        "Is the report final?",
    )
    .await;
    for (kind, body, reply_to) in [
        (
            MailKind::Update,
            "The user notes progress as the child.",
            None,
        ),
        (MailKind::Question, "Should the child keep going?", None),
        (
            MailKind::Answer,
            "Yes, the report is final.",
            Some(asked.item.mail.id),
        ),
    ] {
        user_reply(&mut client, (child.id, root.id), (kind, reply_to), body).await;
        let (call, woken) = request(&listener).await;
        let run = assert_woken_by(&mut client, edge, &woken, (kind, AgentMailOrigin::User)).await;
        acknowledge(&mut client, call, &run).await;
    }

    // The child finishes, after reading what is still unread, and Quip's
    // status mail wakes the root.
    say(&mut child_call, "Finished reporting.").await;
    let (call, woken) = loop {
        let (mut call, body) = request(&listener).await;
        if !from_child(&body) {
            break (call, body);
        }
        say(&mut call, "Finished reporting.").await;
    };
    let run = assert_woken_by(
        &mut client,
        edge,
        &woken,
        (MailKind::Status, AgentMailOrigin::System),
    )
    .await;
    assert!(
        woken["messages"]
            .to_string()
            .contains("completed its assignment")
    );
    acknowledge(&mut client, call, &run).await;
    let record = child_at(&mut client, child.id, AgentState::Complete).await;
    // The later acknowledgement did not replace the explicit report.
    assert_eq!(record.result.unwrap().summary, RESULT);
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// A child that ends its turn with a final response and no mail still
/// reaches its idle parent: Quip reports the completion as status mail.
#[tokio::test]
async fn child_completion_without_mail_wakes_the_idle_root() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, RESULT).await;
    child_at(&mut client, child.id, AgentState::Complete).await;

    let (call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, child.id),
        &woken,
        (MailKind::Status, AgentMailOrigin::System),
    )
    .await;
    let status = newest_mail(&mut client, root.id).await;
    assert_eq!(
        status.context.unwrap().event,
        Some(MailEvent::Completed {
            summary: RESULT.into(),
            result_mail: None,
        })
    );
    let body = &status.item.mail.body;
    assert!(
        body.contains(&format!("completed its assignment. Summary: {RESULT}")),
        "{body}"
    );
    assert!(
        body.contains(&format!(r#"agent_result {{"agent_id": "{}"}}"#, child.id)),
        "{body}"
    );
    acknowledge(&mut client, call, &run).await;
    let cursor = mailbox(&mut client, root.id).await;
    assert_eq!((cursor.accepted, cursor.consumed), (1, 1));
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// A child that fails, and one the user cancels, each reach the idle parent
/// as status mail that says what happened.
#[tokio::test]
async fn child_failure_and_cancellation_reach_the_parent_as_status() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(unspaced_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;

    // A child whose turn ends without a report fails.
    let failing = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "").await;
    let failed = child_at(&mut client, failing.id, AgentState::Failed).await;
    let (call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, failing.id),
        &woken,
        (MailKind::Status, AgentMailOrigin::System),
    )
    .await;
    let status = newest_mail(&mut client, root.id).await;
    let reason = failed.reason.unwrap();
    assert_eq!(
        status.context.unwrap().event,
        Some(MailEvent::Failed {
            reason: reason.clone()
        })
    );
    assert!(
        status.item.mail.body.contains(&format!("failed: {reason}")),
        "{}",
        status.item.mail.body
    );
    acknowledge(&mut client, call, &run).await;

    // The user cancels a running child.
    let cancelled = spawn_research_child(&mut client, root.id, "Inspect the fixture.").await;
    let (held, _) = request(&listener).await;
    let running = child_at(&mut client, cancelled.id, AgentState::Running).await;
    let cancel = AgentControlRequest {
        id: CommandId::new(),
        session_id: root.id,
        command: AgentUserCommand::Cancel {
            agent_id: cancelled.id,
            expected_revision: running.revision,
        },
    };
    control(&mut client, &cancel).await;
    child_at(&mut client, cancelled.id, AgentState::Cancelled).await;
    let (call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, cancelled.id),
        &woken,
        (MailKind::Status, AgentMailOrigin::System),
    )
    .await;
    let status = newest_mail(&mut client, root.id).await;
    assert!(matches!(
        status.context.unwrap().event,
        Some(MailEvent::Cancelled { .. })
    ));
    assert!(
        status.item.mail.body.contains("was cancelled: "),
        "{}",
        status.item.mail.body
    );
    acknowledge(&mut client, call, &run).await;
    drop(held);
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// A turn that mail starts records the message that started it and appends
/// no user message: the model reads the mail as a tool result.
#[tokio::test]
async fn mail_turn_is_attributed_to_agent_mail() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(unspaced_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Ask for the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    ask_parent(&mut call, root.id).await;
    let (mut call, _) = request(&listener).await;
    let question = newest_mail(&mut client, root.id).await.item.mail.id;
    wait_for_answer(&mut call, question).await;

    let (mut call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, child.id),
        &woken,
        (MailKind::Question, AgentMailOrigin::Agent),
    )
    .await;
    let messages = woken["messages"].as_array().unwrap();
    assert!(
        messages.iter().all(|message| message["role"] != "user"),
        "a mail-started turn has no user prompt: {messages:?}"
    );
    let started = run_origin(&mut client, run.id).await.unwrap();
    assert!(started.started_at.is_some() && started.settled_at.is_none());
    answer_child(&mut call, child.id, question).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Answered the child.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    // The controller settles the turn after the run ends.
    let settled = bounded(async {
        loop {
            let origin = run_origin(&mut client, run.id).await.unwrap();
            if origin.settled_at.is_some() {
                break origin;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(settled.trigger, started.trigger);
    assert!(settled.settled_at >= started.started_at);
    let nodes = history(&mut client, root.active_branch).await;
    assert!(
        !nodes.iter().any(|node| matches!(
            &node.payload,
            NodePayload::Message(message) if message.role == Role::User
        )),
        "{nodes:?}"
    );
    let first = nodes
        .iter()
        .find(|node| !matches!(node.payload, NodePayload::SystemPatch(_)));
    let Some(NodePayload::AgentMail { items, .. }) = first.map(|node| &node.payload) else {
        panic!("the woken turn begins with the mail: {nodes:?}");
    };
    assert_eq!(items[0].item.mail.id, question);

    // The child's completion starts the next turn, attributed to its status.
    let (mut call, _) = request(&listener).await;
    say(&mut call, RESULT).await;
    let (call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, child.id),
        &woken,
        (MailKind::Status, AgentMailOrigin::System),
    )
    .await;
    acknowledge(&mut client, call, &run).await;

    // A run the user's prompt starts has no such origin.
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: root.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch");
    };
    let receipt = command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&root, branch.context_revision))),
        )
        .await,
    );
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Done.").await;
    let prompted = receipt_run(&receipt);
    finished_run(&mut client, prompted.id).await;
    assert_eq!(run_origin(&mut client, prompted.id).await, None);
    daemon.stop().await;
}

/// Starts a user turn in `session` and returns its run.
async fn start_turn(client: &mut Client, session: &Session) -> Run {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch");
    };
    let receipt = accept_turn(
        client,
        ClientAction::StartTurn(Box::new(prompt(session, branch.context_revision))),
    )
    .await;
    receipt_run(&receipt)
}

/// Agents that only acknowledge each other's updates stop waking each
/// other after four update-only turns, in idle turns and in continuations of
/// a live run. A question still wakes, and `quip agents wake` lets updates
/// wake again.
#[tokio::test]
async fn chatter_limit_stops_update_only_exchanges() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report progress.").await;
    let (mut child_call, _) = request(&listener).await;
    let note = |round: usize| format!("Progress note {round}.");
    let update = |round: usize| {
        send_call(
            &format!("note-{round}"),
            json!({"recipient": root.id, "kind": "update", "body": note(round)}),
        )
    };

    // Idle turns: each update wakes the root, which only acknowledges it.
    for round in 1..=4 {
        reply(&mut child_call, &update(round)).await;
        let ((call, woken), (next, _)) = parent_and_child(&listener).await;
        child_call = next;
        assert_model_mail(&woken, &note(round), AgentMailOrigin::Agent);
        let run = active_run(&mut client, root.id).await;
        acknowledge(&mut client, call, &run).await;
    }
    reply(&mut child_call, &update(5)).await;
    let (next, body) = request(&listener).await;
    child_call = next;
    assert!(from_child(&body));
    assert!(
        body["messages"]
            .to_string()
            .contains("exchanged 4 update-only turns in a row, so updates no longer wake"),
        "the receipt says why the update starts no turn"
    );
    root_is_idle(&mut client, &listener, root.id).await;

    // A question still wakes the root, which reads the held update with it
    // and answers.
    let ask = json!({"recipient": root.id, "kind": "question", "body": QUESTION});
    reply(&mut child_call, &send_call("ask", ask)).await;
    let ((mut call, woken), (next, _)) = parent_and_child(&listener).await;
    child_call = next;
    assert_model_mail(&woken, &note(5), AgentMailOrigin::Agent);
    assert_model_mail(&woken, QUESTION, AgentMailOrigin::Agent);
    let run = active_run(&mut client, root.id).await;
    let question = newest_mail(&mut client, root.id).await.item.mail.id;
    answer_child(&mut call, child.id, question).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Answered the child.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    // Continuations: an update the child sends while the root writes its
    // final response continues the root's run, four times in a row.
    let run = start_turn(&mut client, &root).await;
    let (mut root_call, _) = request(&listener).await;
    for round in 6..=9 {
        reply(&mut child_call, &update(round)).await;
        let (next, body) = request(&listener).await;
        assert!(from_child(&body));
        child_call = next;
        say(&mut root_call, "Noted.").await;
        let (call, continued) = request(&listener).await;
        assert!(!from_child(&continued));
        assert_model_mail(&continued, &note(round), AgentMailOrigin::Agent);
        assert_eq!(active_run(&mut client, root.id).await.id, run.id);
        root_call = call;
    }
    // The fifth no longer continues it; the update stays unread.
    reply(&mut child_call, &update(10)).await;
    let (next, body) = request(&listener).await;
    assert!(from_child(&body));
    child_call = next;
    say(&mut root_call, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    root_is_idle(&mut client, &listener, root.id).await;
    let cursor = mailbox(&mut client, root.id).await;
    assert_eq!(cursor.accepted - cursor.consumed, 1);

    // `quip agents wake` resets the count, so the unread update wakes the
    // root.
    let wake = AgentControlRequest {
        id: CommandId::new(),
        session_id: root.id,
        command: AgentUserCommand::Wake { agent_id: child.id },
    };
    control(&mut client, &wake).await;
    let (call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, child.id),
        &woken,
        (MailKind::Update, AgentMailOrigin::Agent),
    )
    .await;
    assert_model_mail(&woken, &note(10), AgentMailOrigin::Agent);
    acknowledge(&mut client, call, &run).await;

    say(&mut child_call, RESULT).await;
    let (call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, child.id),
        &woken,
        (MailKind::Status, AgentMailOrigin::System),
    )
    .await;
    acknowledge(&mut client, call, &run).await;
    child_at(&mut client, child.id, AgentState::Complete).await;
    daemon.stop().await;
}

/// Children that settle and waits that end are reported by Quip's status
/// mail, which the woken session reads instead of a generic instruction.
#[tokio::test]
async fn status_mail_replaces_children_settled_prose() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let spawn = json!({"objective": "Delegate the fixture inspection.", "workspace": "research"});
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    let (mut call, _) = request(&listener).await;
    let child = list(&mut client, root.id).await.pop().unwrap();
    wait_for_child(&mut call, child.id, "wait-for-child").await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );

    // The child delegates in turn and ends its turn awaiting that work.
    let (mut call, _) = request(&listener).await;
    let spawn = json!({"objective": "Inspect the fixture.", "workspace": "research"});
    reply(&mut call, &silent_tool("grandchild", "agent_spawn", spawn)).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Delegated the inspection.").await;
    let waiting = child_at(&mut client, child.id, AgentState::Waiting).await;
    assert_eq!(waiting.reason.as_deref(), Some("awaiting delegated work"));
    let grandchild = list(&mut client, child.id).await.pop().unwrap();
    let (mut call, _) = request(&listener).await;
    say(&mut call, RESULT).await;
    child_at(&mut client, grandchild.id, AgentState::Complete).await;

    // The child reads the grandchild's completion as status mail.
    let (mut call, woken) = request(&listener).await;
    let text = woken["messages"].to_string();
    assert!(text.contains("completed its assignment"), "{text}");
    assert!(!text.contains("reached terminal states"), "{text}");
    let status = newest_mail(&mut client, child.id).await;
    assert_eq!(status.item.mail.kind, MailKind::Status);
    assert_eq!(status.item.mail.from, grandchild.id);
    assert_model_mail(&woken, &status.item.mail.body, AgentMailOrigin::System);
    let child_run = active_run(&mut client, child.id).await;
    let started = run_origin(&mut client, child_run.id).await.unwrap();
    assert!(
        matches!(started.trigger, AgentTurnTrigger::Mailbox { mail: Some(id), .. } if id == status.item.mail.id),
        "{started:?}"
    );
    say(&mut call, "The inspection found the value 42.").await;
    child_at(&mut client, child.id, AgentState::Complete).await;

    // The root's wait on the child ends, and it reads the child's
    // completion the same way.
    let (call, woken) = request(&listener).await;
    assert!(!from_child(&woken));
    let text = woken["messages"].to_string();
    assert!(!text.contains("The awaited child"), "{text}");
    assert!(text.contains("completed its assignment"), "{text}");
    let status = newest_mail(&mut client, root.id).await;
    assert_eq!(status.item.mail.kind, MailKind::Status);
    assert_eq!(status.item.mail.from, child.id);
    assert_model_mail(&woken, &status.item.mail.body, AgentMailOrigin::System);
    let run = active_run(&mut client, root.id).await;
    let started = run_origin(&mut client, run.id).await.unwrap();
    assert_eq!(
        started.trigger,
        AgentTurnTrigger::WaitResolved {
            wait: AgentWait::Child {
                agent_id: child.id,
                timeout_seconds: None
            }
        }
    );
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// Mail that spacing defers starts its turn when the spacing ends, with no
/// other event to prompt the scheduler, and its sender is told when.
#[tokio::test]
async fn deferred_mail_starts_its_turn_when_the_spacing_ends() {
    // Long enough that the child's second note, sent as soon as the root's
    // turn settles, arrives within it on a loaded machine. Its length is not
    // what the test checks.
    const SPACING: Duration = Duration::from_secs(5);
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = concurrent_config(&endpoint);
    config.mail_limits.spacing_ms = SPACING.as_millis() as u64;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report progress.").await;
    let (mut child_call, _) = request(&listener).await;
    let note = |round: usize| {
        send_call(
            &format!("note-{round}"),
            json!({"recipient": root.id, "kind": "update", "body": format!("Progress note {round}.")}),
        )
    };
    reply(&mut child_call, &note(1)).await;
    let ((call, _), (next, _)) = parent_and_child(&listener).await;
    child_call = next;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    // Spacing counts from when the daemon settles the turn, which it records
    // after the run completes. A note sent before that is not deferred.
    let settled = bounded(async {
        loop {
            if let Some(at) = run_origin(&mut client, run.id)
                .await
                .and_then(|origin| origin.settled_at)
            {
                break at;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    reply(&mut child_call, &note(2)).await;
    let (_held, body) = request(&listener).await;
    assert!(from_child(&body));
    assert!(
        body["messages"]
            .to_string()
            .contains("Sent and deferred until "),
        "the receipt names the deferral"
    );
    // The turn cannot start before the spacing ends, so the fixture's bound
    // on its request starts there.
    let ends = std::time::UNIX_EPOCH + Duration::from_millis(settled) + SPACING;
    if let Ok(left) = ends.duration_since(std::time::SystemTime::now()) {
        sleep(left).await;
    }
    let (call, woken) = request(&listener).await;
    let run = assert_woken_by(
        &mut client,
        (root.id, child.id),
        &woken,
        (MailKind::Update, AgentMailOrigin::Agent),
    )
    .await;
    // By the daemon's own clock, which settled the first turn and started
    // this one.
    let started = run_origin(&mut client, run.id)
        .await
        .and_then(|origin| origin.started_at)
        .expect("the woken turn started");
    assert!(
        started >= settled + SPACING.as_millis() as u64,
        "woken {} ms after the first turn settled",
        started.saturating_sub(settled)
    );
    acknowledge(&mut client, call, &run).await;
    daemon.stop().await;
}

#[path = "answers.rs"]
mod answers;

#[path = "clear_goal.rs"]
mod clear_goal;

#[path = "external_replies.rs"]
mod external_replies;

#[path = "inspection.rs"]
mod inspection;

#[path = "jobs.rs"]
mod jobs;

#[path = "obligations.rs"]
mod obligations;

#[path = "timers.rs"]
mod timers;
