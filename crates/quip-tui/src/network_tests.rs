use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

fn session() -> (Session, Branch) {
    let id = SessionId::new();
    let branch_id = BranchId::new();
    (
        Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/project".into(),
            name: "chat".into(),
            environment: None,
            active_branch: branch_id,
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
        },
        Branch {
            id: branch_id,
            session_id: id,
            head: None,
            context_revision: 2,
        },
    )
}

fn worker(paths: RuntimePaths) -> Worker {
    let (updates, _) = mpsc::channel(8);
    Worker {
        paths,
        ephemeral_launch: false,
        private_scope: None,
        client: None,
        updates,
        attached: None,
        branch: None,
        run: None,
        goal_card: None,
        agent_card: None,
        goal_refresh: None,
        preview: None,
        input_queue: None,
        pending: None,
        pending_attach: None,
        deferred_prompt: None,
        deferred_tree: None,
        summary: None,
        shell: None,
        viewing_older: false,
    }
}

fn fixture() -> (tempfile::TempDir, RuntimePaths, UnixListener) {
    let directory = tempfile::Builder::new()
        .prefix("quip-ui-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let paths = RuntimePaths::new(directory.path(), directory.path().join("config")).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    (directory, paths, listener)
}

#[tokio::test]
async fn template_queue_retries_frozen_expansion_and_restores_original_draft_on_rejection() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let original = "/review feature";
        let body = "/quit";
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(&request.action, ClientAction::ExpandPromptTemplate { session_id, input } if *session_id == id && input == original));
            reply(&mut stream, &request, ServerResult::ExpandedPrompt(Some(body.into()))).await;
            let first = read_request(&mut stream).await;
            let ClientAction::Execute(first) = first.action else { panic!("expected queue mutation") };
            drop(stream);
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let retry = read_request(&mut stream).await;
            assert!(matches!(&retry.action, ClientAction::Execute(command) if command == &first));
            assert!(matches!(&first.command, Command::QueueInput {input, ..} if input.text == body && input.kind == QueuedInputKind::FollowUp));
            reply_result(&mut stream, &retry, Err(ProtocolError { code: ErrorCode::Conflict, message: "branch changed".into() })).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.branch = Some(branch.clone());
        worker.handle(Action::QueueInput {session_id: id, branch_id: branch.id, lease: RunLease {run_id: RunId::new(), epoch: 1}, kind: QueuedInputKind::FollowUp, text: original.into() }).await.unwrap();
        assert!(worker.pending.is_some());
        worker.finish_pending().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(_))));
        assert!(matches!(rx.recv().await, Some(Update::Error {draft:Some(draft), ..}) if draft == original));
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn reconnect_after_a_failed_switch_binds_before_sending_ephemeral_content() {
    let (_directory, paths, listener) = fixture();
    let id = SessionId::new();
    let missing = SessionId::new();
    let server = tokio::spawn(async move {
        for expected in [missing, id] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(
                matches!(request.action, ClientAction::BindSession { session_id } if session_id == expected)
            );
            reply_result(
                &mut stream,
                &request,
                Err(ProtocolError {
                    code: ErrorCode::NotFound,
                    message: "session expired".into(),
                }),
            )
            .await;
            let mut extra = String::new();
            assert_eq!(stream.read_line(&mut extra).await.unwrap(), 0);
        }
    });
    let mut worker = worker(paths);
    worker.private_scope = Some(id);
    assert!(worker.attach(missing).await.is_err());
    assert!(
        worker
            .ask(ClientAction::StoreTextBlob {
                base64: "cHJpdmF0ZQ==".into()
            })
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn child_guidance_retries_the_same_user_mail_after_disconnect() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (mut child, _) = session();
        let parent = SessionId::new();
        child.parent_id = Some(parent);
        child.root_id = parent;
        let child_id = child.id;
        let server = tokio::spawn(async move {
            let mut first = None;
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let frame: ClientRequest = serde_json::from_str(&line).unwrap();
                let ClientAction::AgentCommand(request) = frame.action else {
                    panic!("guidance must be mail");
                };
                if let Some(first) = first.as_ref() {
                    assert_eq!(first, &request);
                } else {
                    first = Some(request);
                    continue;
                }
                assert_eq!(request.session_id, parent);
                let AgentUserCommand::Send(message) = request.command else {
                    panic!("expected send mail");
                };
                assert_eq!(message.recipient, child_id);
                assert_eq!(message.kind, MailKind::Redirect);
                assert_eq!(message.body, "Use the newest fixture λ.");
                let mail_id = MailId(request.id.0);
                let response = ServerResponse {
                    version: PROTOCOL_VERSION,
                    request_id: frame.request_id,
                    result: Ok(ServerResult::AgentCommand(Box::new(AgentOutcome {
                        command_id: request.id,
                        first_event: 1,
                        last_event: 2,
                        result: AgentCommandResult::Mail(Box::new(AgentMailEnvelope {
                            context: AgentMailContext {
                                id: mail_id,
                                correlation_id: mail_id,
                                origin: AgentMailOrigin::User,
                            },
                            item: MailItem {
                                sequence: 1,
                                mail: AgentMail {
                                    id: mail_id,
                                    from: parent,
                                    to: child_id,
                                    reply_to: None,
                                    kind: message.kind,
                                    body: message.body,
                                    attachments: Vec::new(),
                                },
                            },
                        })),
                    }))),
                };
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                stream.get_mut().write_all(&bytes).await.unwrap();
            }
        });
        let mut worker = worker(paths);
        worker
            .attach_agent_guidance(&child, "Use the newest fixture λ.".into(), None)
            .await
            .unwrap();
        assert!(matches!(
            worker.pending.as_ref().map(|p| &p.after),
            Some(After::Agent {
                uncertain: true,
                ..
            })
        ));
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        server.await.unwrap();
    })
    .await
    .expect("agent mail receipt must settle");
}

