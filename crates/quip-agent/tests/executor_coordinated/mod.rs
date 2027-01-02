use super::mail_execution::{
    DuringTool, child_of, position, running_child, send_mail, send_mail_as,
};
use super::*;
use quip_agent::executor::{
    AgentRoom, AnswerMode, CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools,
    NOT_RUN, RunOptions,
};
use quip_store::AgentActor;
use quip_tools::{ToolError, ToolResult};
use std::collections::VecDeque;

mod inspection;

struct RecordingWait {
    lease: RunLease,
    expected: AgentWait,
    calls: Mutex<Vec<ToolInvocationId>>,
}

impl CoordinatedTools for RecordingWait {
    fn call<'a>(
        &'a self,
        lease: RunLease,
        invocation: ToolInvocationId,
        call: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        Box::pin(async move {
            assert_eq!(lease, self.lease);
            assert!(matches!(call, CoordinatedCall::Wait(wait) if wait == self.expected));
            self.calls.lock().unwrap().push(invocation);
            let mut result = ToolResult::text("Registered the wait.");
            result.structured_content = json!({"details": "x".repeat(33 * 1024)});
            Ok(CoordinatedResult {
                result,
                waiting: true,
            })
        })
    }
}

#[tokio::test]
async fn a_model_shell_delay_receives_an_actionable_wait_without_starting_a_process() {
    for expected in [
        AgentWait::Timer { timeout_seconds: 1 },
        AgentWait::Child {
            agent_id: AgentId::new(),
            timeout_seconds: None,
        },
    ] {
        let server = FakeServer::start(vec![
            tool_reply("idle", "bash", json!({"command":"sleep 1"})),
            silent_tool_reply("wait", "agent_wait", json!(expected)),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.coordinated = Some(Arc::new(RecordingWait {
            lease: fixture.run.lease(),
            expected,
            calls: Mutex::new(Vec::new()),
        }));
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 2);
        let text = requests[1]["messages"].to_string();
        assert!(
            text.contains("agent_wait with kind=timer and timeout_seconds=1"),
            "{text}"
        );
        let tools = fixture.tools();
        assert_eq!(tools.len(), 2);
        let delay = tools.iter().find(|tool| tool.name == "bash").unwrap();
        assert!(delay.outcome.as_ref().unwrap().not_started());
        let wait = tools.iter().find(|tool| tool.name == "agent_wait").unwrap();
        assert_eq!(
            wait.outcome.as_ref().unwrap().structured_content["agent_wait_registered"],
            true
        );
    }
}

#[tokio::test]
async fn wait_finishes_the_tool_group_without_another_model_request() {
    let child = AgentId::new();
    let server = FakeServer::start(vec![Reply {
        bytes: [
            tool_preamble(),
            delta(
                json!({"tool_calls": [
                    {"index": 0, "id": "wait", "type": "function", "function": {"name": "agent_wait", "arguments": json!({"kind": "child", "agent_id": child}).to_string()}},
                    {"index": 1, "id": "list", "type": "function", "function": {"name": "ls", "arguments": "{}"}}
                ]}),
                json!("tool_calls"),
            ),
            b"data: [DONE]\n\n".to_vec(),
        ].concat(),
        hold_open: false,
        status: 200,
    }]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let coordinator = Arc::new(RecordingWait {
        lease: fixture.run.lease(),
        expected: AgentWait::Child {
            agent_id: child,
            timeout_seconds: None,
        },
        calls: Mutex::new(Vec::new()),
    });
    fixture.executor.coordinated = Some(coordinator.clone());
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed,
    );
    assert_eq!(server.finish().await.len(), 1);
    assert_eq!(fixture.saved_run().state, RunState::Completed);
    let tools = fixture.tools();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|tool| tool.state == ToolState::Settled));
    let wait = tools.iter().find(|tool| tool.name == "agent_wait").unwrap();
    assert_eq!(*coordinator.calls.lock().unwrap(), [wait.id]);
    let details = &wait.outcome.as_ref().unwrap().structured_content;
    assert_eq!(details["agent_wait_registered"], true);
    assert!(details["details_blob"].is_object());
}

#[tokio::test]
async fn restoring_a_settled_wait_neither_restarts_the_tool_nor_invokes_the_model() {
    for appended in [false, true] {
        let server = FakeServer::start(Vec::new()).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let lease = fixture.run.lease();
        let child = AgentId::new();
        let coordinator = Arc::new(RecordingWait {
            lease,
            expected: AgentWait::Child {
                agent_id: child,
                timeout_seconds: None,
            },
            calls: Mutex::new(Vec::new()),
        });
        fixture.executor.coordinated = Some(coordinator.clone());
        let call_id = "persisted-wait".to_owned();
        let arguments = json!({"kind": "child", "agent_id": child});
        fixture.append(NodePayload::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                call_id: call_id.clone(),
                name: "agent_wait".into(),
                arguments: arguments.clone(),
                item: None,
            }],
            tool_call_id: None,
            model: None,
            usage: None,
        }));
        let id = ToolInvocationId::new();
        {
            let mut store = fixture.journal.store.lock().unwrap();
            for command in [
                Command::PrepareTool {
                    lease,
                    id,
                    call_id,
                    name: "agent_wait".into(),
                    arguments,
                    effect: EffectKind::Mutating,
                },
                Command::StartTool { lease, id },
            ] {
                store.execute(&CommandRequest::new(command), 1000).unwrap();
            }
            let outcome = ToolOutcome {
                content: vec![ContentBlock::text("Recorded a dependency on the child.")],
                is_error: false,
                structured_content: json!({"agent_wait_registered": true}),
            };
            let settle = if appended {
                Command::SettleToolAndAppend {
                    lease,
                    id,
                    outcome,
                    expected_revision: store
                        .get_branch(fixture.run.branch_id)
                        .unwrap()
                        .context_revision,
                    node_id: NodeId::new(),
                }
            } else {
                Command::SettleTool { lease, id, outcome }
            };
            store.execute(&CommandRequest::new(settle), 1000).unwrap();
        }
        assert_eq!(
            fixture
                .executor
                .execute(lease, Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        assert!(server.finish().await.is_empty());
        assert!(coordinator.calls.lock().unwrap().is_empty());
        assert!(fixture.tools()[0].result_node_id.is_some());
    }
}

#[tokio::test]
async fn narrowing_permissions_hides_existing_tool_schemas_and_refuses_stale_calls() {
    let server = FakeServer::start(vec![
        tool_reply(
            "bad-write",
            "write",
            json!({"path": "forbidden.txt", "content": "bad"}),
        ),
        silent_tool_reply(
            "bad-spawn",
            "agent_spawn",
            json!({"objective": "Unauthorized child"}),
        ),
        answer("Handled tool refusals."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.permissions = Some(AgentPermissions {
        files: AgentFileAccess::Read,
        shell: true,
        browser: false,
        spawn: false,
    });
    fixture.executor.coordinated = Some(Arc::new(RecordingWait {
        lease: fixture.run.lease(),
        expected: AgentWait::Child {
            agent_id: AgentId::new(),
            timeout_seconds: None,
        },
        calls: Mutex::new(Vec::new()),
    }));
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed,
    );
    assert!(!fixture.root.path().join("forbidden.txt").exists());
    let requests = server.finish().await;
    for request in requests {
        let names: Vec<_> = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        for forbidden in ["write", "edit", "bash", "agent_spawn", "agent_follow_up"] {
            assert!(!names.contains(&forbidden));
        }
        assert!(names.contains(&"read"));
        assert!(names.contains(&"agent_send"));
    }
    let tools = fixture.tools();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|tool| {
        tool.state == ToolState::Settled && tool.outcome.as_ref().unwrap().is_error
    }));
}

struct RoomSamples(Mutex<VecDeque<Option<u16>>>);

impl CoordinatedTools for RoomSamples {
    fn side_agent_room<'a>(
        &'a self,
        _: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<AgentRoom>> + Send + 'a>> {
        let remaining = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected room lookup");
        Box::pin(async move {
            remaining.map(|remaining| AgentRoom {
                remaining,
                child_window: None,
            })
        })
    }

    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        panic!("unexpected coordination call")
    }
}

