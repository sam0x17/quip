use super::*;
use base64::Engine;
use std::os::unix::fs::PermissionsExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::oneshot,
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
        chat_model_state: None,
        preview: None,
        input_queue: None,
        pending: None,
        pending_attach: None,
        deferred_prompt: None,
        launch_prefix: None,
        deferred_tree: None,
        summary: None,
        shell: None,
        extensions: Default::default(),
        mcp: Default::default(),
        resources: Default::default(),
        viewing_older: false,
        staged_import: None,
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
        let prefix = "<file name=\"/tmp/start.txt\">launch file</file>\n";
        let invocation = "/review /tmp/fixture.txt";
        let original = format!("{prefix}{invocation}");
        let restored = original.clone();
        let body = "/quit";
        let file = Attachment::text("/tmp/fixture.txt".into(), "content λ".into());
        let item = file.item.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            reply_to_template(&mut stream, id, invocation, body).await;
            let upload = read_request(&mut stream).await;
            let expected = base64::engine::general_purpose::STANDARD.encode("content λ");
            assert!(matches!(&upload.action, ClientAction::StoreTextBlob { base64 } if base64 == &expected));
            reply(&mut stream, &upload, ServerResult::StoredBlob(item.source.clone())).await;
            let first = read_request(&mut stream).await;
            let ClientAction::Execute(first) = first.action else { panic!("expected queue mutation") };
            drop(stream);
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let retry = read_request(&mut stream).await;
            assert!(matches!(&retry.action, ClientAction::Execute(command) if command == &first));
            let Command::QueueInput { input, .. } = &first.command else { panic!("expected queued input") };
            assert_eq!(input.text, restored);
            assert_eq!(input.expanded, Some(format!("{prefix}{body}")));
            assert_eq!(input.attachments, [item]);
            assert_eq!(input.kind, QueuedInputKind::FollowUp);
            reply_result(&mut stream, &retry, Err(ProtocolError { code: ErrorCode::Conflict, message: "branch changed".into() })).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.launch_prefix = Some((id, prefix.into()));
        worker.branch = Some(branch.clone());
        worker.handle(Action::QueueInput {
            session_id: id,
            branch_id: branch.id,
            lease: RunLease { run_id: RunId::new(), epoch: 1 },
            kind: QueuedInputKind::FollowUp,
            text: original.clone(),
            attachments: vec![file],
        }).await.unwrap();
        worker.finish_pending().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(_))));
        worker.finish_pending().await.unwrap();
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
async fn incorrect_private_upload_receipt_restores_the_typed_template_without_starting_a_turn() {
    tokio::time::timeout(Duration::from_secs(3), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let session_id = session.id;
        let bound = session.clone();
        let original = "/review [image 1]";
        let image = Attachment::image("[image 1]".into(), b"\x89PNG\r\n\x1a\nfixture".to_vec()).unwrap();
        let mut incorrect = image.item.source.clone();
        incorrect.sha256 = "0".repeat(64);

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            assert!(matches!(bind.action, ClientAction::BindSession { session_id: id } if id == session_id));
            reply(&mut stream, &bind, ServerResult::BoundSession { session: bound, ephemeral: true }).await;
            reply_to_template(&mut stream, session_id, original, "inspect").await;
            let upload = read_request(&mut stream).await;
            assert!(matches!(&upload.action, ClientAction::StoreImageBlob { .. }));
            reply(&mut stream, &upload, ServerResult::StoredBlob(incorrect)).await;
            let mut trailing = String::new();
            assert_eq!(stream.read_line(&mut trailing).await.unwrap(), 0);
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(4);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.private_scope = Some(session.id);
        worker.handle(Action::Submit {
            session, branch, text: original.into(), attachments: vec![image],
        }).await.unwrap();
        assert!(worker.pending.is_none());
        assert!(matches!(rx.recv().await, Some(Update::Error { message, draft: Some(draft) })
            if draft == original && message.contains("incorrect attachment receipt")));
        drop(worker);
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn child_guidance_retries_the_same_user_mail_after_disconnect() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (mut child, branch) = session();
        let parent = SessionId::new();
        child.parent_id = Some(parent);
        child.root_id = parent;
        let child_id = child.id;
        let prefix = "<file>launch payload</file>\n";
        let draft = "/review [image 1]";
        let body = "Use the newest fixture λ.";
        let image = Attachment::image("[image 1]".into(), b"\x89PNG\r\n\x1a\nfixture".to_vec()).unwrap();
        let image_ref = image.item.source.clone();
        let server = tokio::spawn(async move {
            let mut first = None;
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                if first.is_none() {
                    reply_to_template(&mut stream, child_id, draft, body).await;
                    let upload = read_request(&mut stream).await;
                    let expected = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nfixture");
                    assert!(matches!(&upload.action, ClientAction::StoreImageBlob { base64 } if base64 == &expected));
                    reply(&mut stream, &upload, ServerResult::StoredBlob(image_ref.clone())).await;
                }
                let frame = read_request(&mut stream).await;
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
                assert_eq!(message.body, format!("{prefix}{body}"));
                assert_eq!(message.attachments.as_slice(), std::slice::from_ref(&image_ref));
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
                                    attachments: message.attachments,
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
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(child.clone());
        worker.launch_prefix = Some((child_id, prefix.into()));
        worker.agent_card = Some(AgentCard {
            objective: "review".into(), state: AgentState::Running, model: "fixture".into(), updated_at: 1,
        });
        worker.handle(Action::Submit {
            session: child, branch, text: format!("{prefix}{draft}"), attachments: vec![image],
        }).await.unwrap();
        worker.finish_pending().await.unwrap();
        assert!(matches!(
            worker.pending.as_ref().map(|p| &p.after),
            Some(After::Agent {
                uncertain: true,
                ..
            })
        ));
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        assert!(matches!(rx.recv().await, Some(Update::Status(_))));
        assert!(matches!(rx.recv().await, Some(Update::Accepted)));
        assert!(matches!(rx.recv().await, Some(Update::AgentNotice(_))));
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
            &"preserve λ input".into(),
            None,
        )
        .unwrap();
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

async fn reply_to_template(
    stream: &mut BufReader<tokio::net::UnixStream>,
    session: SessionId,
    draft: &str,
    body: &str,
) {
    let request = read_request(stream).await;
    let ClientAction::ExpandPromptTemplate {
        session_id,
        input,
        templates_only: false,
    } = &request.action
    else {
        panic!("expected a template expansion");
    };
    assert_eq!(*session_id, session);
    assert_eq!(input, draft);
    reply(
        stream,
        &request,
        ServerResult::ExpandedPrompt(Some(body.into())),
    )
    .await;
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
async fn initial_template_with_files_survives_reconnect_and_rejected_expansion() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let prefix = "<file name=\"/tmp/launch.txt\">initial λ</file>\n";
        let mut prompt = UserPrompt::from(prefix);
        prompt.append_invocation("/review first");
        let corrected = format!("{prefix}/review second");
        let command = CommandRequest::new(Command::CreateSession {
            id, branch_id: branch.id, parent_id: None, cwd: session.cwd.clone(),
            name: session.name.clone(), environment: None,
        });
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let request = read_request(&mut stream).await;
            let ClientAction::Execute(ref created) = request.action else { panic!() };
            reply(&mut stream, &request, ServerResult::Command(Box::new(CommandOutcome {
                command_id: created.id, first_event: 1, last_event: 1,
                result: CommandResult::Session(session.clone()),
            }))).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::BindSession { session_id } if session_id == id));
            drop(stream);
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            // The inventory is read on its own connection, which this
            // fixture never answers.
            for step in 0..6 {
                let request = read_request(&mut stream).await;
                let result = match (&request.action, step) {
                    (ClientAction::BindSession { .. }, 0) => ServerResult::BoundSession { session: session.clone(), ephemeral: false },
                    (ClientAction::GetBranch { .. }, 1) => ServerResult::Branch(branch.clone()),
                    (ClientAction::ReadBranch { .. }, 2) => ServerResult::Nodes(Vec::new()),
                    (ClientAction::GetActiveRun { .. }, 3) => ServerResult::ActiveRun(None),
                    (ClientAction::GetChatModels { session_id }, 4) if *session_id == id => ServerResult::ChatModels(ChatModelState {
                        session_id: id,
                        preferences: ChatModelPreferences::default(),
                        models: Vec::new(),
                        display: DisplayProfile {
                            model: "fixture".into(), thinking: "off".into(), context_tokens: 4_096,
                            automatic_compaction: false,
                        },
                        context_limit: 4_096,
                        context_choices: vec![4_096],
                        context_reason: "configured backend limit".into(),
                        context_hint: String::new(),
                        default_thinking: None,
                    }),
                    (ClientAction::GetQueuedInputs { .. }, 5) => ServerResult::QueuedInputs(Vec::new()),
                    _ => panic!("unexpected attach request {request:?}"),
                };
                reply(&mut stream, &request, result).await;
            }
            let request = read_request(&mut stream).await;
            assert!(matches!(&request.action, ClientAction::ExpandPromptTemplate { input, .. } if input == "/review first"));
            reply_result(&mut stream, &request, Err(ProtocolError {
                code: ErrorCode::Conflict, message: "template unavailable".into(),
            })).await;
            reply_to_template(&mut stream, id, "/review second", "expanded body").await;
            let request = read_request(&mut stream).await;
            let ClientAction::StartTurn(ref start) = request.action else { panic!() };
            let Command::BeginTurn { ref message, session_id, .. } = start.command else { panic!() };
            assert_eq!(session_id, id);
            assert_eq!(*message, Message::text(Role::User, format!("{prefix}expanded body")));
            reply_result(&mut stream, &request, Err(ProtocolError {
                code: ErrorCode::Conflict, message: "branch changed".into(),
            })).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(32);
        worker.updates = updates;
        worker.pending = Some(Pending {
            action: ClientAction::Execute(Box::new(command)),
            after: After::Create { prompt: Some(prompt.clone()) },
        });
        assert!(worker.finish_pending().await.is_err());
        assert_eq!(worker.pending_attach, Some(id));
        assert_eq!(worker.deferred_prompt, Some((id, prompt.clone())));
        worker.refresh().await.unwrap();
        assert!(worker.deferred_prompt.is_none());
        loop {
            if let Update::Error { draft, .. } = rx.recv().await.unwrap() {
                assert_eq!(draft.as_deref(), Some(prompt.text.as_str()));
                break;
            }
        }
        for (session, draft) in [
            (SessionId::new(), corrected.clone()),
            (id, corrected.replace("initial λ", "edited file")),
        ] {
            assert!(worker.editor_prompt(session, draft, Vec::new()).template_input().is_none());
        }
        worker.handle(Action::Submit {
            session: worker.attached.clone().unwrap(),
            branch: worker.branch.clone().unwrap(),
            text: corrected.clone(),
            attachments: Vec::new(),
        }).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Error {draft: Some(draft), ..}) if draft == corrected));
        server.await.unwrap();
    }).await.expect("attachment and template retry must finish");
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
async fn large_template_upload_preserves_expanded_bytes_and_keeps_the_editor_draft() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let text = format!("{}\nlast line", "λ🙂".repeat(100_000));
        let id = session.id;
        let draft = "/large";
        let expected = text.clone();
        let (_, uploads) = UserPrompt::from(text.clone()).prepare().unwrap();
        let source = uploads[0].reference.clone();
        assert_eq!(
            source.sha256,
            "787733ec0e279bde9191d5669b467c1fbc6b88488420a127bfad03e6ea8bb527"
        );
        let returned = source.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            reply_to_template(&mut stream, id, draft, &expected).await;
            let request = read_request(&mut stream).await;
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
        worker.attached = Some(session.clone());
        worker
            .handle(Action::Submit {
                session,
                branch,
                text: draft.into(),
                attachments: Vec::new(),
            })
            .await
            .unwrap();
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
        assert!(matches!(&pending.after, After::Submit { draft: original } if original == draft));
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