#[tokio::test]
async fn disconnected_mutation_reuses_the_exact_durable_command() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let pending = prompt_pending(
            session.clone(),
            branch.clone(),
            "preserve λ input".into(),
            None,
        );
        let ClientAction::StartTurn(request) = &pending.action else {
            panic!()
        };
        let expected = request.clone();
        let Command::BeginTurn { id: run_id, .. } = request.command else {
            panic!()
        };
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                let ClientAction::StartTurn(command) = request.action else {
                    panic!()
                };
                assert_eq!(command, expected);
                if attempt == 0 {
                    continue;
                }
                let response = ServerResponse {
                    version: PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: Ok(ServerResult::Command(Box::new(CommandOutcome {
                        command_id: command.id,
                        first_event: 1,
                        last_event: 2,
                        result: CommandResult::Run(Run {
                            id: run_id,
                            session_id: session.id,
                            branch_id: branch.id,
                            epoch: 1,
                            state: RunState::Running,
                            reason: None,
                            pause_requested: false,
                            pause_reason: None,
                        }),
                    }))),
                };
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                stream.get_mut().write_all(&bytes).await.unwrap();
            }
        });
        let mut worker = worker(paths);
        worker.viewing_older = true;
        worker.pending = Some(pending);
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some());
        assert!(worker.run.is_none());
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        assert_eq!(worker.run.as_ref().unwrap().id, run_id);
        assert!(!worker.viewing_older);
        server.await.unwrap();
    })
    .await
    .expect("receipt retry must finish");
}

async fn read_request(stream: &mut BufReader<tokio::net::UnixStream>) -> ClientRequest {
    let mut line = String::new();
    assert!(stream.read_line(&mut line).await.unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}
async fn reply(
    stream: &mut BufReader<tokio::net::UnixStream>,
    request: &ClientRequest,
    result: ServerResult,
) {
    reply_result(stream, request, Ok(result)).await;
}

async fn reply_result(
    stream: &mut BufReader<tokio::net::UnixStream>,
    request: &ClientRequest,
    result: Result<ServerResult, ProtocolError>,
) {
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: request.request_id,
        result,
    };
    let mut bytes = serde_json::to_vec(&response).unwrap();
    bytes.push(b'\n');
    stream.get_mut().write_all(&bytes).await.unwrap();
}