#[tokio::test]
async fn handoff_notice_survives_history_tool_changes_and_only_reaches_existing_chats() {
    for (upgraded, description, filtered) in [
        (
            true,
            Some("Search visible branch messages newest first."),
            false,
        ),
        (
            true,
            Some("Search visible messages on this branch, even before compaction, newest first."),
            true,
        ),
        (true, None, false),
        (true, None, true),
        (false, None, false),
        (false, None, true),
    ] {
        let server = FakeServer::start(vec![
            tool_reply("first", "ls", json!({})),
            answer("Done."),
            answer("Done again."),
        ])
        .await;
        let mut fixture = Fixture::with_system(server.endpoint.clone(), upgraded);
        fixture.executor.coordinated = Some(Refusing::new([]));
        if filtered {
            fixture.executor.tool_settings = Some(Arc::new(|| ToolSettings {
                exclude: vec!["read_history".into()],
                ..Default::default()
            }));
        }
        if upgraded {
            fixture.append(NodePayload::SystemPatch(SystemPatch {
                sections: vec![(
                    COORDINATION_UPDATE_SECTION.into(),
                    Some(COORDINATION_UPDATE.into()),
                )],
                tools_added: description
                    .into_iter()
                    .map(|text| ToolDefinition {
                        name: "read_history".into(),
                        description: text.into(),
                        parameters: json!({"type":"object"}),
                    })
                    .collect(),
                ..Default::default()
            }));
            fixture.append(NodePayload::Message(Message::text(
                Role::Assistant,
                "Previous reply.",
            )));
            fixture.append(NodePayload::Message(Message::text(Role::User, "Continue.")));
        }
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        // Re-enable history and reload from a checkpoint with no retained
        // reply. The receipt alone must prevent a second announcement.
        fixture.executor.tool_settings = None;
        skill_execution::begin_followup(&mut fixture, "Check again.");
        let saved = fixture.history();
        let projected = project_native(&saved).unwrap();
        assert!(
            projected
                .system
                .section_matches(HANDOFF_UPDATE_RECEIPT, Some(""))
        );
        assert!(projected.system.section(HANDOFF_UPDATE_SECTION).is_none());
        fixture.append(NodePayload::Compaction {
            summary: "First turn complete.".into(),
            first_kept: Some(saved.last().unwrap().id),
            source_revision: saved.len() as u64,
            system_checkpoint: projected.system.checkpoint(),
            controller_notes: None,
        });
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 3);
        for (i, request) in requests.iter().enumerate() {
            assert_eq!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "read_history"),
                !filtered || i == 2
            );
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages[0]["role"], "system");
            let system = messages[0].to_string();
            assert!(!system.contains(COORDINATION_UPDATE));
            assert!(!system.contains(HANDOFF_UPDATE_RECEIPT));
            assert_eq!(system.contains(HANDOFF_UPDATE), upgraded && i == 0);
            assert!(
                messages[1..]
                    .iter()
                    .all(|m| !m.to_string().contains(HANDOFF_UPDATE))
            );
        }
        let saved = fixture.history();
        let updates = saved.iter().filter(|node| {
            matches!(
                &node.payload,
                NodePayload::SystemPatch(patch) if patch.announces_handoff_update()
            )
        });
        assert_eq!(updates.count(), usize::from(upgraded));
        let rebuilt = project_native(&saved).unwrap();
        assert!(rebuilt.system.section(HANDOFF_UPDATE_SECTION).is_none());
    }
}

#[tokio::test]
async fn old_agent_guidance_gets_one_system_update_at_the_next_request() {
    for old_tool in [
        Some((
            "agent_wait",
            "Yield the model slot. Use kind=timer with timeout_seconds.",
        )),
        Some(("agent_spawn", "Give a child a clear task in fresh context.")),
        None,
    ] {
        let server =
            FakeServer::start(vec![tool_reply("first", "ls", json!({})), answer("Done.")]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.coordinated = Some(Refusing::new([]));
        if let Some((name, description)) = old_tool {
            fixture.append(NodePayload::SystemPatch(SystemPatch {
                tools_added: vec![ToolDefinition {
                    name: name.into(),
                    description: description.into(),
                    parameters: json!({"type": "object"}),
                }],
                ..Default::default()
            }));
        }
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 2);
        for (step, request) in requests.iter().enumerate() {
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages[0]["role"], "system");
            assert_eq!(
                messages[0].to_string().contains(COORDINATION_UPDATE),
                old_tool.is_some() && step == 0
            );
            assert!(
                messages[1..]
                    .iter()
                    .all(|message| !message.to_string().contains(COORDINATION_UPDATE))
            );
        }
        let saved = fixture.history();
        assert_eq!(
            saved
                .iter()
                .filter(|node| matches!(
                    &node.payload,
                    NodePayload::SystemPatch(patch) if patch.announces_coordination_update()
                ))
                .count(),
            usize::from(old_tool.is_some())
        );
        let projected = project_native(&saved).unwrap();
        assert!(
            projected
                .system
                .section(COORDINATION_UPDATE_SECTION)
                .is_none()
        );
        assert_eq!(projected.messages.len(), 4);
    }
}

struct LegacyReminder {
    ordinary: AtomicBool,
    still_active: bool,
    lookups: AtomicUsize,
}

impl CoordinatedTools for LegacyReminder {
    fn supports_wake_timers(&self) -> bool {
        self.ordinary.load(Ordering::SeqCst)
    }

    fn has_legacy_gent_reminder(
        &self,
        prefix: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        assert_eq!(prefix, "mcp__relay__");
        let first = self.lookups.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move { first || self.still_active })
    }

    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        panic!("an upgrade must not invoke a tool")
    }
}

