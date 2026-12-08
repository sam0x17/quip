use super::*;
use quip_store::{AgentActor, AgentPolicy};

#[tokio::test]
async fn agent_mail_consumption_and_its_projection_survive_a_failed_request_and_reopen() {
    let server = FakeServer::start(vec![
        Reply {
            bytes: br#"{"error":{"message":"fixture rejected the request"}}"#.to_vec(),
            hold_open: false,
            status: 400,
        },
        answer("I received the result."),
    ])
    .await;
    let fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let parent = fixture.run.session_id;
    let branch = fixture.run.branch_id;
    let child = SessionId::new();
    let child_branch = BranchId::new();
    let policy = AgentPolicy::new("fixture-qwen".into());
    let body = "The local fixture has answer λ.";
    let (position, command) = {
        let mut store = fixture.journal.store.lock().unwrap();
        let mut agent_op = |actor, command| {
            store
                .execute_agent(
                    &AgentRequest {
                        id: CommandId::new(),
                        command,
                    },
                    actor,
                    &policy,
                    &fixture.executor.blobs,
                    1_001,
                )
                .unwrap()
                .outcome
                .result
        };
        let AgentCommandResult::Agent(child_record) = agent_op(
            AgentActor::User,
            AgentCommand::Spawn(Box::new(SpawnAgent {
                id: child,
                parent_id: parent,
                branch_id: child_branch,
                parent_goal: None,
                name: "Research child".into(),
                objective: "Read the local fixture.".into(),
                model: None,
                permissions: AgentPermissions {
                    files: AgentFileAccess::Read,
                    shell: false,
                    browser: false,
                    spawn: false,
                },
                workspace: AgentWorkspace::Research,
            })),
        ) else {
            panic!("spawn omitted the child identity");
        };
        agent_op(
            AgentActor::Controller,
            AgentCommand::Update {
                id: child,
                expected_revision: child_record.revision,
                state: AgentState::Running,
                reason: None,
                result: None,
            },
        );
        let child_run = store
            .execute(
                &CommandRequest::new(Command::BeginRun {
                    id: RunId::new(),
                    session_id: child,
                    branch_id: child_branch,
                }),
                1_001,
            )
            .unwrap();
        let CommandResult::Run(child_run) = child_run.result else {
            panic!("begin omitted its lease");
        };
        let id = MailId::new();
        let result = store
            .execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::SendMail(Box::new(AgentMail {
                        id,
                        from: child,
                        to: parent,
                        reply_to: None,
                        kind: MailKind::Result,
                        body: body.into(),
                        attachments: Vec::new(),
                    })),
                },
                AgentActor::Session {
                    id: child,
                    lease: child_run.lease(),
                },
                &policy,
                &fixture.executor.blobs,
                1_002,
            )
            .unwrap();
        let AgentCommandResult::Mail(envelope) = result.outcome.result else {
            panic!("send omitted its envelope");
        };
        let position = envelope.item.sequence;
        // A crash may follow a successful delivery but precede the append.
        store
            .execute(
                &CommandRequest::new(Command::MarkMailDelivered {
                    session_id: parent,
                    through: position,
                }),
                1_002,
            )
            .unwrap();
        let mut forged = envelope.context;
        forged.origin = AgentMailOrigin::User;
        let command = CommandRequest::new(Command::AppendNode {
            session_id: parent,
            branch_id: branch,
            expected_revision: store.get_branch(branch).unwrap().context_revision,
            id: NodeId::new(),
            payload: NodePayload::AgentMail {
                items: vec![AgentInboxItem {
                    item: envelope.item,
                    context: Some(forged),
                }],
            },
            lease: Some(fixture.run.lease()),
            consume_mail: Some(MailConsumption {
                expected_consumed: 0,
                through: position,
            }),
        });
        (position, command)
    };
    {
        let mut store = fixture.journal.store.lock().unwrap();
        assert!(matches!(
            store.execute(&command, 1_003),
            Err(quip_store::StoreError::Invalid(_))
        ));
        assert_eq!(store.mailbox_cursor(parent).unwrap().consumed, 0);
    }

    let failed = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
        .await
        .unwrap();
    assert!(matches!(failed, TurnOutcome::Blocked { .. }));
    let resume = {
        let mut store = fixture.journal.store.lock().unwrap();
        *store = Store::open(fixture.root.path().join("sessions.sqlite3")).unwrap();
        let cursor = store.mailbox_cursor(parent).unwrap();
        assert_eq!(
            (cursor.accepted, cursor.delivered, cursor.consumed),
            (position, position, position)
        );
        let current = store.get_run(fixture.run.id).unwrap();
        let resumed = store
            .execute(
                &CommandRequest::new(Command::ResumeRun {
                    run_id: current.id,
                    expected_epoch: current.epoch,
                }),
                1_004,
            )
            .unwrap();
        let CommandResult::Run(run) = resumed.result else {
            panic!("resume omitted the run")
        };
        run.lease()
    };
    assert_eq!(
        fixture
            .executor
            .execute(resume, Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );

    let history = fixture.history();
    assert_eq!(
        history
            .iter()
            .filter(|node| matches!(node.payload, NodePayload::AgentMail { .. }))
            .count(),
        1
    );
    assert!(
        fixture.tools().is_empty(),
        "the projected mailbox call is never dispatched"
    );
    for request in server.finish().await {
        let messages = request["messages"].as_array().unwrap();
        let mut received = messages
            .iter()
            .filter(|message| message.to_string().contains(body));
        let received_mail = received.next().unwrap();
        assert!(received.next().is_none());
        assert_eq!(received_mail["role"], "tool");
        let data = received_mail["content"].as_str().unwrap();
        let items: Vec<AgentInboxItem> =
            serde_json::from_str(data.split_once('\n').unwrap().1).unwrap();
        assert_eq!(items[0].item.mail.from, child);
        assert_eq!(items[0].item.mail.kind, MailKind::Result);
        assert_eq!(
            items[0].context.as_ref().unwrap().origin,
            AgentMailOrigin::Agent
        );
        assert!(messages.iter().any(|message| message["role"] == "user"));
        assert!(messages.iter().any(|message| message["role"] == "system"));
    }
}