#[tokio::test]
async fn shell_lost_start_reuses_its_exact_request_and_cancel_survives_reconnection() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_dir, paths, listener) = fixture();
        let (session, branch) = session();
        let request = UserShellRequest { id: CommandId::new(), session_id: session.id, branch_id: branch.id,
            command: "echo fire-once".into(), exclude_from_context: true };
        let scope = request.scope();
        let id = request.id;
        let record = UserShellRecord { request: request.clone(), status: UserShellStatus::Running,
            output: "seen".into(), truncated: false, artifact: None };
        let server = tokio::spawn(async move {
            let mut conn = BufReader::new(listener.accept().await.unwrap().0);
            let req = read_request(&mut conn).await;
            assert!(matches!(req.action, ClientAction::UserShell(action) if *action == UserShellAction::Start(record.request.clone())));
            drop(conn);
            let mut conn = BufReader::new(listener.accept().await.unwrap().0);
            let retried = read_request(&mut conn).await;
            assert!(matches!(&retried.action, ClientAction::UserShell(action) if **action == UserShellAction::Start(record.request.clone())));
            reply(&mut conn, &retried, ServerResult::UserShell(Some(Box::new(record.clone())))).await;
            let cancel = read_request(&mut conn).await;
            assert!(matches!(&cancel.action, ClientAction::UserShell(action) if **action == (UserShellAction::Cancel { scope, id })));
            drop(conn);
            let mut conn = BufReader::new(listener.accept().await.unwrap().0);
            let retry = read_request(&mut conn).await;
            assert!(matches!(&retry.action, ClientAction::UserShell(action) if **action == (UserShellAction::Cancel { scope, id })));
            reply(&mut conn, &retry, ServerResult::UserShell(Some(Box::new(UserShellRecord {
                status: UserShellStatus::Cancelled, ..record
            })))).await;
        });
        let (updates, mut rx) = mpsc::channel(8);
        let mut w = worker(paths);
        w.attached = Some(session);
        w.updates = updates;
        w.handle(Action::RunShell(request)).await.unwrap();
        w.poll_shell().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(_))));
        assert!(matches!(rx.recv().await, Some(Update::Shell(record)) if record.output == "seen"));
        w.handle(Action::CancelShell { scope, id }).await.unwrap();
        w.poll_shell().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(_))));
        assert!(matches!(rx.recv().await, Some(Update::Shell(record)) if record.status == UserShellStatus::Cancelled));
        assert!(w.shell.is_none());
        server.await.unwrap();
    }).await.expect("shell reconnect should finish");
}

#[tokio::test]
async fn shell_discovers_a_detached_process_and_cancels_by_its_original_id() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_dir, paths, listener) = fixture();
        let (session, branch) = session();
        let request = UserShellRequest { id: CommandId::new(), session_id: session.id, branch_id: branch.id,
            command: "sleep 10".into(), exclude_from_context: false };
        let scope = request.scope();
        let id = request.id;
        let server = tokio::spawn(async move {
            let mut conn = BufReader::new(listener.accept().await.unwrap().0);
            let active = read_request(&mut conn).await;
            assert!(matches!(&active.action, ClientAction::UserShell(action) if **action == UserShellAction::Active(scope)));
            let record = UserShellRecord { request, status: UserShellStatus::Running,
                output: "resumed".into(), truncated: false, artifact: None };
            reply(&mut conn, &active, ServerResult::UserShell(Some(Box::new(record.clone())))).await;
            let cancel = read_request(&mut conn).await;
            assert!(matches!(&cancel.action, ClientAction::UserShell(action) if **action == (UserShellAction::Cancel { scope, id })));
            reply(&mut conn, &cancel, ServerResult::UserShell(Some(Box::new(UserShellRecord {
                status: UserShellStatus::Cancelled, ..record
            })))).await;
        });
        let (updates, mut rx) = mpsc::channel(8);
        let mut w = worker(paths);
        w.attached = Some(session);
        w.updates = updates;
        w.poll_shell().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Shell(record)) if record.output == "resumed"));
        w.handle(Action::CancelShell { scope, id }).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Shell(record)) if record.status == UserShellStatus::Cancelled));
        assert!(w.shell.is_none());
        server.await.unwrap();
    }).await.expect("shell discovery should finish");
}