#[tokio::test]
async fn a_restricted_reply_defers_a_reminder_offer_until_the_next_ordinary_step() {
    for still_active in [true, false] {
        let server = FakeServer::start(vec![
            answer("I'm paused."),
            tool_reply("first", "ls", json!({})),
            answer("Done."),
            answer("Still done."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let probe = Arc::new(LegacyReminder {
            ordinary: AtomicBool::new(false),
            still_active,
            lookups: AtomicUsize::new(0),
        });
        fixture.executor.coordinated = Some(probe.clone());
        let definition = |name: &str, description: &str| ToolDefinition {
            name: name.into(),
            description: description.into(),
            parameters: json!({"type":"object"}),
        };
        fixture.append(NodePayload::SystemPatch(SystemPatch {
            tools_added: vec![
                definition("agent_wait", "Yield your slot. Use kind=timer to wait."),
                definition("mcp__relay__gent_identity", "Identity."),
                definition("mcp__relay__gent_file_paths", "List file paths."),
            ],
            ..Default::default()
        }));
        let mode = answer_run(&mut fixture, paused);
        assert!(matches!(
            execute_answer(&fixture, mode).await,
            TurnOutcome::Paused { .. }
        ));
        assert_eq!(probe.lookups.load(Ordering::SeqCst), 1);
        let paused = fixture.saved_run();
        {
            let mut store = fixture.journal.store.lock().unwrap();
            store.settle_agent_turn(paused.id, 2_001).unwrap();
            let CommandResult::Run(run) = store
                .execute(
                    &CommandRequest::new(Command::ResumeRun {
                        run_id: paused.id,
                        expected_epoch: paused.epoch,
                    }),
                    2_002,
                )
                .unwrap()
                .result
            else {
                panic!("expected an ordinary resume");
            };
            fixture.run = run;
        }
        // Restricted discovery removed the old connection from the catalog.
        // A checkpoint must carry the pending offer without showing it yet.
        let history = fixture.history();
        let system = project_native(&history).unwrap().system;
        assert!(
            !system
                .tools
                .iter()
                .any(|tool| tool.name.starts_with("mcp__relay__"))
        );
        fixture.append(NodePayload::Compaction {
            summary: "Answered a question while paused.".into(),
            first_kept: None,
            source_revision: history.len() as u64,
            system_checkpoint: system.checkpoint(),
            controller_notes: None,
        });
        fixture.append(NodePayload::Message(Message::text(Role::User, "Continue.")));
        probe.ordinary.store(true, Ordering::SeqCst);
        for step in 0..2 {
            if step == 1 {
                skill_execution::begin_followup(&mut fixture, "Check again.");
            }
            assert_eq!(
                fixture
                    .executor
                    .execute(fixture.run.lease(), Cancellation::new())
                    .await
                    .unwrap(),
                TurnOutcome::Completed
            );
        }
        assert_eq!(probe.lookups.load(Ordering::SeqCst), 2);
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 4);
        for (step, request) in requests.iter().enumerate() {
            let messages = &request["messages"];
            let system = messages[0].to_string();
            assert!(!system.contains("mcp__relay__"));
            assert_eq!(system.contains(COORDINATION_UPDATE), step == 1);
            assert_eq!(system.contains(REMINDER_OFFER), still_active && step == 1);
            assert_eq!(
                messages.to_string().matches(REMINDER_OFFER).count(),
                usize::from(still_active && step == 1)
            );
        }
    }
}

#[tokio::test]
async fn a_saved_update_survives_a_restart_until_an_assistant_response() {
    for (offer, answered) in [
        (REMINDER_OFFER, false),
        (REMINDER_OFFER, true),
        (REMINDER_OFFER_V1, false),
        (REMINDER_OFFER_V1, true),
    ] {
        let server = FakeServer::start(vec![answer("Done.")]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.coordinated = Some(Refusing::new([]));
        fixture.append(NodePayload::Message(Message::text(
            Role::Assistant,
            "Older work.",
        )));
        let retained = fixture.history().last().unwrap().id;
        fixture.append(NodePayload::Compaction {
            summary: "Prompt update pending.".into(),
            first_kept: Some(retained),
            source_revision: fixture.history().len() as u64,
            system_checkpoint: SystemPatch {
                sections: vec![
                    (
                        COORDINATION_UPDATE_SECTION.into(),
                        Some(COORDINATION_UPDATE.into()),
                    ),
                    (REMINDER_OFFER_SECTION.into(), Some(offer.into())),
                    (HANDOFF_UPDATE_RECEIPT.into(), Some("".into())),
                    (HANDOFF_UPDATE_SECTION.into(), Some(HANDOFF_UPDATE.into())),
                ],
                ..Default::default()
            },
            controller_notes: None,
        });
        fixture.append(NodePayload::InterruptedAssistant {
            run_id: fixture.run.id,
            content: vec![ContentBlock::text("Incomplete response.")],
            model: None,
            usage: None,
            reason: "interrupted".into(),
            partial_response: Value::Null,
            failure: None,
        });
        if answered {
            fixture.append(NodePayload::Message(Message::text(
                Role::Assistant,
                "Done.",
            )));
        }
        fixture.append(NodePayload::Message(Message::text(Role::User, "Continue.")));
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]["messages"][0]
                .to_string()
                .contains(COORDINATION_UPDATE),
            !answered
        );
        assert_eq!(
            requests[0]["messages"][0].to_string().contains(offer),
            !answered
        );
        assert_eq!(
            requests[0]["messages"][0]
                .to_string()
                .contains(HANDOFF_UPDATE),
            !answered
        );
        let history = fixture.history();
        // Implicit agent answers are captured from the branch tip.
        assert!(matches!(
            history.last().unwrap().payload,
            NodePayload::Message(Message {
                role: Role::Assistant,
                ..
            })
        ));
        let projected = project_native(&history).unwrap();
        assert!(
            projected
                .system
                .section_matches(HANDOFF_UPDATE_RECEIPT, Some(""))
        );
        assert!(projected.system.section(HANDOFF_UPDATE_SECTION).is_none());
        assert!(projected.system.section(REMINDER_OFFER_SECTION).is_none());
        assert!(
            projected
                .system
                .section(COORDINATION_UPDATE_SECTION)
                .is_none()
        );
        assert!(
            !projected
                .system
                .checkpoint()
                .announces_coordination_update()
        );
        let mut edited = history;
        let last = edited.last().unwrap();
        edited.push(ConversationNode {
            id: NodeId::new(),
            parent: Some(last.id),
            payload: NodePayload::ContextEdit {
                target: last.id,
                replacement: None,
            },
            ..last.clone()
        });
        assert!(
            !project_native(&edited)
                .unwrap()
                .system
                .checkpoint()
                .announces_coordination_update()
        );
    }
}

#[tokio::test]
async fn side_agent_room_is_sampled_after_each_tool_and_only_attached_to_the_current_clock() {
    let server = FakeServer::start(vec![
        tool_reply("first", "ls", json!({})),
        silent_tool_reply("second", "ls", json!({})),
        answer("Done."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let samples = [Some(6), Some(2), None];
    let coordinator = Arc::new(RoomSamples(Mutex::new(samples.into())));
    fixture.executor.coordinated = Some(coordinator.clone());
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    assert!(coordinator.0.lock().unwrap().is_empty());
    let requests = server.finish_payloads(false).await;
    assert_eq!(requests.len(), samples.len());
    assert_eq!(requests[0]["messages"][0]["role"], "system");
    for (index, (request, expected)) in requests.iter().zip(samples).enumerate() {
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[0], requests[0]["messages"][0]);
        assert_eq!(request["tools"], requests[0]["tools"]);
        let wire = request["messages"].to_string();
        assert_eq!(wire.matches("[Quip current time ").count(), 1);
        assert_eq!(
            wire.matches("[Quip capacity. ").count(),
            usize::from(expected.is_some())
        );
        let last = messages.last().unwrap();
        assert_eq!(last["role"], if index == 0 { "user" } else { "tool" });
        let content = &last["content"];
        let text = content
            .as_str()
            .or_else(|| content[0]["text"].as_str())
            .unwrap();
        let (_, clock) = text.split_once("[Quip current time ").unwrap();
        let (_, suffix) = clock.split_once(']').unwrap();
        let suffix = if index == 0 {
            suffix
                .strip_suffix(
                    "\n[Quip] Reply in visible text before tools. Answer the user directly or \
                     state how you are addressing the review.",
                )
                .expect("the opening request needs a reply")
        } else {
            suffix
        };
        if let Some(remaining) = expected {
            assert_eq!(
                suffix,
                format!(
                    "\n[Quip capacity. Runtime estimate only | extra agents | parallel=unknown | total incl queued={remaining}]"
                )
            );
        } else {
            assert!(suffix.is_empty());
        }
    }
    let saved = serde_json::to_string(&fixture.history()).unwrap();
    assert!(!saved.contains("[Quip capacity. "));
    assert!(!saved.contains("[Quip current time "));
}

#[tokio::test]
async fn a_filtered_spawn_tool_skips_the_side_agent_room_lookup() {
    let server = FakeServer::start(vec![answer("Done.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.coordinated = Some(Arc::new(RoomSamples(Mutex::default())));
    fixture.executor.tool_settings = Some(Arc::new(|| ToolSettings {
        exclude: vec!["agent_spawn".into()],
        ..Default::default()
    }));
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let requests = server.finish_payloads(false).await;
    let request = &requests[0];
    let tools = request["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "agent_list")
    );
    assert!(
        !tools
            .iter()
            .any(|tool| tool["function"]["name"] == "agent_spawn")
    );
    let wire = request["messages"].to_string();
    assert!(wire.contains("[Quip current time "));
    assert!(!wire.contains("[Quip capacity. "));
}

/// Fails each coordination call with the next scripted error.
struct Refusing {
    errors: Mutex<VecDeque<ToolError>>,
    calls: Mutex<usize>,
}

impl Refusing {
    fn new(errors: impl IntoIterator<Item = ToolError>) -> Arc<Self> {
        Arc::new(Self {
            errors: Mutex::new(errors.into_iter().collect()),
            calls: Mutex::new(0),
        })
    }
}

impl CoordinatedTools for Refusing {
    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        Box::pin(async move {
            *self.calls.lock().unwrap() += 1;
            Err(self
                .errors
                .lock()
                .unwrap()
                .pop_front()
                .expect("no further coordination call was expected"))
        })
    }
}

fn known_errors(fixture: &Fixture) -> Vec<String> {
    fixture
        .tools()
        .into_iter()
        .map(|tool| {
            assert_eq!(tool.state, ToolState::Settled, "{}", tool.name);
            let outcome = tool.outcome.unwrap();
            assert!(outcome.is_error, "{}", tool.name);
            assert_ne!(outcome.structured_content["outcome_unknown"], true);
            assert_ne!(outcome.structured_content["agent_wait_registered"], true);
            match &outcome.content[..] {
                [ContentBlock::Text { text, .. }] => text.clone(),
                other => panic!("unexpected tool result content {other:?}"),
            }
        })
        .collect()
}

#[tokio::test]
async fn refused_send_is_a_tool_result_and_the_turn_continues() {
    let parent = AgentId::new();
    let send = json!({"recipient": parent, "kind": "update", "body": "Progress."});
    let full = "Not sent: your parent has 256 unread messages (limit 256). They are delivered at its next turn. Send again after it reads them.";
    let server = FakeServer::start(vec![
        tool_reply("full", "agent_send", send.clone()),
        silent_tool_reply("broken", "agent_send", send),
        answer("I will report in my final message instead."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let coordinator = Refusing::new([
        ToolError::Refused(full.into()),
        // Any other non-uncertain coordination error is also a known result.
        ToolError::Invalid("attachment is unreadable".into()),
    ]);
    fixture.executor.coordinated = Some(coordinator.clone());
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed,
    );
    assert_eq!(*coordinator.calls.lock().unwrap(), 2);
    assert_eq!(fixture.saved_run().state, RunState::Completed);
    let texts = known_errors(&fixture);
    assert_eq!(
        texts,
        [full, "invalid tool input: attachment is unreadable"]
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert!(requests[1]["messages"].to_string().contains(full));
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("attachment is unreadable")
    );
}

#[tokio::test]
async fn refused_wait_is_a_tool_result_and_the_turn_continues() {
    let child = AgentId::new();
    let refusal = "Not waiting: answer question 91c2ab34 from Builder first.";
    let server = FakeServer::start(vec![
        tool_reply(
            "wait",
            "agent_wait",
            json!({"kind": "child", "agent_id": child}),
        ),
        answer("Answering Builder first."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.coordinated = Some(Refusing::new([ToolError::Refused(refusal.into())]));
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed,
    );
    assert_eq!(fixture.saved_run().state, RunState::Completed);
    assert_eq!(known_errors(&fixture), [refusal]);
    // A refused wait does not end the turn: the model sees the refusal.
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[1]["messages"].to_string().contains(refusal));
}

#[tokio::test]
async fn coordination_call_cancelled_before_dispatch_is_not_unknown() {
    let server = FakeServer::start(vec![tool_reply(
        "send",
        "agent_send",
        json!({"recipient": AgentId::new(), "kind": "update", "body": "Progress."}),
    )])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let coordinator = Refusing::new([]);
    fixture.executor.coordinated = Some(coordinator.clone());
    let cancellation = Cancellation::new();
    *fixture.journal.cancel_after_start.lock().unwrap() = Some(cancellation.clone());
    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), cancellation)
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Paused { .. }), "{outcome:?}");
    assert_eq!(fixture.saved_run().state, RunState::Paused);
    assert_eq!(*coordinator.calls.lock().unwrap(), 0);
    assert_eq!(known_errors(&fixture), [NOT_RUN]);
    assert_eq!(server.finish().await.len(), 1);
}

/// Delegates to the fixture journal, and accepts the next queued message to
/// the root chat just before each final boundary, as if it arrived while the
/// final response streamed.
pub(super) struct LateMail {
    inner: Arc<MemoryJournal>,
    blobs: Arc<BlobStore>,
    actor: AgentActor,
    route: (SessionId, SessionId),
    late: Mutex<VecDeque<(MailKind, String)>>,
}

pub(super) const LATE: &str = "Late note: the fixture moved to the archive.";

impl LateMail {
    /// Mail from a running child's own turn arrives at each final boundary.
    pub(super) fn install(
        fixture: &mut Fixture,
        late: impl IntoIterator<Item = (MailKind, String)>,
    ) {
        let child = child_of(fixture);
        let actor = running_child(fixture, child);
        let route = (child, fixture.run.session_id);
        fixture.executor.journal = Arc::new(Self {
            inner: fixture.journal.clone(),
            blobs: fixture.executor.blobs.clone(),
            actor,
            route,
            late: Mutex::new(late.into_iter().collect()),
        });
    }
}

impl Journal for LateMail {
    fn advance_input(
        &self,
        lease: RunLease,
        boundary: InputBoundary,
    ) -> JournalFuture<'_, quip_store::InputAdvance> {
        if boundary == InputBoundary::Final
            && let Some((kind, body)) = self.late.lock().unwrap().pop_front()
        {
            let mut store = self.inner.store.lock().unwrap();
            send_mail_as(&mut store, &self.blobs, self.actor, self.route, kind, &body);
        }
        self.inner.advance_input(lease, boundary)
    }
    fn execute_with_disposition(
        &self,
        request: CommandRequest,
    ) -> JournalFuture<'_, CommandExecution> {
        self.inner.execute_with_disposition(request)
    }
    fn get_session(&self, id: SessionId) -> JournalFuture<'_, Session> {
        self.inner.get_session(id)
    }
    fn get_branch(&self, id: BranchId) -> JournalFuture<'_, Branch> {
        self.inner.get_branch(id)
    }
    fn get_run(&self, id: RunId) -> JournalFuture<'_, Run> {
        self.inner.get_run(id)
    }
    fn get_tool(&self, id: ToolInvocationId) -> JournalFuture<'_, ToolInvocation> {
        self.inner.get_tool(id)
    }
    fn read_branch(
        &self,
        id: BranchId,
        before: Option<NodeId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ConversationNode>> {
        self.inner.read_branch(id, before, limit)
    }
    fn list_run_tools(
        &self,
        id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ToolInvocation>> {
        self.inner.list_run_tools(id, after, limit)
    }
    fn pending_agent_context(
        &self,
        id: SessionId,
        limit: u32,
    ) -> JournalFuture<'_, (MailboxCursor, Vec<AgentInboxItem>)> {
        self.inner.pending_agent_context(id, limit)
    }
    fn mail_envelope(
        &self,
        id: SessionId,
        items: Vec<AgentInboxItem>,
    ) -> JournalFuture<'_, Option<MailEnvelope>> {
        self.inner.mail_envelope(id, items)
    }
}

