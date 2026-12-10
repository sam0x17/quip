use super::*;
use quip_agent::executor::{
    CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools,
};
use quip_tools::ToolResult;

struct RecordingWait {
    lease: RunLease,
    child: AgentId,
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
            assert!(
                matches!(call, CoordinatedCall::Wait(AgentWait::Child { agent_id }) if agent_id == self.child)
            );
            self.calls.lock().unwrap().push(invocation);
            let mut result = ToolResult::text("Recorded a dependency on the child.");
            result.structured_content = json!({"details": "x".repeat(33 * 1024)});
            Ok(CoordinatedResult {
                result,
                waiting: true,
            })
        })
    }
}

#[tokio::test]
async fn wait_finishes_the_tool_group_without_another_model_request() {
    let child = AgentId::new();
    let server = FakeServer::start(vec![Reply {
        bytes: [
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
        child,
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
            child,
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
        tool_reply(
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
        child: AgentId::new(),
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