#[tokio::test]
async fn summary_inspects_after_a_lost_start_and_retries_a_lost_cancel() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let request = BranchSummaryRequest {
            id: CommandId::new(),
            session_id: session.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            node_id: NodeId::new(),
            branch_id: BranchId::new(),
            summary_node_id: NodeId::new(),
            instructions: Some("Keep λ".into()),
        };
        let expected = request.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let query = read_request(&mut stream).await;
            assert!(matches!(query.action, ClientAction::GetSessionNode { session_id, node_id }
                if session_id == expected.session_id && node_id == expected.node_id));
            reply(&mut stream, &query, ServerResult::SessionNode(Box::new(ConversationNode {
                id: expected.node_id,
                session_id: expected.session_id,
                branch_id: branch.id,
                parent: None,
                payload: NodePayload::Message(Message::text(Role::User, "selected user draft")),
                created_at: 1,
            }))).await;
            let start = read_request(&mut stream).await;
            assert!(matches!(start.action, ClientAction::BranchSummary(action)
                if matches!(action.as_ref(), BranchSummaryAction::Start(value) if value == &expected)));
            drop(stream);

            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let inspect = read_request(&mut stream).await;
            assert!(matches!(&inspect.action, ClientAction::BranchSummary(action)
                if matches!(action.as_ref(), BranchSummaryAction::Inspect(value) if value == &expected)));
            reply(&mut stream, &inspect, ServerResult::BranchSummary(BranchSummaryStatus::Running)).await;
            let cancel = read_request(&mut stream).await;
            assert!(matches!(cancel.action, ClientAction::BranchSummary(action)
                if matches!(action.as_ref(), BranchSummaryAction::Cancel(value) if value == &expected)));
            drop(stream);

            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let cancel = read_request(&mut stream).await;
            assert!(matches!(&cancel.action, ClientAction::BranchSummary(action)
                if matches!(action.as_ref(), BranchSummaryAction::Cancel(value) if value == &expected)));
            reply(&mut stream, &cancel, ServerResult::BranchSummary(BranchSummaryStatus::Cancelled)).await;
        });

        let mut worker = worker(paths);
        let (updates, mut notices) = mpsc::channel(8);
        worker.updates = updates;
        let id = request.id;
        worker.handle(Action::SummarizeBranch(request)).await.unwrap();
        assert!(matches!(notices.recv().await, Some(Update::BranchSummary { id: received, state: SummaryUpdate::Reconnecting }) if received == id));
        worker.poll_summary().await.unwrap();
        assert!(matches!(notices.recv().await, Some(Update::BranchSummary { id: received, state: SummaryUpdate::Running }) if received == id));
        worker.handle(Action::CancelSummary(id)).await.unwrap();
        assert!(matches!(notices.recv().await, Some(Update::BranchSummary { id: received, state: SummaryUpdate::Reconnecting }) if received == id));
        worker.poll_summary().await.unwrap();
        assert!(matches!(notices.recv().await, Some(Update::BranchSummary { id: received, state: SummaryUpdate::Cancelled }) if received == id));
        assert!(worker.summary.is_none());
        assert!(worker.deferred_tree.is_none());
        server.await.unwrap();
    })
    .await
    .expect("summary acknowledgement recovery must finish");
}