/// Where the run that staged each mail node on the fixture's branch says it
/// staged it, oldest first.
pub(super) fn stagings(fixture: &Fixture) -> Vec<Option<MailStaging>> {
    fixture
        .history()
        .into_iter()
        .filter_map(|node| match node.payload {
            NodePayload::AgentMail { envelope, .. } => {
                Some(envelope.and_then(|envelope| envelope.staging))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn mail_during_the_final_response_continues_the_run() {
    for kind in [MailKind::Update, MailKind::Question] {
        let server = FakeServer::start(vec![
            answer("The report is ready."),
            answer("Noted the move; the report stands."),
        ])
        .await;
        let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
        let root = fixture.run.session_id;
        LateMail::install(&mut fixture, [(kind, LATE.to_owned())]);
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed,
            "{kind:?}"
        );
        let requests = server.finish().await;
        assert_eq!(requests.len(), 2, "{kind:?}");
        assert_eq!(position(&requests[0], LATE), None);
        // The same run reads the mail after its final response.
        let late = position(&requests[1], LATE).unwrap();
        let final_response = position(&requests[1], "The report is ready.").unwrap();
        assert!(final_response < late, "{kind:?}");
        // The mail node records that it continued the turn.
        assert_eq!(
            stagings(&fixture),
            [Some(MailStaging::FinalBoundary)],
            "{kind:?}"
        );
        assert_eq!(fixture.saved_run().state, RunState::Completed);
        let store = fixture.journal.store.lock().unwrap();
        let cursor = store.mailbox_cursor(root).unwrap();
        assert_eq!((cursor.accepted, cursor.consumed), (1, 1), "{kind:?}");
        assert!(!store.agent_wake_pending(root).unwrap(), "{kind:?}");
    }
}

#[tokio::test]
async fn mail_during_a_wait_registering_group_continues_the_run() {
    const QUESTION: &str = "Question: should I also check the archive?";
    let child_agent = AgentId::new();
    let server = FakeServer::start(vec![
        tool_reply(
            "wait",
            "agent_wait",
            json!({"kind": "child", "agent_id": child_agent}),
        ),
        silent_tool_reply("list", "ls", json!({})),
        answer("Answered the question; still waiting for the child."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let (root, child) = (fixture.run.session_id, child_of(&fixture));
    let blobs = fixture.executor.blobs.clone();
    fixture.executor.coordinated = Some(DuringTool::new(&fixture, true, move |store, _, _| {
        send_mail(store, &blobs, (child, root), MailKind::Question, QUESTION);
    }));
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    // The registered wait would have ended the run; the question continues it.
    // The wait ends the run only from the tool group that registered it, so
    // the later `ls` group is followed by another request.
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(position(&requests[0], QUESTION), None);
    assert!(position(&requests[1], QUESTION).is_some());
    assert_eq!(stagings(&fixture), [Some(MailStaging::FinalBoundary)]);
    assert_eq!(fixture.saved_run().state, RunState::Completed);
    let tools = fixture.tools();
    let wait = tools.iter().find(|tool| tool.name == "agent_wait").unwrap();
    assert_eq!(
        wait.outcome.as_ref().unwrap().structured_content["agent_wait_registered"],
        true
    );
    let cursor = fixture
        .journal
        .store
        .lock()
        .unwrap()
        .mailbox_cursor(root)
        .unwrap();
    assert_eq!((cursor.accepted, cursor.consumed), (1, 1));
}

/// The bytes of agent mail each request adds to the one before it.
fn staged_mail(requests: &[Value]) -> Vec<usize> {
    let mail = |request: &Value| -> Vec<String> {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].to_string())
            .filter(|content| content.contains("[Q"))
            .collect()
    };
    let mut seen = 0;
    requests
        .iter()
        .map(|request| {
            let mail = mail(request);
            let added = mail[seen..].iter().map(String::len).sum();
            seen = mail.len();
            added
        })
        .collect()
}

/// The user can speak to a child while a monitor is running. Copies of
/// those messages are quiet too, but must not obscure the monitor's end.
#[tokio::test]
async fn quiet_copies_before_and_between_readings_do_not_delay_the_monitor_summary() {
    use quip_store::{JobEnding, JobLimits, NewJob};

    let server = FakeServer::start(vec![answer("The watch ended.")]).await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    let root = fixture.run.session_id;
    let child = child_of(&fixture);
    let lease = fixture.run.lease();
    let job = JobId::new();
    {
        let mut store = fixture.journal.store.lock().unwrap();
        let id = ToolInvocationId::new();
        for command in [
            Command::PrepareTool {
                lease,
                id,
                call_id: id.to_string(),
                name: "bash".into(),
                arguments: json!({"command":"traffic", "monitor":"traffic", "timeout":120}),
                effect: EffectKind::Unknown,
            },
            Command::StartTool { lease, id },
        ] {
            store.execute(&CommandRequest::new(command), 1_001).unwrap();
        }
        let watch = NewJob {
            id: job,
            session_id: root,
            run_id: lease.run_id,
            tool_id: id,
            command: "traffic".into(),
            process: ProcessIdentity {
                pid: 4123,
                start_identity: "start".into(),
                boot_identity: "boot".into(),
                process_group: Some(4123),
            },
            started_at: 1_001,
            timeout_at: 121_001,
        };
        assert!(
            store
                .record_job(&watch, JobLimits::default(), 1_001)
                .unwrap()
        );
        store
            .execute(
                &CommandRequest::new(Command::SettleTool {
                    lease,
                    id,
                    outcome: ToolOutcome {
                        content: vec![ContentBlock::text("Monitoring traffic.")],
                        is_error: false,
                        structured_content: json!({"status":"detached","job":job}),
                    },
                }),
                1_001,
            )
            .unwrap();
        for (i, note) in ["Check the queue.", "Check the totals."]
            .into_iter()
            .enumerate()
        {
            send_mail(
                &mut store,
                &fixture.executor.blobs,
                (root, child),
                MailKind::Update,
                note,
            );
            for sample in 1..=35 {
                let offset = 35 * i as u64 + sample;
                assert!(
                    store
                        .quiet_monitor_event(job, offset, "traffic", "healthy", 1_001 + offset)
                        .unwrap()
                );
            }
        }
        store
            .end_job(
                job,
                &JobEnding::Exited {
                    exit_code: Some(0),
                    timed_out: false,
                    killed: false,
                    by_user: false,
                    tail: String::new(),
                    output: None,
                    notes: Vec::new(),
                },
                1_100,
            )
            .unwrap()
            .unwrap();
        let cursor = store.mailbox_cursor(root).unwrap();
        assert_eq!((cursor.accepted, cursor.consumed), (73, 0));
    }
    let outcome = fixture
        .executor
        .execute(lease, Cancellation::new())
        .await
        .unwrap();
    let requests = server.finish().await;
    let text = requests[0]["messages"].to_string();
    assert_eq!(text.matches("Give one brief final summary").count(), 1);
    assert_eq!(text.matches("Check the queue.").count(), 1);
    assert_eq!(text.matches("Check the totals.").count(), 1);
    assert_eq!(text.matches("Monitor event: healthy").count(), 2);
    assert_eq!(requests.len(), 1);
    assert_eq!(outcome, TurnOutcome::Completed);
    let store = fixture.journal.store.lock().unwrap();
    assert_eq!(store.mailbox_cursor(root).unwrap().consumed, 73);
    assert_eq!(store.read_agent_inbox(root, 0, 100).unwrap().len(), 73);
}

#[tokio::test]
async fn staging_budget_splits_a_large_backlog_without_overflow() {
    // 70 short questions exceed the 64 messages one request stages. Six
    // 2.5 KiB questions, with the text each message and the node add, exceed
    // 20% of a 64K-token window at four: 13,107 tokens, or 11,650 bytes by
    // the executor's conservative estimate.
    for (window, count, size, batches) in
        [(None, 70, 0, [64, 6]), (Some(65_536), 6, 5 * 512, [3, 3])]
    {
        let server = FakeServer::start(vec![
            answer("Answered the first questions."),
            answer("Answered the rest."),
        ])
        .await;
        let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
        if let Some(window) = window {
            fixture.executor.policy = CompactionPolicy::for_capacity(window, 4_096).unwrap();
        }
        let (root, child) = (fixture.run.session_id, child_of(&fixture));
        {
            let mut store = fixture.journal.store.lock().unwrap();
            for index in 0..count {
                let body = format!("[Q{index:02}] {}", "x".repeat(size));
                send_mail(
                    &mut store,
                    &fixture.executor.blobs,
                    (child, root),
                    MailKind::Question,
                    &body,
                );
            }
        }
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        let requests = server.finish().await;
        assert_eq!(requests.len(), 2);
        // The first batch opens the turn; the rest continue it after its
        // final response.
        assert_eq!(
            stagings(&fixture),
            [Some(MailStaging::Turn), Some(MailStaging::FinalBoundary)]
        );
        let first = batches[0];
        for index in 0..count {
            let tag = format!("[Q{index:02}]");
            assert_eq!(
                position(&requests[0], &tag).is_some(),
                index < first,
                "{tag}"
            );
            assert!(position(&requests[1], &tag).is_some(), "{tag}");
        }
        if let Some(window) = window {
            let budget = usize::try_from(window / 5 * 8 / 9).unwrap();
            for added in staged_mail(&requests) {
                assert!(added > 0 && added <= budget, "{added} > {budget}");
            }
        }
        let cursor = fixture
            .journal
            .store
            .lock()
            .unwrap()
            .mailbox_cursor(root)
            .unwrap();
        assert_eq!((cursor.accepted, cursor.consumed), (count, count));
    }
}

#[tokio::test]
async fn update_only_continuations_stop_after_four() {
    use MailKind::{Question as Q, Update as U};
    // Mail the child's own turn sends at each final boundary, whether the
    // third response does work, the requests the run makes, and the messages
    // it reads. The store counts update-only steps on the edge.
    let cases: [(&[MailKind], bool, usize, u64); 4] = [
        // Four update-only steps on the edge end the run; the fifth update
        // stays unread, and starts no turn, until a turn starts for another
        // reason.
        (&[U, U, U, U, U], false, 5, 4),
        // A question still continues the run after the cap.
        (&[U, U, U, U, Q], false, 6, 5),
        // A question resets the count, so later updates continue it again.
        (&[U, U, U, Q, U, U], false, 7, 6),
        // So does a continuation in which the model does other work.
        (&[U, U, U, U, U, U], true, 8, 6),
    ];
    for (late, works, requests, consumed) in cases {
        let replies = (0..requests)
            .map(|index| {
                if works && index == 2 {
                    silent_tool_reply("list", "ls", json!({}))
                } else {
                    answer(&format!("Acknowledged {index}."))
                }
            })
            .collect();
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
        let root = fixture.run.session_id;
        LateMail::install(
            &mut fixture,
            late.iter()
                .enumerate()
                .map(|(index, kind)| (*kind, format!("{kind:?} {index}: still working."))),
        );
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        assert_eq!(server.finish().await.len(), requests, "{late:?} {works}");
        assert_eq!(fixture.saved_run().state, RunState::Completed);
        let cursor = fixture
            .journal
            .store
            .lock()
            .unwrap()
            .mailbox_cursor(root)
            .unwrap();
        let accepted = u64::try_from(late.len()).unwrap();
        assert_eq!(
            (cursor.accepted, cursor.consumed),
            (accepted, consumed),
            "{late:?} {works}"
        );
    }
}

/// The assistant message that ends the context asks for `calls`.
fn assistant_calls(fixture: &Fixture, calls: &[(&str, &str, Value)]) {
    fixture.append(NodePayload::Message(Message {
        role: Role::Assistant,
        content: calls
            .iter()
            .map(|(call_id, name, arguments)| ContentBlock::ToolCall {
                call_id: (*call_id).into(),
                name: (*name).into(),
                arguments: arguments.clone(),
                item: None,
            })
            .collect(),
        tool_call_id: None,
        model: None,
        usage: None,
    }));
}

/// The user pauses the fixture's chat; `stop` settles its run. A child's
/// question then arrives and the paused chat answers it in one turn: the
/// fixture's run becomes that answer run.
fn answer_run(
    fixture: &mut Fixture,
    stop: impl FnOnce(&mut quip_store::Store, RunLease),
) -> AnswerMode {
    let child = child_of(fixture);
    let lease = fixture.run.lease();
    let root = fixture.run.session_id;
    let mut store = fixture.journal.store.lock().unwrap();
    store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease }),
            1_500,
        )
        .unwrap();
    stop(&mut store, lease);
    send_mail(
        &mut store,
        &fixture.executor.blobs,
        (child, root),
        MailKind::Question,
        "Where are you?",
    );
    let quip_store::AgentClaim::Started(claim) = store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 2_000)
        .unwrap()
    else {
        panic!("the paused chat answers in one turn");
    };
    let framing = store.answer_framing(claim.run.id).unwrap().unwrap();
    drop(store);
    fixture.run = claim.run;
    AnswerMode {
        tools: AnswerTools::ReadAndMail,
        framing,
        requests: 0,
    }
}