fn archived_receipt(request: &ClientRequest, session: &Session) -> ServerResult {
    let ClientAction::Execute(command) = &request.action else {
        panic!("expected a command, got {:?}", request.action);
    };
    assert!(matches!(
        command.command,
        Command::ArchiveSession { session_id, expected_revision }
            if session_id == session.id && expected_revision == session.metadata_revision
    ));
    let mut archived = session.clone();
    archived.archived = true;
    archived.metadata_revision += 1;
    ServerResult::Command(Box::new(CommandOutcome {
        command_id: command.id,
        first_event: 1,
        last_event: 1,
        result: CommandResult::Session(archived),
    }))
}

async fn serve_empty_picker(listener: &UnixListener) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(socket);
    let page = read_request(&mut stream).await;
    assert!(matches!(page.action, ClientAction::ListSessionPage { .. }));
    reply(&mut stream, &page, ServerResult::Sessions(Vec::new())).await;
    let ephemeral = read_request(&mut stream).await;
    assert!(matches!(ephemeral.action, ClientAction::ListEphemeral));
    reply(&mut stream, &ephemeral, ServerResult::Sessions(Vec::new())).await;
}

#[tokio::test]
async fn deleting_the_attached_chat_forgets_it_and_opens_the_picker() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let target = session.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            let receipt = archived_receipt(&request, &target);
            reply(&mut stream, &request, receipt).await;
            serve_empty_picker(&listener).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.branch = Some(branch.clone());
        worker.run = Some(Run {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
            epoch: 2,
            state: RunState::Paused,
            reason: None,
            pause_requested: false,
            pause_reason: None,
        });
        worker.input_queue = Some((branch.id, Vec::new()));
        worker.goal_refresh = Some(Instant::now());
        worker.launch_prefix = Some((session.id, "prefix".into()));
        worker
            .handle(Action::Delete {
                session: session.clone(),
                ephemeral: false,
            })
            .await
            .unwrap();
        let Some(Update::Deleted(deleted)) = rx.recv().await else {
            panic!("expected the deleted chat");
        };
        assert!(deleted.archived && deleted.id == session.id);
        assert!(matches!(rx.recv().await, Some(Update::Picker(rows)) if rows.is_empty()));
        assert!(worker.attached.is_none() && worker.branch.is_none() && worker.run.is_none());
        assert!(worker.input_queue.is_none() && worker.goal_refresh.is_none());
        assert!(worker.launch_prefix.is_none() && worker.pending.is_none());
        // The deleted chat is not polled again.
        worker.refresh().await.unwrap();
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refused_delete_is_reported_once_without_a_retry() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(&request.action, ClientAction::Execute(command)
                if matches!(command.command, Command::ArchiveSession { .. })));
            reply_result(
                &mut stream,
                &request,
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message:
                        "busy: This chat is still working. Press Esc to stop it, then delete it."
                            .into(),
                }),
            )
            .await;
            let mut extra = String::new();
            assert_eq!(stream.read_line(&mut extra).await.unwrap(), 0);
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.branch = Some(branch);
        worker
            .handle(Action::Delete {
                session: session.clone(),
                ephemeral: false,
            })
            .await
            .unwrap();
        assert!(
            matches!(rx.recv().await, Some(Update::Error { message, draft: None })
            if message == "This chat is still working. Press Esc to stop it, then delete it.")
        );
        assert!(worker.pending.is_none());
        assert_eq!(worker.attached.as_ref().map(|s| s.id), Some(session.id));
        worker.finish_pending().await.unwrap();
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_full_daemon_queue_retries_the_same_delete_command() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let target = session.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let first = read_request(&mut stream).await;
            let ClientAction::Execute(command) = &first.action else {
                panic!("expected a command");
            };
            let id = command.id;
            reply_result(
                &mut stream,
                &first,
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "execution queue is full; retry the same command ID".into(),
                }),
            )
            .await;
            let retry = read_request(&mut stream).await;
            assert!(
                matches!(&retry.action, ClientAction::Execute(command) if command.id == id),
                "the retry used a new command ID"
            );
            let receipt = archived_receipt(&retry, &target);
            reply(&mut stream, &retry, receipt).await;
            serve_empty_picker(&listener).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.branch = Some(branch);
        worker
            .handle(Action::Delete {
                session: session.clone(),
                ephemeral: false,
            })
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Status(status))
            if status == "The daemon is busy; retrying the delete…"));
        assert!(worker.pending.is_some(), "the receipt was dropped");
        worker.finish_pending().await.unwrap();
        assert!(
            matches!(rx.recv().await, Some(Update::Deleted(deleted)) if deleted.id == session.id)
        );
        assert!(matches!(rx.recv().await, Some(Update::Picker(_))));
        assert!(worker.pending.is_none() && worker.attached.is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn deleting_a_picker_row_uses_a_separate_connection_and_keeps_the_attached_chat() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (attached, _) = session();
        let (row, _) = session();
        let target = row.clone();
        let server = tokio::spawn(async move {
            // A durable row is archived without binding, so a retry can replay.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            let receipt = archived_receipt(&request, &target);
            reply(&mut stream, &request, receipt).await;
            // The open picker keeps its place, so nothing reloads the listing.
            assert!(
                tokio::time::timeout(Duration::from_millis(200), listener.accept())
                    .await
                    .is_err()
            );
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(attached.clone());
        worker
            .handle(Action::Delete {
                session: row.clone(),
                ephemeral: false,
            })
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Deleted(deleted)) if deleted.id == row.id));
        assert!(rx.try_recv().is_err());
        assert_eq!(worker.attached.as_ref().map(|s| s.id), Some(attached.id));
        assert!(worker.client.is_none() && worker.pending.is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_lost_ephemeral_delete_receipt_is_recognized_on_rebinding() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            assert!(matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id));
            reply_result(
                &mut stream,
                &bind,
                Err(ProtocolError {
                    code: ErrorCode::NotFound,
                    message: "This chat was deleted.".into(),
                }),
            )
            .await;
            serve_empty_picker(&listener).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.private_scope = Some(id);
        worker.attached = Some(session.clone());
        worker.branch = Some(branch);
        worker
            .handle(Action::Delete {
                session: session.clone(),
                ephemeral: true,
            })
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Deleted(deleted)) if deleted.id == id && deleted.archived));
        assert!(matches!(rx.recv().await, Some(Update::Picker(_))));
        assert!(worker.private_scope.is_none() && worker.client.is_none());
        assert!(worker.attached.is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn refresh_leaves_a_chat_deleted_by_another_client() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let mut archived = session.clone();
        archived.archived = true;
        archived.metadata_revision += 1;
        let reply_session = archived.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GetSession { .. }));
            reply(&mut stream, &request, ServerResult::Session(reply_session)).await;
            serve_empty_picker(&listener).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session);
        worker.branch = Some(branch);
        worker.refresh().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Session(seen)) if seen == archived));
        assert!(matches!(rx.recv().await, Some(Update::Picker(_))));
        assert!(worker.attached.is_none() && worker.branch.is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_picker_omits_deleted_ephemeral_chats() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (mut session, _) = session();
        session.archived = true;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let page = read_request(&mut stream).await;
            reply(&mut stream, &page, ServerResult::Sessions(Vec::new())).await;
            let ephemeral = read_request(&mut stream).await;
            assert!(matches!(ephemeral.action, ClientAction::ListEphemeral));
            reply(
                &mut stream,
                &ephemeral,
                ServerResult::Sessions(vec![session]),
            )
            .await;
            let mut extra = String::new();
            assert_eq!(stream.read_line(&mut extra).await.unwrap(), 0);
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.picker().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Picker(rows)) if rows.is_empty()));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn attaching_a_deleted_chat_shows_the_restore_command() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let id = SessionId::new();
        let message =
            format!("This chat was deleted. Restore it with quip session unarchive {id}.");
        let refusal = message.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply_result(
                &mut stream,
                &bind,
                Err(ProtocolError {
                    code: ErrorCode::NotFound,
                    message: refusal,
                }),
            )
            .await;
        });
        let mut worker = worker(paths);
        let error = worker.attach(id).await.unwrap_err();
        assert_eq!(error.to_string(), message);
        assert!(worker.pending_attach.is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn extension_commands_bind_their_own_connection_and_refuse_a_changed_chat() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let request = ExtensionCommandRequest {
            session_id: id,
            extension: "hello".into(),
            command: "hello".into(),
            arguments: "Ada".into(),
        };
        let outcome = ExtensionCommandOutcome {
            extension: "hello".into(),
            command: "hello".into(),
            output: "Hello, Ada!".into(),
            is_error: false,
            panel: None,
            failure: None,
        };
        let list = ExtensionCommandList {
            commands: vec![ExtensionCommandInfo {
                extension: "hello".into(),
                name: "hello".into(),
                description: "Greet someone".into(),
                argument_hint: None,
            }],
            diagnostics: Vec::new(),
        };
        let server = {
            let (session, request, outcome, list) =
                (session.clone(), request.clone(), outcome.clone(), list.clone());
            tokio::spawn(async move {
                for _ in 0..2 {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(socket);
                    // An ephemeral chat's content is reachable only after binding.
                    let bind = read_request(&mut stream).await;
                    assert!(matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id));
                    reply(&mut stream, &bind, ServerResult::BoundSession { session: session.clone(), ephemeral: true }).await;
                    let next = read_request(&mut stream).await;
                    let result = match &next.action {
                        ClientAction::ListExtensionCommands { session_id, reload: true } if *session_id == id => {
                            ServerResult::ExtensionCommands(list.clone())
                        }
                        ClientAction::RunExtensionCommand(sent) if **sent == request => {
                            ServerResult::ExtensionCommand(Box::new(outcome.clone()))
                        }
                        other => panic!("unexpected extension request {other:?}"),
                    };
                    reply(&mut stream, &next, result).await;
                }
            })
        };
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.private_scope = Some(id);
        worker.list_extension_commands(id, true);
        assert!(matches!(
            rx.recv().await,
            Some(Update::ExtensionCommands { session_id, result: Ok(received) }) if session_id == id && received == list
        ));
        // The chat worker is not blocked by an unrelated pending receipt.
        worker.pending = Some(Pending {
            action: ClientAction::GetDisplayProfile,
            after: After::RunControl,
        });
        worker.handle(Action::RunExtensionCommand(request.clone())).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ExtensionCommand { session_id, result: Ok(received), .. }) if session_id == id && received == outcome
        ));
        server.await.unwrap();
        worker.attached = None;
        worker.handle(Action::RunExtensionCommand(request)).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ExtensionCommand { result: Err(message), .. }) if message.contains("active chat changed")
        ));
    })
    .await
    .unwrap();
}

/// Each request a fake daemon received, by the connection it came on, the
/// first accepted being 0.
type Seen = mpsc::UnboundedReceiver<(usize, ClientAction)>;

/// How long [`serve_slow_inventory`] takes for a chat's inventory and
/// reload: past the worker's two-second request cycle.
const SLOW: Duration = Duration::from_millis(2500);

/// A daemon that answers a chat's inventory and reload after `delay`, and
/// lists the chat's extension commands at once. Like the real daemon with
/// an idle ephemeral chat, it binds the chat only on the first connection,
/// which opened it.
fn serve_slow_inventory(
    listener: UnixListener,
    session: &Session,
    ephemeral: bool,
    inventory: &ResourceInventory,
) -> (tokio::task::JoinHandle<()>, Seen) {
    serve_resources(listener, session, ephemeral, inventory, SLOW)
}