#[tokio::test]
async fn goal_edit_reuses_the_same_request_and_criteria_after_lost_receipt() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let session_id = session.id;
        let goal_id = GoalId::new();
        let revision = 7;
        let target = GoalTarget { id: goal_id, revision };
        let criteria = vec!["Tests pass.".to_owned()];
        let spec = GoalSpec {
            objective: "Revised objective λ".into(),
            criteria: criteria.clone(),
        };
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let query = read_request(&mut stream).await;
            assert!(matches!(
                query.action,
                ClientAction::GetGoal { session_id: id, goal_id: None } if id == session_id
            ));
            reply(
                &mut stream,
                &query,
                ServerResult::Goal(Some(Box::new(GoalView {
                    record: GoalRecord {
                        id: goal_id,
                        session_id,
                        revision,
                        slot: GoalSlot::Active,
                        queue_order: None,
                        checkpoint: GoalCheckpoint {
                            controller_revision: 3,
                            status: GoalStatusKind::Paused,
                            wake_at: None,
                            attempt: None,
                            state: BlobRef {
                                sha256: "0".repeat(64),
                                byte_length: 1,
                                media_type: "application/json".into(),
                            },
                        },
                    },
                    spec: GoalSpec {
                        objective: "Previous objective".into(),
                        criteria,
                    },
                    reason: None,
                    work_items: Vec::new(),
                }))),
            )
            .await;
            let first = read_request(&mut stream).await;
            let ClientAction::GoalCommand(expected) = first.action else {
                panic!("expected goal mutation");
            };
            assert_eq!(expected.command, GoalUserCommand::Edit { target, spec });
            assert_eq!(expected.session_id, session_id);
            drop(stream);

            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let busy = read_request(&mut stream).await;
            assert!(matches!(&busy.action, ClientAction::GoalCommand(command) if command == &expected));
            reply_result(
                &mut stream,
                &busy,
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "execution queue is full".into(),
                }),
            )
            .await;
            let retry = read_request(&mut stream).await;
            assert!(matches!(&retry.action, ClientAction::GoalCommand(command) if command == &expected));
            reply(
                &mut stream,
                &retry,
                ServerResult::GoalCommand(GoalOperationOutcome {
                    command_id: expected.id,
                    first_event: 20,
                    last_event: 20,
                }),
            )
            .await;
        });

        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.attached = Some(session);
        worker.updates = updates;
        worker
            .handle(Action::Goal {
                session_id,
                action: goal::Action::parse("edit Revised objective λ").unwrap(),
                draft: "/goal edit Revised objective λ".into(),
            })
            .await
            .unwrap();
        assert!(worker.pending.is_some());
        assert!(matches!(received.recv().await, Some(Update::Status(message)) if message.contains("receipt pending")));

        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some());
        assert!(
            matches!(received.recv().await, Some(Update::Status(message)) if message.contains("execution queue is full"))
        );
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        assert!(matches!(received.recv().await, Some(Update::GoalNotice(message)) if message.contains(&goal_id.to_string())));
        server.await.unwrap();
    })
    .await
    .expect("goal receipt retry must finish");
}

#[tokio::test]
async fn goal_busy_rejection_returns_the_unchanged_draft() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let session_id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GoalCommand(_)));
            reply_result(
                &mut stream,
                &request,
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "wait for the current turn".into(),
                }),
            )
            .await;
        });
        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.attached = Some(session);
        worker.updates = updates;
        let draft = "/goal Review the Unicode changes λ";
        worker
            .handle(Action::Goal {
                session_id,
                action: goal::Action::parse("Review the Unicode changes λ").unwrap(),
                draft: draft.into(),
            })
            .await
            .unwrap();
        assert!(worker.pending.is_none());
        assert!(matches!(
            received.recv().await,
            Some(Update::Error { message, draft: Some(restored) })
                if message.contains("wait for the current turn") && restored == draft
        ));
        server.await.unwrap();
    })
    .await
    .expect("busy goal rejection must reach the terminal");
}