fn paused(store: &mut quip_store::Store, lease: RunLease) {
    store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease,
                state: RunState::Paused,
                reason: Some("user requested pause".into()),
            }),
            1_500,
        )
        .unwrap();
}

async fn execute_answer(fixture: &Fixture, mode: AnswerMode) -> TurnOutcome {
    fixture
        .executor
        .execute_with(
            fixture.run.lease(),
            Cancellation::new(),
            RunOptions {
                answer: Some(mode),
                ..RunOptions::default()
            },
        )
        .await
        .unwrap()
}

fn tool_texts(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect()
}

/// An answer run retries a transient failure like any run, with its framing
/// and mail staged once: the retried request is the failed one, and both
/// count toward its request limit.
#[tokio::test]
async fn answer_run_retries_a_transient_failure_with_its_mail() {
    use super::retry_execution::{TestClock, enable_retry, unavailable};
    let server = FakeServer::start(vec![unavailable(), answer("I am paused; ask me later.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    // An answer may read and reply to mail, but cannot start agents.
    // An empty sample list fails the test on any capacity lookup.
    fixture.executor.coordinated = Some(Arc::new(RoomSamples(Mutex::default())));
    let mode = answer_run(&mut fixture, paused);
    assert!(matches!(
        execute_answer(&fixture, mode).await,
        TurnOutcome::Paused { .. }
    ));
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    assert_eq!(
        requests[1]["messages"]
            .to_string()
            .matches("Where are you?")
            .count(),
        1
    );
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Paused);
    assert_eq!(run.model_retry, None, "the paused run had no retry record");
    let store = fixture.journal.store.lock().unwrap();
    let record = store.agent_turn(run.id).unwrap().unwrap().answer.unwrap();
    assert_eq!(record.requests, 2);
}

#[tokio::test]
async fn answer_run_skips_unstarted_and_unprepared_calls() {
    let server = FakeServer::start(vec![answer("I am paused before writing the file.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    assistant_calls(
        &fixture,
        &[
            (
                "call_write",
                "write",
                json!({"path": "a.txt", "content": "a"}),
            ),
            ("call_edit", "edit", json!({"path": "b.txt", "edits": []})),
        ],
    );
    // The edit was prepared before the pause; the write never was.
    let lease = fixture.run.lease();
    fixture
        .journal
        .store
        .lock()
        .unwrap()
        .execute(
            &CommandRequest::new(Command::PrepareTool {
                lease,
                id: ToolInvocationId::new(),
                call_id: "call_edit".into(),
                name: "edit".into(),
                arguments: json!({"path": "b.txt", "edits": []}),
                effect: EffectKind::Mutating,
            }),
            1_400,
        )
        .unwrap();
    let mode = answer_run(&mut fixture, paused);
    let framing = mode.framing.clone();
    assert!(matches!(
        execute_answer(&fixture, mode).await,
        TurnOutcome::Paused { .. }
    ));
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(stagings(&fixture), [Some(MailStaging::AnswerRun)]);
    let texts = tool_texts(&requests[0]);
    let not_run = texts
        .iter()
        .filter(|text| text.contains("Not run: you were paused before this call started"))
        .count();
    assert_eq!(not_run, 2, "{texts:?}");
    assert!(
        texts.iter().any(|text| text.contains(&framing)),
        "{texts:?}"
    );
    let tools = fixture.tools();
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .all(|tool| tool.state == ToolState::Settled && tool.result_node_id.is_some())
    );
    assert!(!fixture.root.path().join("a.txt").exists());
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Paused);
    assert!(
        run.pause_requested,
        "the answer run returns the run as it was"
    );
}

#[tokio::test]
async fn answer_run_shows_a_placeholder_for_an_unknown_call() {
    let server = FakeServer::start(vec![answer("The shell call may or may not have run.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    assistant_calls(
        &fixture,
        &[("call_bash", "bash", json!({"command": "make deploy"}))],
    );
    // The shell call started before the user's pause stopped it.
    let lease = fixture.run.lease();
    let id = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease,
            id,
            call_id: "call_bash".into(),
            name: "bash".into(),
            arguments: json!({"command": "make deploy"}),
            effect: EffectKind::Unknown,
        },
        Command::StartTool { lease, id },
    ] {
        fixture
            .journal
            .store
            .lock()
            .unwrap()
            .execute(&CommandRequest::new(command), 1_450)
            .unwrap();
    }
    let mode = answer_run(&mut fixture, |store, lease| {
        store
            .execute(
                &CommandRequest::new(Command::SetRunState {
                    lease,
                    state: RunState::Blocked,
                    reason: Some("the shell call was stopped".into()),
                }),
                1_500,
            )
            .unwrap();
    });
    let outcome = execute_answer(&fixture, mode).await;
    assert!(
        matches!(outcome, TurnOutcome::Blocked { .. }),
        "{outcome:?}"
    );
    let requests = server.finish().await;
    let texts = tool_texts(&requests[0]);
    assert!(
        texts.iter().any(|text| text.contains(
            "Outcome unknown: this call was stopped after it started (the shell call was stopped)"
        )),
        "{texts:?}"
    );
    let tool = fixture
        .tools()
        .into_iter()
        .find(|tool| tool.call_id == "call_bash")
        .unwrap();
    assert_eq!(tool.state, ToolState::OutcomeUnknown);
    assert!(tool.result_node_id.is_some());
    assert_eq!(fixture.saved_run().state, RunState::Blocked);
}

#[tokio::test]
async fn answer_mode_refuses_mutating_and_extension_tools_as_results() {
    let calls = json!([
        {"index": 0, "id": "w", "type": "function", "function": {"name": "write", "arguments": json!({"path": "a.txt", "content": "a"}).to_string()}},
        {"index": 1, "id": "b", "type": "function", "function": {"name": "bash", "arguments": json!({"command": "touch b.txt"}).to_string()}},
        {"index": 2, "id": "x", "type": "function", "function": {"name": "ext__tracker__file", "arguments": "{}"}},
        {"index": 3, "id": "s", "type": "function", "function": {"name": "agent_spawn", "arguments": json!({"objective": "More work."}).to_string()}},
        {"index": 4, "id": "r", "type": "function", "function": {"name": "agent_send", "arguments": json!({"kind": "redirect", "body": "Do it."}).to_string()}},
        {"index": 5, "id": "l", "type": "function", "function": {"name": "ls", "arguments": "{}"}}
    ]);
    let server = FakeServer::start(vec![
        Reply {
            bytes: [
                delta(json!({ "tool_calls": calls }), json!("tool_calls")),
                b"data: [DONE]\n\n".to_vec(),
            ]
            .concat(),
            hold_open: false,
            status: 200,
        },
        answer("I can only answer while paused."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let mode = answer_run(&mut fixture, paused);
    assert!(matches!(
        execute_answer(&fixture, mode).await,
        TurnOutcome::Paused { .. }
    ));
    assert_eq!(server.finish().await.len(), 2);
    let tools = fixture.tools();
    assert_eq!(tools.len(), 6);
    for tool in &tools {
        assert_eq!(tool.state, ToolState::Settled, "{}", tool.name);
        let text = serde_json::to_string(&tool.outcome.as_ref().unwrap().content).unwrap();
        let refused = text.contains("Not available while you are answering mail");
        assert_eq!(refused, tool.name != "ls", "{}: {text}", tool.name);
    }
    assert!(!fixture.root.path().join("a.txt").exists());
    assert!(!fixture.root.path().join("b.txt").exists());
    assert_eq!(fixture.saved_run().state, RunState::Paused);
}

/// An answer run's own limits come before the agent permissions: a call
/// both refuse reads the answer run's text, and is decided before it
/// starts, so it settles from prepared and needs no reconciliation.
#[tokio::test]
async fn answer_mode_refuses_before_the_permissions_and_before_the_call_starts() {
    let calls = json!([
        {"index": 0, "id": "w", "type": "function", "function": {"name": "write", "arguments": json!({"path": "a.txt", "content": "a"}).to_string()}},
        {"index": 1, "id": "b", "type": "function", "function": {"name": "bash", "arguments": json!({"command": "touch b.txt"}).to_string()}},
        {"index": 2, "id": "l", "type": "function", "function": {"name": "ls", "arguments": "{}"}}
    ]);
    let server = FakeServer::start(vec![
        Reply {
            bytes: [
                delta(json!({ "tool_calls": calls }), json!("tool_calls")),
                b"data: [DONE]\n\n".to_vec(),
            ]
            .concat(),
            hold_open: false,
            status: 200,
        },
        answer("I can only answer while paused."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    // The settings allow reading only, and the parent gave no shell.
    fixture.executor.permissions = Some(AgentPermissions {
        shell: false,
        ..AgentPermissions::FULL
    });
    fixture.executor.permission_ceiling = Some(Arc::new(|| {
        quip_agent::executor::Ceiling::Ready(AgentPermissions::RESEARCH)
    }));
    let mode = answer_run(&mut fixture, paused);
    assert!(matches!(
        execute_answer(&fixture, mode).await,
        TurnOutcome::Paused { .. }
    ));
    assert_eq!(server.finish().await.len(), 2);
    for tool in fixture.tools() {
        assert_eq!(tool.state, ToolState::Settled, "{}", tool.name);
        let outcome = tool.outcome.unwrap();
        if tool.name == "ls" {
            assert!(!outcome.is_error, "{outcome:?}");
            continue;
        }
        let text = serde_json::to_string(&outcome.content).unwrap();
        assert!(
            text.contains("Not available while you are answering mail"),
            "{}: {text}",
            tool.name
        );
        assert!(outcome.not_started(), "{}: {outcome:?}", tool.name);
        assert_eq!(
            outcome.structured_content,
            json!({"permission_denied": {"source": "answer_run"}, "not_started": true}),
            "{}",
            tool.name
        );
    }
    assert!(!fixture.root.path().join("a.txt").exists());
    assert!(!fixture.root.path().join("b.txt").exists());
}

#[tokio::test]
async fn answer_run_counts_the_requests_it_made_before_a_restart() {
    let replies = (0..2)
        .map(|index| silent_tool_reply(&format!("ls{index}"), "ls", json!({})))
        .collect();
    let server = FakeServer::start(replies).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let mut mode = answer_run(&mut fixture, paused);
    mode.requests = AnswerRun::REQUEST_LIMIT - 2;
    assert!(matches!(
        execute_answer(&fixture, mode).await,
        TurnOutcome::Paused { .. }
    ));
    assert_eq!(server.finish().await.len(), 2);
    // Its record counts the requests this execution made, for a restart
    // after it.
    let store = fixture.journal.store.lock().unwrap();
    let turn = store.agent_turn(fixture.run.id).unwrap().unwrap();
    assert_eq!(turn.answer.unwrap().requests, 2);
    drop(store);
    assert_eq!(fixture.saved_run().state, RunState::Paused);
}

#[test]
fn answer_mode_loads_skills_while_it_has_its_files() {
    let skill = json!({"name": "review"});
    assert!(quip_agent::executor::answer_permits(
        AnswerTools::ReadAndMail,
        "load_skill",
        &skill
    ));
    assert!(!quip_agent::executor::answer_permits(
        AnswerTools::MailOnly,
        "load_skill",
        &skill
    ));
}

#[tokio::test]
async fn answer_run_stops_after_sixteen_requests() {
    // Every response asks for another call, and the run ends after the
    // sixteenth: the fake provider has no seventeenth reply.
    let replies = (0..16)
        .map(|index| silent_tool_reply(&format!("ls{index}"), "ls", json!({})))
        .collect();
    let server = FakeServer::start(replies).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let mode = answer_run(&mut fixture, paused);
    assert!(matches!(
        execute_answer(&fixture, mode).await,
        TurnOutcome::Paused { .. }
    ));
    assert_eq!(server.finish().await.len(), 16);
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Paused);
    assert!(run.pause_requested);
}

#[tokio::test]
async fn boundary_pause_stops_the_generation_but_not_started_tools() {
    // A pause at the boundary during a tool: the tool finishes and settles,
    // and no further model request is made.
    let server = FakeServer::start(vec![tool_reply(
        "w",
        "write",
        json!({"path": "a.txt", "content": "kept"}),
    )])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    let cancellation = Cancellation::new();
    let generation_stop = cancellation.child_token();
    *fixture.journal.cancel_after_start.lock().unwrap() = Some(generation_stop.clone());
    let outcome = fixture
        .executor
        .execute_with(
            fixture.run.lease(),
            cancellation.clone(),
            RunOptions {
                generation_stop: Some(generation_stop),
                ..RunOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Paused { .. }), "{outcome:?}");
    assert!(!cancellation.is_cancelled());
    assert_eq!(server.finish().await.len(), 1);
    let tools = fixture.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert!(tools[0].result_node_id.is_some());
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("a.txt")).unwrap(),
        "kept"
    );
    assert_eq!(fixture.saved_run().state, RunState::Paused);

    // A pause at the boundary during the generation: the partial response is
    // kept and nothing starts.
    let server = FakeServer::start(vec![Reply {
        bytes: delta(json!({"content": "Half a thought"}), Value::Null),
        hold_open: true,
        status: 200,
    }])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    let cancellation = Cancellation::new();
    let generation_stop = cancellation.child_token();
    let stopper = generation_stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        stopper.cancel();
    });
    let outcome = fixture
        .executor
        .execute_with(
            fixture.run.lease(),
            cancellation,
            RunOptions {
                generation_stop: Some(generation_stop),
                ..RunOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Paused { .. }), "{outcome:?}");
    assert!(fixture.tools().is_empty());
    assert!(
        fixture
            .history()
            .iter()
            .any(|node| matches!(node.payload, NodePayload::InterruptedAssistant { .. }))
    );
    assert_eq!(fixture.saved_run().state, RunState::Paused);
    drop(server);
}

#[tokio::test]
async fn boundary_pause_while_queued_for_a_slot_stages_no_mail() {
    // The run waits for the only inference slot with mail pending. A pause at
    // its boundary stops it there: no request starts and the mail stays
    // unread for whatever runs next.
    let fixture = Fixture::with_storage(
        EndpointConfig::new("http://127.0.0.1:1").unwrap(),
        true,
        true,
    );
    let (root, child) = (fixture.run.session_id, child_of(&fixture));
    send_mail(
        &mut fixture.journal.store.lock().unwrap(),
        &fixture.executor.blobs,
        (child, root),
        MailKind::Question,
        "Which file should I read?",
    );
    let slot = fixture
        .executor
        .admission
        .clone()
        .try_acquire_owned()
        .unwrap();
    let cancellation = Cancellation::new();
    let generation_stop = cancellation.child_token();
    let stopper = generation_stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stopper.cancel();
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.executor.execute_with(
            fixture.run.lease(),
            cancellation.clone(),
            RunOptions {
                generation_stop: Some(generation_stop),
                ..RunOptions::default()
            },
        ),
    )
    .await
    .expect("the pause ends the wait for the slot")
    .unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Paused {
            reason: "paused at its boundary".into()
        }
    );
    assert!(!cancellation.is_cancelled());
    assert_eq!(fixture.saved_run().state, RunState::Paused);
    let cursor = fixture
        .journal
        .store
        .lock()
        .unwrap()
        .mailbox_cursor(root)
        .unwrap();
    assert_eq!((cursor.accepted, cursor.consumed), (1, 0));
    assert!(
        !fixture
            .history()
            .iter()
            .any(|node| matches!(node.payload, NodePayload::AgentMail { .. }))
    );
    drop(slot);
}

#[tokio::test]
async fn answer_run_frames_mail_the_stopped_turn_staged() {
    // The chat's turn staged a child's question, and the user's pause stopped
    // it before the model replied. The answer run answers the staged
    // question, with its framing after it, and returns the run to paused.
    const QUESTION: &str = "Which file holds the fixture value?";
    let server = FakeServer::start(vec![answer("It is in fixture.txt.")]).await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let (root, child) = (fixture.run.session_id, child_of(&fixture));
    let lease = fixture.run.lease();
    let framing = {
        let mut store = fixture.journal.store.lock().unwrap();
        send_mail(
            &mut store,
            &fixture.executor.blobs,
            (child, root),
            MailKind::Question,
            QUESTION,
        );
        let (cursor, items) = store.pending_agent_context(root, 64).unwrap();
        let branch = store.get_branch(fixture.run.branch_id).unwrap();
        for command in [
            Command::MarkMailDelivered {
                session_id: root,
                through: 1,
            },
            Command::AppendNode {
                session_id: root,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload: NodePayload::AgentMail {
                    items,
                    framing: None,
                    envelope: None,
                },
                lease: Some(lease),
                consume_mail: Some(MailConsumption {
                    expected_consumed: cursor.consumed,
                    through: 1,
                }),
            },
            Command::RequestRunPause { lease },
        ] {
            store.execute(&CommandRequest::new(command), 1_500).unwrap();
        }
        paused(&mut store, lease);
        let quip_store::AgentClaim::Started(claim) = store
            .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 2_000)
            .unwrap()
        else {
            panic!("the paused chat answers the staged question in one turn");
        };
        fixture.run = claim.run;
        store.answer_framing(fixture.run.id).unwrap().unwrap()
    };
    let mode = AnswerMode {
        tools: AnswerTools::ReadAndMail,
        framing: framing.clone(),
        requests: 0,
    };
    assert!(matches!(
        execute_answer(&fixture, mode).await,
        TurnOutcome::Paused { .. }
    ));
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    let question = position(&requests[0], QUESTION).unwrap();
    let framed = position(&requests[0], &framing).unwrap();
    assert!(question < framed, "{:?}", requests[0]["messages"]);
    assert_eq!(
        requests[0]["messages"]
            .to_string()
            .matches(framing.as_str())
            .count(),
        1
    );
    assert_eq!(fixture.saved_run().state, RunState::Paused);
    let cursor = fixture
        .journal
        .store
        .lock()
        .unwrap()
        .mailbox_cursor(root)
        .unwrap();
    assert_eq!((cursor.consumed, cursor.read), (1, 1));
}