fn serve_resources(
    listener: UnixListener,
    session: &Session,
    ephemeral: bool,
    inventory: &ResourceInventory,
    delay: Duration,
) -> (tokio::task::JoinHandle<()>, Seen) {
    serve_answers(
        listener,
        session,
        inventory,
        Answers {
            ephemeral,
            read_delay: delay,
            reload_delay: delay,
            ..Answers::default()
        },
    )
}

/// How [`serve_answers`] answers.
#[derive(Clone, Default)]
struct Answers {
    ephemeral: bool,
    /// Whether a connection other than the first may bind the chat, as the
    /// daemon lets one while an ephemeral chat runs a turn.
    bind_any: bool,
    bind_delay: Duration,
    read_delay: Duration,
    reload_delay: Duration,
    /// The daemon's refusal of a reload, if it refuses.
    reload_refusal: Option<ProtocolError>,
}

fn serve_answers(
    listener: UnixListener,
    session: &Session,
    inventory: &ResourceInventory,
    answers: Answers,
) -> (tokio::task::JoinHandle<()>, Seen) {
    let (seen, requests) = mpsc::unbounded_channel();
    let (session, inventory) = (session.clone(), inventory.clone());
    let id = session.id;
    let server = tokio::spawn(async move {
        for connection in 0usize..16 {
            let (socket, _) = listener.accept().await.unwrap();
            let (session, inventory, seen, answers) = (
                session.clone(),
                inventory.clone(),
                seen.clone(),
                answers.clone(),
            );
            tokio::spawn(async move {
                let mut stream = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    let _ = seen.send((connection, request.action.clone()));
                    let result = match &request.action {
                        ClientAction::BindSession { session_id }
                            if *session_id == id && (connection == 0 || answers.bind_any) =>
                        {
                            tokio::time::sleep(answers.bind_delay).await;
                            Ok(ServerResult::BoundSession {
                                session: session.clone(),
                                ephemeral: answers.ephemeral,
                            })
                        }
                        ClientAction::BindSession { session_id } => Err(ProtocolError {
                            code: ErrorCode::NotFound,
                            message: format!("session {session_id} was not found"),
                        }),
                        ClientAction::GetActiveRun { .. } => Ok(ServerResult::ActiveRun(None)),
                        ClientAction::GetSessionResources { session_id } if *session_id == id => {
                            tokio::time::sleep(answers.read_delay).await;
                            Ok(ServerResult::SessionResources(inventory.clone()))
                        }
                        ClientAction::ReloadSessionResources { session_id }
                            if *session_id == id =>
                        {
                            tokio::time::sleep(answers.reload_delay).await;
                            match &answers.reload_refusal {
                                Some(refusal) => Err(refusal.clone()),
                                None => {
                                    Ok(ServerResult::ResourcesReloaded(Box::new(ResourceReload {
                                        inventory: inventory.clone(),
                                        mcp: McpReload::Restarted,
                                    })))
                                }
                            }
                        }
                        ClientAction::ListExtensionCommands {
                            session_id,
                            reload: true,
                        } if *session_id == id => Ok(ServerResult::ExtensionCommands(
                            ExtensionCommandList::default(),
                        )),
                        other => panic!("unexpected request {other:?}"),
                    };
                    let response = ServerResponse {
                        version: PROTOCOL_VERSION,
                        request_id: request.request_id,
                        result,
                    };
                    let mut bytes = serde_json::to_vec(&response).unwrap();
                    bytes.push(b'\n');
                    // A replaced read has closed its connection.
                    let _ = stream.get_mut().write_all(&bytes).await;
                }
            });
        }
    });
    (server, requests)
}

fn drain(requests: &mut Seen) -> Vec<(usize, ClientAction)> {
    let mut seen = Vec::new();
    while let Ok(request) = requests.try_recv() {
        seen.push(request);
    }
    seen
}

#[tokio::test]
async fn a_slow_inventory_arrives_on_its_own_connection_while_the_worker_keeps_answering() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            ..Default::default()
        };
        let (server, mut requests) = serve_slow_inventory(listener, &session, false, &inventory);
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        let active_run = ClientAction::GetActiveRun { session_id: id };
        assert!(matches!(worker.ask(active_run.clone()).await, Ok(ServerResult::ActiveRun(None))));

        // A newer read replaces an older one, also while a chat command
        // waits for its receipt.
        worker.pending = Some(Pending {
            action: ClientAction::GetDisplayProfile,
            after: After::RunControl,
        });
        let started = Instant::now();
        worker.handle(Action::ReadResources(id)).await.unwrap();
        worker.handle(Action::ReadResources(id)).await.unwrap();
        // The worker keeps answering while the inventory is read.
        assert!(matches!(worker.ask(active_run.clone()).await, Ok(ServerResult::ActiveRun(None))));
        assert!(matches!(
            rx.recv().await,
            Some(Update::Resources { session_id, inventory: received })
                if session_id == id && received == inventory
        ));
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert!(worker.ask(active_run).await.is_ok());
        // Nothing else arrives from the replaced read.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(rx.try_recv().is_err());
        server.abort();

        let seen = drain(&mut requests);
        let worker_requests: Vec<_> = seen.iter().filter(|(connection, _)| *connection == 0).collect();
        assert_eq!(worker_requests.len(), 3, "{seen:?}");
        assert!(worker_requests.iter().all(
            |(_, action)| matches!(action, ClientAction::GetActiveRun { session_id } if *session_id == id)
        ));
        // Each read asked on a connection of its own, without binding.
        let reads: Vec<_> = seen.iter().filter(|(connection, _)| *connection > 0).collect();
        assert!(!reads.is_empty());
        assert!(reads.iter().all(
            |(_, action)| matches!(action, ClientAction::GetSessionResources { session_id } if *session_id == id)
        ), "{seen:?}");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_slow_ephemeral_inventory_arrives_on_the_connection_that_keeps_the_chat_bound() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            ..Default::default()
        };
        let (server, mut requests) = serve_slow_inventory(listener, &session, true, &inventory);
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.private_scope = Some(id);
        let active_run = ClientAction::GetActiveRun { session_id: id };
        assert!(matches!(
            worker.ask(active_run.clone()).await,
            Ok(ServerResult::ActiveRun(None))
        ));

        // The read waits past the worker's usual two seconds without
        // dropping the connection that keeps the chat.
        let started = Instant::now();
        worker.read_resources(id).await;
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::Resources { session_id, inventory: received })
                if session_id == id && received == inventory
        ));
        assert!(matches!(
            worker.ask(active_run).await,
            Ok(ServerResult::ActiveRun(None))
        ));
        server.abort();

        // One connection, bound once, carried everything.
        let seen = drain(&mut requests);
        let actions: Vec<_> = seen
            .iter()
            .map(|(connection, action)| {
                assert_eq!(*connection, 0, "{seen:?}");
                action
            })
            .collect();
        assert!(
            matches!(
                actions[..],
                [
                    ClientAction::BindSession { session_id: bound },
                    ClientAction::GetActiveRun { .. },
                    ClientAction::GetSessionResources { session_id: read },
                    ClientAction::GetActiveRun { .. },
                ] if *bound == id && *read == id
            ),
            "{seen:?}"
        );
    })
    .await
    .unwrap();
}

/// The next update other than an extension command list, which a reload
/// also asks for.
async fn next_resource_update(rx: &mut mpsc::Receiver<Update>) -> Update {
    loop {
        match rx.recv().await {
            Some(Update::ExtensionCommands { .. }) => {}
            Some(update) => return update,
            None => panic!("the worker stopped"),
        }
    }
}

#[tokio::test]
async fn a_reload_runs_on_its_own_connection_while_the_worker_keeps_answering() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            ..Default::default()
        };
        let (server, mut requests) = serve_slow_inventory(listener, &session, false, &inventory);
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        let active_run = ClientAction::GetActiveRun { session_id: id };
        assert!(matches!(
            worker.ask(active_run.clone()).await,
            Ok(ServerResult::ActiveRun(None))
        ));

        // It does not wait for a chat command's receipt.
        worker.pending = Some(Pending {
            action: ClientAction::GetDisplayProfile,
            after: After::RunControl,
        });
        let started = Instant::now();
        worker.handle(Action::Reload(id)).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            worker.ask(active_run.clone()).await,
            Ok(ServerResult::ActiveRun(None))
        ));
        // The extensions are listed again with a restart.
        assert!(matches!(
            rx.recv().await,
            Some(Update::ExtensionCommands { session_id, result: Ok(_) }) if session_id == id
        ));
        let Some(Update::Reloaded {
            session_id,
            result: Ok(reload),
        }) = rx.recv().await
        else {
            panic!("expected the reload's answer");
        };
        assert_eq!(session_id, id);
        assert_eq!(
            reload,
            ResourceReload {
                inventory: inventory.clone(),
                mcp: McpReload::Restarted
            }
        );
        assert!(started.elapsed() >= Duration::from_secs(2));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(rx.try_recv().is_err());
        assert!(worker.ask(active_run).await.is_ok());
        server.abort();

        let seen = drain(&mut requests);
        assert!(
            seen.iter()
                .filter(|(connection, _)| *connection == 0)
                .all(|(_, action)| matches!(action, ClientAction::GetActiveRun { .. })),
            "{seen:?}"
        );
        // The reload and the listing each asked on a connection of their
        // own, without binding.
        let side: Vec<_> = seen
            .iter()
            .filter(|(connection, _)| *connection > 0)
            .map(|(_, action)| action)
            .collect();
        assert!(side.iter().any(|action| matches!(
            action,
            ClientAction::ReloadSessionResources { session_id } if *session_id == id
        )));
        assert!(side.iter().any(|action| matches!(
            action,
            ClientAction::ListExtensionCommands { session_id, reload: true } if *session_id == id
        )));
        assert!(
            side.iter()
                .all(|action| !matches!(action, ClientAction::BindSession { .. })),
            "{seen:?}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_reload_that_times_out_fails_and_leaves_the_worker_connection_open() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let (server, mut requests) = serve_resources(
            listener,
            &session,
            false,
            &ResourceInventory::default(),
            Duration::from_secs(3600),
        );
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.resources.set_timeout(Duration::from_millis(300));
        worker.attached = Some(session.clone());
        let active_run = ClientAction::GetActiveRun { session_id: id };
        assert!(worker.ask(active_run.clone()).await.is_ok());
        worker.handle(Action::Reload(id)).await.unwrap();
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Reloaded { session_id, result: Err(message) }
                if session_id == id && message == resources::RELOAD_TIMED_OUT
        ));
        assert_eq!(
            resources::RELOAD_TIMED_OUT,
            "the daemon did not answer within 30 seconds"
        );
        // The worker's connection, which would keep an ephemeral chat, was
        // never used for it and still answers.
        assert!(worker.ask(active_run).await.is_ok());
        server.abort();
        let seen = drain(&mut requests);
        let worker_requests: Vec<_> = seen
            .iter()
            .filter(|(connection, _)| *connection == 0)
            .collect();
        assert_eq!(worker_requests.len(), 2, "{seen:?}");
    })
    .await
    .unwrap();
}

/// A worker attached to `session`, which is persistent until a test says
/// otherwise, and the updates it sends.
fn resource_worker(paths: RuntimePaths, session: &Session) -> (Worker, mpsc::Receiver<Update>) {
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(session.clone());
    (worker, rx)
}

#[tokio::test]
async fn a_read_that_a_failed_reload_overtook_still_arrives() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            ..Default::default()
        };
        let (server, _requests) = serve_answers(
            listener,
            &session,
            &inventory,
            Answers {
                read_delay: Duration::from_millis(400),
                reload_refusal: Some(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "busy: the daemon is stopping".into(),
                }),
                ..Answers::default()
            },
        );
        let (mut worker, mut rx) = resource_worker(paths, &session);
        // As when /reload follows the read at attach, or the one after a
        // /settings save.
        worker.handle(Action::ReadResources(id)).await.unwrap();
        worker.handle(Action::Reload(id)).await.unwrap();
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Reloaded { session_id, result: Err(message) }
                if session_id == id && message == "the daemon is stopping"
        ));
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Resources { session_id, inventory: received }
                if session_id == id && received == inventory
        ));
        server.abort();
    })
    .await
    .unwrap();
}