#[tokio::test]
async fn initial_prompt_survives_lost_attachment_after_session_creation() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture(); let (session, branch) = session(); let expected_id = session.id;
        let command = CommandRequest::new(Command::CreateSession { id: session.id, branch_id: branch.id, parent_id: None, cwd: session.cwd.clone(), name: session.name.clone(), environment: None });
        let server = tokio::spawn(async move {
            let (stream,_) = listener.accept().await.unwrap(); let mut stream = BufReader::new(stream);
            let request = read_request(&mut stream).await; let ClientAction::Execute(ref created) = request.action else { panic!() };
            reply(&mut stream, &request, ServerResult::Command(Box::new(CommandOutcome { command_id: created.id, first_event: 1, last_event: 1, result: CommandResult::Session(session.clone()) }))).await;
            let request = read_request(&mut stream).await; assert!(matches!(request.action, ClientAction::BindSession { session_id } if session_id == session.id)); drop(stream);
            let (stream,_) = listener.accept().await.unwrap(); let mut stream = BufReader::new(stream);
            for expected in 0..6 {
                let request = read_request(&mut stream).await;
                let result = match (&request.action,expected) {
                    (ClientAction::BindSession {..},0) => ServerResult::BoundSession { session: session.clone(), ephemeral: false },
                    (ClientAction::GetBranch {..},1) => ServerResult::Branch(branch.clone()),
                    (ClientAction::ReadBranch {..},2) => ServerResult::Nodes(Vec::new()),
                    (ClientAction::GetActiveRun {..},3) => ServerResult::ActiveRun(None),
                    (ClientAction::GetSessionResources {..},4) => ServerResult::SessionResources(Default::default()),
                    (ClientAction::GetQueuedInputs {..},5) => ServerResult::QueuedInputs(Vec::new()),
                    _ => panic!("unexpected attach request {request:?}"),
                }; reply(&mut stream,&request,result).await;
            }
        });
        let mut worker = worker(paths); worker.pending = Some(Pending { action: ClientAction::Execute(Box::new(command)), after: After::Create { prompt: Some("initial λ task\n".into()) } });
        assert!(worker.finish_pending().await.is_err()); assert_eq!(worker.pending_attach,Some(expected_id)); assert_eq!(worker.deferred_prompt,Some((expected_id,"initial λ task\n".into())));
        worker.refresh().await.unwrap(); assert!(worker.deferred_prompt.is_none());
        let ClientAction::StartTurn(request) = &worker.pending.as_ref().unwrap().action else { panic!() }; let Command::BeginTurn { session_id,message,.. } = &request.command else { panic!() };
        assert_eq!(*session_id,expected_id); assert_eq!(message,&Message::text(Role::User,"initial λ task\n")); server.await.unwrap();
    }).await.expect("attachment retry must finish");
}

#[tokio::test]
async fn external_branch_selection_discards_previous_branch_run() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (old_session, old_branch) = session();
        let old_run = Run {
            id: RunId::new(),
            session_id: old_session.id,
            branch_id: old_branch.id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
        };
        let mut new_session = old_session.clone();
        new_session.active_branch = BranchId::new();
        new_session.metadata_revision += 1;
        let new_branch = Branch {
            id: new_session.active_branch,
            session_id: new_session.id,
            head: None,
            context_revision: 0,
        };
        let new_run = Run {
            id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
            session_id: new_session.id,
            branch_id: new_branch.id,
            epoch: 2,
            state: RunState::Paused,
            reason: None,
            pause_requested: true,
            pause_reason: None,
        };
        let expected = new_run.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for step in 0..5 {
                let request = read_request(&mut stream).await;
                let result = match (&request.action, step) {
                    (ClientAction::GetSession { .. }, 0) => {
                        ServerResult::Session(new_session.clone())
                    }
                    (ClientAction::GetBranch { branch_id }, 1) if *branch_id == new_branch.id => {
                        ServerResult::Branch(new_branch.clone())
                    }
                    (ClientAction::ReadBranch { branch_id, .. }, 2)
                        if *branch_id == new_branch.id =>
                    {
                        ServerResult::Nodes(Vec::new())
                    }
                    (ClientAction::GetActiveRun { session_id }, 3)
                        if *session_id == new_run.session_id =>
                    {
                        ServerResult::ActiveRun(Some(new_run.clone()))
                    }
                    (ClientAction::GetQueuedInputs { branch_id, .. }, 4)
                        if *branch_id == new_branch.id =>
                    {
                        ServerResult::QueuedInputs(Vec::new())
                    }
                    _ => panic!("unexpected branch refresh {request:?}"),
                };
                reply(&mut stream, &request, result).await;
            }
        });
        let mut worker = worker(paths);
        worker.attached = Some(old_session);
        worker.branch = Some(old_branch);
        worker.run = Some(old_run);
        worker.viewing_older = true;
        worker.refresh().await.unwrap();
        assert_eq!(worker.run, Some(expected));
        assert!(!worker.viewing_older);
        server.await.unwrap();
    })
    .await
    .expect("branch refresh must finish");
}

