use super::*;
use quip_agent::executor::{
    CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools,
};
use quip_store::{AgentActor, AgentPolicy};
use quip_tools::ToolResult;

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

/// Spawn a research child of the fixture's root chat.
pub(super) fn child_of(fixture: &Fixture) -> SessionId {
    let child = SessionId::new();
    fixture
        .journal
        .store
        .lock()
        .unwrap()
        .execute_agent(
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Spawn(Box::new(SpawnAgent {
                    id: child,
                    parent_id: fixture.run.session_id,
                    branch_id: BranchId::new(),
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
            },
            AgentActor::User,
            &AgentPolicy::new("fixture-qwen".into()),
            &fixture.executor.blobs,
            1_001,
        )
        .unwrap();
    child
}

/// Accept agent mail from the user acting as `from`.
pub(super) fn send_mail(
    store: &mut Store,
    blobs: &BlobStore,
    (from, to): (SessionId, SessionId),
    kind: MailKind,
    body: &str,
) -> MailId {
    let id = MailId::new();
    store
        .execute_agent(
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::SendMail(Box::new(AgentMail {
                    id,
                    from,
                    to,
                    reply_to: None,
                    kind,
                    body: body.into(),
                    attachments: Vec::new(),
                })),
            },
            AgentActor::User,
            &AgentPolicy::new("fixture-qwen".into()),
            blobs,
            1_001,
        )
        .unwrap();
    id
}

type During = dyn Fn(&mut Store, RunLease, usize) + Send + Sync;

/// Runs `during` against the journal inside each coordination call, as if
/// another client acted while the tool ran. Each call reports `waiting`.
pub(super) struct DuringTool {
    journal: Arc<MemoryJournal>,
    calls: AtomicUsize,
    waiting: bool,
    during: Box<During>,
}

impl DuringTool {
    pub(super) fn new(
        fixture: &Fixture,
        waiting: bool,
        during: impl Fn(&mut Store, RunLease, usize) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            journal: fixture.journal.clone(),
            calls: AtomicUsize::new(0),
            waiting,
            during: Box::new(during),
        })
    }
}

impl CoordinatedTools for DuringTool {
    fn call<'a>(
        &'a self,
        lease: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            (self.during)(&mut self.journal.store.lock().unwrap(), lease, call);
            let mut result = ToolResult::text("[]");
            if self.waiting {
                result.structured_content = json!({"agent_wait_registered": true});
            }
            Ok(CoordinatedResult {
                result,
                waiting: self.waiting,
            })
        })
    }
}

/// The index of the first request message whose content contains `text`.
pub(super) fn position(request: &Value, text: &str) -> Option<usize> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .position(|message| message["content"].to_string().contains(text))
}

#[tokio::test]
async fn mail_reaches_the_request_after_the_current_tool_group() {
    let server = FakeServer::start(vec![
        tool_reply("list", "agent_list", json!({})),
        tool_reply("list-again", "agent_list", json!({})),
        answer("Both questions are noted."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let (root, child) = (fixture.run.session_id, child_of(&fixture));
    let blobs = fixture.executor.blobs.clone();
    fixture.executor.coordinated = Some(DuringTool::new(&fixture, false, move |store, _, call| {
        let body = format!("Question {call} asked during a tool call.");
        send_mail(store, &blobs, (child, root), MailKind::Question, &body);
    }));
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    let first = "Question 0 asked";
    let second = "Question 1 asked";
    assert_eq!(position(&requests[0], first), None);
    // Mail accepted during a tool group is in the request after that group.
    assert!(position(&requests[1], first).is_some());
    assert_eq!(position(&requests[1], second), None);
    assert!(position(&requests[2], second).is_some());
    let cursor = fixture
        .journal
        .store
        .lock()
        .unwrap()
        .mailbox_cursor(root)
        .unwrap();
    assert_eq!((cursor.accepted, cursor.consumed), (2, 2));
}

#[tokio::test]
async fn steering_and_mail_share_a_request_in_pi_order() {
    const STEER: &str = "Steer: prefer the cached fixture.";
    const MAIL: &str = "Mail: the fixture value is 42.";
    let server = FakeServer::start(vec![
        tool_reply("list", "agent_list", json!({})),
        answer("Used the cache and the value."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let (root, branch, child) = (
        fixture.run.session_id,
        fixture.run.branch_id,
        child_of(&fixture),
    );
    let blobs = fixture.executor.blobs.clone();
    fixture.executor.coordinated =
        Some(DuringTool::new(&fixture, false, move |store, lease, _| {
            // The user steers and the child reports while the tool runs.
            store
                .execute(
                    &CommandRequest::new(Command::QueueInput {
                        session_id: root,
                        branch_id: branch,
                        lease,
                        input: QueuedInput {
                            id: NodeId::new(),
                            kind: QueuedInputKind::Steering,
                            text: STEER.into(),
                            expanded: None,
                            attachments: Vec::new(),
                        },
                    }),
                    1_001,
                )
                .unwrap();
            send_mail(store, &blobs, (child, root), MailKind::Update, MAIL);
        }));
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
    let messages = requests[1]["messages"].as_array().unwrap();
    let steer = position(&requests[1], STEER).unwrap();
    let mail = position(&requests[1], MAIL).unwrap();
    // Pi applies steering after the tool group; mail follows it in the same request.
    assert_eq!(messages[steer]["role"], "user");
    assert_eq!(messages[mail]["role"], "tool");
    assert_eq!(messages[steer - 1]["role"], "tool");
    assert!(steer < mail, "steering {steer} must precede mail {mail}");
    let store = fixture.journal.store.lock().unwrap();
    assert!(store.queued_inputs(root, branch).unwrap().is_empty());
    assert_eq!(store.mailbox_cursor(root).unwrap().consumed, 1);
}