/// Reads and then reloads a persistent chat's resources with a daemon that
/// answers the read after `read` and the reload after `reload`, and names
/// the read's and the reload's updates in the order they arrived.
async fn read_then_reload(read: Duration, reload: Duration) -> Vec<&'static str> {
    let (_directory, paths, listener) = fixture();
    let (session, _) = session();
    let id = session.id;
    let (server, _requests) = serve_answers(
        listener,
        &session,
        &ResourceInventory::default(),
        Answers {
            read_delay: read,
            reload_delay: reload,
            ..Answers::default()
        },
    );
    let (mut worker, mut rx) = resource_worker(paths, &session);
    worker.handle(Action::ReadResources(id)).await.unwrap();
    worker.handle(Action::Reload(id)).await.unwrap();
    tokio::time::sleep(read.max(reload) + Duration::from_millis(400)).await;
    server.abort();
    let mut updates = Vec::new();
    while let Ok(update) = rx.try_recv() {
        updates.push(match update {
            Update::ExtensionCommands { .. } => continue,
            Update::Resources { session_id, .. } if session_id == id => "inventory",
            Update::Reloaded {
                session_id,
                result: Ok(_),
            } if session_id == id => "reloaded",
            _ => "other",
        });
    }
    updates
}

#[tokio::test]
async fn a_read_never_replaces_the_inventory_of_a_reload_that_overtook_it() {
    assert_eq!(
        read_then_reload(Duration::from_millis(600), Duration::from_millis(100)).await,
        ["reloaded"]
    );
    // A read that finishes first arrives before the reload's answer.
    assert_eq!(
        read_then_reload(Duration::from_millis(100), Duration::from_millis(400)).await,
        ["inventory", "reloaded"]
    );
}

/// A running turn in `session`.
fn running_run(session: &Session) -> Run {
    Run {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        epoch: 1,
        state: RunState::Running,
        reason: None,
        pause_requested: false,
        pause_reason: None,
    }
}

#[tokio::test]
async fn an_ephemeral_chat_that_runs_a_turn_reads_on_a_bound_connection_of_its_own() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            ..Default::default()
        };
        let (server, mut requests) = serve_answers(
            listener,
            &session,
            &inventory,
            Answers {
                ephemeral: true,
                bind_any: true,
                read_delay: SLOW,
                ..Answers::default()
            },
        );
        let (mut worker, mut rx) = resource_worker(paths, &session);
        worker.private_scope = Some(id);
        let active_run = ClientAction::GetActiveRun { session_id: id };
        assert!(worker.ask(active_run.clone()).await.is_ok());
        worker.run = Some(running_run(&session));

        // The worker keeps polling the turn while the inventory is read.
        let started = Instant::now();
        worker.handle(Action::ReadResources(id)).await.unwrap();
        assert!(worker.ask(active_run).await.is_ok());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Resources { session_id, inventory: received }
                if session_id == id && received == inventory
        ));
        server.abort();

        let seen = drain(&mut requests);
        let read_on = seen
            .iter()
            .find(|(_, action)| matches!(action, ClientAction::GetSessionResources { .. }))
            .map(|(connection, _)| *connection)
            .unwrap();
        assert_ne!(read_on, 0, "{seen:?}");
        let side: Vec<_> = seen
            .iter()
            .filter(|(connection, _)| *connection == read_on)
            .map(|(_, action)| action)
            .collect();
        assert!(
            matches!(
                side[..],
                [
                    ClientAction::BindSession { session_id: bound },
                    ClientAction::GetSessionResources { session_id: read },
                ] if *bound == id && *read == id
            ),
            "{seen:?}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_ephemeral_read_uses_the_worker_connection_when_the_turn_ended_meanwhile() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            ..Default::default()
        };
        // The daemon refuses a second connection's binding: the turn the
        // worker last saw has ended.
        let (server, mut requests) = serve_answers(
            listener,
            &session,
            &inventory,
            Answers {
                ephemeral: true,
                ..Answers::default()
            },
        );
        let (mut worker, mut rx) = resource_worker(paths, &session);
        worker.private_scope = Some(id);
        assert!(
            worker
                .ask(ClientAction::GetActiveRun { session_id: id })
                .await
                .is_ok()
        );
        worker.run = Some(running_run(&session));
        worker.handle(Action::ReadResources(id)).await.unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::Resources { session_id, inventory: received })
                if session_id == id && received == inventory
        ));
        server.abort();
        let seen = drain(&mut requests);
        assert!(
            seen.iter().any(|(connection, action)| *connection == 0
                && matches!(action, ClientAction::GetSessionResources { .. })),
            "{seen:?}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_ephemeral_reload_names_the_30_second_wait_only_when_the_reply_took_it() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        // Binding the reopened connection takes past its two seconds.
        let (server, _requests) = serve_answers(
            listener,
            &session,
            &ResourceInventory::default(),
            Answers {
                ephemeral: true,
                bind_delay: Duration::from_secs(3600),
                ..Answers::default()
            },
        );
        let (mut worker, mut rx) = resource_worker(paths, &session);
        worker.private_scope = Some(id);
        worker.handle(Action::Reload(id)).await.unwrap();
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Reloaded { session_id, result: Err(message) }
                if session_id == id && message == "daemon response timed out; reconnecting"
        ));
        server.abort();

        // A reply that takes the whole wait does, and closes the
        // connection, since the reply may still come.
        let (_directory, paths, listener) = fixture();
        let (server, _requests) = serve_answers(
            listener,
            &session,
            &ResourceInventory::default(),
            Answers {
                ephemeral: true,
                reload_delay: Duration::from_secs(3600),
                ..Answers::default()
            },
        );
        let (mut worker, mut rx) = resource_worker(paths, &session);
        worker.private_scope = Some(id);
        worker.resources.set_timeout(Duration::from_millis(300));
        assert!(
            worker
                .ask(ClientAction::GetActiveRun { session_id: id })
                .await
                .is_ok()
        );
        worker.handle(Action::Reload(id)).await.unwrap();
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Reloaded { session_id, result: Err(message) }
                if session_id == id && message == resources::RELOAD_TIMED_OUT
        ));
        assert!(worker.client.is_none());
        server.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_ephemeral_reload_answers_on_the_connection_that_keeps_the_chat_bound() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            ..Default::default()
        };
        let (server, mut requests) = serve_slow_inventory(listener, &session, true, &inventory);
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.private_scope = Some(id);
        let active_run = ClientAction::GetActiveRun { session_id: id };
        assert!(worker.ask(active_run.clone()).await.is_ok());

        let started = Instant::now();
        worker.handle(Action::Reload(id)).await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Reloaded { session_id, result: Ok(reload) }
                if session_id == id && reload.inventory == inventory
        ));
        assert!(worker.ask(active_run).await.is_ok());
        server.abort();

        // The worker's connection, bound once, carried the reload.
        let seen = drain(&mut requests);
        let worker_requests: Vec<_> = seen
            .iter()
            .filter(|(connection, _)| *connection == 0)
            .map(|(_, action)| action)
            .collect();
        assert!(
            matches!(
                worker_requests[..],
                [
                    ClientAction::BindSession { session_id: bound },
                    ClientAction::GetActiveRun { .. },
                    ClientAction::ReloadSessionResources { session_id: reloaded },
                    ClientAction::GetActiveRun { .. },
                ] if *bound == id && *reloaded == id
            ),
            "{seen:?}"
        );
        assert!(
            seen.iter().all(|(connection, action)| *connection == 0
                || !matches!(action, ClientAction::ReloadSessionResources { .. })),
            "{seen:?}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_reload_for_a_chat_no_longer_open_is_answered_at_once() {
    let (_directory, paths, _listener) = fixture();
    let (session, _) = session();
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.handle(Action::Reload(session.id)).await.unwrap();
    assert!(matches!(
        rx.try_recv(),
        Ok(Update::Reloaded { session_id, result: Err(message) })
            if session_id == session.id && message == "the chat is no longer open"
    ));
}

#[tokio::test]
async fn cancelling_an_extension_command_closes_its_connection() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let request = ExtensionCommandRequest {
            session_id: id,
            extension: "hello".into(),
            command: "hello".into(),
            arguments: String::new(),
        };
        let (received, received_ready) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let next = read_request(&mut stream).await;
            assert!(matches!(next.action, ClientAction::RunExtensionCommand(_)));
            received.send(()).unwrap();
            // The daemon sees end of input, which cancels the command.
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).await.unwrap();
            assert!(rest.is_empty());
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.handle(Action::RunExtensionCommand(request.clone())).await.unwrap();
        received_ready.await.unwrap();
        // Another chat cannot cancel it.
        worker
            .handle(Action::CancelExtensionCommand(SessionId::new()))
            .await
            .unwrap();
        worker.handle(Action::CancelExtensionCommand(id)).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ExtensionCommandCancelled { session_id, command }) if session_id == id && command == "hello"
        ));
        server.await.unwrap();
        // Nothing is running now, so a second cancel is ignored.
        worker.handle(Action::CancelExtensionCommand(id)).await.unwrap();
        assert!(rx.try_recv().is_err());
    })
    .await
    .unwrap();
}

/// Serves the requests a worker makes while attaching any of `chats`. Each
/// extension command reports its chat when it starts and again when its
/// connection closes, which is how the daemon learns to cancel it.
fn serve_chats(
    listener: UnixListener,
    chats: Vec<(Session, Branch)>,
    commands: mpsc::UnboundedSender<(SessionId, &'static str)>,
) -> tokio::task::JoinHandle<()> {
    let chats = std::sync::Arc::new(chats);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (chats, commands) = (chats.clone(), commands.clone());
            tokio::spawn(async move {
                let mut stream = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    let result = match &request.action {
                        ClientAction::BindSession { session_id } => chats
                            .iter()
                            .find(|(session, _)| session.id == *session_id)
                            .map(|(session, _)| ServerResult::BoundSession {
                                session: session.clone(),
                                ephemeral: false,
                            }),
                        ClientAction::GetBranch { branch_id } => chats
                            .iter()
                            .find(|(_, branch)| branch.id == *branch_id)
                            .map(|(_, branch)| ServerResult::Branch(branch.clone())),
                        ClientAction::ReadBranch { .. } => Some(ServerResult::Nodes(Vec::new())),
                        ClientAction::GetActiveRun { .. } => Some(ServerResult::ActiveRun(None)),
                        ClientAction::GetQueuedInputs { .. } => {
                            Some(ServerResult::QueuedInputs(Vec::new()))
                        }
                        ClientAction::ListExtensionCommands { .. } => Some(
                            ServerResult::ExtensionCommands(ExtensionCommandList::default()),
                        ),
                        ClientAction::RunExtensionCommand(command) => {
                            let session_id = command.session_id;
                            commands.send((session_id, "started")).unwrap();
                            let mut rest = Vec::new();
                            let _ = stream.read_to_end(&mut rest).await;
                            commands.send((session_id, "closed")).unwrap();
                            return;
                        }
                        _ => None,
                    };
                    let result = result.ok_or(ProtocolError {
                        code: ErrorCode::NotFound,
                        message: "not served by this fixture".into(),
                    });
                    reply_result(&mut stream, &request, result).await;
                }
            });
        }
    })
}