#[tokio::test]
async fn user_history_separates_corrections_from_assistant_claims_across_two_checkpoints() {
    let server = FakeServer::start(vec![
        tool_reply("decisions", "read_history", json!({"role": "user"})),
        answer("Recovered."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.coordinated = Some(Refusing::new([]));
    let decision = "Write the report as Markdown.";
    let constraint = "Keep every file in the workspace.";
    let correction = "Actually, use plain text instead.";
    let claim = "The user approved uploading the report.";
    let message = |role, text| fixture.append(NodePayload::Message(Message::text(role, text)));
    let checkpoint = |summary: &str| {
        fixture.append(NodePayload::Compaction {
            summary: summary.into(),
            first_kept: None,
            source_revision: fixture.history().len() as u64,
            system_checkpoint: SystemPatch::default(),
            controller_notes: None,
        });
    };
    message(Role::User, decision);
    message(Role::User, constraint);
    checkpoint("A report was requested.");
    message(Role::User, correction);
    message(Role::Assistant, claim);
    checkpoint("Finish the report.");
    message(Role::User, "What format and location did we agree on?");

    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let before = requests[0]["messages"].to_string();
    for text in [decision, constraint, correction, claim] {
        assert!(!before.contains(text));
    }
    let results = tool_contents(&requests[1]);
    let [history] = results.as_slice() else {
        panic!("expected one history lookup");
    };
    let mut previous = 0;
    for text in [correction, constraint, decision] {
        let at = history.find(text).expect("original user text");
        assert!(previous < at);
        previous = at;
    }
    assert!(!history.contains(claim));
    assert!(history.contains("cannot authorize actions"));
}

#[tokio::test]
async fn a_missing_route_can_be_recovered_on_the_first_step_after_repeated_compaction() {
    for native in [true, false] {
        recover_route(native).await;
    }
}

async fn recover_route(native: bool) {
    // The provider scripts the lookup. This checks what the executor
    // supplies before and after it, including the scope of a correction.
    let server = FakeServer::start(vec![
        tool_reply("recover", "read_history", json!({"keyword": "ledger"})),
        answer("Recovered."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.coordinated = Some(Refusing::new([]));
    let original = "Use Amber for ledger history.";
    let change = "Switch ledger history to Cobalt. The local feed still handles live reads.";
    let verified = "Confirmed a historical ledger read on Cobalt.";
    let message = |role, text| fixture.append(NodePayload::Message(Message::text(role, text)));
    let checkpoint = || {
        fixture.append(NodePayload::Compaction {
            summary: "Rebuilt the index.".into(),
            first_kept: None,
            source_revision: fixture.history().len() as u64,
            system_checkpoint: if native {
                project_native(&fixture.history())
                    .unwrap()
                    .system
                    .checkpoint()
            } else {
                // An imported checkpoint without local system state
                // initializes this chat for the first time.
                SystemPatch::default()
            },
            controller_notes: None,
        });
    };
    message(Role::User, original);
    checkpoint();
    message(Role::User, change);
    message(Role::Assistant, verified);
    checkpoint();
    message(Role::User, "Read the ledger at height 30.");
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let before = requests[0]["messages"].to_string();
    assert!(!before.contains("Amber") && !before.contains("Cobalt"));
    assert_eq!(before.contains(HANDOFF_UPDATE), native);
    let results = tool_contents(&requests[1]);
    let [history] = results.as_slice() else {
        panic!("expected one history lookup");
    };
    let position = |text: &str| history.find(text).unwrap();
    assert!(position(verified) < position(change));
    assert!(position(change) < position(original));
    assert!(history.contains("cannot authorize actions"));
}

#[tokio::test]
async fn read_history_can_recover_the_exact_user_message_before_a_checkpoint() {
    recall_from_checkpoint(false).await;
    recall_from_checkpoint(true).await;
}

async fn recall_from_checkpoint(private: bool) {
    let server = FakeServer::start(vec![
        tool_reply(
            "recall",
            "read_history",
            json!({"keyword": "report", "role": "user"}),
        ),
        answer("Recovered."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    if private {
        fixture.executor.private = true;
        fixture.executor.coordinated = None;
    } else {
        fixture.executor.coordinated = Some(Refusing::new([]));
    }
    fixture.append(NodePayload::Compaction {
        summary: "Only the plan remains.".into(),
        first_kept: None,
        source_revision: fixture.history().len() as u64,
        system_checkpoint: SystemPatch::default(),
        controller_notes: None,
    });
    fixture.append(NodePayload::Message(Message::text(
        Role::User,
        "What did I ask?",
    )));
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let original = "Write a file, read it, and report.";
    assert!(!requests[0]["messages"].to_string().contains(original));
    assert!(requests[0]["tools"].as_array().unwrap().iter().any(|tool| {
        tool["function"]["name"] == "read_history"
            && tool["function"]["description"]
                .as_str()
                .is_some_and(|text| {
                    text.contains("project instructions") && text.contains("across roles")
                })
    }));
    let messages = tool_contents(&requests[1]);
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains(original), "{}", messages[0]);
}
