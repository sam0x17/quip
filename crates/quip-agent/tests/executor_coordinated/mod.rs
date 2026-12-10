use super::mail_execution::{
    DuringTool, child_of, position, running_child, send_mail, send_mail_as,
};
use super::*;
use quip_agent::executor::{
    CoordinatedCall, CoordinatedFuture, CoordinatedResult, CoordinatedTools, NOT_RUN,
};
use quip_store::AgentActor;
use quip_tools::{ToolError, ToolResult};
use std::collections::VecDeque;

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
                [ContentBlock::Text { text }] => text.clone(),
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
        tool_reply("broken", "agent_send", send),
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
struct LateMail {
    inner: Arc<MemoryJournal>,
    blobs: Arc<BlobStore>,
    actor: AgentActor,
    route: (SessionId, SessionId),
    late: Mutex<VecDeque<(MailKind, String)>>,
}

const LATE: &str = "Late note: the fixture moved to the archive.";

impl LateMail {
    /// Mail from a running child's own turn arrives at each final boundary.
    fn install(fixture: &mut Fixture, late: impl IntoIterator<Item = (MailKind, String)>) {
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
        tool_reply("list", "ls", json!({})),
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

#[tokio::test]
async fn staging_budget_splits_a_large_backlog_without_overflow() {
    // 70 short questions exceed the 64 messages one request stages. Six 3 KiB
    // questions exceed 20% of a 64K-token window at three: 13,107 tokens, or
    // 11,650 bytes by the executor's conservative estimate.
    for (window, count, size, batches) in
        [(None, 70, 0, [64, 6]), (Some(65_536), 6, 3 * 1024, [3, 3])]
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
                    tool_reply("list", "ls", json!({}))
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