#[tokio::test]
async fn leaving_a_chat_cancels_its_extension_command_so_others_can_run() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let first = session();
        let second = session();
        let (commands_tx, mut commands) = mpsc::unbounded_channel();
        let server = serve_chats(listener, vec![first.clone(), second.clone()], commands_tx);
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        let request = |session_id| ExtensionCommandRequest {
            session_id,
            extension: "hello".into(),
            command: "hello".into(),
            arguments: String::new(),
        };

        worker.attach(first.0.id).await.unwrap();
        worker
            .handle(Action::RunExtensionCommand(request(first.0.id)))
            .await
            .unwrap();
        assert_eq!(commands.recv().await, Some((first.0.id, "started")));
        // A second command in the same chat waits for the first.
        worker
            .handle(Action::RunExtensionCommand(request(first.0.id)))
            .await
            .unwrap();
        // Reattaching the same chat keeps the command.
        worker.attach(first.0.id).await.unwrap();
        assert!(worker.extensions.running.is_some());

        // Opening another chat closes the command's connection.
        worker.attach(second.0.id).await.unwrap();
        assert_eq!(commands.recv().await, Some((first.0.id, "closed")));
        assert!(worker.extensions.running.is_none());
        worker
            .handle(Action::RunExtensionCommand(request(second.0.id)))
            .await
            .unwrap();
        assert_eq!(commands.recv().await, Some((second.0.id, "started")));

        // Deleting the chat cancels its command too.
        worker.forget_attached();
        assert_eq!(commands.recv().await, Some((second.0.id, "closed")));
        assert!(worker.extensions.running.is_none());

        let mut refusals = 0;
        while let Ok(update) = rx.try_recv() {
            if let Update::ExtensionCommand {
                result: Err(message),
                ..
            } = update
            {
                assert!(message.contains("still running"), "{message}");
                refusals += 1;
            }
        }
        assert_eq!(refusals, 1, "only the command in the busy chat waits");
        server.abort();
    })
    .await
    .unwrap();
}

/// Serves staged imports of any file with `preview`, committing to `imported`.
/// Chats answer as `serve_chats` does, a deleted one with the daemon's
/// restore advice, and `deleted` marks every chat deleted by another client.
/// Each transfer connection reports when it closes, which is when the daemon
/// discards the file it staged.
fn serve_imports(
    listener: UnixListener,
    chats: Vec<(Session, Branch)>,
    deleted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    preview: SessionImportPreview,
    imported: Session,
    closed: mpsc::UnboundedSender<()>,
) -> tokio::task::JoinHandle<()> {
    use std::sync::atomic::Ordering;
    let shared = std::sync::Arc::new((chats, preview, imported));
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (shared, deleted, closed) = (shared.clone(), deleted.clone(), closed.clone());
            tokio::spawn(async move {
                let (chats, preview, imported) = &*shared;
                let mut stream = BufReader::new(socket);
                let mut staging = false;
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        if staging {
                            let _ = closed.send(());
                        }
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    let chat = |id: SessionId| {
                        chats.iter().find(|(session, _)| session.id == id).map(
                            |(session, branch)| {
                                let mut session = session.clone();
                                session.archived |= deleted.load(Ordering::SeqCst);
                                (session, branch.clone())
                            },
                        )
                    };
                    let result = match &request.action {
                        ClientAction::BindSession { session_id } => match chat(*session_id) {
                            Some((session, _)) if session.archived => Err(ProtocolError {
                                code: ErrorCode::NotFound,
                                message: format!(
                                    "This chat was deleted. Restore it with quip session unarchive {}.",
                                    session.id
                                ),
                            }),
                            Some((session, _)) => Ok(ServerResult::BoundSession {
                                session,
                                ephemeral: false,
                            }),
                            None => Err(ProtocolError {
                                code: ErrorCode::NotFound,
                                message: "unknown chat".into(),
                            }),
                        },
                        ClientAction::GetSession { session_id } => chat(*session_id)
                            .map(|(session, _)| ServerResult::Session(session))
                            .ok_or(ProtocolError {
                                code: ErrorCode::NotFound,
                                message: "unknown chat".into(),
                            }),
                        ClientAction::GetBranch { branch_id } => chats
                            .iter()
                            .find(|(_, branch)| branch.id == *branch_id)
                            .map(|(_, branch)| ServerResult::Branch(branch.clone()))
                            .ok_or(ProtocolError {
                                code: ErrorCode::NotFound,
                                message: "unknown branch".into(),
                            }),
                        ClientAction::ReadBranch { .. } => Ok(ServerResult::Nodes(Vec::new())),
                        ClientAction::GetActiveRun { .. } => Ok(ServerResult::ActiveRun(None)),
                        ClientAction::GetQueuedInputs { .. } => {
                            Ok(ServerResult::QueuedInputs(Vec::new()))
                        }
                        ClientAction::ListSessionPage { .. } | ClientAction::ListEphemeral => {
                            Ok(ServerResult::Sessions(Vec::new()))
                        }
                        ClientAction::ListExtensionCommands { .. } => Ok(
                            ServerResult::ExtensionCommands(ExtensionCommandList::default()),
                        ),
                        ClientAction::SessionTransfer(action) => {
                            staging = true;
                            Ok(ServerResult::SessionTransfer(Box::new(match &**action {
                                SessionTransferAction::BeginImport { .. } => {
                                    SessionTransferResult::Received { length: 0 }
                                }
                                SessionTransferAction::Write { offset, base64 } => {
                                    let length = base64::engine::general_purpose::STANDARD
                                        .decode(base64)
                                        .unwrap()
                                        .len()
                                        as u64;
                                    SessionTransferResult::Received {
                                        length: offset + length,
                                    }
                                }
                                SessionTransferAction::Inspect => {
                                    SessionTransferResult::Inspected(preview.clone())
                                }
                                SessionTransferAction::Commit { .. } => {
                                    SessionTransferResult::Imported(SessionImportReceipt {
                                        session: imported.clone(),
                                        format: preview.format,
                                        applied: preview.existing.is_none(),
                                    })
                                }
                                other => panic!("unexpected transfer action {other:?}"),
                            })))
                        }
                        other => Err(ProtocolError {
                            code: ErrorCode::NotFound,
                            message: format!("not served by this fixture: {other:?}"),
                        }),
                    };
                    reply_result(&mut stream, &request, result).await;
                }
            });
        }
    })
}

fn preview(existing: Option<SessionId>, cwd: &str) -> SessionImportPreview {
    SessionImportPreview {
        format: SessionImportFormat::Quip,
        sha256: "0".repeat(64),
        name: "imported".into(),
        cwd: Some(cwd.into()),
        branches: 1,
        nodes: 1,
        existing,
    }
}

#[tokio::test]
async fn reimporting_a_deleted_chats_file_reports_how_to_restore_it() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let file = directory.path().join("chat.jsonl");
        std::fs::write(&file, b"{}\n").unwrap();
        let (mut archived, branch) = session();
        archived.archived = true;
        let (closed_tx, mut closed) = mpsc::unbounded_channel();
        let server = serve_imports(
            listener,
            vec![(archived.clone(), branch)],
            Default::default(),
            preview(Some(archived.id), "/project"),
            archived.clone(),
            closed_tx,
        );
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker
            .handle(Action::Import {
                path: file,
                display: "chat.jsonl".into(),
            })
            .await
            .unwrap();
        let mut failures = Vec::new();
        while let Ok(update) = rx.try_recv() {
            assert!(!matches!(update, Update::Attached { .. }));
            if let Update::TransferFailed(message) = update {
                failures.push(message);
            }
        }
        assert_eq!(
            failures,
            [format!(
                "Session already imported from: chat.jsonl. This chat was deleted. Restore it with quip session unarchive {}.",
                archived.id
            )]
        );
        assert!(worker.attached.is_none() && worker.pending_attach.is_none());
        // The transfer connection is gone, so the daemon keeps no file.
        assert_eq!(closed.recv().await, Some(()));
        server.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_remote_delete_discards_a_staged_import() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let file = directory.path().join("chat.jsonl");
        std::fs::write(&file, b"{}\n").unwrap();
        let chat = session();
        let deleted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (closed_tx, mut closed) = mpsc::unbounded_channel();
        let server = serve_imports(
            listener,
            vec![chat.clone()],
            deleted.clone(),
            preview(None, "/quip-test-missing/recorded project"),
            chat.0.clone(),
            closed_tx,
        );
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.attach(chat.0.id).await.unwrap();
        worker
            .handle(Action::Import {
                path: file,
                display: "chat.jsonl".into(),
            })
            .await
            .unwrap();
        let mut asked = false;
        while let Ok(update) = rx.try_recv() {
            asked |= matches!(
                &update,
                Update::ImportDirectoryMissing { recorded, .. }
                    if recorded == "/quip-test-missing/recorded project"
            );
        }
        assert!(asked);
        assert!(worker.staged_import.is_some());
        assert!(closed.try_recv().is_err());

        // Another client deletes the attached chat while the question is open.
        deleted.store(true, std::sync::atomic::Ordering::SeqCst);
        worker.refresh().await.unwrap();
        assert!(worker.staged_import.is_none());
        assert!(worker.attached.is_none());
        assert_eq!(closed.recv().await, Some(()));
        server.abort();
    })
    .await
    .unwrap();
}

fn mcp_view(session_id: SessionId, state: McpConnectionState) -> Box<McpSessionView> {
    Box::new(McpSessionView {
        session_id,
        settings_path: "/cfg/settings.toml".into(),
        notices: Vec::new(),
        restriction: None,
        servers: vec![McpServerView {
            server: McpServerRef::Configured("notes".into()),
            name: "notes".into(),
            scope: McpServerScope::Global,
            source: "/cfg/settings.toml".into(),
            override_source: None,
            transport: Some(McpTransport::Stdio),
            target: "/opt/notes".into(),
            enabled: true,
            state,
            attempt: 1,
            tools: Vec::new(),
            tools_omitted: 0,
        }],
    })
}

/// The next MCP view update, unboxed.
async fn mcp_update(
    rx: &mut mpsc::Receiver<Update>,
    id: SessionId,
) -> Result<McpSessionView, String> {
    match rx.recv().await {
        Some(Update::McpSession {
            session_id,
            update: McpUpdate::View(view),
        }) if session_id == id => view.map(|view| *view),
        _ => panic!("expected an MCP view update"),
    }
}