#[tokio::test]
async fn large_prompt_upload_preserves_all_bytes_and_references_the_blob() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let text = format!("{}\nlast line", "λ🙂".repeat(100_000));
        let expected = text.clone();
        let length = text.len() as u64;
        let source = BlobRef {
            sha256: "a".repeat(64),
            byte_length: length,
            media_type: "text/plain".into(),
        };
        let returned = source.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: ClientRequest = serde_json::from_str(&line).unwrap();
            let ClientAction::StoreTextBlob { base64 } = request.action else {
                panic!()
            };
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(base64)
                    .unwrap(),
                expected.as_bytes()
            );
            let response = ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Ok(ServerResult::StoredBlob(returned)),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        });
        let mut worker = worker(paths);
        worker.pending = Some(prompt_pending(session, branch, text.clone(), None));
        worker.finish_pending().await.unwrap();
        let pending = worker.pending.as_ref().unwrap();
        let ClientAction::StartTurn(request) = &pending.action else {
            panic!()
        };
        let Command::BeginTurn {
            message,
            expected_revision,
            ..
        } = &request.command
        else {
            panic!()
        };
        assert_eq!(*expected_revision, 2);
        let [
            ContentBlock::TextBlob {
                source: actual,
                preview,
                kind,
            },
        ] = message.content.as_slice()
        else {
            panic!()
        };
        assert_eq!(actual, &source);
        assert_eq!(*kind, TextBlobKind::Text);
        assert!(preview.len() <= 16 * 1024);
        assert!(text.starts_with(preview));
        assert!(matches!(&pending.after, After::Submit { draft } if draft == &text));
        server.await.unwrap();
    })
    .await
    .expect("blob upload must finish");
}

#[tokio::test]
async fn copy_last_reply_skips_interrupted_output_and_stops_at_an_empty_completed_reply() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let node = |payload| ConversationNode {
        id: NodeId::new(),
        session_id: session.id,
        branch_id: branch.id,
        parent: None,
        payload,
        created_at: 1,
    };
    let interrupted = node(NodePayload::InterruptedAssistant {
        run_id: RunId::new(),
        content: vec![ContentBlock::text("discard this fragment")],
        reason: "interrupted".into(),
        partial_response: serde_json::Value::Null,
        model: None,
        usage: None,
    });
    let completed = node(NodePayload::Message(Message::text(
        Role::Assistant,
        "  complete  ",
    )));
    let no_text = node(NodePayload::Message(Message {
        content: vec![ContentBlock::Thinking {
            text: "private reasoning".into(),
        }],
        ..Message::text(Role::Assistant, "")
    }));
    let branch_id = branch.id;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        for nodes in [
            vec![interrupted, completed.clone()],
            vec![no_text, completed],
        ] {
            let frame = read_request(&mut stream).await;
            assert!(
                matches!(frame.action, ClientAction::ReadBranch { branch_id: id, before: None, .. } if id == branch_id)
            );
            reply(&mut stream, &frame, ServerResult::Nodes(nodes)).await;
        }
    });
    let mut worker = worker(paths);
    assert_eq!(
        worker
            .last_assistant_text(branch_id)
            .await
            .unwrap()
            .as_deref(),
        Some("complete")
    );
    assert!(
        worker
            .last_assistant_text(branch_id)
            .await
            .unwrap()
            .is_none()
    );
    server.await.unwrap();
}