#[tokio::test]
async fn the_mcp_manager_polls_on_its_own_bound_connection_while_it_is_open() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let server = {
            let session = session.clone();
            tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                // An ephemeral chat's view is reachable only after binding.
                let bind = read_request(&mut stream).await;
                assert!(matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id));
                reply(&mut stream, &bind, ServerResult::BoundSession { session, ephemeral: true }).await;
                let mut connecting = true;
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        seen_tx.send(None).unwrap();
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    let ClientAction::Mcp(mcp) = &request.action else {
                        panic!("unexpected request {:?}", request.action);
                    };
                    assert_eq!(mcp.session_id, id);
                    seen_tx.send(Some((mcp.action.clone(), Instant::now()))).unwrap();
                    let state = if std::mem::take(&mut connecting) {
                        McpConnectionState::Connecting
                    } else {
                        McpConnectionState::Connected
                    };
                    reply(&mut stream, &request, ServerResult::McpSession(mcp_view(id, state))).await;
                }
            })
        };
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.private_scope = Some(id);
        // A pending chat command receipt does not hold the manager up.
        worker.pending = Some(Pending {
            action: ClientAction::GetDisplayProfile,
            after: After::RunControl,
        });
        let (open, closed) = oneshot::channel::<()>();
        worker.handle(Action::McpPanel { session_id: id, closed }).await.unwrap();
        let (opened, opened_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(opened, McpSessionAction::View { connect: true, keepalive: true });
        assert_eq!(
            mcp_update(&mut rx, id).await.unwrap().servers[0].state,
            McpConnectionState::Connecting
        );
        // A connecting server is polled four times a second.
        let (poll, polled_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(poll, McpSessionAction::View { connect: false, keepalive: true });
        let interval = polled_at - opened_at;
        assert!((Duration::from_millis(200)..Duration::from_millis(1500)).contains(&interval), "{interval:?}");
        assert_eq!(
            mcp_update(&mut rx, id).await.unwrap().servers[0].state,
            McpConnectionState::Connected
        );
        // Otherwise every two seconds.
        let (poll, idle_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(poll, McpSessionAction::View { connect: false, keepalive: true });
        let interval = idle_at - polled_at;
        assert!((Duration::from_millis(1900)..Duration::from_secs(4)).contains(&interval), "{interval:?}");
        mcp_update(&mut rx, id).await.unwrap();
        let reconnect = McpSessionAction::Reconnect {
            server: McpServerRef::Configured("notes".into()),
            expected_attempt: Some(1),
        };
        worker
            .handle(Action::McpControl(McpSessionRequest { session_id: id, action: reconnect.clone() }))
            .await
            .unwrap();
        assert_eq!(seen.recv().await.unwrap().unwrap().0, reconnect);
        mcp_update(&mut rx, id).await.unwrap();
        // Closing the manager drops its sender, which stops the polling with
        // no action, but keeps the connection.
        drop(open);
        assert!(tokio::time::timeout(Duration::from_millis(2500), seen.recv()).await.is_err());
        // Opening it again connects and polls again.
        let (_open, closed) = oneshot::channel::<()>();
        worker.handle(Action::McpPanel { session_id: id, closed }).await.unwrap();
        let (reopened, reopened_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(reopened, McpSessionAction::View { connect: true, keepalive: true });
        mcp_update(&mut rx, id).await.unwrap();
        let (poll, polled_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(poll, McpSessionAction::View { connect: false, keepalive: true });
        assert!(polled_at - reopened_at >= Duration::from_millis(1900));
        mcp_update(&mut rx, id).await.unwrap();
        // Leaving the chat closes it.
        worker.forget_attached();
        assert_eq!(seen.recv().await, Some(None));
        server.await.unwrap();
        assert!(rx.try_recv().is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_mcp_manager_reports_a_lost_daemon_and_reconnects_at_its_next_poll() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let (closed_tx, closed) = oneshot::channel();
        let server = tokio::spawn(async move {
            // The daemon answers once, while a server connects, and goes away.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            reply(&mut stream, &request, ServerResult::McpSession(mcp_view(id, McpConnectionState::Connecting))).await;
            drop(stream);
            // A new daemon answers the next poll.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(&request.action, ClientAction::Mcp(mcp) if mcp.action == McpSessionAction::View { connect: false, keepalive: true }));
            reply(&mut stream, &request, ServerResult::McpSession(mcp_view(id, McpConnectionState::Connected))).await;
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).await.unwrap();
            closed_tx.send(()).unwrap();
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        // A chat that is not attached gets no watch.
        let (_open, panel_closed) = oneshot::channel::<()>();
        worker.handle(Action::McpPanel { session_id: id, closed: panel_closed }).await.unwrap();
        assert!(worker.mcp.is_idle());
        worker.attached = Some(session.clone());
        let (_open, panel_closed) = oneshot::channel::<()>();
        worker.handle(Action::McpPanel { session_id: id, closed: panel_closed }).await.unwrap();
        mcp_update(&mut rx, id).await.unwrap();
        assert_eq!(mcp_update(&mut rx, id).await, Err(MCP_LOST.to_owned()));
        assert_eq!(
            mcp_update(&mut rx, id).await.unwrap().servers[0].state,
            McpConnectionState::Connected
        );
        // Attaching another chat ends the watch and its connection.
        worker.leave_mcp(Some(SessionId::new()));
        closed.await.unwrap();
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// A settings host that records each switch, taking `delay` over the first,
/// and refuses the servers named in `refuse`.
struct SwitchHost {
    calls: std::sync::Mutex<Vec<(McpServerRef, bool)>>,
    delay: Duration,
    refuse: &'static [&'static str],
}

impl crate::settings::Source for SwitchHost {
    fn open(&self, _paths: &RuntimePaths) -> Result<crate::settings::Snapshot, String> {
        Err("not opened in this test".into())
    }

    fn set_mcp_enabled(
        &self,
        _paths: &RuntimePaths,
        server: &McpServerRef,
        enabled: bool,
    ) -> Result<Revision, String> {
        if self.calls.lock().unwrap().is_empty() {
            std::thread::sleep(self.delay);
        }
        self.calls.lock().unwrap().push((server.clone(), enabled));
        match server {
            McpServerRef::Configured(name) if self.refuse.contains(&name.as_str()) => {
                Err("conflict: another client saved first".into())
            }
            _ => Ok(5),
        }
    }
}

#[tokio::test]
async fn mcp_switches_save_in_order_then_apply_and_a_failure_reaches_a_closed_manager() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                let ClientAction::Mcp(mcp) = &request.action else {
                    panic!("unexpected request {:?}", request.action);
                };
                seen_tx.send(mcp.action.clone()).unwrap();
                reply(
                    &mut stream,
                    &request,
                    ServerResult::McpSession(mcp_view(id, McpConnectionState::Connected)),
                )
                .await;
            }
        });
        let host = std::sync::Arc::new(SwitchHost {
            calls: Default::default(),
            delay: Duration::from_millis(300),
            refuse: &["broken"],
        });
        let switch = |name: &str, enabled| {
            Action::McpSwitch(McpSwitch {
                session_id: id,
                server: McpServerRef::Configured(name.into()),
                name: name.into(),
                enabled,
                settings_path: "/cfg/settings.toml".into(),
                source: host.clone(),
            })
        };
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        let (open, closed) = oneshot::channel::<()>();
        worker
            .handle(Action::McpPanel {
                session_id: id,
                closed,
            })
            .await
            .unwrap();
        assert_eq!(
            seen.recv().await.unwrap(),
            McpSessionAction::View {
                connect: true,
                keepalive: true
            }
        );
        mcp_update(&mut rx, id).await.unwrap();
        // The second switch arrives while the first is still saving, and the
        // manager closes before either finishes.
        worker.handle(switch("off", true)).await.unwrap();
        worker.handle(switch("notes", false)).await.unwrap();
        worker.handle(switch("broken", true)).await.unwrap();
        drop(open);
        // Each saved switch is applied to the chat, in order.
        for name in ["off", "notes"] {
            assert_eq!(
                seen.recv().await.unwrap(),
                McpSessionAction::Sync {
                    server: McpServerRef::Configured(name.into())
                }
            );
        }
        // The refused switch is reported, with nothing to apply; the views
        // after the two applied ones may arrive before or after it.
        let mut views = 0;
        let mut failures = Vec::new();
        while views + failures.len() < 3 {
            match rx.recv().await {
                Some(Update::McpSession { session_id, update }) if session_id == id => match update
                {
                    McpUpdate::View(view) => {
                        view.unwrap();
                        views += 1;
                    }
                    failed => failures.push(failed),
                },
                _ => panic!("expected an MCP update"),
            }
        }
        assert_eq!(
            failures,
            [McpUpdate::SwitchFailed {
                name: "broken".into(),
                message:
                    "Could not update /cfg/settings.toml: conflict: another client saved first"
                        .into(),
            }]
        );
        assert_eq!(
            *host.calls.lock().unwrap(),
            [
                (McpServerRef::Configured("off".into()), true),
                (McpServerRef::Configured("notes".into()), false),
                (McpServerRef::Configured("broken".into()), true),
            ]
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), seen.recv())
                .await
                .is_err()
        );
        // A switch outlives the chat's watch: leaving the chat still saves
        // it, with no chat to apply it to.
        let last = switch("later", true);
        worker.handle(last).await.unwrap();
        worker.forget_attached();
        tokio::time::timeout(Duration::from_secs(5), async {
            while host.calls.lock().unwrap().len() < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        server.await.unwrap();
        assert!(rx.try_recv().is_err());
    })
    .await
    .unwrap();
}

type McpAnswer = Result<Box<McpSessionView>, ProtocolError>;

/// A daemon that answers each MCP request on one connection with `answer`,
/// given the request's index and action. It reports each action with the
/// time it arrived, and `None` once the connection closes.
fn mcp_daemon(
    listener: UnixListener,
    mut answer: impl FnMut(usize, &McpSessionAction) -> McpAnswer + Send + 'static,
) -> (
    tokio::task::JoinHandle<()>,
    mpsc::UnboundedReceiver<Option<(McpSessionAction, Instant)>>,
) {
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        for index in 0.. {
            let mut line = String::new();
            if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                let _ = seen_tx.send(None);
                return;
            }
            let request: ClientRequest = serde_json::from_str(&line).unwrap();
            let ClientAction::Mcp(mcp) = &request.action else {
                panic!("unexpected request {:?}", request.action);
            };
            let _ = seen_tx.send(Some((mcp.action.clone(), Instant::now())));
            let result = answer(index, &mcp.action).map(ServerResult::McpSession);
            reply_result(&mut stream, &request, result).await;
        }
    });
    (server, seen)
}

/// The next MCP update for `id`.
async fn mcp_next(rx: &mut mpsc::Receiver<Update>, id: SessionId) -> McpUpdate {
    match rx.recv().await {
        Some(Update::McpSession { session_id, update }) if session_id == id => update,
        _ => panic!("expected an MCP update"),
    }
}

/// The view of one server in `state`, with the given connect attempt.
fn mcp_row(id: SessionId, state: McpConnectionState, attempt: u64) -> Box<McpSessionView> {
    let mut view = mcp_view(id, state);
    view.servers[0].attempt = attempt;
    view
}

const POLL: McpSessionAction = McpSessionAction::View {
    connect: false,
    keepalive: true,
};
const CONNECT: McpSessionAction = McpSessionAction::View {
    connect: true,
    keepalive: true,
};

#[test]
fn the_mcp_watch_keeps_pi_cadences() {
    assert_eq!(
        mcp::Cadence::default(),
        mcp::Cadence {
            connecting: Duration::from_millis(250),
            idle: Duration::from_secs(2),
            keepalive: Duration::from_secs(20),
            settle: Duration::from_secs(30),
            reconnect: Duration::from_secs(35),
        }
    );
}

#[tokio::test]
async fn attaching_a_chat_connects_its_servers_reports_once_they_settle_and_keeps_them_open() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let (server, mut seen) = mcp_daemon(listener, move |index, _| {
            Ok(mcp_row(
                id,
                if index == 0 {
                    McpConnectionState::Connecting
                } else {
                    McpConnectionState::Failed {
                        error: "spawn ENOENT".into(),
                    }
                },
                1,
            ))
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.mcp.set_cadence(mcp::Cadence {
            keepalive: Duration::from_millis(700),
            ..Default::default()
        });
        worker.attached = Some(session.clone());
        worker.mcp_attached(id);
        // The chat's servers connect, and their view is asked for four
        // times a second until none connects.
        let (first, attached_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(first, CONNECT);
        let (poll, polled_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(poll, POLL);
        let interval = polled_at - attached_at;
        assert!(
            (Duration::from_millis(200)..Duration::from_millis(1500)).contains(&interval),
            "{interval:?}"
        );
        let McpUpdate::View(Ok(connecting)) = mcp_next(&mut rx, id).await else {
            panic!("expected a view");
        };
        assert_eq!(connecting.servers[0].state, McpConnectionState::Connecting);
        let McpUpdate::View(Ok(failed)) = mcp_next(&mut rx, id).await else {
            panic!("expected a view");
        };
        // The settled view is reported once.
        assert_eq!(mcp_next(&mut rx, id).await, McpUpdate::Settled(failed));
        // Attaching the same chat again, as a tree change does, starts
        // nothing new; the chat's sessions are kept open at the keepalive
        // cadence, without another report.
        worker.mcp_attached(id);
        let mut previous = polled_at;
        for _ in 0..2 {
            let (keepalive, kept_at) = seen.recv().await.unwrap().unwrap();
            assert_eq!(keepalive, POLL);
            let interval = kept_at - previous;
            assert!(
                (Duration::from_millis(650)..Duration::from_secs(3)).contains(&interval),
                "{interval:?}"
            );
            assert!(matches!(
                mcp_next(&mut rx, id).await,
                McpUpdate::View(Ok(_))
            ));
            previous = kept_at;
        }
        assert!(rx.try_recv().is_err());
        // Leaving the chat ends the watch and its connection.
        worker.leave_mcp(Some(SessionId::new()));
        while let Some(Some((action, _))) = seen.recv().await {
            assert_eq!(action, POLL);
        }
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_reload_connects_the_chats_servers_again_and_reports_once_they_settle() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        // A connect finds the server connecting; it has failed by the poll.
        let (server, mut seen) = mcp_daemon(listener, move |_, action| {
            Ok(mcp_row(
                id,
                if *action == CONNECT {
                    McpConnectionState::Connecting
                } else {
                    McpConnectionState::Failed {
                        error: "spawn ENOENT".into(),
                    }
                },
                1,
            ))
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.mcp_attached(id);
        for round in 0..2 {
            for expected in [CONNECT, POLL] {
                assert_eq!(seen.recv().await.unwrap().unwrap().0, expected);
            }
            assert!(matches!(
                mcp_next(&mut rx, id).await,
                McpUpdate::View(Ok(_))
            ));
            let McpUpdate::View(Ok(failed)) = mcp_next(&mut rx, id).await else {
                panic!("expected a view");
            };
            assert_eq!(mcp_next(&mut rx, id).await, McpUpdate::Settled(failed));
            if round == 0 {
                // A reload starts the attach sequence again, also while a
                // chat command waits for its receipt.
                worker.pending = Some(Pending {
                    action: ClientAction::GetDisplayProfile,
                    after: After::RunControl,
                });
                worker.handle(Action::McpReloaded(id)).await.unwrap();
            }
        }
        assert!(rx.try_recv().is_err());
        worker.leave_mcp(None);
        server.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_attach_report_connects_until_a_view_succeeds_and_waits_at_most_its_bound() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        // The daemon refuses the first connect, then a server keeps
        // connecting.
        let (server, mut seen) = mcp_daemon(listener, move |index, _| {
            if index == 0 {
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "busy: the daemon is starting".into(),
                })
            } else {
                Ok(mcp_row(id, McpConnectionState::Connecting, 1))
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.mcp.set_cadence(mcp::Cadence {
            settle: Duration::from_millis(900),
            keepalive: Duration::from_secs(60),
            ..Default::default()
        });
        worker.attached = Some(session.clone());
        worker.private_scope = None;
        worker.mcp_attached(id);
        let (first, attached_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(first, CONNECT);
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::View(Err("the daemon is starting".into()))
        );
        // A refused connect is asked for again, and the polls after the
        // first answered one only look.
        assert_eq!(seen.recv().await.unwrap().unwrap().0, CONNECT);
        let settled = loop {
            match mcp_next(&mut rx, id).await {
                McpUpdate::View(view) => assert_eq!(
                    view.unwrap().servers[0].state,
                    McpConnectionState::Connecting
                ),
                McpUpdate::Settled(view) => break view,
                other => panic!("unexpected update {other:?}"),
            }
        };
        let waited = attached_at.elapsed();
        assert!(
            (Duration::from_millis(850)..Duration::from_secs(3)).contains(&waited),
            "{waited:?}"
        );
        assert_eq!(settled.servers[0].state, McpConnectionState::Connecting);
        let mut polls = 0;
        while let Ok(request) = seen.try_recv() {
            assert_eq!(request.unwrap().0, POLL);
            polls += 1;
        }
        assert!(polls >= 2, "{polls}");
        // After the report, only the keepalive asks again.
        assert!(
            tokio::time::timeout(Duration::from_millis(700), seen.recv())
                .await
                .is_err()
        );
        worker.leave_mcp(None);
        assert_eq!(seen.recv().await, Some(None));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mcp_subcommands_wait_for_the_attach_connects_and_reconnects_for_their_attempt() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let notes = McpServerRef::Configured("notes".into());
        let failed = move |attempt| {
            mcp_row(
                id,
                McpConnectionState::Failed {
                    error: "spawn ENOENT".into(),
                },
                attempt,
            )
        };
        let (server, mut seen) = mcp_daemon(listener, move |index, _| match index {
            0 => Ok(mcp_row(id, McpConnectionState::Connecting, 1)),
            1 => Ok(failed(1)),
            2 => Ok(mcp_row(id, McpConnectionState::Connecting, 2)),
            3 | 4 => Ok(mcp_row(id, McpConnectionState::Connected, 2)),
            5 => Err(ProtocolError {
                code: ErrorCode::Busy,
                message: "busy: the daemon is stopping".into(),
            }),
            6 => Ok(failed(3)),
            _ => Ok(mcp_row(id, McpConnectionState::Connecting, 4)),
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(16);
        worker.updates = updates;
        worker.mcp.set_cadence(mcp::Cadence {
            keepalive: Duration::from_secs(60),
            reconnect: Duration::from_millis(800),
            ..Default::default()
        });
        worker.attached = Some(session.clone());
        let reconnect = |expected_attempt| McpReconnect {
            session_id: id,
            name: "notes".into(),
            server: notes.clone(),
            expected_attempt,
        };
        let reconnected = |view| McpUpdate::Reconnected {
            name: "notes".into(),
            server: notes.clone(),
            view,
        };
        let view = |update| match update {
            McpUpdate::View(Ok(view)) => view,
            _ => panic!("expected a view"),
        };

        // A subcommand right after attaching waits for its connects, as
        // Pi's commands wait for the startup connections.
        worker.mcp_attached(id);
        worker.mcp_command(id, McpCommand::Reconnect(None));
        assert_eq!(seen.recv().await.unwrap().unwrap().0, CONNECT);
        assert_eq!(seen.recv().await.unwrap().unwrap().0, POLL);
        view(mcp_next(&mut rx, id).await);
        let settled = view(mcp_next(&mut rx, id).await);
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::Settled(settled.clone())
        );
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::Command {
                command: McpCommand::Reconnect(None),
                view: Ok(settled),
            }
        );

        // A reconnect names the attempt it saw and is answered once its
        // server stops connecting.
        worker.mcp_reconnect(reconnect(1));
        let (action, sent_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(
            action,
            McpSessionAction::Reconnect {
                server: notes.clone(),
                expected_attempt: Some(1),
            }
        );
        let (poll, polled_at) = seen.recv().await.unwrap().unwrap();
        assert_eq!(poll, POLL);
        let interval = polled_at - sent_at;
        assert!(
            (Duration::from_millis(200)..Duration::from_millis(1500)).contains(&interval),
            "{interval:?}"
        );
        view(mcp_next(&mut rx, id).await);
        let connected = view(mcp_next(&mut rx, id).await);
        assert_eq!(connected.servers[0].state, McpConnectionState::Connected);
        assert_eq!(
            mcp_next(&mut rx, id).await,
            reconnected(Ok(connected.clone()))
        );

        // Once the connects settled, a subcommand gets a fresh view.
        worker.mcp_command(id, McpCommand::Login(Some("notes".into())));
        assert_eq!(seen.recv().await.unwrap().unwrap().0, POLL);
        view(mcp_next(&mut rx, id).await);
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::Command {
                command: McpCommand::Login(Some("notes".into())),
                view: Ok(connected),
            }
        );

        // A refused reconnect says why, and one whose server fails at once
        // is answered at once.
        worker.mcp_reconnect(reconnect(2));
        seen.recv().await.unwrap().unwrap();
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::View(Err("the daemon is stopping".into()))
        );
        assert_eq!(
            mcp_next(&mut rx, id).await,
            reconnected(Err("the daemon is stopping".into()))
        );
        worker.mcp_reconnect(reconnect(2));
        seen.recv().await.unwrap().unwrap();
        view(mcp_next(&mut rx, id).await);
        assert_eq!(mcp_next(&mut rx, id).await, reconnected(Ok(failed(3))));

        // A server that keeps connecting is reported as it is when the wait
        // ends.
        let started = Instant::now();
        worker.mcp_reconnect(reconnect(3));
        let still = loop {
            match mcp_next(&mut rx, id).await {
                McpUpdate::View(view) => assert_eq!(
                    view.unwrap().servers[0].state,
                    McpConnectionState::Connecting
                ),
                McpUpdate::Reconnected { view, .. } => break view.unwrap(),
                _ => panic!("unexpected update"),
            }
        };
        let waited = started.elapsed();
        assert!(
            (Duration::from_millis(750)..Duration::from_secs(3)).contains(&waited),
            "{waited:?}"
        );
        assert_eq!(still.servers[0].state, McpConnectionState::Connecting);
        worker.leave_mcp(None);
        while let Some(Some(_)) = seen.recv().await {}
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mcp_subcommands_skip_a_pending_receipt_and_say_when_the_daemon_is_gone() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        drop(listener);
        let (session, _) = session();
        let id = session.id;
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        // A pending chat command receipt does not hold subcommands up.
        worker.pending = Some(Pending {
            action: ClientAction::GetDisplayProfile,
            after: After::RunControl,
        });
        // The manager's line promises a retry; a subcommand's answer does not.
        worker
            .handle(Action::McpCommand {
                session_id: id,
                command: McpCommand::Logout(None),
            })
            .await
            .unwrap();
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::View(Err(MCP_LOST.into()))
        );
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::Command {
                command: McpCommand::Logout(None),
                view: Err("Lost connection to the Quip daemon.".into()),
            }
        );
        worker
            .handle(Action::McpReconnect(McpReconnect {
                session_id: id,
                name: "notes".into(),
                server: McpServerRef::Configured("notes".into()),
                expected_attempt: 1,
            }))
            .await
            .unwrap();
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::View(Err(MCP_LOST.into()))
        );
        assert_eq!(
            mcp_next(&mut rx, id).await,
            McpUpdate::Reconnected {
                name: "notes".into(),
                server: McpServerRef::Configured("notes".into()),
                view: Err("Lost connection to the Quip daemon.".into()),
            }
        );
        // Commands for a chat that is not attached are dropped.
        worker
            .handle(Action::McpCommand {
                session_id: SessionId::new(),
                command: McpCommand::Login(None),
            })
            .await
            .unwrap();
        assert!(worker.pending.is_some());
        assert!(
            tokio::time::timeout(Duration::from_millis(300), rx.recv())
                .await
                .is_err()
        );
    })
    .await
    .unwrap();
}

/// Sends `action`, typed as `typed`, against a daemon that answers its
/// expansion with `answer` after `delay`, and returns the chat command the
/// worker sent next, if any, with the updates it emitted. The daemon refuses
/// that command, so nothing retries it.
async fn expand_then_send(
    action: impl FnOnce(Session, Branch) -> Action,
    typed: &'static str,
    answer: Result<ServerResult, ProtocolError>,
    delay: Duration,
) -> (Option<ClientAction>, Vec<Update>) {
    expand_twice_then_send(action, typed, vec![answer], delay).await
}

/// [`expand_then_send`] with an answer for each expansion the worker asks
/// for: the first, and then the expansion as a template only.
async fn expand_twice_then_send(
    action: impl FnOnce(Session, Branch) -> Action,
    typed: &'static str,
    answers: Vec<Result<ServerResult, ProtocolError>>,
    delay: Duration,
) -> (Option<ClientAction>, Vec<Update>) {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let id = session.id;
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        for (index, answer) in answers.into_iter().enumerate() {
            let request = read_request(&mut stream).await;
            assert!(matches!(
                &request.action,
                ClientAction::ExpandPromptTemplate { session_id, input, templates_only }
                    if *session_id == id && input == typed && *templates_only == (index > 0)
            ));
            tokio::time::sleep(delay).await;
            reply_result(&mut stream, &request, answer).await;
        }
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap() == 0 {
            return None;
        }
        let request: ClientRequest = serde_json::from_str(&line).unwrap();
        let refusal = ProtocolError {
            code: ErrorCode::Conflict,
            message: "fixture refusal".into(),
        };
        reply_result(&mut stream, &request, Err(refusal)).await;
        Some(request.action)
    });
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(16);
    worker.updates = updates;
    worker.attached = Some(session.clone());
    worker.branch = Some(branch.clone());
    worker.handle(action(session, branch)).await.unwrap();
    drop(worker);
    let sent = server.await.unwrap();
    let mut emitted = Vec::new();
    while let Ok(update) = rx.try_recv() {
        emitted.push(update);
    }
    (sent, emitted)
}

fn submit(typed: &'static str) -> impl FnOnce(Session, Branch) -> Action {
    move |session, branch| Action::Submit {
        session,
        branch,
        text: typed.into(),
        attachments: Vec::new(),
    }
}

/// The user text of the turn `sent` starts.
fn turn_text(sent: Option<ClientAction>) -> String {
    let Some(ClientAction::StartTurn(request)) = sent else {
        panic!("expected the turn to start");
    };
    let Command::BeginTurn { message, .. } = request.command else {
        panic!("expected a new turn");
    };
    let [ContentBlock::Text { text }] = message.content.as_slice() else {
        panic!("expected inline text");
    };
    text.clone()
}

fn load_failures(updates: &[Update]) -> Vec<&str> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::SkillLoadFailed(message) => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn skill_commands_send_the_daemons_block_or_the_typed_text() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let block = "<skill name=\"fixture\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nBody\n</skill>\n\ngo";
        let (sent, updates) = expand_then_send(
            submit("/skill:fixture go"),
            "/skill:fixture go",
            Ok(ServerResult::ExpandedPrompt(Some(block.into()))),
            Duration::ZERO,
        )
        .await;
        assert_eq!(turn_text(sent), block);
        assert!(load_failures(&updates).is_empty());

        // No skill has the name: Pi sends the command as typed.
        let (sent, updates) = expand_then_send(
            submit("/skill:missing go"),
            "/skill:missing go",
            Ok(ServerResult::ExpandedPrompt(None)),
            Duration::ZERO,
        )
        .await;
        assert_eq!(turn_text(sent), "/skill:missing go");
        assert!(load_failures(&updates).is_empty());

        // A skill the daemon could not read is reported, and the command is
        // then expanded as a template, or sent as typed when no template has
        // its name or the daemon predates `templates_only` and answers the
        // same error again.
        let message = skill_block::skill_load_error("broken", "skill body exceeds its byte limit");
        let unreadable = || {
            Err(ProtocolError {
                code: ErrorCode::InvalidRequest,
                message: message.clone(),
            })
        };
        for (template, sent) in [
            (
                Ok(ServerResult::ExpandedPrompt(Some("template for go".into()))),
                "template for go",
            ),
            (Ok(ServerResult::ExpandedPrompt(None)), "/skill:broken go"),
            (unreadable(), "/skill:broken go"),
        ] {
            let (turn, updates) = expand_twice_then_send(
                submit("/skill:broken go"),
                "/skill:broken go",
                vec![unreadable(), template],
                Duration::ZERO,
            )
            .await;
            assert_eq!(turn_text(turn), sent);
            assert_eq!(load_failures(&updates), [message.as_str()]);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn other_skill_command_failures_keep_the_draft() {
    tokio::time::timeout(Duration::from_secs(10), async {
        // A load error for another skill, an error of another kind, and an
        // oversized block are not Pi's read error.
        for (typed, error) in [
            (
                "/skill:edit go",
                ProtocolError {
                    code: ErrorCode::InvalidRequest,
                    message: skill_block::skill_load_error("other", "reason"),
                },
            ),
            (
                "/skill:edit go",
                ProtocolError {
                    code: ErrorCode::Busy,
                    message: skill_block::skill_load_error("edit", "reason"),
                },
            ),
            (
                "/skill:edit go",
                ProtocolError {
                    code: ErrorCode::InvalidRequest,
                    message: "expanded skill command exceeds its byte limit".into(),
                },
            ),
        ] {
            let (sent, updates) =
                expand_then_send(submit(typed), typed, Err(error), Duration::ZERO).await;
            assert!(sent.is_none());
            assert!(load_failures(&updates).is_empty());
            assert!(matches!(
                updates.as_slice(),
                [Update::Error { draft: Some(draft), .. }] if draft == typed
            ));
        }
        // After the skill's load error, the template's refusal keeps the
        // draft, as any template's does.
        let message = skill_block::skill_load_error("edit", "reason");
        let (sent, updates) = expand_twice_then_send(
            submit("/skill:edit go"),
            "/skill:edit go",
            vec![
                Err(ProtocolError {
                    code: ErrorCode::InvalidRequest,
                    message: message.clone(),
                }),
                Err(ProtocolError {
                    code: ErrorCode::InvalidRequest,
                    message: "settings are invalid".into(),
                }),
            ],
            Duration::ZERO,
        )
        .await;
        assert!(sent.is_none());
        assert!(matches!(
            updates.as_slice(),
            [Update::SkillLoadFailed(failed), Update::Error { draft: Some(draft), .. }]
                if *failed == message && draft == "/skill:edit go"
        ));
        // A template still needs to exist, and a load error's wording does
        // not make a template's refusal one.
        let (sent, updates) = expand_then_send(
            submit("/review go"),
            "/review go",
            Ok(ServerResult::ExpandedPrompt(None)),
            Duration::ZERO,
        )
        .await;
        assert!(sent.is_none());
        assert!(matches!(
            updates.as_slice(),
            [Update::Error { message, draft: Some(draft) }]
                if draft == "/review go" && message.contains("no longer available")
        ));
        let (sent, updates) = expand_then_send(
            submit("/review go"),
            "/review go",
            Err(ProtocolError {
                code: ErrorCode::InvalidRequest,
                message: skill_block::skill_load_error("review", "reason"),
            }),
            Duration::ZERO,
        )
        .await;
        assert!(sent.is_none());
        assert!(load_failures(&updates).is_empty());
        assert!(matches!(
            updates.as_slice(),
            [Update::Error { draft: Some(draft), .. }] if draft == "/review go"
        ));
    })
    .await
    .unwrap();
}

fn queue(typed: &'static str) -> impl FnOnce(Session, Branch) -> Action {
    move |session, branch| Action::QueueInput {
        session_id: session.id,
        branch_id: branch.id,
        lease: RunLease {
            run_id: RunId::new(),
            epoch: 1,
        },
        kind: QueuedInputKind::Steering,
        text: typed.into(),
        attachments: Vec::new(),
    }
}

/// The typed and expanded text of the input `sent` queues.
fn queued(sent: Option<ClientAction>) -> (String, Option<String>) {
    let Some(ClientAction::Execute(request)) = sent else {
        panic!("expected the input to be queued");
    };
    let Command::QueueInput { input, .. } = request.command else {
        panic!("expected queued input");
    };
    (input.text, input.expanded)
}

#[tokio::test]
async fn queued_skill_commands_freeze_the_block_or_the_typed_text() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let block = "<skill name=\"fixture\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nBody\n</skill>";
        let (sent, _) = expand_then_send(
            queue("/skill:fixture"),
            "/skill:fixture",
            Ok(ServerResult::ExpandedPrompt(Some(block.into()))),
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            queued(sent),
            ("/skill:fixture".into(), Some(block.into()))
        );
        let (sent, _) = expand_then_send(
            queue("/skill:missing"),
            "/skill:missing",
            Ok(ServerResult::ExpandedPrompt(None)),
            Duration::ZERO,
        )
        .await;
        assert_eq!(queued(sent), ("/skill:missing".into(), None));
        let message = skill_block::skill_load_error("broken", "reason");
        for (template, expanded) in [
            (ServerResult::ExpandedPrompt(None), None),
            (
                ServerResult::ExpandedPrompt(Some("template".into())),
                Some("template".into()),
            ),
        ] {
            let (sent, updates) = expand_twice_then_send(
                queue("/skill:broken"),
                "/skill:broken",
                vec![
                    Err(ProtocolError {
                        code: ErrorCode::InvalidRequest,
                        message: message.clone(),
                    }),
                    Ok(template),
                ],
                Duration::ZERO,
            )
            .await;
            assert_eq!(queued(sent), ("/skill:broken".into(), expanded));
            assert_eq!(load_failures(&updates), [message.as_str()]);
        }
    })
    .await
    .unwrap();
}

/// Pi's editor submits its text trimmed, so a newline or tab typed or pasted
/// after a skill's name does not become part of the name, which no skill
/// has. A launch prompt is expanded as given, as Pi's initial message is.
#[tokio::test]
async fn the_editors_commands_lose_trailing_whitespace_before_expansion() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let block = "<skill name=\"fixture\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nBody\n</skill>";
        let (sent, _) = expand_then_send(
            submit("/skill:fixture\n"),
            "/skill:fixture",
            Ok(ServerResult::ExpandedPrompt(Some(block.into()))),
            Duration::ZERO,
        )
        .await;
        assert_eq!(turn_text(sent), block);
        let (sent, _) = expand_then_send(
            submit("/skill:fixture go \u{3000}\n\t"),
            "/skill:fixture go",
            Ok(ServerResult::ExpandedPrompt(Some(format!("{block}\n\ngo")))),
            Duration::ZERO,
        )
        .await;
        assert_eq!(turn_text(sent), format!("{block}\n\ngo"));
        let (sent, _) = expand_then_send(
            queue("/skill:fixture\t"),
            "/skill:fixture",
            Ok(ServerResult::ExpandedPrompt(Some(block.into()))),
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            queued(sent),
            ("/skill:fixture\t".into(), Some(block.into()))
        );
        // Templates are trimmed the same way.
        let (sent, _) = expand_then_send(
            submit("/review first\n"),
            "/review first",
            Ok(ServerResult::ExpandedPrompt(Some("expanded".into()))),
            Duration::ZERO,
        )
        .await;
        assert_eq!(turn_text(sent), "expanded");

        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            reply(&mut stream, &request, ServerResult::ExpandedPrompt(None)).await;
            request.action
        });
        let mut worker = worker(paths);
        worker.attached = Some(session.clone());
        worker.branch = Some(branch.clone());
        let prompt = UserPrompt::new("/skill:fixture\n".into(), Vec::new());
        assert_eq!(
            worker
                .expand_template(session.id, branch.id, &prompt, false)
                .await
                .unwrap(),
            None
        );
        drop(worker);
        assert!(matches!(
            server.await.unwrap(),
            ClientAction::ExpandPromptTemplate { input, .. } if input == "/skill:fixture\n"
        ));
    })
    .await
    .unwrap();
}

/// The daemon discovers skills to expand a `/skill:` command, which can take
/// longer than the worker's usual two-second wait. Timing out would drop
/// the connection, and with it an ephemeral chat that holds no running work.
#[tokio::test]
async fn a_skill_command_waits_for_a_slow_expansion_on_the_same_connection() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (sent, updates) = expand_then_send(
            submit("/skill:fixture"),
            "/skill:fixture",
            Ok(ServerResult::ExpandedPrompt(Some("expanded".into()))),
            Duration::from_millis(2500),
        )
        .await;
        assert_eq!(turn_text(sent), "expanded");
        // Only the daemon's refusal of the turn is an error.
        assert!(matches!(
            updates.as_slice(),
            [Update::Error { message, .. }] if message.ends_with("fixture refusal")
        ));
    })
    .await
    .unwrap();
}
