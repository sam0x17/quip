use super::*;
use crate::terminal_caps::ImageProtocol;
use base64::Engine;
use quip_runtime::chat_setup::{self, PreparedSetup};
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
            // An existing directory, so attaching asks nothing.
            cwd: "/".into(),
            name: "chat".into(),
            environment: None,
            active_branch: branch_id,
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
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
        review: None,
        review_lifetime: None,
        paths,
        connect_command: None,
        chat_flags: Default::default(),
        ephemeral_launch: false,
        fresh: Default::default(),
        private_scope: None,
        opened: None,
        anonymous: None,
        client: None,
        updates,
        attached: None,
        branch: None,
        run: None,
        goal_card: None,
        agent_card: None,
        mailbox: None,
        gent_review: None,
        goal_refresh: None,
        chat_model_state: None,
        retry_model_read: false,
        preview: None,
        input_queue: None,
        pending: None,
        pending_attach: None,
        deferred_prompt: None,
        launch_prompt: None,
        launch_prefix: None,
        deferred_tree: None,
        summary: None,
        shell: None,
        unread_images: Default::default(),
        clipboard: Default::default(),
        extensions: Default::default(),
        mcp: Default::default(),
        resources: Default::default(),
        provider_checks: Default::default(),
        viewing_older: false,
        staged_import: None,
        gpu_wait: GpuWaitPoll::default(),
        capacity: CapacityPoll::default(),
        model_jobs: Default::default(),
        tool_summaries: Default::default(),
        patches: Default::default(),
        agent_names: Default::default(),
        directory: Default::default(),
        trust: Default::default(),
        link: Default::default(),
        totals: Default::default(),
        checkout: None,
        report: Default::default(),
        window: Default::default(),
    }
}

pub(super) fn fixture() -> (tempfile::TempDir, RuntimePaths, UnixListener) {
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
            assert_eq!(input.text.complete(), Some(restored.as_str()));
            assert_eq!(input.expanded, Some(format!("{prefix}{body}").into()));
            assert_eq!(input.attachments, [item]);
            assert_eq!(input.kind, QueuedInputKind::FollowUp);
            reply_result(&mut stream, &retry, Err(ProtocolError::new(ErrorCode::Conflict, "branch changed"))).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.launch_prefix = Some((id, prefix.into()));
        worker.branch = Some(branch.clone());
        worker.handle(Action::QueueInput {
            literal: false,
            session_id: id,
            branch_id: branch.id,
            target: QueueTarget::Run(RunLease { run_id: RunId::new(), epoch: 1 }),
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
async fn a_mismatched_active_queue_receipt_rechecks_the_original_send() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let mut client = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        client.updates = updates;
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());
        let mut original = None;
        for attempt in 0..2 {
            let serve = async {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let query = read_request(&mut stream).await;
                let ClientAction::Execute(command) = &query.action else {
                    panic!("expected a queue command")
                };
                let Command::QueueInput { input, .. } = &command.command else {
                    panic!("expected a queued input")
                };
                assert_eq!(original.get_or_insert_with(|| command.clone()), command);
                let mut wrong = command.as_ref().clone();
                let id = if attempt == 0 {
                    wrong.id = CommandId::new();
                    input.id
                } else {
                    NodeId::new()
                };
                reply(
                    &mut stream,
                    &query,
                    command_receipt(&wrong, CommandResult::QueuedInput(id)),
                )
                .await;
            };
            let send = async {
                if attempt == 0 {
                    client
                        .handle(queue("still waiting")(chat.clone(), branch.clone()))
                        .await
                        .unwrap();
                } else {
                    client.finish_pending().await.unwrap();
                }
            };
            tokio::join!(serve, send);
            assert!(
                matches!(received.try_recv(), Ok(Update::Status(text)) if text.contains("receipt"))
            );
            assert!(received.try_recv().is_err());
            assert!(matches!(
                client.pending.as_ref().unwrap().after,
                After::QueueInput {
                    uncertain: true,
                    ..
                }
            ));
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_first_steering_receipt_releases_the_editor_with_the_queue_id_before_refresh() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let mut action = queue("new direction [Image 1]")(chat.clone(), branch.clone());
        let Action::QueueInput { attachments, .. } = &mut action else {
            unreachable!()
        };
        let file = Attachment::image("[Image 1]".into(), b"\x89PNG\r\n\x1a\nfixture".to_vec()).unwrap().item;
        let source = file.source.clone();
        attachments.push(Attachment::stored(file));
        let mut client = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        client.updates = updates;
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());
        client.input_queue = Some((branch.id, Vec::new()));
        let server = async {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let query = read_request(&mut stream).await;
            let ClientAction::Execute(command) = &query.action else {
                panic!("expected a queue command")
            };
            let Command::QueueInput { input, .. } = &command.command else {
                panic!("expected a queued input")
            };
            let receipt = command_receipt(command, CommandResult::QueuedInput(input.id));
            reply(&mut stream, &query, receipt).await;
            // The refresh request has arrived but has no answer yet.
            let _refresh = read_request(&mut stream).await;
            assert!(matches!(received.recv().await,
                Some(Update::SteeringAccepted { branch_id, input_id, preview, images, waiting_for_workspace: false })
                if branch_id == branch.id && input_id == input.id && preview == "new direction [Image 1]" && images == [source.clone()]
            ));
        };
        tokio::select! {
            () = server => {}
            result = client.handle(action) => {
                panic!("unexpected completion before the refresh: {result:?}")
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn held_turn_uses_one_guarded_start_and_keeps_the_original_draft_on_conflict() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let target = GoalTarget { id: GoalId::new(), revision: 7 };
        let mut client = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        client.updates = updates;
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());
        client.input_queue = Some((branch.id, Vec::new()));
        client.goal_card=Some(Some(GoalCard{id:Some(target.id),objective:"Check".into(),status:GoalStatusKind::Running,blocked_on:None}));
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let first = read_request(&mut stream).await;
            let ClientAction::Execute(ref queue) = first.action else { panic!("expected steering") };
            let Command::QueueGoalInput { ref input, goal_id, .. } = queue.command else { panic!("expected goal input") };
            assert_eq!(goal_id, target.id);
            let error = ProtocolError::new(ErrorCode::Conflict, "goal stopped").with_detail(
                ErrorDetail::GoalOnHold {target, status: GoalStatusKind::Paused, context_revision: 24, stopped_goal: None}
            );
            reply_result(&mut stream, &first, Err(error)).await;
            let second = read_request(&mut stream).await;
            let ClientAction::StartHeldTurn {request, target: held} = &second.action else { panic!("expected guarded prompt") };
            assert_eq!(*held, target);
            assert_eq!(request.id, queue.id);
            let Command::BeginTurn { user_node_id, message, supersede: None, from_queue: None, expected_revision: 24, .. } = &request.command else { panic!("expected fresh prompt") };
            assert_eq!(*user_node_id, input.id);
            assert_eq!(*message, Message::text(Role::User, "Check the build"));
            drop(stream);
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let retry = read_request(&mut stream).await;
            assert!(matches!(&retry.action, ClientAction::StartHeldTurn {request: same, target: guard} if same==request && guard==held));
            reply_result(&mut stream, &retry, Err(ProtocolError::new(ErrorCode::Conflict, "goal changed"))).await;
        });
        client.handle(Action::QueueInput {
            session_id: chat.id, branch_id:branch.id, target:QueueTarget::Goal(target.id), literal:false,
            kind: QueuedInputKind::Steering, text:"Check the build".into(), attachments:Vec::new(),
        }).await.unwrap();
        assert!(matches!(received.recv().await, Some(Update::GoalCard {goal:Some(card),..}) if card.id==Some(target.id) && card.status==GoalStatusKind::Paused));
        assert!(matches!(received.recv().await, Some(Update::Status(_))));
        assert!(client.input_queue.is_none());
        assert!(client.goal_refresh.is_some());
        client.finish_pending().await.unwrap();
        assert!(client.pending.is_none());
        assert!(matches!(received.recv().await, Some(Update::Error {draft:Some(draft), ..}) if draft=="Check the build"));
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn held_turn_unlocks_after_the_right_receipt_even_if_history_is_slow() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let target = GoalTarget {
            id: GoalId::new(),
            revision: 7,
        };
        let mut client = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        client.updates = updates;
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());
        let session_id = chat.id;
        let branch_id = branch.id;
        let server = async {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let first = read_request(&mut stream).await;
            assert!(matches!(first.action, ClientAction::Execute(_)));
            let error = ProtocolError::new(ErrorCode::Conflict, "goal stopped").with_detail(
                ErrorDetail::GoalOnHold {
                    target,
                    status: GoalStatusKind::Blocked,
                    context_revision: 24,
                    stopped_goal: None,
                },
            );
            reply_result(&mut stream, &first, Err(error)).await;
            let second = read_request(&mut stream).await;
            let ClientAction::StartHeldTurn { request, .. } = &second.action else {
                panic!()
            };
            let Command::BeginTurn { id, .. } = request.command else {
                panic!()
            };
            let mut run = running_run(&chat);
            let wrong = command_receipt(request, CommandResult::Run(run.clone()));
            assert!(!goals::matches_held_turn(request, &wrong));
            run.id = id;
            let receipt = command_receipt(request, CommandResult::Run(run.clone()));
            reply(&mut stream, &second, receipt).await;
            let _refresh = read_request(&mut stream).await;
            let Some(Update::GoalCard {
                session_id: owner,
                goal: Some(card),
            }) = received.recv().await
            else {
                panic!("the confirmed goal must stay addressable during refresh");
            };
            assert_eq!(owner, session_id);
            assert_eq!(card.id, Some(target.id));
            assert_eq!(card.status, GoalStatusKind::Blocked);
            assert!(matches!(received.recv().await,Some(Update::Run(Some(actual))) if actual==run));
            assert!(matches!(received.recv().await, Some(Update::Accepted)));
            assert!(received.try_recv().is_err());
        };
        let enter = client.handle(Action::QueueInput {
            session_id,
            branch_id,
            target: QueueTarget::Goal(target.id),
            literal: false,
            kind: QueuedInputKind::Steering,
            text: "Review the output".into(),
            attachments: Vec::new(),
        });
        tokio::select! {
            () = server => {}
            result = enter => panic!("unexpected completion before the refresh: {result:?}"),
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn held_turn_only_converts_confirmed_steering_and_keeps_frozen_uploads() {
    let (_directory, paths, _listener) = fixture();
    let (chat, branch) = session();
    let mut client = worker(paths);
    client.attached = Some(chat.clone());
    let target = GoalTarget {
        id: GoalId::new(),
        revision: 3,
    };
    let file = Attachment::text("/tmp/fixture.txt".into(), "content λ".into());
    let attachment = file.item.block();
    let prompt = UserPrompt::new("/review /tmp/fixture.txt".into(), vec![file]);
    let expanded = "expanded text λ".repeat(32_000);
    let pending = |kind, uncertain| {
        let (input, _) = prompt.prepare_queued(kind, Some(&expanded)).unwrap();
        Pending {
            action: ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueGoalInput {
                session_id: chat.id,
                branch_id: branch.id,
                goal_id: target.id,
                input,
            }))),
            after: After::QueueInput {
                draft: prompt.text.clone(),
                steering: Some(branch.id),
                uncertain,
            },
        }
    };
    let steering = pending(QueuedInputKind::Steering, false);
    let turn = client
        .chat_after_goal_stopped(&steering, target, 8, None)
        .unwrap();
    let ClientAction::StartHeldTurn { request, .. } = turn.action else {
        panic!()
    };
    let Command::BeginTurn { message, .. } = request.command else {
        panic!()
    };
    assert!(
        matches!(message.content.as_slice(), [ContentBlock::TextBlob {source,preview,..}, file] if source.byte_length==expanded.len() as u64 && *preview==QueuedBody::preview(&expanded) && *file==attachment)
    );
    for rejected in [
        pending(QueuedInputKind::Steering, true),
        pending(QueuedInputKind::FollowUp, false),
    ] {
        assert!(
            client
                .chat_after_goal_stopped(&rejected, target, 8, None)
                .is_none()
        );
    }
    assert!(
        client
            .chat_after_goal_stopped(
                &steering,
                GoalTarget {
                    id: GoalId::new(),
                    ..target
                },
                8,
                None
            )
            .is_none()
    );
    client.attached.as_mut().unwrap().active_branch = BranchId::new();
    assert!(
        client
            .chat_after_goal_stopped(&steering, target, 8, None)
            .is_none()
    );
}

/// The first input queued for a goal with no live turn must show up
/// even if the last poll cached an empty queue. Losing the receipt still
/// retries the original command through a subsequent busy response.
#[tokio::test]
async fn a_goal_between_attempts_refreshes_its_empty_queue_after_a_retried_follow_up() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let session_id = chat.id;
        let branch_id = branch.id;
        let goal_id = GoalId::new();
        let text = "Check the rendering";
        let mut client = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        client.updates = updates;
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());
        client.input_queue = Some((branch_id, Vec::new()));
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let first = read_request(&mut stream).await;
            let ClientAction::Execute(sent) = first.action else {
                panic!("expected a mutation")
            };
            let Command::QueueGoalInput {
                goal_id: recipient,
                input,
                ..
            } = &sent.command
            else {
                panic!("expected goal input")
            };
            assert_eq!(*recipient, goal_id);
            assert_eq!(input.kind, QueuedInputKind::FollowUp);
            assert_eq!(input.text.complete(), Some(text));
            drop(stream);
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            for attempt in 1..=2 {
                let retry = read_request(&mut stream).await;
                assert!(
                    matches!(&retry.action, ClientAction::Execute(command) if command == &sent)
                );
                let result = if attempt == 1 {
                    Err(ProtocolError::new(
                        ErrorCode::Busy,
                        "execution queue is full",
                    ))
                } else {
                    Ok(command_receipt(&sent, CommandResult::QueuedInput(input.id)))
                };
                reply_result(&mut stream, &retry, result).await;
            }
            let mut read_queue = false;
            loop {
                let query = read_request(&mut stream).await;
                let result = match query.action {
                    ClientAction::GetSession { .. } => ServerResult::Session(chat.clone()),
                    ClientAction::GetBranch { .. } => ServerResult::Branch(branch.clone()),
                    ClientAction::GetActiveRun { .. } => ServerResult::ActiveRun(None),
                    ClientAction::GetQueuedInputs {
                        branch_id: requested,
                        ..
                    } => {
                        assert_eq!(requested, branch_id);
                        read_queue = true;
                        ServerResult::QueuedInputs(vec![QueuedInputPreview {
                            images: Vec::new(),
                            observer_reply: false,
                            reply_during_tool: None,
                            waiting_for_workspace: false,
                            id: None,
                            goal_id: None,
                            kind: input.kind,
                            preview: text.into(),
                        }])
                    }
                    ClientAction::GetMailboxSummary { .. } => {
                        reply(
                            &mut stream,
                            &query,
                            ServerResult::MailboxSummary(Box::default()),
                        )
                        .await;
                        assert!(read_queue);
                        break;
                    }
                    _ => panic!("unexpected read {:?}", query.action),
                };
                reply(&mut stream, &query, result).await;
            }
        });
        client
            .handle(Action::QueueInput {
                literal: false,
                session_id,
                branch_id,
                target: QueueTarget::Goal(goal_id),
                kind: QueuedInputKind::FollowUp,
                text: text.into(),
                attachments: Vec::new(),
            })
            .await
            .unwrap();
        for _ in 0..2 {
            assert!(client.pending.is_some());
            assert!(matches!(received.recv().await, Some(Update::Status(_))));
            client.finish_pending().await.unwrap();
        }
        assert!(client.pending.is_none());
        assert!(matches!(received.recv().await, Some(Update::Accepted)));
        assert!(
            matches!(received.recv().await, Some(Update::InputQueue { branch_id: shown, items })
            if shown == branch_id && items.len() == 1 && items[0].preview == text)
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refused_resume_keeps_the_idle_draft_and_saves_its_model_once() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_dir, paths, listener) = fixture();
        let (draft, branch) = session();
        let id = draft.id;
        let target = SessionId::new();
        let mut state = launch_chat_models(id, 7);
        state.preferences.model = Some("qwen4-standard".into());
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.attached = Some(draft.clone());
        worker.branch = Some(branch);
        worker.private_scope = Some(id);
        worker.fresh.id = Some(id);
        let creation = CommandId::new();
        worker.opened = Some((id, creation));
        worker.chat_model_state = Some(Box::new(state.clone()));
        worker.client = Some(connect(&worker.paths).await.unwrap());

        // Only this socket knows the draft. The saved journal starts empty.
        let mut owner = BufReader::new(listener.accept().await.unwrap().0);
        let daemon = SharedDaemon::default();
        let mut seen = serve_directory(listener, daemon.clone());
        let serve_owner = async {
            let read = read_request(&mut owner).await;
            assert!(matches!(
                read.action,
                ClientAction::GetSession { session_id } if session_id == id
            ));
            reply(&mut owner, &read, ServerResult::Session(draft.clone())).await;
            answer_trust(&mut owner, id).await;
            // The successful switch releases the old journal.
            assert_eq!(owner.read_line(&mut String::new()).await.unwrap(), 0);
        };
        let switch = async {
            let error = worker
                .handle(Action::Attach(SessionId::new()))
                .await
                .unwrap_err();
            worker.error(error, None).await;
            assert!(matches!(
                drain(&mut rx).as_slice(),
                [Update::Error { draft: None, .. }]
            ));
            assert!(worker.pending_attach.is_none());
            assert_eq!(worker.session(id).await.unwrap(), draft);
            assert_eq!(worker.opened, Some((id, creation)));
            submit_first_prompt(&mut worker, &mut rx, target).await;
            assert!(worker.private_scope.is_none());
            assert!(matches!(worker.attached.as_ref(), Some(chat) if chat.id == target));
            assert!(matches!(shown(&drain(&mut rx)), Some(chat) if chat.id == target));
        };
        tokio::join!(serve_owner, switch);
        let sent = drain_seen(&mut seen);
        let first = only_first_prompt(&sent);
        assert_eq!((first.draft, first.creation), (id, creation));
        assert_eq!(first.preferences, state.preferences);
        let daemon = daemon.lock().unwrap();
        assert_eq!(daemon.turns.len(), 1);
        assert!(daemon.model_changes.is_empty());
        assert_eq!(daemon.preferences[&target].model, state.preferences.model);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reconnect_after_a_failed_switch_binds_before_sending_ephemeral_content() {
    let (_directory, paths, listener) = fixture();
    let id = SessionId::new();
    let missing = SessionId::new();
    let server = tokio::spawn(async move {
        // Leaving the ephemeral chat reads the next one over another
        // connection first, so a Cancel there keeps the ephemeral chat bound.
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let request = read_request(&mut stream).await;
        assert!(
            matches!(request.action, ClientAction::GetSession { session_id } if session_id == missing)
        );
        reply_result(
            &mut stream,
            &request,
            Err(ProtocolError::new(ErrorCode::NotFound, "session expired")),
        )
        .await;
        let mut extra = String::new();
        assert_eq!(stream.read_line(&mut extra).await.unwrap(), 0);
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
                Err(ProtocolError::new(ErrorCode::NotFound, "session expired")),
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
            review: None,
check_goal: None,
            session, branch, text: original.into(), attachments: vec![image],
            supersede: None,
            from_queue: None,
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
                assert_eq!(message.recipient, Some(child_id));
                assert_eq!(message.kind, MailKind::Update);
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
                            delivery: None,
                            context: AgentMailContext::new(
                                mail_id,
                                mail_id,
                                AgentMailOrigin::User,
                            ),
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
                reply_session_name(&mut stream, child_id, "Reviewer").await;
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
            review: None,
check_goal: None,
            session: child, branch, text: format!("{prefix}{draft}"), attachments: vec![image],
            supersede: None,
            from_queue: None,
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
        assert!(matches!(rx.recv().await, Some(Update::MailDelivery(notice)) if notice == "Sent to Reviewer."));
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
            None,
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
                            final_response: None,
                            attempt_started_at: None,
                            model_retry: None,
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

/// While a capacity probe holds new turns, a submitted prompt stays
/// pending with the probe's progress in the status line, and the same
/// command is accepted once the probe has ended.
#[tokio::test]
async fn a_prompt_held_by_a_capacity_probe_says_so_and_retries_the_same_command() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let pending =
            prompt_pending(
                session.clone(),
                branch.clone(),
                &"after the probe".into(),
                None,
                None,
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
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let first = read_request(&mut stream).await;
            assert!(matches!(&first.action, ClientAction::StartTurn(command) if **command == *expected));
            reply_result(
                &mut stream,
                &first,
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "a hardware probe is measuring the engine (step 2 of 5); retry \
                              the same command ID"
                        .into(),
                    detail: None,
                }),
            )
            .await;
            let retry = read_request(&mut stream).await;
            let ClientAction::StartTurn(command) = &retry.action else {
                panic!("expected the same turn again");
            };
            assert_eq!(**command, *expected);
            let run = Run {
                id: run_id,
                session_id: session.id,
                branch_id: branch.id,
                epoch: 1,
                state: RunState::Running,
                reason: None,
                pause_requested: false,
                pause_reason: None,
                final_response: None,
                attempt_started_at: None,
                model_retry: None,
            };
            let receipt = ServerResult::Command(Box::new(CommandOutcome {
                command_id: command.id,
                first_event: 1,
                last_event: 2,
                result: CommandResult::Run(run),
            }));
            reply(&mut stream, &retry, receipt).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.pending = Some(pending);
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some(), "the held prompt was dropped");
        assert!(matches!(rx.recv().await, Some(Update::Status(status))
            if status == "Waiting: a hardware probe is measuring the engine (step 2 of 5); retrying…"));
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        assert_eq!(worker.run.as_ref().unwrap().id, run_id);
        server.await.unwrap();
    })
    .await
    .expect("the held prompt must be accepted");
}

/// An immediate saved-chat submission opts in on the submitting socket
/// before any upload or turn. A queue mutation skips this exchange.
async fn after_prompt_opt_in(
    stream: &mut BufReader<tokio::net::UnixStream>,
    poll: &ClientRequest,
    id: SessionId,
) -> ClientRequest {
    assert!(matches!(
        poll.action,
        ClientAction::GetMailboxSummary { session_id, gent_secrets: true } if session_id == id
    ));
    reply(stream, poll, ServerResult::MailboxSummary(Box::default())).await;
    read_request(stream).await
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

/// Answer the worker's request for a chat's name.
async fn reply_session_name(
    stream: &mut BufReader<tokio::net::UnixStream>,
    id: SessionId,
    name: &str,
) {
    let request = read_request(stream).await;
    assert!(
        matches!(request.action, ClientAction::GetSession { session_id } if session_id == id),
        "{:?}",
        request.action
    );
    let (mut session, _) = session();
    session.id = id;
    session.name = name.into();
    reply(stream, &request, ServerResult::Session(session)).await;
}

/// A chat folder that defines no project resources: nothing to ask or warn.
pub(super) fn quiet_trust(session_id: SessionId) -> ServerResult {
    ServerResult::ProjectTrust(Box::new(ProjectTrustView {
        session_id,
        root: "/".into(),
        parent: None,
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: true,
            source: DecisionSource::Undecided,
        },
        effective_trusted: true,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: None,
        manifest_digest: "sha256:empty".into(),
        resources: Vec::new(),
        omitted_resources: 0,
        diagnostics: Vec::new(),
        store_problem: None,
    }))
}

/// Answers the trust read of an attach, after the bind and the launch
/// flags, with a folder that has nothing to decide.
pub(super) async fn answer_trust(stream: &mut BufReader<tokio::net::UnixStream>, id: SessionId) {
    let request = read_request(stream).await;
    assert!(
        matches!(request.action, ClientAction::GetProjectTrust { session_id } if session_id == id),
        "expected the attach's trust read, got {:?}",
        request.action
    );
    reply(stream, &request, quiet_trust(id)).await;
}

/// Clear the previous count until the new chat has been counted.
fn totals_for(update: Option<Update>, id: SessionId) -> bool {
    matches!(update, Some(Update::Totals { session_id, usage: None, counting: false }) if session_id == id)
}

pub(super) async fn read_request(stream: &mut BufReader<tokio::net::UnixStream>) -> ClientRequest {
    let mut line = String::new();
    assert!(stream.read_line(&mut line).await.unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}
pub(super) async fn reply(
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
        // Lifecycle requests have their own protocol version.
        version: request.version,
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
            output: "seen".into(), truncated: false, artifact: None, output_offset: 0, printed_bytes: None,
            output_raw_end: None };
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
                output: "resumed".into(), truncated: false, artifact: None, output_offset: 0, printed_bytes: None,
            output_raw_end: None };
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
                step_ms: None,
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
                    stopped_chat_turn: None,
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
                Err(ProtocolError::new(ErrorCode::Busy, "execution queue is full")),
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
                Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "wait for the current turn",
                )),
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

/// The status a running goal answers with at `revision`.
fn running_goal(goal_id: GoalId, session_id: SessionId, revision: u64) -> ServerResult {
    ServerResult::Goal(Some(Box::new(GoalView {
        stopped_chat_turn: None,
        record: GoalRecord {
            id: goal_id,
            session_id,
            revision,
            slot: GoalSlot::Active,
            queue_order: None,
            checkpoint: GoalCheckpoint {
                controller_revision: revision,
                status: GoalStatusKind::Running,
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
            objective: "Keep going".into(),
            criteria: Vec::new(),
        },
        reason: None,
        work_items: Vec::new(),
    })))
}

#[tokio::test]
async fn create_after_chat_keeps_the_displayed_lease_and_restores_refused_drafts() {
    async fn round_trip(refusal: Option<ErrorCode>) {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let session_id = chat.id;
        let mut current = running_run(&chat);
        current.state = RunState::Paused;
        let lease = current.lease();
        current.epoch += 1;
        let spec = GoalSpec {
            objective: "finish λ".into(),
            criteria: vec!["Tests pass".into()],
        };
        let expected = GoalUserCommand::CreateAfterChat {
            spec: spec.clone(),
            lease,
        };
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let request = read_request(&mut stream).await;
            let ClientAction::GoalCommand(command) = &request.action else {
                panic!("expected a goal command")
            };
            assert_eq!(command.session_id, session_id);
            assert_eq!(command.command, expected);
            let result = match refusal {
                Some(code) => Err(ProtocolError::new(code, "refused goal command")),
                None => Ok(ServerResult::GoalCommand(GoalOperationOutcome {
                    command_id: command.id,
                    first_event: 10,
                    last_event: 11,
                })),
            };
            reply_result(&mut stream, &request, result).await;
            GoalId(command.id.0)
        });
        let mut client = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        client.updates = updates;
        client.attached = Some(chat);
        client.run = Some(current);
        let draft = "/goal finish λ\n- Tests pass";
        client
            .handle(Action::Goal {
                session_id,
                action: goal::Action::CreateAfterChat { spec, lease },
                draft: draft.into(),
            })
            .await
            .unwrap();
        let id = server.await.unwrap();
        assert!(client.pending.is_none());
        let events = drain(&mut rx);
        if refusal.is_some() {
            assert!(
                matches!(events.as_slice(), [Update::Error { draft: Some(text), .. }] if text == draft)
            );
        } else {
            let [
                Update::GoalStarted(owner, goal),
                Update::GoalNotice(message),
            ] = events.as_slice()
            else {
                panic!("expected both start and receipt notices")
            };
            assert_eq!(*owner, session_id);
            assert_eq!(*goal, id);
            assert_eq!(message, &format!("Goal started ({id})."));
        }
    }

    for refusal in [
        None,
        Some(ErrorCode::InvalidRequest),
        Some(ErrorCode::Conflict),
    ] {
        tokio::time::timeout(Duration::from_secs(5), round_trip(refusal))
            .await
            .expect("a refused command must not retry or fall back to plain goal creation");
    }
}

#[tokio::test]
async fn an_unseen_chat_turn_cannot_be_replaced_by_goal_resume() {
    let (_directory, paths, listener) = fixture();
    let (chat, _) = session();
    let session_id = chat.id;
    let id = GoalId::new();
    let server = tokio::spawn(async move {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let read = read_request(&mut stream).await;
        let ServerResult::Goal(Some(mut held)) = running_goal(id, session_id, 3) else {
            unreachable!()
        };
        held.record.checkpoint.status = GoalStatusKind::Blocked;
        held.stopped_chat_turn = Some(RunLease {
            run_id: RunId::new(),
            epoch: 2,
        });
        reply(&mut stream, &read, ServerResult::Goal(Some(held))).await;
    });
    let mut client = worker(paths);
    client.attached = Some(chat);
    let (updates, mut received) = mpsc::channel(2);
    client.updates = updates;
    client
        .handle(Action::Goal {
            session_id,
            action: goal::Action::Change(Some(id), goal::Change::Resume(None, None)),
            draft: "/goal resume".into(),
        })
        .await
        .unwrap();
    server.await.unwrap();
    assert!(
        matches!(received.recv().await,Some(Update::Error {draft:Some(draft),message})
        if message.contains("turn changed") && draft=="/goal resume")
    );
    assert!(client.pending.is_none());
}

#[tokio::test]
async fn resume_commands_distinguish_a_stopped_chat_turn_from_its_held_goal() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for ordinary in [true,false] {
            let (_directory, paths, listener) = fixture();
            let (chat,_) = session();
            let session_id = chat.id;
            let goal = GoalId::new();
            let lease = RunLease { run_id: RunId::new(), epoch: 3 };
            let server = tokio::spawn(async move {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let read = read_request(&mut stream).await;
                assert!(matches!(read.action,ClientAction::GetGoal { goal_id:Some(id),.. } if id==goal));
                let ServerResult::Goal(Some(mut held))=running_goal(goal,session_id,3) else { unreachable!() };
                held.record.checkpoint.status = GoalStatusKind::Paused;
                held.stopped_chat_turn = Some(lease);
                reply(&mut stream,&read, ServerResult::Goal(Some(held))).await;
                let submitted = read_request(&mut stream).await;
                if ordinary {
                    assert!(matches!(&submitted.action,ClientAction::ResumeTurn(cmd)
                        if matches!(cmd.command,Command::ResumeRun {run_id, expected_epoch}
                            if run_id == lease.run_id && expected_epoch == lease.epoch)));
                } else {
                    assert!(matches!(&submitted.action, ClientAction::GoalCommand(cmd)
                        if matches!(cmd.command,GoalUserCommand::ResumeAfterChat {target, lease: seen, ..}
                            if seen == lease && target.id == goal && target.revision == 3)));
                }
                reply_result(&mut stream, &submitted, Err(ProtocolError::new(ErrorCode::Conflict,"turn changed"))).await;
            });
            let mut client = worker(paths);
            let (updates, _rx) = mpsc::channel(8);
            client.updates = updates;
            client.attached = Some(chat);
            client.handle(Action::Goal {
                session_id,
                action: goal::Action::Change(Some(goal), if ordinary {
                    goal::Change::ResumeRun(lease)
                } else { goal::Change::Resume(None,Some(lease)) }),
                draft: if ordinary {"/run-resume"} else {"/goal resume"}.into(),
            }).await.unwrap();
            server.await.unwrap();
            assert!(client.pending.is_none());
        }
    }).await.unwrap();
}

#[tokio::test]
async fn a_goal_start_notice_identifies_reopened_and_immediately_promoted_work_only() {
    tokio::time::timeout(Duration::from_secs(10),async {
        for (reopen,promoted) in [(true,true),(false,true),(false,false)] {
            let (_directory,paths,listener) = fixture();
            let (chat,_) = session();
            let session_id = chat.id;
            let previous = GoalId::new();
            let server = tokio::spawn(async move {
                let (socket,_) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                if reopen {
                    let query = read_request(&mut stream).await;
                    assert!(matches!(query.action,ClientAction::GetGoal{goal_id:Some(id),..} if id==previous));
                    let ServerResult::Goal(Some(mut old))=running_goal(previous,session_id,5) else { unreachable!() };
                    old.record.slot = GoalSlot::History;
                    old.record.checkpoint.status = GoalStatusKind::Complete;
                    reply(&mut stream,&query,ServerResult::Goal(Some(old))).await;
                }
                let request=read_request(&mut stream).await;
                let ClientAction::GoalCommand(command)=&request.action else {panic!("expected goal command")};
                let id=if reopen {previous} else {GoalId(command.id.0)};
                reply(&mut stream,&request,ServerResult::GoalCommand(GoalOperationOutcome{
                    command_id:command.id,first_event:10,last_event:11,
                })).await;
                if !reopen {
                    let mail=read_request(&mut stream).await;
                    assert!(matches!(mail.action,ClientAction::GetMailboxSummary{session_id:owner,..} if owner==session_id));
                    reply(&mut stream,&mail,ServerResult::MailboxSummary(Box::default())).await;
                    let read=read_request(&mut stream).await;
                    assert!(matches!(read.action,ClientAction::GetGoalCard{session_id:owner} if owner==session_id));
                    reply(&mut stream,&read,ServerResult::GoalCard(Some(GoalCard{
                        id:Some(if promoted {id} else {previous}),
                        status:GoalStatusKind::Running,
                        objective:"Active".into(),blocked_on:None,
                    }))).await;
                }
                id
            });
            let mut worker=worker(paths);
            let (updates,mut rx)=mpsc::channel(8);
            worker.attached=Some(chat);
            worker.updates=updates;
            let command=if reopen {format!("reopen {previous}")} else {"queue later".to_string()};
            worker.handle(Action::Goal{
                session_id,action:goal::Action::parse(&command).unwrap(),draft:format!("/goal {command}"),
            }).await.unwrap();
            let updates=drain(&mut rx);
            assert_eq!(updates.iter().filter(|u| matches!(u,Update::GoalStarted(..))).count(),usize::from(promoted));
            let target=server.await.unwrap();
            if promoted {
                assert!(updates.iter().any(|u| matches!(u,Update::GoalStarted(owner,id) if *owner==session_id && *id==target)));
                assert!(matches!(updates.last(),Some(Update::GoalNotice(_))));
            } else {
                assert!(matches!(updates.last(),Some(Update::GoalQueued(owner,id,_)) if *owner==session_id && *id==target));
            }
        }
    }).await.unwrap();
}

fn goal_changed() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Conflict,
        "conflict: goal changed; refresh its status and retry",
    )
}

/// A slow read, then two conflicts across a gap between attempts. Only
/// Ctrl+C interrupts an active attempt. A lost reply retries the exact
/// command, even if the next goal has started by the time it arrives.
#[tokio::test]
async fn deferred_goal_stops_keep_the_boundary_and_identity_across_refreshes() {
    tokio::time::timeout(Duration::from_secs(10), async {
        // A waiting goal has no visible attempt lease. It can promote
        // before the first lookup or while retrying a denied command.
        for (cancel, waiting) in [(false, false), (true, false), (true, true)] {
            let (_directory, paths, listener) = fixture();
            let (chat, _) = session();
            let session_id = chat.id;
            let goal = GoalId::new();
            let seen = RunLease {
                run_id: RunId::new(),
                epoch: 1,
            };
            let server = tokio::spawn(async move {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let mut command_id = None;
                let resumed = RunLease { epoch: 3, ..seen };
                let next = RunLease {
                    run_id: RunId::new(),
                    epoch: 1,
                };
                for (revision, lease) in [(7, Some(resumed)), (8, None), (9, Some(next))] {
                    let query = read_request(&mut stream).await;
                    assert!(matches!(query.action, ClientAction::GetGoal {
                        session_id: owner, goal_id: Some(id)
                    } if owner == session_id && id == goal));
                    let ServerResult::Goal(Some(mut view)) =
                        running_goal(goal, session_id, revision)
                    else {
                        unreachable!()
                    };
                    view.record.checkpoint.attempt =
                        lease.map(|lease| GoalAttempt { item: 1, lease });
                    reply(&mut stream, &query, ServerResult::Goal(Some(view))).await;
                    let request = read_request(&mut stream).await;
                    let ClientAction::GoalCommand(command) = &request.action else {
                        panic!("expected a goal stop");
                    };
                    assert_eq!(command.session_id, session_id);
                    assert_eq!(*command_id.get_or_insert(command.id), command.id);
                    let target = GoalTarget { id: goal, revision };
                    let expected = match lease {
                        Some(lease) => GoalUserCommand::StopAfterTool {
                            target,
                            lease,
                            cancel,
                        },
                        None if cancel => GoalUserCommand::Cancel { target },
                        None => GoalUserCommand::Pause { target },
                    };
                    assert_eq!(command.command, expected);
                    if revision < 9 {
                        reply_result(&mut stream, &request, Err(goal_changed())).await;
                    } else {
                        drop(stream);
                        let mut reconnect = BufReader::new(listener.accept().await.unwrap().0);
                        let retry = read_request(&mut reconnect).await;
                        assert!(matches!(&retry.action, ClientAction::GoalCommand(replayed)
                            if replayed == command));
                        reply(
                            &mut reconnect,
                            &retry,
                            ServerResult::GoalCommand(GoalOperationOutcome {
                                command_id: command.id,
                                first_event: 20,
                                last_event: 20,
                            }),
                        )
                        .await;
                        return;
                    }
                }
            });
            let mut client = worker(paths);
            let (updates, mut received) = mpsc::channel(8);
            client.attached = Some(chat);
            client.updates = updates;
            client
                .handle(Action::Goal {
                    session_id,
                    action: goal::Action::Change(
                        Some(goal),
                        if waiting {
                            goal::Change::Cancel
                        } else {
                            goal::Change::StopAfterTool {
                                lease: seen,
                                cancel,
                            }
                        },
                    ),
                    draft: if cancel { "/goal clear" } else { "/goal pause" }.into(),
                })
                .await
                .unwrap();
            assert!(matches!(received.recv().await, Some(Update::Status(_))));
            client.finish_pending().await.unwrap();
            assert!(client.pending.is_none());
            assert!(
                matches!(received.recv().await, Some(Update::GoalNotice(text))
                if text.contains("after the next tool"))
            );
            server.await.unwrap();
        }
    })
    .await
    .expect("a late receipt must resolve the original deferred stop");
}

#[tokio::test]
async fn a_conflicting_deferred_stop_cannot_follow_a_different_goal() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let session_id = chat.id;
        let goal = GoalId::new();
        let lease = running_run(&chat).lease();
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let query = read_request(&mut stream).await;
            let ServerResult::Goal(Some(mut view)) = running_goal(goal, session_id, 7) else {
                unreachable!()
            };
            view.record.checkpoint.attempt = Some(GoalAttempt { item: 1, lease });
            reply(&mut stream, &query, ServerResult::Goal(Some(view))).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(&request.action, ClientAction::GoalCommand(command)
                if matches!(command.command, GoalUserCommand::StopAfterTool { target, .. }
                    if target.id == goal)));
            reply_result(&mut stream, &request, Err(goal_changed())).await;
            let refresh = read_request(&mut stream).await;
            assert!(
                matches!(refresh.action, ClientAction::GetGoal { goal_id: Some(id), .. }
                if id == goal)
            );
            reply(
                &mut stream,
                &refresh,
                running_goal(GoalId::new(), session_id, 8),
            )
            .await;
        });
        let mut client = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        client.attached = Some(chat);
        client.updates = updates;
        client
            .handle(Action::Goal {
                session_id,
                action: goal::Action::Change(
                    Some(goal),
                    goal::Change::StopAfterTool {
                        lease,
                        cancel: true,
                    },
                ),
                draft: "/goal clear".into(),
            })
            .await
            .unwrap();
        assert!(client.pending.is_none());
        assert!(matches!(received.recv().await, Some(Update::Error {
            draft: Some(draft), ..
        }) if draft == "/goal clear"));
        server.await.unwrap();
    })
    .await
    .expect("a different goal must leave the original draft available");
}

/// A running goal advances its revision at every attempt, so one can start
/// between `/goal pause` reading the goal and the pause arriving. The pause
/// or cancel then goes again, with the same command ID, to the goal it read,
/// at the revision the goal reached.
#[tokio::test]
async fn a_goal_stop_goes_again_to_the_same_goal_when_it_moved_on() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (word, verb) in [("pause", "paused"), ("cancel", "cleared")] {
            let (_directory, paths, listener) = fixture();
            let (session, _) = session();
            let session_id = session.id;
            let goal_id = GoalId::new();
            let working = running_run(&session);
            let mut stopped = working.clone();
            stopped.state = RunState::Paused;
            stopped.pause_requested = true;
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let query = read_request(&mut stream).await;
                assert!(matches!(
                    query.action,
                    ClientAction::GetGoal { goal_id: None, .. }
                ));
                reply(&mut stream, &query, running_goal(goal_id, session_id, 7)).await;
                let mut sent = Vec::new();
                for revision in [7, 8, 9] {
                    let request = read_request(&mut stream).await;
                    let ClientAction::GoalCommand(command) = &request.action else {
                        panic!("expected a goal command");
                    };
                    let (GoalUserCommand::Pause { target } | GoalUserCommand::Cancel { target }) =
                        &command.command
                    else {
                        panic!("expected a stop");
                    };
                    assert_eq!(*target, GoalTarget { id: goal_id, revision });
                    sent.push(command.clone());
                    if revision == 9 {
                        reply(
                            &mut stream,
                            &request,
                            ServerResult::GoalCommand(GoalOperationOutcome {
                                command_id: command.id,
                                first_event: 20,
                                last_event: 20,
                            }),
                        )
                        .await;
                        break;
                    }
                    reply_result(&mut stream, &request, Err(goal_changed())).await;
                    let query = read_request(&mut stream).await;
                    assert!(matches!(
                        query.action,
                        ClientAction::GetGoal { goal_id: Some(id), .. } if id == goal_id
                    ));
                    // An immediate interrupt (including Ctrl+C) stays
                    // immediate even if an attempt began during the read.
                    let ServerResult::Goal(Some(mut current)) =
                        running_goal(goal_id, session_id, revision + 1)
                    else {
                        unreachable!()
                    };
                    current.record.checkpoint.attempt = Some(GoalAttempt {
                        item: 1,
                        lease: stopped.lease(),
                    });
                    reply(&mut stream, &query, ServerResult::Goal(Some(current))).await;
                }
                let card = read_request(&mut stream).await;
                assert!(matches!(
                    card.action,
                    ClientAction::GetGoalCard { session_id: owner } if owner == session_id
                ));
                let goal = (word == "pause").then(|| GoalCard {
                    id: Some(goal_id),
                    objective: "Keep going".into(),
                    status: GoalStatusKind::Paused,
                    blocked_on: None,
                });
                reply(&mut stream, &card, ServerResult::GoalCard(goal)).await;
                if word == "pause" {
                    let run = read_request(&mut stream).await;
                    assert!(matches!(run.action, ClientAction::GetActiveRun { .. }));
                    reply(&mut stream, &run, ServerResult::ActiveRun(Some(stopped))).await;
                    let preview = read_request(&mut stream).await;
                    assert!(matches!(preview.action, ClientAction::GetTurnPreview { .. }));
                    reply(&mut stream, &preview, ServerResult::TurnPreview(None)).await;
                }
                sent
            });

            let (updates, mut received) = mpsc::channel(8);
            let mut worker = worker(paths);
            worker.attached = Some(session);
            worker.updates = updates;
            worker.run = (word == "pause").then_some(working);
            worker.goal_card = Some(Some(GoalCard {
                id: Some(goal_id),
                objective: "Keep going".into(),
                status: GoalStatusKind::Running,
                blocked_on: None,
            }));
            worker
                .handle(Action::Goal {
                    session_id,
                    action: goal::Action::parse(word).unwrap(),
                    draft: format!("/goal {word}"),
                })
                .await
                .unwrap();
            assert!(worker.pending.is_none());
            // The notice unlocks Enter. At this point the card must
            // already route it as a chat message.
            let Some(Update::GoalCard { session_id: owner, goal }) = received.recv().await else {
                panic!("the editor was released before the goal card changed");
            };
            assert_eq!(owner, session_id);
            assert_eq!(goal.map(|card| card.status), (word == "pause").then_some(GoalStatusKind::Paused));
            if word == "pause" {
                assert!(matches!(received.recv().await, Some(Update::Run(Some(run))) if run.state == RunState::Paused));
            }
            let notice = format!("Goal {verb} ({goal_id}).");
            assert!(
                matches!(received.recv().await, Some(Update::GoalNotice(message)) if message == notice)
            );
            let sent = server.await.unwrap();
            assert!(sent.iter().all(|command| command.id == sent[0].id
                && command.session_id == session_id));
        }
    })
    .await
    .expect("a stop to a goal that moved on must finish");
}

/// The refusal stands when the goal did not move on, so the conflict had
/// another cause, when a goal keeps moving on after four more tries, and
/// for an edit, whose meaning depends on what the goal was.
#[tokio::test]
async fn a_goal_conflict_stands_for_an_unmoved_goal_a_restless_one_and_an_edit() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (word, attempts) in [("pause", 1), ("cancel", 5), ("edit Keep going", 1)] {
            let (_directory, paths, listener) = fixture();
            let (session, _) = session();
            let session_id = session.id;
            let goal_id = GoalId::new();
            let stop = word != "edit Keep going";
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let query = read_request(&mut stream).await;
                reply(&mut stream, &query, running_goal(goal_id, session_id, 7)).await;
                let mut commands = 0;
                let mut revision = 7;
                loop {
                    let request = read_request(&mut stream).await;
                    match &request.action {
                        ClientAction::GoalCommand(_) => {
                            commands += 1;
                            reply_result(&mut stream, &request, Err(goal_changed())).await;
                        }
                        ClientAction::GetGoal {
                            goal_id: Some(id), ..
                        } if stop && *id == goal_id => {
                            // A restless goal moved on again; an unmoved one
                            // is where it was read.
                            if attempts > 1 {
                                revision += 1;
                            }
                            reply(
                                &mut stream,
                                &request,
                                running_goal(goal_id, session_id, revision),
                            )
                            .await;
                            if attempts == 1 {
                                break;
                            }
                        }
                        other => panic!("unexpected request {other:?}"),
                    }
                    if commands == attempts && !(stop && attempts == 1) {
                        break;
                    }
                }
                commands
            });

            let (updates, mut received) = mpsc::channel(8);
            let mut worker = worker(paths);
            worker.attached = Some(session);
            worker.updates = updates;
            let draft = format!("/goal {word}");
            worker
                .handle(Action::Goal {
                    session_id,
                    action: goal::Action::parse(word).unwrap(),
                    draft: draft.clone(),
                })
                .await
                .unwrap();
            assert!(worker.pending.is_none());
            assert!(matches!(
                received.recv().await,
                Some(Update::Error { message, draft: Some(restored) })
                    if message.contains("goal changed") && restored == draft
            ));
            assert_eq!(server.await.unwrap(), attempts);
        }
    })
    .await
    .expect("a standing goal conflict must reach the terminal");
}

/// `/agents list` shows what each child can use now: its cap within the
/// settings read for the list, marked when the settings hold it below its
/// cap. Without the settings, it shows the cap. A child with full access,
/// as almost every child has, shows nothing more.
#[tokio::test]
async fn agent_list_shows_effective_permissions_and_when_settings_limit_them() {
    use super::agents::CANCEL_HINT;

    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let (name, _) = session();
        let parent = chat.id;
        let record = |objective: &str, permissions| {
            let mut record = child_record(parent, AgentState::Running);
            record.objective = objective.into();
            record.permissions = permissions;
            record.workspace = AgentWorkspace::Shared;
            record
        };
        let records = vec![
            record("Fix the fixture.", AgentPermissions::FULL),
            record("Read the fixture.", AgentPermissions::RESEARCH),
        ];
        let listed = records.clone();
        // Each list reads the children, the chat's inbox, and each child's
        // name, inbox and live run.
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut lists = 0;
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                let result = match &request.action {
                    ClientAction::ListAgents { after: Some(_), .. } => ServerResult::Agents(vec![]),
                    ClientAction::ListAgents { parent_id, .. } => {
                        assert_eq!(*parent_id, parent);
                        lists += 1;
                        ServerResult::Agents(listed.clone())
                    }
                    ClientAction::ReadAgentInbox { .. } => ServerResult::AgentInbox(Vec::new()),
                    ClientAction::GetSession { session_id } => {
                        let mut child = name.clone();
                        child.id = *session_id;
                        child.name = "Fixer".into();
                        ServerResult::Session(child)
                    }
                    ClientAction::GetActiveRun { .. } => ServerResult::ActiveRun(None),
                    other => panic!("unexpected request: {other:?}"),
                };
                reply(&mut stream, &request, result).await;
            }
            assert_eq!(lists, 3);
        });
        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.attached = Some(chat.clone());
        worker.updates = updates;
        let mut list = async |ceiling| {
            worker
                .handle(Action::AgentActivity {
                    session: chat.clone(),
                    action: crate::agents::Action::parse("list").unwrap(),
                    draft: "/agents list".into(),
                    ceiling,
                })
                .await
                .unwrap();
            let Some(Update::AgentNotice(rows)) = received.recv().await else {
                panic!("expected the list");
            };
            rows
        };
        let rows = list(Some(AgentPermissions::RESEARCH)).await;
        assert_eq!(
            rows,
            format!(
                "Fixer · {} · running · read files, no shell commands (limited by settings)\n\
                 Fix the fixture.\n\
                 Fixer · {} · running · read files, no shell commands\nRead the fixture.\n{CANCEL_HINT}",
                records[0].id, records[1].id
            )
        );
        let expected = format!(
            "Fixer · {} · running\nFix the fixture.\n\
             Fixer · {} · running · read files, no shell commands\nRead the fixture.\n{CANCEL_HINT}",
            records[0].id, records[1].id
        );
        assert_eq!(list(None).await, expected);
        assert_eq!(list(Some(AgentPermissions::FULL)).await, expected);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .expect("the agent list must reach the terminal");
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
            tools: None,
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
            for step in 0..7 {
                let request = read_request(&mut stream).await;
                let result = match (&request.action, step) {
                    (ClientAction::BindSession { .. }, 0) => ServerResult::BoundSession { session: session.clone(), ephemeral: false },
                    (ClientAction::GetProjectTrust { .. }, 1) => quiet_trust(id),
                    (ClientAction::GetBranch { .. }, 2) => ServerResult::Branch(branch.clone()),
                    (ClientAction::ReadBranch { .. }, 3) => ServerResult::Nodes(Vec::new()),
                    (ClientAction::GetActiveRun { .. }, 4) => ServerResult::ActiveRun(None),
                    (ClientAction::GetChatModels { session_id }, 5) if *session_id == id => ServerResult::ChatModels(ChatModelState {
                        turn_preferences: None,
                        session_id: id,
                        preferences: ChatModelPreferences::default(),
                        models: Vec::new(),
                        display: DisplayProfile {
                            model: "fixture".into(), thinking: "off".into(), context_tokens: 4_096,
                            automatic_compaction: false,
                            context_policy: None,
                        },
                        context_limit: 4_096,
                        context_choices: vec![4_096],
                        context_reason: "configured backend limit".into(),
                        context_hint: String::new(),
                        context_conservative: false,
                        default_thinking: None,
                        thinking_default: None,
                        switch_thinking: Default::default(),
                        switch_effort: Default::default(),
                        providers: Vec::new(),
                    }),
                    (ClientAction::GetQueuedInputs { .. }, 6) => ServerResult::QueuedInputs(Vec::new()),
                    _ => panic!("unexpected attach request {request:?}"),
                };
                reply(&mut stream, &request, result).await;
            }
            let request = read_request(&mut stream).await;
            assert!(matches!(&request.action, ClientAction::ExpandPromptTemplate { input, .. } if input == "/review first"));
            reply_result(&mut stream, &request, Err(ProtocolError::new(ErrorCode::Conflict, "template unavailable"))).await;
            reply_to_template(&mut stream, id, "/review second", "expanded body").await;
            let poll = read_request(&mut stream).await;
            let request = after_prompt_opt_in(&mut stream, &poll, id).await;
            let ClientAction::StartTurn(ref start) = request.action else { panic!() };
            let Command::BeginTurn { ref message, session_id, .. } = start.command else { panic!() };
            assert_eq!(session_id, id);
            assert_eq!(*message, Message::text(Role::User, format!("{prefix}expanded body")));
            reply_result(&mut stream, &request, Err(ProtocolError::new(ErrorCode::Conflict, "branch changed"))).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(32);
        worker.updates = updates;
        worker.pending = Some(Pending {
            action: ClientAction::Execute(Box::new(command)),
            after: After::Create { prompt: Some(prompt.clone()), draft: false, uncertain: false },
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
            review: None,
check_goal: None,
            session: worker.attached.clone().unwrap(),
            branch: worker.branch.clone().unwrap(),
            text: corrected.clone(),
            attachments: Vec::new(),
            supersede: None,
            from_queue: None,
        }).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::MailboxSummary { session_id, summary: Some(_) }) if session_id == id));
        assert!(matches!(rx.recv().await, Some(Update::Error {draft: Some(draft), ..}) if draft == corrected));
        server.await.unwrap();
    }).await.expect("attachment and template retry must finish");
}

/// A run that ended between two polls, as a chat's first turn can, is
/// asked for its last preview once, and that preview's provider notices
/// reach the app: the daemon counts a one-time notice as shown only once a
/// client has it.
#[tokio::test]
async fn a_run_that_ended_between_polls_hands_over_its_notices() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let run = Run {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        };
        let lease = run.lease();
        let notice = "Quip is using your Codex login through the Codex pipe.";
        // The run's reply moved the branch on: the history follows the
        // notices, which then sit above the reply.
        let mut served_branch = branch.clone();
        served_branch.context_revision += 1;
        let served_session = session.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut previews = 0;
            loop {
                let request = read_request(&mut stream).await;
                let result = match &request.action {
                    ClientAction::GetSession { .. } => {
                        ServerResult::Session(served_session.clone())
                    }
                    ClientAction::GetBranch { .. } => ServerResult::Branch(served_branch.clone()),
                    ClientAction::ReadBranch { .. } => ServerResult::Nodes(Vec::new()),
                    ClientAction::GetActiveRun { .. } => ServerResult::ActiveRun(None),
                    ClientAction::GetQueuedInputs { .. } => ServerResult::QueuedInputs(Vec::new()),
                    ClientAction::GetSessionStats { .. } => {
                        ServerResult::SessionStats(SessionStats::default())
                    }
                    ClientAction::GetTurnPreview { run_id, after } => {
                        assert_eq!((*run_id, after), (lease.run_id, &None));
                        previews += 1;
                        ServerResult::TurnPreview(Some(TurnPreview {
                            steerable: true,
                            settled_tools: None,
                            cache_apart: None,
                            lease,
                            stream_id: "stream".into(),
                            revision: 3,
                            phase: TurnPhase::Generating,
                            text: "done".into(),
                            thinking: String::new(),
                            tools: Vec::new(),
                            usage: TokenUsage::default(),
                            truncated: false,
                            notices: vec![notice.into()],
                            text_offset: 0,
                            thinking_offset: 0,
                            settings_keys: None,
                            summarized_bytes: None,
                            prefill: None,
                            wait: None,
                        }))
                    }
                    _ => break,
                };
                reply(&mut stream, &request, result).await;
            }
            previews
        });
        let (updates, mut rx) = mpsc::channel(64);
        let mut worker = worker(paths);
        worker.updates = updates;
        worker.attached = Some(session);
        worker.branch = Some(branch);
        worker.run = Some(run);
        let _ = worker.refresh().await;
        assert_eq!(worker.run, None);
        drop(worker);
        let mut handed = Vec::new();
        let mut order = Vec::new();
        while let Some(update) = rx.recv().await {
            match update {
                Update::EndedRunNotices {
                    lease: ended,
                    notices,
                } => {
                    order.push("notices");
                    handed.push((ended, notices));
                }
                Update::History { .. } => order.push("history"),
                _ => {}
            }
        }
        assert_eq!(handed, [(lease, vec![notice.to_owned()])]);
        assert_eq!(order, ["notices", "history"]);
        assert_eq!(server.await.unwrap(), 1);
    })
    .await
    .expect("the ended run's refresh must finish");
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
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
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
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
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
            let poll = read_request(&mut stream).await;
            let request = after_prompt_opt_in(&mut stream, &poll, id).await;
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
                review: None,
                check_goal: None,
                session,
                branch,
                text: draft.into(),
                attachments: Vec::new(),
                supersede: None,
                from_queue: None,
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
                ..
            },
        ] = message.content.as_slice()
        else {
            panic!()
        };
        assert_eq!(actual, &source);
        assert_eq!(*kind, TextBlobKind::Text);
        assert!(preview.len() <= 16 * 1024);
        assert!(text.starts_with(preview));
        assert!(
            matches!(&pending.after, After::Submit { draft: original, .. } if original == draft)
        );
        server.await.unwrap();
    })
    .await
    .expect("blob upload must finish");
}

#[tokio::test]
async fn copy_last_reply_uses_the_latest_visible_tool_reply_on_this_branch() {
    let (_directory, paths, listener) = fixture();
    let mut worker = worker(paths);
    let branch = BranchId::new();
    let other = BranchId::new();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        for expected in [other, branch] {
            let frame = read_request(&mut stream).await;
            assert!(
                matches!(frame.action, ClientAction::ReadBranch { branch_id, .. } if branch_id == expected)
            );
            reply(&mut stream, &frame, ServerResult::Nodes(Vec::new())).await;
        }
    });
    let preview = |reply: Option<&str>| QueuedInputPreview {
        images: Vec::new(),
        waiting_for_workspace: false,
        id: Some(NodeId::new()),
        goal_id: None,
        kind: QueuedInputKind::Steering,
        preview: "user text".into(),
        observer_reply: false,
        reply_during_tool: reply.map(str::to_owned),
    };
    let markdown = "    example()  \n";
    let mut observer = preview(Some("Observer: Still waiting."));
    observer.observer_reply = true;
    let mut held = preview(None);
    held.kind = QueuedInputKind::FollowUp;
    worker.input_queue = Some((
        branch,
        vec![
            preview(Some("earlier")),
            preview(Some("")),
            preview(Some(markdown)),
            observer,
            preview(None),
            held,
        ],
    ));
    assert_eq!(
        worker.last_assistant_text(branch).await.unwrap().as_deref(),
        Some(markdown)
    );
    worker.input_queue = Some((branch, vec![preview(Some("/secret fixture"))]));
    let error = worker.last_assistant_text(branch).await.unwrap_err();
    assert!(error.to_string().contains("hidden text"));
    assert!(!error.to_string().contains("fixture"));
    assert!(worker.last_assistant_text(other).await.unwrap().is_none());
    worker.input_queue = Some((branch, vec![preview(None)]));
    assert!(worker.last_assistant_text(branch).await.unwrap().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn copy_last_reply_skips_interrupted_output_and_stops_at_an_empty_completed_reply() {
    let (_directory, paths, listener) = fixture();
    let (session, branch) = session();
    let node = |payload| ConversationNode {
        step_ms: None,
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
        failure: None,
    });
    let markdown = "    example()\n\n| **Step** | Cost |\n| :--- | ---: |\n| Setup | 10 |  \n";
    let completed = node(NodePayload::Message(Message::text(
        Role::Assistant,
        markdown,
    )));
    let blank = node(NodePayload::Message(Message::text(Role::Assistant, "  \n")));
    let no_text = node(NodePayload::Message(Message {
        content: vec![ContentBlock::thinking("private reasoning")],
        ..Message::text(Role::Assistant, "")
    }));
    let branch_id = branch.id;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        for nodes in [
            vec![interrupted, completed.clone()],
            vec![blank, completed.clone()],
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
        Some(markdown)
    );
    assert!(
        worker
            .last_assistant_text(branch_id)
            .await
            .unwrap()
            .is_none()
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
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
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
                Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "busy: This chat is still working. Press Esc to stop it, then delete it.",
                )),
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
                Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "execution queue is full; retry the same command ID",
                )),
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
                Err(ProtocolError::new(ErrorCode::NotFound, "This chat was deleted.")),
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
                Err(ProtocolError::new(ErrorCode::NotFound, refusal)),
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
    /// When given, a chat's inventory and reload are answered once the test
    /// releases this gate, after their delays.
    gate: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    /// The daemon's refusal of a reload, if it refuses.
    reload_refusal: Option<ProtocolError>,
}

impl Answers {
    /// Waits for the test to release [`Answers::gate`], if there is one.
    async fn gated(&self) {
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
    }
}

/// A gate for [`Answers`] that the test releases once per answer it lets
/// through.
fn answer_gate() -> std::sync::Arc<tokio::sync::Semaphore> {
    std::sync::Arc::new(tokio::sync::Semaphore::new(0))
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
                        ClientAction::SetLaunchResources(_) => Ok(ServerResult::LaunchResourcesSet),
                        ClientAction::BindSession { session_id }
                            if *session_id == id && (connection == 0 || answers.bind_any) =>
                        {
                            tokio::time::sleep(answers.bind_delay).await;
                            Ok(ServerResult::BoundSession {
                                session: session.clone(),
                                ephemeral: answers.ephemeral,
                            })
                        }
                        ClientAction::BindSession { session_id } => Err(ProtocolError::new(
                            ErrorCode::NotFound,
                            format!("session {session_id} was not found"),
                        )),
                        ClientAction::GetActiveRun { .. } => Ok(ServerResult::ActiveRun(None)),
                        ClientAction::GetSessionResources { session_id } if *session_id == id => {
                            tokio::time::sleep(answers.read_delay).await;
                            answers.gated().await;
                            Ok(ServerResult::SessionResources(inventory.clone()))
                        }
                        ClientAction::ReloadSessionResources { session_id }
                            if *session_id == id =>
                        {
                            tokio::time::sleep(answers.reload_delay).await;
                            answers.gated().await;
                            match &answers.reload_refusal {
                                Some(refusal) => Err(refusal.clone()),
                                None => {
                                    Ok(ServerResult::ResourcesReloaded(Box::new(ResourceReload {
                                        inventory: inventory.clone(),
                                        mcp: McpReload::Restarted,
                                        settings: Default::default(),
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

fn drain_requests(requests: &mut Seen) -> Vec<(usize, ClientAction)> {
    let mut seen = Vec::new();
    while let Ok(request) = requests.try_recv() {
        seen.push(request);
    }
    seen
}

#[tokio::test]
async fn memory_migration_sends_the_reviewed_prompt_only_to_the_attached_chat_without_replay() {
    let (_directory, paths, listener) = fixture();
    let (session, _) = session();
    let id = session.id;
    let agent_id = AgentId::new();
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(session);
    let prompt = "Read the saved chat.\nKeep durable choices.";
    let decision = |session_id, run| Action::DecideMemoryMigration {
        session_id,
        prompt: prompt.into(),
        run,
    };
    worker
        .handle(decision(SessionId::new(), true))
        .await
        .unwrap();
    assert!(matches!(
        rx.try_recv(),
        Ok(Update::MemoryMigration { result: Err(_), .. })
    ));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        for run in [true, false] {
            let request = read_request(&mut stream).await;
            assert!(matches!(
                &request.action,
                ClientAction::DecideMemoryMigration {session_id, prompt: body, run: requested}
                    if *session_id == id && body == prompt && *requested == run
            ));
            if run {
                reply(
                    &mut stream,
                    &request,
                    ServerResult::MemoryMigrationDecided {
                        agent_id: Some(agent_id),
                    },
                )
                .await;
            }
            // Lose the second reply after the daemon received the decision.
        }
    });
    worker.handle(decision(id, true)).await.unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(Update::MemoryMigration {session_id, result: Ok(Some(child))}) if session_id == id && child == agent_id)
    );
    worker.handle(decision(id, false)).await.unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(Update::MemoryMigration {session_id, result: Err(message)}) if session_id == id && message.contains("unconfirmed"))
    );
    assert!(worker.pending.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn the_terminal_resends_launch_resources_for_inventory_and_reconnect() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, mut paths, listener) = fixture();
        paths.launch = LaunchResources {
            no_skills: true,
            ..Default::default()
        }
        .into();
        let (session, _) = session();
        let id = session.id;
        let (server, mut requests) = serve_answers(
            listener,
            &session,
            &ResourceInventory::default(),
            Answers::default(),
        );
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session);
        let active = ClientAction::GetActiveRun { session_id: id };
        worker.ask(active.clone()).await.unwrap();
        worker.handle(Action::ReadResources(id)).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Resources { .. })));
        worker.client = None;
        worker.ask(active).await.unwrap();
        server.abort();
        let seen = drain_requests(&mut requests);
        assert_eq!(seen.len(), 6, "{seen:?}");
        for (connection, pair) in seen.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(pair[0].0, connection);
            assert_eq!(pair[1].0, connection);
            assert!(
                matches!(&pair[0].1, ClientAction::SetLaunchResources(launch) if launch.no_skills)
            );
        }
    })
    .await
    .unwrap();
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

        let seen = drain_requests(&mut requests);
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
        let seen = drain_requests(&mut requests);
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
        // The reload is answered only once the worker has answered again,
        // and no sooner than SLOW after it was asked for.
        let gate = answer_gate();
        let (server, mut requests) = serve_answers(
            listener,
            &session,
            &inventory,
            Answers {
                read_delay: SLOW,
                reload_delay: SLOW,
                gate: Some(gate.clone()),
                ..Answers::default()
            },
        );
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
        assert!(matches!(
            worker.ask(active_run.clone()).await,
            Ok(ServerResult::ActiveRun(None))
        ));
        gate.add_permits(1);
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
                mcp: McpReload::Restarted,
                settings: Default::default(),
            }
        );
        assert!(started.elapsed() >= Duration::from_secs(2));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(rx.try_recv().is_err());
        assert!(worker.ask(active_run).await.is_ok());
        server.abort();

        let seen = drain_requests(&mut requests);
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
        let seen = drain_requests(&mut requests);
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
                reload_refusal: Some(ProtocolError::new(
                    ErrorCode::Busy,
                    "busy: the daemon is stopping",
                )),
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
        final_response: Default::default(),
        attempt_started_at: None,
        model_retry: Default::default(),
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
        let gate = answer_gate();
        let (server, mut requests) = serve_answers(
            listener,
            &session,
            &inventory,
            Answers {
                ephemeral: true,
                bind_any: true,
                read_delay: SLOW,
                gate: Some(gate.clone()),
                ..Answers::default()
            },
        );
        let (mut worker, mut rx) = resource_worker(paths, &session);
        worker.private_scope = Some(id);
        let active_run = ClientAction::GetActiveRun { session_id: id };
        assert!(worker.ask(active_run.clone()).await.is_ok());
        worker.run = Some(running_run(&session));

        // The worker keeps polling the turn while the inventory is read: the
        // read is answered only once it has.
        worker.handle(Action::ReadResources(id)).await.unwrap();
        assert!(worker.ask(active_run).await.is_ok());
        gate.add_permits(1);
        assert!(matches!(
            next_resource_update(&mut rx).await,
            Update::Resources { session_id, inventory: received }
                if session_id == id && received == inventory
        ));
        server.abort();

        let seen = drain_requests(&mut requests);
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
        let seen = drain_requests(&mut requests);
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
        let seen = drain_requests(&mut requests);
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
async fn provider_checks_run_on_their_own_connection_and_report_refusals() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let report = ProviderCheckReport {
            session_id: id,
            provider: ExternalProviderId::Codex,
            provenance: Vec::new(),
            checks: vec![ProviderCheckLine {
                name: "providers.codex.cli".into(),
                level: CheckLevel::Ok,
                detail: "Codex 0.175.0 on PATH".into(),
            }],
            checked_at: 1,
        };
        let server = {
            let (session, report) = (session.clone(), report.clone());
            tokio::spawn(async move {
                for attempt in 0..2 {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(socket);
                    let bind = read_request(&mut stream).await;
                    assert!(matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id));
                    reply(&mut stream, &bind, ServerResult::BoundSession { session: session.clone(), ephemeral: true }).await;
                    let next = read_request(&mut stream).await;
                    assert!(matches!(
                        next.action,
                        ClientAction::CheckProvider { session_id, provider: ExternalProviderId::Codex }
                            if session_id == id
                    ));
                    if attempt == 0 {
                        reply(&mut stream, &next, ServerResult::ProviderCheck(Box::new(report.clone()))).await;
                    } else {
                        // A refusal reaches the panel with its advice.
                        reply_result(
                            &mut stream,
                            &next,
                            Err(ProtocolError::new(
                                ErrorCode::InvalidRequest,
                                "the daemon cannot read this request; run `quip restart`",
                            )),
                        )
                        .await;
                    }
                }
            })
        };
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(session.clone());
        worker.private_scope = Some(id);
        // A pending chat receipt doesn't hold the check back.
        worker.pending = Some(Pending {
            action: ClientAction::GetDisplayProfile,
            after: After::RunControl,
        });
        let check = Action::CheckProvider {
            session_id: id,
            provider: ExternalProviderId::Codex,
        };
        worker.handle(check).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ProviderCheck { session_id, provider: ExternalProviderId::Codex, result: Ok(received) })
                if session_id == id && *received == report
        ));
        worker
            .handle(Action::CheckProvider {
                session_id: id,
                provider: ExternalProviderId::Codex,
            })
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ProviderCheck { result: Err(message), .. }) if message.contains("quip restart")
        ));
        server.await.unwrap();
        worker.attached = None;
        worker
            .handle(Action::CheckProvider {
                session_id: id,
                provider: ExternalProviderId::Claude,
            })
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ProviderCheck { result: Err(message), .. }) if message.contains("active chat changed")
        ));
    })
    .await
    .unwrap();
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

/// T26: after the agent permissions change, the chat's extension commands
/// are listed again without a reload and reported as a refresh. A listing
/// still in flight for opening the chat starts again as it was, so the chat
/// gets its report, now under the new permissions.
#[tokio::test]
async fn a_permission_change_lists_extension_commands_again_without_a_reload() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let list = ExtensionCommandList {
            commands: vec![ExtensionCommandInfo {
                extension: "hello".into(),
                name: "hello".into(),
                description: "Greet someone".into(),
                argument_hint: None,
            }],
            diagnostics: Vec::new(),
        };
        let (held, held_ready) = oneshot::channel();
        let server = {
            let list = list.clone();
            tokio::spawn(async move {
                async fn next(
                    listener: &UnixListener,
                    id: SessionId,
                ) -> (BufReader<tokio::net::UnixStream>, ClientRequest, bool) {
                    let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                    let request = read_request(&mut stream).await;
                    let ClientAction::ListExtensionCommands { session_id, reload } = request.action
                    else {
                        panic!("expected an extension command list");
                    };
                    assert_eq!(session_id, id);
                    (stream, request, reload)
                }
                // A refresh on its own lists without a reload.
                let (mut stream, request, reload) = next(&listener, id).await;
                assert!(!reload);
                reply(
                    &mut stream,
                    &request,
                    ServerResult::ExtensionCommands(list.clone()),
                )
                .await;
                // A reload listing is held, then replaced by the refresh.
                let (mut first, _, reload) = next(&listener, id).await;
                assert!(reload);
                held.send(()).unwrap();
                let (mut stream, request, reload) = next(&listener, id).await;
                assert!(reload);
                let mut rest = Vec::new();
                first.read_to_end(&mut rest).await.unwrap();
                reply(&mut stream, &request, ServerResult::ExtensionCommands(list)).await;
            })
        };
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        // Another chat's refresh is ignored.
        worker
            .handle(Action::RefreshExtensionCommands(id))
            .await
            .unwrap();
        worker.attached = Some(session.clone());
        // The chat worker is not blocked by an unrelated pending receipt.
        worker.pending = Some(Pending {
            action: ClientAction::GetDisplayProfile,
            after: After::RunControl,
        });
        worker
            .handle(Action::RefreshExtensionCommands(id))
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ExtensionCommandsRefreshed { session_id, result: Ok(received) })
                if session_id == id && received == list
        ));
        worker.list_extension_commands(id, true);
        held_ready.await.unwrap();
        worker
            .handle(Action::RefreshExtensionCommands(id))
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::ExtensionCommands { session_id, result: Ok(received) })
                if session_id == id && received == list
        ));
        server.await.unwrap();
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
                    let result = result.ok_or(ProtocolError::new(
                        ErrorCode::NotFound,
                        "not served by this fixture",
                    ));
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
                            Some((session, _)) if session.archived => Err(ProtocolError::new(
                                ErrorCode::NotFound,
                                format!(
                                    "This chat was deleted. Restore it with quip session unarchive {}.",
                                    session.id
                                ),
                            )),
                            Some((session, _)) => Ok(ServerResult::BoundSession {
                                session,
                                ephemeral: false,
                            }),
                            None => Err(ProtocolError::new(ErrorCode::NotFound, "unknown chat")),
                        },
                        ClientAction::GetSession { session_id } => chat(*session_id)
                            .map(|(session, _)| ServerResult::Session(session))
                            .ok_or(ProtocolError::new(ErrorCode::NotFound, "unknown chat")),
                        ClientAction::GetBranch { branch_id } => chats
                            .iter()
                            .find(|(_, branch)| branch.id == *branch_id)
                            .map(|(_, branch)| ServerResult::Branch(branch.clone()))
                            .ok_or(ProtocolError::new(ErrorCode::NotFound, "unknown branch")),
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
                        // The imported chat keeps a saved selection.
                        ClientAction::GetChatTools { session_id } => {
                            let flags = if *session_id == imported.id {
                                no_tools()
                            } else {
                                ToolFlags::default()
                            };
                            Ok(ServerResult::ChatTools(ChatToolsState {
                                session_id: *session_id,
                                record: ToolFlagRecord {
                                    revision: u64::from(!flags.is_default()),
                                    flags,
                                },
                                ancestors: Vec::new(),
                            }))
                        }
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
                        other => Err(ProtocolError::new(
                            ErrorCode::NotFound,
                            format!("not served by this fixture: {other:?}"),
                        )),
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
        foreign: None,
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
fn the_mcp_watch_keeps_its_cadences() {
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
                Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "busy: the daemon is starting",
                ))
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
            5 => Err(ProtocolError::new(
                ErrorCode::Busy,
                "busy: the daemon is stopping",
            )),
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

        // A subcommand right after attaching waits for its connects, as the
        // reference agent's commands wait for the startup connections.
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
    let action = action(session.clone(), branch.clone());
    // Only an expansion has connected this fixture before submission.
    // A restored literal opens a new socket with the turn itself.
    let opt_in = !answers.is_empty() && matches!(action, Action::Submit { .. });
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
        let request = if opt_in {
            after_prompt_opt_in(&mut stream, &request, id).await
        } else {
            request
        };
        let refusal = ProtocolError::new(ErrorCode::Conflict, "fixture refusal");
        reply_result(&mut stream, &request, Err(refusal)).await;
        Some(request.action)
    });
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(16);
    worker.updates = updates;
    worker.attached = Some(session);
    worker.branch = Some(branch);
    worker.handle(action).await.unwrap();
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
        review: None,
        check_goal: None,
        session,
        branch,
        text: typed.into(),
        attachments: Vec::new(),
        supersede: None,
        from_queue: None,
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
    let [ContentBlock::Text { text, .. }] = message.content.as_slice() else {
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

        // No skill has the name: the reference agent sends the command as
        // typed.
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
            Err(ProtocolError::new(ErrorCode::InvalidRequest, message.clone()))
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
        // oversized block are not the reference agent's read error.
        for (typed, error) in [
            (
                "/skill:edit go",
                ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    skill_block::skill_load_error("other", "reason"),
                ),
            ),
            (
                "/skill:edit go",
                ProtocolError::new(
                    ErrorCode::Busy,
                    skill_block::skill_load_error("edit", "reason"),
                ),
            ),
            (
                "/skill:edit go",
                ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "expanded skill command exceeds its byte limit",
                ),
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
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    message.clone(),
                )),
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "settings are invalid",
                )),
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
            Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                skill_block::skill_load_error("review", "reason"),
            )),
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
        literal: false,
        session_id: session.id,
        branch_id: branch.id,
        target: QueueTarget::Run(RunLease {
            run_id: RunId::new(),
            epoch: 1,
        }),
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
    (
        input.text.complete().unwrap().to_owned(),
        input
            .expanded
            .map(|body| body.complete().unwrap().to_owned()),
    )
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
                    Err(ProtocolError::new(ErrorCode::InvalidRequest, message.clone())),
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

/// The reference agent's editor submits its text trimmed, so a newline or tab
/// typed or pasted after a skill's name does not become part of the name, which
/// no skill has. A launch prompt is expanded as given, as the reference agent's
/// initial message is.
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
                .expand_template(session.id, branch.id, &prompt, PromptOrigin::Launch)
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
            [Update::MailboxSummary { summary: Some(_), .. }, Update::Error { message, .. }]
                if message.ends_with("fixture refusal")
        ));
    })
    .await
    .unwrap();
}

fn engine_status(gpu_wait: Option<&str>) -> ServerResult {
    engine_status_from(EngineBackend::LlamaCpp, gpu_wait)
}

fn engine_status_from(backend: EngineBackend, gpu_wait: Option<&str>) -> ServerResult {
    ServerResult::Engine(EngineStatus {
        backend,
        inhibited: false,
        process_id: Some(4242),
        activity: None,
        affected_runs: Vec::new(),
        gpus: Vec::new(),
        next_gpus: None,
        gpu_switch_error: None,
        gpu_budgets: Vec::new(),
        assignments: Vec::new(),
        pool: None,
        gpu_wait: gpu_wait.map(str::to_owned),
        probe: None,
    })
}

#[tokio::test]
async fn engine_restart_sends_one_forced_request_alongside_a_pending_receipt() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for (answer, expected) in [
            (Some(Ok(engine_status(None))), None),
            (
                Some(Ok(engine_status_from(EngineBackend::Omlx, None))),
                None,
            ),
            (
                Some(Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "probe in progress",
                ))),
                Some("probe in progress"),
            ),
            (
                Some(Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "unmanaged engine",
                ))),
                Some("unmanaged engine"),
            ),
            (
                Some(Err(ProtocolError::new(
                    ErrorCode::Internal,
                    "status read failed",
                ))),
                Some("status read failed"),
            ),
            (
                Some(Err(ProtocolError::new(
                    ErrorCode::Internal,
                    "The llama.cpp router stopped, but Quip could not confirm that all workers exited. Automatic loading is off. Check the GPU driver before running `quip engine start`.",
                ))),
                Some("The llama.cpp router stopped"),
            ),
            (
                Some(Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "Quip still cannot confirm that all llama.cpp workers exited. Check the GPU driver before trying again.",
                ))),
                Some("Quip still cannot confirm"),
            ),
            (
                Some(Err(ProtocolError::new(
                    ErrorCode::Internal,
                    "status read failed. The llama.cpp router stopped, but Quip could not confirm that all workers exited. Automatic loading is off.",
                ))),
                Some("status read failed"),
            ),
            (
                Some(Ok(engine_status_from(EngineBackend::None, None))),
                Some("outcome unknown"),
            ),
            (None, Some("outcome unknown")),
        ] {
            let (_directory, paths, listener) = fixture();
            let (updates, mut rx) = mpsc::channel(8);
            let mut worker = worker(paths);
            worker.updates = updates;
            worker.pending = Some(Pending {
                action: ClientAction::Engine(EngineCommand::Status),
                after: After::Submit {
                    draft: "Unacknowledged input".into(),
                    queue_source: None,
                },
            });
            worker.handle(Action::RestartEngine).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(
                request.action,
                ClientAction::Engine(EngineCommand::Restart { force: true })
            ));
            if let Some(answer) = answer {
                reply_result(&mut stream, &request, answer).await;
            }
            drop(stream);
            let update = tokio::select! {
                _ = listener.accept() => panic!("restart was replayed"),
                update = rx.recv() => update.unwrap(),
            };
            let Update::EngineRestarted(result) = update else {
                panic!("restart needs a separate receipt");
            };
            if let Some(expected) = expected {
                let failure = result.unwrap_err();
                let message = match &failure {
                    RestartFailure::WorkerExitUnconfirmed(diagnosis) => *diagnosis,
                    RestartFailure::Other(message) => message.as_str(),
                };
                assert_eq!(
                    matches!(failure, RestartFailure::WorkerExitUnconfirmed(_)),
                    matches!(expected, "The llama.cpp router stopped" | "Quip still cannot confirm"),
                    "{message}"
                );
                assert!(message.contains(expected), "{message}");
                let uncertain = matches!(expected, "status read failed" | "outcome unknown");
                assert_eq!(message.contains("outcome unknown"), uncertain, "{message}");
                assert_eq!(
                    message.contains("quip engine status"),
                    uncertain,
                    "{message}"
                );
                if uncertain {
                    assert!(!message.contains("restart failed"), "{message}");
                }
            } else {
                result.unwrap();
            }
            assert!(matches!(worker.pending.unwrap().after,
                After::Submit { draft, .. } if draft == "Unacknowledged input"));
            assert!(rx.try_recv().is_err());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn engine_restart_reports_an_unavailable_daemon_and_reopens_on_version_mismatch() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.handle(Action::RestartEngine).await.unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut request = read_request(&mut stream).await;
        request.version += 1;
        let refusal = ProtocolError::new(ErrorCode::VersionMismatch, "newer daemon");
        reply_result(&mut stream, &request, Err(refusal)).await;
        assert!(matches!(
            rx.recv().await,
            Some(Update::Upgrade { draft: None })
        ));
        drop(listener);
        worker.handle(Action::RestartEngine).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::EngineRestarted(Err(RestartFailure::Other(message)))) if message.contains("not sent")
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_run_waiting_for_its_model_shows_why_the_engine_waits_for_the_gpu() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let message = "GPU has 22,018 MiB free; the 184,320-token context needs 23,968 MiB.";
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for answer in [
                Ok(engine_status(Some(message))),
                Ok(engine_status(None)),
                // A busy engine shows nothing rather than failing the view.
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "an engine transition is in progress".into(),
                    detail: None,
                }),
            ] {
                let request = read_request(&mut stream).await;
                assert!(matches!(
                    request.action,
                    ClientAction::Engine(EngineCommand::Status)
                ));
                reply_result(&mut stream, &request, answer).await;
            }
        });
        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.updates = updates;

        // Only a run waiting for its model asks the engine.
        worker.gpu_wait.phase = Some(TurnPhase::Generating);
        worker.refresh_gpu_wait().await;
        assert!(received.try_recv().is_err());

        worker.gpu_wait.phase = Some(TurnPhase::WaitingForModel);
        worker.refresh_gpu_wait().await;
        assert!(matches!(
            received.try_recv().unwrap(),
            Update::GpuWait(Some(wait)) if wait == message
        ));
        // The engine is asked at most every two seconds.
        worker.refresh_gpu_wait().await;
        assert!(received.try_recv().is_err());
        worker.gpu_wait.checked = Some(Instant::now() - GPU_WAIT_POLL);
        worker.refresh_gpu_wait().await;
        assert!(matches!(
            received.try_recv().unwrap(),
            Update::GpuWait(None)
        ));

        worker.gpu_wait.message = Some(message.into());
        worker.gpu_wait.checked = Some(Instant::now() - GPU_WAIT_POLL);
        worker.refresh_gpu_wait().await;
        assert!(matches!(
            received.try_recv().unwrap(),
            Update::GpuWait(None)
        ));
        assert!(worker.client.is_some(), "a refusal keeps the connection");
        server.await.unwrap();

        // Leaving the wait clears it without asking.
        worker.gpu_wait.message = Some(message.into());
        worker.gpu_wait.phase = Some(TurnPhase::Generating);
        worker.refresh_gpu_wait().await;
        assert!(matches!(
            received.try_recv().unwrap(),
            Update::GpuWait(None)
        ));
        assert_eq!(worker.gpu_wait.checked, None);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_a_managed_llama_engine_is_asked_why_a_run_waits() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(
                request.action,
                ClientAction::Engine(EngineCommand::Status)
            ));
            reply_result(
                &mut stream,
                &request,
                Ok(engine_status_from(EngineBackend::Omlx, None)),
            )
            .await;
            // No further request arrives on this connection.
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).await.unwrap();
            assert!(rest.is_empty());
        });
        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.updates = updates;
        worker.gpu_wait.phase = Some(TurnPhase::WaitingForModel);
        worker.refresh_gpu_wait().await;
        assert_eq!(worker.gpu_wait.backend, Some(EngineBackend::Omlx));
        for _ in 0..3 {
            worker.gpu_wait.checked = Some(Instant::now() - GPU_WAIT_POLL);
            worker.refresh_gpu_wait().await;
        }
        assert!(received.try_recv().is_err());
        worker.client = None;
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn anonymous_owner_survives_busy_shell_and_stalled_engine_polls() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let server = tokio::spawn(async move {
            let mut owner = BufReader::new(listener.accept().await.unwrap().0);
            let request = read_request(&mut owner).await;
            assert!(matches!(request.action, ClientAction::UserShell(_)));
            reply_result(
                &mut owner,
                &request,
                Err(ProtocolError::new(ErrorCode::Busy, "busy")),
            )
            .await;
            let mut status = BufReader::new(listener.accept().await.unwrap().0);
            let request = read_request(&mut status).await;
            assert!(matches!(
                request.action,
                ClientAction::Engine(EngineCommand::Status)
            ));
            let retry = read_request(&mut owner).await;
            assert!(matches!(retry.action, ClientAction::UserShell(_)));
            reply(&mut owner, &retry, ServerResult::UserShell(None)).await;
            drop(status);
        });
        let mut worker = worker(paths);
        let (updates, _received) = mpsc::channel(8);
        worker.updates = updates;
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.anonymous = Some(session.id);
        worker.attached = Some(session);
        worker.poll_shell().await.unwrap();
        assert!(worker.client.is_some());
        worker.gpu_wait.phase = Some(TurnPhase::WaitingForModel);
        worker.refresh_gpu_wait().await;
        assert!(worker.client.is_some());
        worker.poll_shell().await.unwrap();
        assert!(worker.client.is_some());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_engine_status_that_does_not_answer_is_dropped_after_two_seconds() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let message = "Another compute job is using the GPU.";
        let server = tokio::spawn(async move {
            // The first connection reads the request and never answers.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stalled = BufReader::new(socket);
            read_request(&mut stalled).await;
            // The next poll opens a new connection.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            reply_result(&mut stream, &request, Ok(engine_status(Some(message)))).await;
            drop(stalled);
        });
        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.updates = updates;
        worker.gpu_wait.phase = Some(TurnPhase::WaitingForModel);
        let started = Instant::now();
        worker.refresh_gpu_wait().await;
        assert!(started.elapsed() >= GPU_WAIT_TIMEOUT);
        assert!(started.elapsed() < GPU_WAIT_TIMEOUT * 2);
        assert!(worker.client.is_none());
        assert!(received.try_recv().is_err());
        worker.gpu_wait.checked = Some(Instant::now() - GPU_WAIT_POLL);
        worker.refresh_gpu_wait().await;
        assert!(matches!(
            received.try_recv().unwrap(),
            Update::GpuWait(Some(wait)) if wait == message
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

fn capacity_status(backend: EngineBackend, phase: Option<CapacityPhase>) -> ServerResult {
    ServerResult::Capacity(Box::new(CapacityStatus {
        backend,
        probe_model: None,
        current: None,
        run: phase.map(|phase| CapacityRun {
            run_id: "r1".into(),
            phase,
            started_at: 1,
            updated_at: 2,
            detail: None,
            deferred: None,
            progress: None,
            before: None,
            after: None,
            proposal: None,
            applies_at_next_start: false,
            automatic: false,
        }),
        work: None,
        other_health: Default::default(),
        health: None,
        auto_probe: Default::default(),
    }))
}

fn capacity_lifecycle(paths: &RuntimePaths) -> LifecycleStatus {
    LifecycleStatus {
        identity: DaemonIdentity {
            instance_id: CommandId::new(),
            pid: 1,
            state_dir: paths.state.clone(),
            config_dir: paths.config.clone(),
            executable: "/quip".into(),
            service_id: None,
        },
        generation: 1,
        admission_open: true,
        operation: None,
        settings: None,
        goals_paused_at_startup: 0,
        update_busy: false,
    }
}

/// `/probe` and its subcommands are capacity requests over the runtime
/// client. A started run is followed with status requests until it ends,
/// each update naming the daemon generation for the banner; a refusal is
/// the daemon's sentence.
#[tokio::test]
async fn capacity_requests_go_to_the_daemon_and_a_started_run_is_followed() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let lifecycle = capacity_lifecycle(&paths);
        let generation = lifecycle.identity.instance_id.to_string();
        let backend = EngineBackend::Omlx;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut asked = Vec::new();
            for answer in [
                Ok(capacity_status(backend, Some(CapacityPhase::Pending))),
                Ok(ServerResult::Lifecycle(lifecycle)),
                Ok(capacity_status(backend, Some(CapacityPhase::Applied))),
                Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "busy: a capacity probe (run r2) is running; wait for it to \
                              finish or cancel it"
                        .into(),
                    detail: None,
                }),
            ] {
                let request = read_request(&mut stream).await;
                asked.push(request.action.clone());
                reply_result(&mut stream, &request, answer).await;
            }
            asked
        });
        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.updates = updates;
        let start = CapacityCommand::Start(CapacityProbeRequest {
            scope: CapacityScope::ContextOnly,
            ..CapacityProbeRequest::default()
        });
        worker
            .handle(Action::Capacity(start.clone()))
            .await
            .unwrap();
        let Update::Capacity {
            status: Ok(status),
            generation: Some(answered),
            requested: true,
        } = received.try_recv().unwrap()
        else {
            panic!("expected a capacity update");
        };
        assert_eq!(status.run.unwrap().phase, CapacityPhase::Pending);
        assert_eq!(answered, generation);
        assert!(worker.capacity.follow);
        // Followed at most once a second, until the run ends.
        worker.poll_capacity().await;
        assert!(received.try_recv().is_err());
        worker.capacity.checked = Some(Instant::now() - CAPACITY_POLL);
        worker.poll_capacity().await;
        let Update::Capacity {
            status: Ok(status), ..
        } = received.try_recv().unwrap()
        else {
            panic!("expected the followed status");
        };
        assert_eq!(status.run.unwrap().phase, CapacityPhase::Applied);
        assert!(!worker.capacity.follow);
        worker.capacity.checked = Some(Instant::now() - CAPACITY_POLL);
        worker.poll_capacity().await;
        assert!(received.try_recv().is_err());

        worker
            .handle(Action::Capacity(CapacityCommand::Cancel))
            .await
            .unwrap();
        let Update::Capacity {
            status: Err(refused),
            ..
        } = received.try_recv().unwrap()
        else {
            panic!("expected the refusal");
        };
        assert_eq!(
            refused,
            "a capacity probe (run r2) is running; wait for it to finish or cancel it"
        );
        let asked: Vec<String> = server
            .await
            .unwrap()
            .iter()
            .map(|action| serde_json::to_string(action).unwrap())
            .collect();
        let expected: Vec<String> = [
            ClientAction::Capacity(Box::new(start)),
            ClientAction::Lifecycle(LifecycleCommand::Inspect),
            ClientAction::Capacity(Box::new(CapacityCommand::Status)),
            ClientAction::Capacity(Box::new(CapacityCommand::Cancel)),
        ]
        .iter()
        .map(|action| serde_json::to_string(action).unwrap())
        .collect();
        assert_eq!(asked, expected);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_plain_new_chats_request_the_daemon_default_before_attach() {
    let (_directory, paths, listener) = fixture();
    let mut client = Client::connect(&paths).await.unwrap();
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let fresh = Launch::from(LaunchMode::New {
        cwd: "/".into(),
        ephemeral: false,
        initial_prompt: None,
    });
    let mut specific = fresh.clone();
    specific.setup.models.model = Some("selected".into());
    let id = SessionId::new();
    let mut thinking = fresh.clone();
    thinking.setup.models.thinking = Some(ThinkingLevel::High);
    for launch in [
        LaunchMode::Resume {
            session: Some(id),
            initial_prompt: None,
        }
        .into(),
        LaunchMode::Resume {
            session: None,
            initial_prompt: None,
        }
        .into(),
        LaunchMode::Continue {
            cwd: "/".into(),
            initial_prompt: None,
        }
        .into(),
        specific,
        thinking,
    ] {
        assert!(
            crate::app::startup_profile(&mut client, &launch)
                .await
                .is_none()
        );
    }
    // The same connection is still unused. A timed-out speculative
    // request would have closed it and poisoned the next read.
    let profile = launch_chat_models(id, 1).display;
    let server = async {
        let request = read_request(&mut socket).await;
        assert!(matches!(request.action, ClientAction::GetDisplayProfile));
        reply(
            &mut socket,
            &request,
            ServerResult::DisplayProfile(Some(profile.clone())),
        )
        .await;
    };
    let (received, ()) = tokio::join!(crate::app::startup_profile(&mut client, &fresh), server);
    assert_eq!(received, Some(profile));
}

#[tokio::test]
async fn initial_model_read_recovers_from_busy_without_repeating_a_refusal() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let mut worker = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        worker.updates = updates;
        let id = SessionId::new();
        let state = launch_chat_models(id, 1);
        let server = async {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            for answer in [
                Err(ProtocolError::new(ErrorCode::InvalidRequest, "not supported")),
                Err(ProtocolError::new(ErrorCode::Busy, "busy")),
                Err(ProtocolError::new(ErrorCode::Busy, "busy")),
                Ok(ServerResult::ChatModels(state.clone())),
            ] {
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::GetChatModels { session_id } if session_id == id));
                reply_result(&mut stream, &request, answer).await;
            }
        };
        let client = async {
            worker.chat_models(id, None, false).await;
            assert!(!worker.retry_model_read);
            assert!(matches!(received.try_recv(), Ok(Update::ChatModels { error: Some(_), .. })));
            worker.chat_models(id, None, false).await;
            assert!(matches!(received.try_recv(), Ok(Update::ChatModels { error: Some(_), .. })));
            assert!(worker.retry_model_read);
            worker.chat_models(id, None, true).await;
            assert!(worker.retry_model_read && received.try_recv().is_err());
            worker.chat_models(id, None, true).await;
            assert!(!worker.retry_model_read);
            assert!(matches!(received.try_recv(), Ok(Update::ChatModels { state: Some(next), error: None, .. }) if *next == state));
        };
        tokio::join!(client, server);
    }).await.unwrap();
}

/// Ordinary model reads must pick up and clear pool notices even if
/// the chat stays open. Neither an extra capacity probe read nor a
/// picker update is needed when the pool alone changes.
#[tokio::test]
async fn model_refresh_tracks_shared_pool_notices_without_extra_requests() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let id = SessionId::new();
        let mut initial = launch_chat_models(id, 1);
        initial.models[0].local = Some(LocalModelInfo::default());
        let mut worker = worker(paths);
        worker.chat_model_state = Some(Box::new(initial.clone()));
        let (updates, mut received) = mpsc::channel(8);
        worker.updates = updates;
        let healthy = PoolStatus::default();
        let active = PoolStatus { waiting_for_idle: false, max_requests: Some(1) };
        let waiting = PoolStatus { waiting_for_idle: true, ..active };
        let readings = [
            Some(healthy),
            Some(active),
            Some(active),
            Some(waiting),
            Some(active),
            Some(healthy),
            None,
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for pool in readings {
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::GetChatModels { session_id } if session_id == id));
                let mut state = initial.clone();
                state.models[0].local.as_mut().unwrap().pool = pool;
                reply(&mut stream, &request, ServerResult::ChatModels(state)).await;
            }
        });
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.capacity.generation = Some("same daemon".into());
        worker.capacity.asked = true;
        let mut previous = None;
        for expected in readings {
            worker.chat_models(id, None, true).await;
            worker.poll_capacity().await;
            if previous != expected {
                assert!(matches!(received.try_recv().unwrap(), Update::Pool(pool) if pool == expected));
                previous = expected;
            }
            assert!(received.try_recv().is_err());
        }
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn background_capacity_reads_only_inspect_managed_engines_and_clear_old_pools() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let mut worker = worker(paths);
        let (updates, mut received) = mpsc::channel(8);
        worker.updates = updates;
        let id = SessionId::new();
        let mut initial = launch_chat_models(id, 1);
        initial.models[0].local = Some(LocalModelInfo::default());
        worker.chat_model_state = Some(Box::new(initial.clone()));
        let limited = PoolStatus {
            waiting_for_idle: false,
            max_requests: Some(1),
        };

        for (backend, pool) in [
            (EngineBackend::None, None),
            (EngineBackend::LlamaCpp, Some(limited)),
            (EngineBackend::External, None),
            (EngineBackend::Omlx, Some(PoolStatus::default())),
            (EngineBackend::None, None),
            (EngineBackend::LlamaCpp, None),
        ] {
            worker.client = None;
            let managed = matches!(backend, EngineBackend::LlamaCpp | EngineBackend::Omlx);
            let lifecycle = managed.then(|| capacity_lifecycle(&worker.paths));
            let expected = lifecycle
                .as_ref()
                .map(|s| s.identity.instance_id.to_string());
            let server = async {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let check = read_request(&mut stream).await;
                assert!(matches!(
                    &check.action,
                    ClientAction::Capacity(command) if **command == CapacityCommand::Status
                ));
                reply(&mut stream, &check, capacity_status(backend, None)).await;
                if let Some(status) = lifecycle {
                    let inspect = read_request(&mut stream).await;
                    assert!(matches!(
                        inspect.action,
                        ClientAction::Lifecycle(LifecycleCommand::Inspect)
                    ));
                    reply(&mut stream, &inspect, ServerResult::Lifecycle(status)).await;
                }
                // On unmanaged engines the model read must be next on this socket.
                let models = read_request(&mut stream).await;
                assert!(matches!(
                    models.action,
                    ClientAction::GetChatModels { session_id } if session_id == id
                ));
                let mut state = initial.clone();
                state.models[0].local.as_mut().unwrap().pool = pool;
                reply(&mut stream, &models, ServerResult::ChatModels(state)).await;
            };
            let client = async {
                let clear_pool = worker.capacity.pool.is_some() && !managed;
                worker.handle(Action::CapacityCheck).await.unwrap();
                if clear_pool {
                    assert!(matches!(received.try_recv(), Ok(Update::Pool(None))));
                }
                assert!(matches!(
                    received.try_recv(),
                    Ok(Update::Capacity { status: Ok(status), generation, requested: false })
                        if status.backend == backend && generation == expected
                ));
                assert!(worker.capacity.pool.is_none());
                assert!(worker.capacity.pool_notice.is_none());
                worker.chat_models(id, None, true).await;
                if pool.is_some() {
                    assert!(matches!(received.try_recv(), Ok(Update::Pool(next)) if next == pool));
                }
                assert_eq!(worker.capacity.pool, pool);
                assert_eq!(
                    worker.capacity.pool_notice,
                    pool.and_then(PoolStatus::notice)
                );
                assert!(received.try_recv().is_err());
            };
            tokio::join!(client, server);
        }
    })
    .await
    .unwrap();
}

/// A background read, a daemon that keeps refusing it and a new
/// connection: each answer, a refusal too, counts toward the poll
/// interval, the updates say the user did not ask, and a new connection,
/// which may reach a new daemon, reads its capacity again.
#[tokio::test]
async fn background_capacity_reads_are_throttled_and_repeated_on_a_new_connection() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let status = capacity_lifecycle(&paths);
        let lifecycle = move || Ok(ServerResult::Lifecycle(status.clone()));
        let backend = EngineBackend::Omlx;
        let busy = || {
            Err(ProtocolError {
                code: ErrorCode::Busy,
                message: "an engine transition is in progress".into(),
                detail: None,
            })
        };
        let server = tokio::spawn(async move {
            let mut asked = Vec::new();
            for answers in [
                vec![
                    Ok(capacity_status(backend, Some(CapacityPhase::Measuring))),
                    lifecycle(),
                    busy(),
                    busy(),
                ],
                vec![lifecycle(), Ok(capacity_status(backend, None)), lifecycle()],
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                for answer in answers {
                    let request = read_request(&mut stream).await;
                    asked.push(request.action.clone());
                    reply_result(&mut stream, &request, answer).await;
                }
            }
            asked
        });
        let (updates, mut received) = mpsc::channel(8);
        let mut worker = worker(paths);
        worker.updates = updates;
        worker.handle(Action::CapacityCheck).await.unwrap();
        let Update::Capacity {
            status: Ok(_),
            requested: false,
            ..
        } = received.try_recv().unwrap()
        else {
            panic!("expected the background read");
        };
        assert!(worker.capacity.follow);

        for _ in 0..2 {
            worker.capacity.checked = Some(Instant::now() - CAPACITY_POLL);
            worker.poll_capacity().await;
            let Update::Capacity {
                status: Err(refused),
                requested: false,
                ..
            } = received.try_recv().unwrap()
            else {
                panic!("expected the refusal");
            };
            assert_eq!(refused, "an engine transition is in progress");
            // A refusal counts toward the interval.
            worker.poll_capacity().await;
            assert!(received.try_recv().is_err());
        }

        // A new connection reads capacity again, once.
        worker.client = None;
        worker.capacity.follow = false;
        worker
            .ask(ClientAction::Lifecycle(LifecycleCommand::Inspect))
            .await
            .unwrap();
        assert!(worker.capacity.reconnected);
        worker.capacity.checked = Some(Instant::now() - CAPACITY_POLL);
        worker.poll_capacity().await;
        let Update::Capacity {
            status: Ok(status),
            generation: Some(_),
            requested: false,
        } = received.try_recv().unwrap()
        else {
            panic!("expected the read of the new connection");
        };
        assert!(status.run.is_none());
        worker.capacity.checked = Some(Instant::now() - CAPACITY_POLL);
        worker.poll_capacity().await;
        assert!(received.try_recv().is_err());

        let status = ClientAction::Capacity(Box::new(CapacityCommand::Status));
        let inspect = ClientAction::Lifecycle(LifecycleCommand::Inspect);
        let asked: Vec<String> = server
            .await
            .unwrap()
            .iter()
            .map(|action| serde_json::to_string(action).unwrap())
            .collect();
        let expected: Vec<String> = [
            &status, &inspect, &status, &status, &inspect, &status, &inspect,
        ]
        .iter()
        .map(|action| serde_json::to_string(action).unwrap())
        .collect();
        assert_eq!(asked, expected);
    })
    .await
    .unwrap();
}

/// `/reconcile succeeded` in the attached chat finds its one tool call
/// whose outcome is unknown and records the user's outcome for it.
#[tokio::test]
async fn reconcile_command_settles_the_attached_chats_unknown_tool() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let chat_id = chat.id;
        let run = Run {
            id: RunId::new(),
            session_id: chat_id,
            branch_id: chat.active_branch,
            epoch: 2,
            state: RunState::Interrupted,
            reason: Some("the daemon stopped".into()),
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        };
        let tool = |id, state| ToolInvocation {
            id,
            run_id: run.id,
            session_id: chat_id,
            call_id: "build".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "cargo build"}),
            effect: EffectKind::Mutating,
            state,
            process: None,
            outcome: None,
            result_node_id: None,
        };
        let (settled, unknown) = (ToolInvocationId::new(), ToolInvocationId::new());
        let tools = vec![
            tool(settled, ToolState::Settled),
            tool(unknown, ToolState::OutcomeUnknown),
        ];
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let request = read_request(&mut stream).await;
            assert!(matches!(
                request.action,
                ClientAction::ListRuns { session_id: Some(id), after: None, .. } if id == chat_id
            ));
            reply(&mut stream, &request, ServerResult::Runs(vec![run.clone()])).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(
                request.action,
                ClientAction::ListRunTools { run_id, after: None, .. } if run_id == run.id
            ));
            reply(&mut stream, &request, ServerResult::Tools(tools.clone())).await;
            let request = read_request(&mut stream).await;
            let ClientAction::Execute(command) = &request.action else {
                panic!("expected the reconciliation command");
            };
            let Command::ReconcileTool { id, outcome } = &command.command else {
                panic!("expected ReconcileTool, got {:?}", command.command);
            };
            assert_eq!(*id, unknown);
            assert!(!outcome.is_error);
            let mut reconciled = tools[1].clone();
            reconciled.state = ToolState::Settled;
            reconciled.outcome = Some(outcome.clone());
            reply(
                &mut stream,
                &request,
                ServerResult::Command(Box::new(CommandOutcome {
                    command_id: command.id,
                    first_event: 7,
                    last_event: 7,
                    result: CommandResult::Tool(reconciled),
                })),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        let action = crate::agents::parse_reconcile("succeeded").unwrap();
        worker
            .handle(Action::AgentActivity {
                session: chat,
                action,
                draft: "/reconcile succeeded".into(),
                ceiling: None,
            })
            .await
            .unwrap();
        let Some(Update::AgentNotice(notice)) = rx.recv().await else {
            panic!("expected a notice");
        };
        assert!(notice.contains(&unknown.to_string()), "{notice}");
        assert!(notice.contains("succeeded"), "{notice}");
        assert!(notice.contains("Nothing resumed"), "{notice}");
        server.await.unwrap();
    })
    .await
    .expect("the reconciliation must settle");
}

fn background_job(session_id: SessionId) -> JobRecord {
    JobRecord {
        id: "0193f2a4-7c1e-7d3a-9b2f-1a2b3c4d5e6f".parse().unwrap(),
        session_id,
        run_id: RunId::new(),
        tool_id: ToolInvocationId::new(),
        command: "cargo build\n  --release".into(),
        process: ProcessIdentity {
            pid: 4123,
            start_identity: "start".into(),
            boot_identity: "boot".into(),
            process_group: Some(4123),
        },
        started_at: quip_runtime::now_ms() - 180_000,
        timeout_at: quip_runtime::now_ms() + 60_000,
        state: JobState::Running,
        exit_code: None,
        output: None,
        ended_at: None,
    }
}

/// `/jobs` lists the running jobs with their chats, and `/jobs kill` names
/// one by the end of its ID that the list shows.
#[tokio::test]
async fn jobs_command_lists_and_kills_a_background_job() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let builder = SessionId::new();
        let listed = background_job(builder);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for kill in [false, true] {
                let request = read_request(&mut stream).await;
                assert!(matches!(
                    request.action,
                    ClientAction::ListJobs { session_id: None }
                ));
                reply(&mut stream, &request, ServerResult::Jobs(vec![listed.clone()])).await;
                if kill {
                    let request = read_request(&mut stream).await;
                    assert!(matches!(
                        request.action,
                        ClientAction::KillJob { job_id } if job_id == listed.id
                    ));
                    let mut killed = listed.clone();
                    killed.state = JobState::Killed;
                    reply(&mut stream, &request, ServerResult::Jobs(vec![killed])).await;
                }
                reply_session_name(&mut stream, builder, "Builder").await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        for (input, expected) in [
            (
                "",
                "Job 3c4d5e6f in Builder, running 3 min: cargo build --release\n/jobs kill <job-id> stops one.",
            ),
            (
                "kill 3C4D5E6F",
                "Killed job 3c4d5e6f. Builder hears that you killed it.",
            ),
        ] {
            worker
                .handle(Action::AgentActivity {
                    session: chat.clone(),
                    action: crate::agents::parse_jobs(input).unwrap(),
                    draft: format!("/jobs {input}"),
                    ceiling: None,
                })
                .await
                .unwrap();
            let Some(Update::AgentNotice(notice)) = rx.recv().await else {
                panic!("expected a notice");
            };
            assert_eq!(notice, expected);
        }
        server.await.unwrap();
    })
    .await
    .expect("the job commands must finish");
}

#[tokio::test]
async fn remote_chat_jobs_include_the_host_argument_in_the_reattach_hint() {
    let (_directory, mut paths, listener) = fixture();
    paths.remote = true;
    let (chat, _) = session();
    let id = chat.id;
    let session = chat.clone();
    let server = tokio::spawn(async move {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let bind = read_request(&mut stream).await;
        assert!(
            matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id)
        );
        reply(
            &mut stream,
            &bind,
            ServerResult::BoundSession {
                session,
                ephemeral: false,
            },
        )
        .await;
        let request = read_request(&mut stream).await;
        assert!(matches!(
            request.action,
            ClientAction::ListJobs { session_id: Some(s) } if s == id
        ));
        reply(
            &mut stream,
            &request,
            ServerResult::Jobs(vec![background_job(id)]),
        )
        .await;
    });
    let mut worker = worker(paths);
    worker.connect_command = Some("quip connect -p 2200 user@dev".into());
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(chat.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        worker
            .handle(Action::AgentActivity {
                session: chat,
                action: crate::agents::parse_ps("").unwrap(),
                draft: "/ps".into(),
                ceiling: None,
            })
            .await
            .unwrap();
        let Update::AgentNotice(message) = rx.recv().await.unwrap() else {
            panic!("expected the remote job list");
        };
        let command = format!("quip connect -p 2200 user@dev {id}");
        assert!(message.lines().any(|line| line == command), "{message}");
        server.await.unwrap();
    })
    .await
    .expect("remote job listing must finish");
}

#[tokio::test]
async fn chat_jobs_list_and_stop_only_running_commands_in_the_attached_session() {
    use crate::agents::{parse_ps, parse_stop};
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let id = chat.id;
        let first = background_job(id);
        let mut second = background_job(id);
        second.id = "0193f2a4-7c1e-7d3a-9b2f-1a2bca11ab1e".parse().unwrap();
        let mut other = background_job(SessionId::new());
        other.id = "0193f2a4-7c1e-7d3a-9b2f-1a2bdeadbeef".parse().unwrap();
        let mut ended = background_job(id);
        ended.id = JobId::new();
        ended.state = JobState::Exited;
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            // Even a stale or unfiltered response cannot expand the scope.
            for step in 0..7 {
                let request = read_request(&mut stream).await;
                assert!(matches!(
                    request.action,
                    ClientAction::ListJobs { session_id: Some(s) } if s == id
                ));
                let mut listing = vec![other.clone(), ended.clone()];
                if step != 6 {
                    listing.extend([first.clone(), second.clone()]);
                }
                reply(&mut stream, &request, ServerResult::Jobs(listing)).await;
                let targets: &[&JobRecord] = match step {
                    3 => &[&second],
                    4 | 5 => &[&first, &second],
                    _ => &[],
                };
                for &job in targets {
                    let request = read_request(&mut stream).await;
                    assert!(matches!(
                        request.action, ClientAction::KillJob { job_id } if job_id == job.id
                    ));
                    if step == 5 && job.id == first.id {
                        reply_result(
                            &mut stream,
                            &request,
                            Err(ProtocolError {
                                code: ErrorCode::InvalidRequest,
                                message: "Job still running.".into(),
                                detail: None,
                            }),
                        ).await;
                        continue;
                    }
                    let mut result = job.clone();
                    result.state = if job.id == first.id {
                        JobState::Exited
                    } else {
                        JobState::Killed
                    };
                    reply(&mut stream, &request, ServerResult::Jobs(vec![result])).await;
                }
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        for (draft, action, expected) in [
            (
                "/ps",
                parse_ps(""),
                "Job 3c4d5e6f in this chat, running 3 min: cargo build --release\n\
                 Job ca11ab1e in this chat, running 3 min: cargo build --release\n\
                 /close leaves these jobs running. Reattach with quip resume.\n\
                 /stop <job-id> stops one. /stop stops all in this chat.",
            ),
            (
                "/stop deadbeef",
                parse_stop("deadbeef"),
                "No running background job is deadbeef. /ps lists them.",
            ),
            (
                "/stop 0193f2a4",
                parse_stop("0193f2a4"),
                "0193f2a4 names several jobs. Use more of its ID.",
            ),
            ("/stop CA11AB1E", parse_stop("CA11AB1E"), "Stopped job ca11ab1e."),
            ("/stop", parse_stop(""), "Job 3c4d5e6f already ended.\nStopped job ca11ab1e."),
            (
                "/stop",
                parse_stop(""),
                "Could not confirm that job 3c4d5e6f stopped. Job still running.\nStopped job ca11ab1e.",
            ),
            ("/stop", parse_stop(""), "No background commands are running in this chat."),
        ] {
            worker.handle(Action::AgentActivity {
                session: chat.clone(),
                action: action.unwrap(),
                draft: draft.into(),
                ceiling: None,
            }).await.unwrap();
            let message = match rx.recv().await.unwrap() {
                Update::AgentNotice(message) => message,
                Update::Error { message, draft: restored } => {
                    assert_eq!(restored.as_deref(), Some(draft));
                    message
                }
                _ => panic!("expected a job command response"),
            };
            assert_eq!(message, expected, "{draft}");
        }
        server.await.unwrap();
    })
    .await
    .expect("chat job commands must finish");
}

/// A direct agent of `parent` in `state`.
fn child_record(parent: SessionId, state: AgentState) -> AgentRecord {
    AgentRecord {
        context: None,
        model_approval_required: false,
        id: SessionId::new(),
        parent_id: parent,
        root_id: parent,
        branch_id: BranchId::new(),
        parent_goal: None,
        depth: 1,
        objective: "Build the parser.".into(),
        model: "fixture".into(),
        permissions: AgentPermissions::FULL,
        workspace: AgentWorkspace::Research,
        state,
        reason: None,
        result: None,
        revision: 3,
        created_at: 1,
        updated_at: 2,
        assignment_event: 0,
        pause_cause: None,
    }
}

/// The daemon's receipt for user mail, with Quip's delivery sentence.
fn mail_receipt(
    request: &AgentControlRequest,
    to: SessionId,
    reply_to: Option<MailId>,
    delivery: &str,
) -> ServerResult {
    let AgentUserCommand::Send(message) = &request.command else {
        panic!("expected mail");
    };
    let id = MailId(request.id.0);
    ServerResult::AgentCommand(Box::new(AgentOutcome {
        command_id: request.id,
        first_event: 1,
        last_event: 2,
        result: AgentCommandResult::Mail(Box::new(AgentMailEnvelope {
            item: MailItem {
                sequence: 1,
                mail: AgentMail {
                    id,
                    from: request.session_id,
                    to,
                    reply_to,
                    kind: message.kind,
                    body: message.body.clone(),
                    attachments: Vec::new(),
                },
            },
            context: AgentMailContext::new(id, id, AgentMailOrigin::User),
            delivery: Some(MailDelivery {
                decision: DeliveryDecision::Boundary,
                text: delivery.into(),
            }),
        })),
    }))
}

/// Answer the requests that name a chat's direct agents: the list, then
/// each agent's name.
async fn end_children(stream: &mut BufReader<tokio::net::UnixStream>) {
    let end = read_request(stream).await;
    assert!(matches!(
        end.action,
        ClientAction::ListAgents {
            after: Some(_),
            include_capacity: false,
            ..
        }
    ));
    reply(stream, &end, ServerResult::Agents(Vec::new())).await;
}

async fn reply_children(
    stream: &mut BufReader<tokio::net::UnixStream>,
    parent: SessionId,
    children: &[(AgentRecord, &str)],
) {
    let request = read_request(stream).await;
    assert!(
        matches!(request.action, ClientAction::ListAgents {
            parent_id, visible_only: false, include_capacity: false, ..
        } if parent_id == parent),
        "{:?}",
        request.action
    );
    reply(
        stream,
        &request,
        ServerResult::Agents(children.iter().map(|(record, _)| record.clone()).collect()),
    )
    .await;
    if !children.is_empty() {
        end_children(stream).await;
    }
    for (record, name) in children {
        reply_session_name(stream, record.id, name).await;
    }
}

async fn agents_command(worker: &mut Worker, chat: Session, input: &str) {
    let action = crate::agents::Action::parse(input).unwrap();
    worker
        .handle(Action::AgentActivity {
            session: chat,
            action,
            draft: format!("/agents {input}"),
            ceiling: None,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn agent_navigation_distinguishes_a_refused_lookup_from_a_dropped_bind() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (mut chat, _) = session();
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat.clone(), "parent").await;
        assert!(matches!(
            rx.recv().await,
            Some(Update::Error { draft: Some(draft), .. }) if draft == "/agents parent"
        ));
        assert!(worker.pending_attach.is_none());

        let parent = SessionId::new();
        chat.parent_id = Some(parent);
        chat.root_id = parent;
        worker.attached = Some(chat.clone());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut BufReader::new(socket)).await;
            assert!(
                matches!(request.action, ClientAction::BindSession { session_id } if session_id == parent)
            );
        });
        let error = worker
            .handle(Action::AgentActivity {
                session: chat,
                action: crate::agents::Action::Parent,
                draft: "/agents parent".into(),
                ceiling: None,
            })
            .await
            .unwrap_err();
        assert!(worker.connection_failed(&error).await);
        assert_eq!(worker.pending_attach, Some(parent));
        while let Ok(update) = rx.try_recv() {
            assert!(!matches!(update, Update::Error { .. }));
        }
        server.await.unwrap();

        // A local timeout after the drop is an ordinary display error.
        // The automatic bind retry is still pending, so it must not
        // unlock the source editor before the destination replaces it.
        let error = connection_timeout(false, "daemon response timed out; reconnecting");
        assert!(!worker.connection_failed(&error).await);
        worker.error(error, None).await;
        assert_eq!(worker.pending_attach, Some(parent));
        assert!(matches!(rx.recv().await,
            Some(Update::Status(message)) if message.contains("reconnecting")));
        assert!(rx.try_recv().is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn typed_input_in_a_child_chat_sends_an_update() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (mut child, branch) = session();
        let parent = SessionId::new();
        child.parent_id = Some(parent);
        child.root_id = parent;
        let child_id = child.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            let ClientAction::AgentCommand(command) = &request.action else {
                panic!("typed input in a child chat is mail: {:?}", request.action);
            };
            assert_eq!(command.session_id, parent);
            let AgentUserCommand::Send(message) = &command.command else {
                panic!("expected mail");
            };
            assert_eq!(message.recipient, Some(child_id));
            assert_eq!(message.kind, MailKind::Update);
            assert_eq!(message.body, "Keep the old API.");
            let receipt = mail_receipt(
                command,
                child_id,
                None,
                "Sent. Builder sees it before its next model request.",
            );
            reply(&mut stream, &request, receipt).await;
            reply_session_name(&mut stream, child_id, "Builder").await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(child.clone());
        worker.agent_card = Some(AgentCard {
            objective: "Build the parser.".into(),
            state: AgentState::Running,
            model: "fixture".into(),
            updated_at: 1,
        });
        worker
            .handle(Action::Submit {
                review: None,
                check_goal: None,
                session: child,
                branch,
                text: "Keep the old API.".into(),
                attachments: Vec::new(),
                supersede: None,
                from_queue: None,
            })
            .await
            .unwrap();
        worker.finish_pending().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::Accepted)));
        assert!(matches!(
            rx.recv().await,
            Some(Update::MailDelivery(notice))
                if notice == "Sent to Builder. Builder sees it before its next model request."
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn closed_agent_controls_report_the_outcome_without_sending_a_command() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for state in [
                AgentState::Failed,
                AgentState::Complete,
                AgentState::Cancelled,
            ] {
                reply_children(&mut stream, root, &[(child_record(root, state), "Builder")]).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        for (command, outcome) in [
            ("kill", "failed"),
            ("resume", "complete"),
            ("pause", "cancelled"),
        ] {
            agents_command(&mut worker, chat.clone(), &format!("{command} Builder")).await;
            assert!(matches!(
                rx.recv().await,
                Some(Update::AgentNotice(notice))
                    if notice == format!("Builder’s assignment is already {outcome}.")
            ));
        }
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agents_kill_cancels_the_named_paused_child_at_its_current_revision() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let mut child = child_record(root, AgentState::Paused);
        child.revision = 17;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            reply_children(&mut stream, root, &[(child.clone(), "Turing 2")]).await;
            let request = read_request(&mut stream).await;
            let ClientAction::AgentCommand(command) = &request.action else {
                panic!("expected a cancellation");
            };
            assert_eq!(command.session_id, root);
            assert_eq!(
                command.command,
                AgentUserCommand::Cancel {
                    agent_id: child.id,
                    expected_revision: child.revision,
                }
            );
            child.state = AgentState::Cancelled;
            child.revision += 1;
            reply(
                &mut stream,
                &request,
                ServerResult::AgentCommand(Box::new(AgentOutcome {
                    command_id: command.id,
                    first_event: 1,
                    last_event: 2,
                    result: AgentCommandResult::Agent(Box::new(child)),
                })),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "kill Turing 2").await;
        assert!(matches!(
            rx.recv().await,
            Some(Update::AgentNotice(notice))
                if notice == "Cancelled Turing 2 and the agents it started."
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agents_follow_up_reopens_a_finished_child() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let builder = child_record(root, AgentState::Complete);
        let tester = child_record(root, AgentState::Running);
        let builder_id = builder.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            // A unique start of the name picks the finished child.
            reply_children(
                &mut stream,
                root,
                &[(builder, "Builder"), (tester, "Tester")],
            )
            .await;
            let request = read_request(&mut stream).await;
            let ClientAction::AgentCommand(command) = &request.action else {
                panic!("expected mail: {:?}", request.action);
            };
            let AgentUserCommand::Send(message) = &command.command else {
                panic!("expected mail");
            };
            // A redirect gives a finished child a new assignment.
            assert_eq!(message.recipient, Some(builder_id));
            assert_eq!(message.kind, MailKind::Redirect);
            assert_eq!(message.body, "Also write the docs.");
            // The receipt the daemon sends for it; quip-cli's
            // agents_follow_up_reopens_a_finished_child runs it end to end.
            let receipt = mail_receipt(command, builder_id, None, "Sent.");
            reply(&mut stream, &request, receipt).await;
            reply_session_name(&mut stream, builder_id, "Builder").await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "follow-up bui Also write the docs.").await;
        assert!(matches!(rx.recv().await, Some(Update::Accepted)));
        assert!(matches!(
            rx.recv().await,
            Some(Update::MailDelivery(notice))
                if notice == "Sent to Builder."
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agents_reply_without_id_answers_the_only_question() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let builder = child_record(root, AgentState::Waiting);
        let builder_id = builder.id;
        let question = MailId::new();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            // The first word names no agent, so the whole text is the answer.
            reply_children(&mut stream, root, &[(builder, "Builder")]).await;
            let request = read_request(&mut stream).await;
            let ClientAction::AgentCommand(command) = &request.action else {
                panic!("expected mail: {:?}", request.action);
            };
            let AgentUserCommand::Send(message) = &command.command else {
                panic!("expected mail");
            };
            // Quip binds an answer that names neither to the only open
            // question.
            assert_eq!(
                (message.recipient, message.kind, message.reply_to, message.body.as_str()),
                (None, MailKind::Answer, None, "Keep the old API for now.")
            );
            let receipt = mail_receipt(
                command,
                builder_id,
                Some(question),
                "Sent. It starts a turn for Builder.",
            );
            reply(&mut stream, &request, receipt).await;
            reply_session_name(&mut stream, builder_id, "Builder").await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "reply Keep the old API for now.").await;
        assert!(matches!(rx.recv().await, Some(Update::Accepted)));
        assert!(matches!(
            rx.recv().await,
            Some(Update::MailDelivery(notice)) if notice == "Sent to Builder. It starts a turn for Builder."
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// An inbox item as a read with states reports it.
fn inbox_item(
    from: SessionId,
    to: SessionId,
    (kind, origin): (MailKind, AgentMailOrigin),
    body: &str,
    (accepted_at, state): (u64, MailState),
) -> AgentInboxItem {
    let id = MailId::new();
    AgentInboxItem {
        item: MailItem {
            sequence: accepted_at,
            mail: AgentMail {
                id,
                from,
                to,
                reply_to: None,
                kind,
                body: body.into(),
                attachments: Vec::new(),
            },
        },
        context: Some(AgentMailContext::new(id, id, origin)),
        accepted_at: Some(accepted_at),
        state: Some(state),
    }
}

#[tokio::test]
async fn activity_view_shows_user_to_child_traffic() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (mut chat, _) = session();
        chat.name = "Parent chat".into();
        let root = chat.id;
        let builder = child_record(root, AgentState::Complete);
        let child = builder.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            reply_children(&mut stream, root, &[(builder, "Builder")]).await;
            let incoming = read_request(&mut stream).await;
            assert!(matches!(
                incoming.action,
                ClientAction::ReadAgentInbox { session_id, newest_first: true, .. } if session_id == root
            ));
            reply(
                &mut stream,
                &incoming,
                ServerResult::AgentInbox(vec![
                    inbox_item(
                        child,
                        root,
                        (MailKind::Status, AgentMailOrigin::System),
                        "Builder completed: parser done.",
                        (30, MailState::Pending),
                    ),
                    inbox_item(
                        child,
                        root,
                        (MailKind::Update, AgentMailOrigin::Agent),
                        "Tests pass.",
                        (20, MailState::Read),
                    ),
                ]),
            )
            .await;
            let outgoing = read_request(&mut stream).await;
            assert!(matches!(
                outgoing.action,
                ClientAction::ReadAgentInbox { session_id, .. } if session_id == child
            ));
            reply(
                &mut stream,
                &outgoing,
                ServerResult::AgentInbox(vec![inbox_item(
                    root,
                    child,
                    (MailKind::Update, AgentMailOrigin::User),
                    "Use the new API.",
                    (10, MailState::Read),
                )]),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "activity").await;
        let Some(Update::AgentNotice(notice)) = rx.recv().await else {
            panic!("expected the activity view");
        };
        assert_eq!(
            notice.lines().collect::<Vec<_>>(),
            [
                "You -> Builder: Use the new API. (update, read)",
                "Builder -> Parent chat: Tests pass. (update, read)",
                "Quip for Builder -> Parent chat: Builder completed: parser done. (status, unread)",
            ]
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mailbox_summary_is_polled_on_the_tick() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let id = chat.id;
        let summary = MailboxSummary {
            jobs: vec![BackgroundJob {
                id: JobId::new(),
                label: "cargo build".into(),
                started_at: 1,
                last_line: Some("Compiling alpha".into()),
                recent_lines: vec![],
            }],
            open_questions: 1,
            unread_count: 1,
            ..MailboxSummary::default()
        };
        let mut polled = summary.clone();
        let reply_chat = chat.clone();
        let reply_branch = branch.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for tick in 0..4 {
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::GetSession { .. }));
                reply(&mut stream, &request, ServerResult::Session(reply_chat.clone())).await;
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::GetBranch { .. }));
                reply(&mut stream, &request, ServerResult::Branch(reply_branch.clone())).await;
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::GetActiveRun { .. }));
                reply(&mut stream, &request, ServerResult::ActiveRun(None)).await;
                let request = read_request(&mut stream).await;
                assert!(
                    matches!(request.action, ClientAction::GetMailboxSummary { session_id, gent_secrets: true } if session_id == id),
                    "{:?}",
                    request.action
                );
                // Only the job output changes. The run and journal stay idle.
                if tick == 3 {
                    polled.jobs[0].last_line = Some("Compiling beta".into());
                }
                // A failed poll is not fatal.
                let result = if tick == 2 {
                    Err(ProtocolError {
                        code: ErrorCode::Internal,
                        message: "summary failed".into(),
                        detail: None,
                    })
                } else {
                    Ok(ServerResult::MailboxSummary(Box::new(polled.clone())))
                };
                reply_result(&mut stream, &request, result).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat);
        worker.branch = Some(branch.clone());
        worker.input_queue = Some((branch.id, Vec::new()));
        for _ in 0..4 {
            worker.refresh().await.unwrap();
        }
        // Only a change is sent on.
        assert!(matches!(
            rx.recv().await,
            Some(Update::MailboxSummary { session_id, summary: Some(sent) })
                if session_id == id && *sent == summary
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::MailboxSummary { session_id, summary: Some(sent) })
                if session_id == id && sent.jobs[0].last_line.as_deref() == Some("Compiling beta")
        ));
        assert!(rx.try_recv().is_err());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_agent_name_is_resolved_beyond_the_first_page_of_assignments() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let mut records = (0..65)
            .map(|_| child_record(root, AgentState::Complete))
            .collect::<Vec<_>>();
        records.sort_by_key(|r| r.id);
        records[64].state = AgentState::Running;
        let target = records[64].id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut cursor = None;
            for page in records.chunks(64) {
                let list = read_request(&mut stream).await;
                assert!(
                    matches!(list.action, ClientAction::ListAgents { after, .. } if after == cursor)
                );
                reply(&mut stream, &list, ServerResult::Agents(page.to_vec())).await;
                cursor = page.last().map(|r| r.id);
            }
            end_children(&mut stream).await;
            for record in records {
                let name = if record.id == target {
                    "Turing"
                } else {
                    "Reviewer"
                };
                reply_session_name(&mut stream, record.id, name).await;
            }
            let request = read_request(&mut stream).await;
            let (command, message) = sent_mail(&request);
            assert_eq!(message.recipient, Some(target));
            let receipt = mail_receipt(command, target, None, "Sent.");
            reply(&mut stream, &request, receipt).await;
            reply_session_name(&mut stream, target, "Turing").await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "tell Turing Check the parser.").await;
        assert!(matches!(rx.recv().await, Some(Update::Accepted)));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// A missing name could duplicate the one already matched. No command
/// can safely be sent until all the names on this level are known.
#[tokio::test]
async fn an_unverified_name_cannot_hide_an_ambiguous_agent_target() {
    for missing in [true, false] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_directory, paths, listener) = fixture();
            let (chat, _) = session();
            let root = chat.id;
            let mut records = (0..65)
                .map(|_| child_record(root, AgentState::Complete))
                .collect::<Vec<_>>();
            records.sort_by_key(|r| r.id);
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                for page in records.chunks(64) {
                    let list = read_request(&mut stream).await;
                    assert!(matches!(list.action, ClientAction::ListAgents { .. }));
                    reply(&mut stream, &list, ServerResult::Agents(page.to_vec())).await;
                }
                end_children(&mut stream).await;
                for (index, record) in records[..64].iter().enumerate() {
                    let name = if index == 0 { "Turing" } else { "Reviewer" };
                    reply_session_name(&mut stream, record.id, name).await;
                }
                let last = read_request(&mut stream).await;
                assert!(matches!(last.action, ClientAction::GetSession {session_id} if session_id == records[64].id));
                if missing {
                    reply_result(&mut stream, &last, Err(ProtocolError::new(ErrorCode::Conflict, "name unavailable"))).await;
                } else {
                    let (wrong, _) = session();
                    reply(&mut stream, &last, ServerResult::Session(wrong)).await;
                }
                let mut bytes = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut bytes).await.unwrap();
                assert!(bytes.is_empty(), "a command was sent after an incomplete lookup");
            });
            let mut worker = worker(paths);
            let (updates, mut rx) = mpsc::channel(8);
            worker.updates = updates;
            worker.attached = Some(chat.clone());
            agents_command(&mut worker, chat, "tell Turing Check the parser.").await;
            assert!(next_error(&mut rx).await.contains("verify"));
            drop(worker);
            server.await.unwrap();
        }).await.unwrap();
    }
}

#[tokio::test]
async fn agents_clear_only_requests_a_list_change_and_reports_the_confirmed_count() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for remote in [false, true] {
            check_agents_clear(remote).await;
        }
    })
    .await
    .unwrap();
}

async fn check_agents_clear(remote: bool) {
    let (_directory, mut paths, listener) = fixture();
    paths.remote = remote;
    let (chat, _) = session();
    let parent = chat.id;
    let cases = [
        (2, "Cleared 2 finished agents."),
        (1, "Cleared 1 finished agent."),
        (0, "No finished agents to clear."),
    ];
    let bound = chat.clone();
    let server = tokio::spawn(async move {
        for result in cases
            .map(|(count, _)| Some(ServerResult::AgentListCleared(count)))
            .into_iter()
            .chain([Some(ServerResult::Agents(vec![])), None])
        {
            // Every clear binds its own socket, including after a reconnect.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            assert!(
                matches!(bind.action, ClientAction::BindSession { session_id } if session_id == parent)
            );
            let session = if result.is_some() {
                bound.clone()
            } else {
                session().0
            };
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            if let Some(result) = result {
                let request = read_request(&mut stream).await;
                assert!(
                    matches!(request.action, ClientAction::ClearAgentList { parent_id } if parent_id == parent)
                );
                reply(&mut stream, &request, result).await;
            }
            // No cancellation, and no clear at all after a mismatched bind.
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        }
    });
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(chat.clone());
    for (_, expected) in cases {
        agents_command(&mut worker, chat.clone(), "clear").await;
        let Some(Update::AgentNotice(notice)) = rx.recv().await else {
            panic!("expected a clear confirmation");
        };
        assert!(
            notice.starts_with(expected) && notice.contains("/agents history"),
            "{notice}"
        );
    }
    for _ in 0..2 {
        agents_command(&mut worker, chat.clone(), "clear").await;
        assert!(
            matches!(rx.recv().await, Some(Update::Error { draft: Some(draft), .. })
            if draft == "/agents clear")
        );
    }
    server.await.unwrap();

    worker.private_scope = Some(parent);
    agents_command(&mut worker, chat, "clear").await;
    assert!(next_error(&mut rx).await.contains("Only saved chats"));
}

#[tokio::test]
async fn empty_agent_pages_show_only_the_estimate_requested_for_that_page() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let parent = chat.id;
        let cursor = AgentId::new();
        let room = |parallel_now, including_queued| Some(AdditionalAgents { parallel_now, including_queued });
        let cases = [
            (None, room(None, 7), "Additional agents · parallel capacity unknown · 7 total including queued\n"),
            (None, room(Some(0), 7), "Additional agents · 0 can run now · 7 total including queued\n"),
            (None, room(Some(0), 0), "No room for additional agents under current limits.\n"),
            // An older daemon ignores the flag. No retry or cached estimate.
            (None, None, ""),
            (Some(cursor), None, ""),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for (after, capacity, _) in cases {
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::ListAgents {
                    parent_id, after: requested, include_capacity, visible_only: true, ..
                } if parent_id == parent && requested == after && include_capacity == after.is_none()));
                let result = match capacity {
                    Some(additional_agents) => ServerResult::AgentsWithCapacity {
                        agents: vec![], additional_agents,
                    },
                    None => ServerResult::Agents(vec![]),
                };
                reply(&mut stream, &request, result).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        for (after, _, header) in cases {
            let command = after.map_or_else(|| "list".into(), |id| format!("list {id}"));
            agents_command(&mut worker, chat.clone(), &command).await;
            let Some(Update::AgentNotice(notice)) = rx.recv().await else { panic!("list") };
            assert_eq!(notice, format!("{header}No agent activity on this page."));
        }
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn old_pages_of_history_cannot_hide_a_working_agent() {
    check_agent_pages("", "list", true).await;
}

#[tokio::test]
async fn agents_history_includes_cleared_assignments_on_every_page() {
    check_agent_pages("history", "history", false).await;
}

async fn check_agent_pages(command: &str, next: &str, filtered: bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let mut records = (0..9).map(|_| child_record(root, AgentState::Complete)).collect::<Vec<_>>();
        records.sort_by_key(|r| r.id);
        records[8].state = AgentState::Running;
        let active = records[8].id;
        let last = records[7].id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            // The first page ends early, e.g. because of the byte budget.
            for (after, range) in [(None, 0..3), (Some(records[2].id), 3..9)] {
                let list = read_request(&mut stream).await;
                assert!(matches!(list.action, ClientAction::ListAgents { after: cursor, include_capacity, visible_only, .. }
                    if cursor == after && include_capacity == after.is_none() && visible_only == filtered));
                let agents = records[range].to_vec();
                let page = if after.is_none() {
                    ServerResult::AgentsWithCapacity {
                        agents,
                        additional_agents: AdditionalAgents { parallel_now: Some(2), including_queued: 7 },
                    }
                } else {
                    ServerResult::Agents(agents)
                };
                reply(&mut stream, &list, page).await;
            }
            let summary = read_request(&mut stream).await;
            assert!(matches!(summary.action, ClientAction::GetMailboxSummary { session_id, gent_secrets: false } if session_id == root));
            reply(&mut stream, &summary, ServerResult::MailboxSummary(Box::new(MailboxSummary {
                active_agents: vec![ActiveAgent {
                    agent_id: active, name: "Turing".into(), state: AgentState::Running, model: Some("fixture".into()),
                    assignment_event: Some(1),
                    effort: Some("max".into()), context_tokens: Some(262_144), started_at_ms: 3, model_wait_started_at_ms: None, phase: None, run_id: None
                }],
                ..Default::default()
            }))).await;
            let incoming = read_request(&mut stream).await;
            reply(&mut stream, &incoming, ServerResult::AgentInbox(Vec::new())).await;
            for record in records.into_iter().take(8) {
                reply_session_name(&mut stream, record.id, "Reviewer").await;
                let inbox = read_request(&mut stream).await;
                reply(&mut stream, &inbox, ServerResult::AgentInbox(Vec::new())).await;
                let run = read_request(&mut stream).await;
                reply(&mut stream, &run, ServerResult::ActiveRun(None)).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, command).await;
        let Some(Update::AgentNotice(notice)) = rx.recv().await else { panic!("list") };
        assert!(notice.starts_with(&format!(
            "Additional agents · 2 can run now · 7 total including queued\nTuring · {active} · running · fixture · max · 256K\nAgent history\n"
        )));
        assert_eq!(notice.matches("Additional agents").count(), 1);
        assert!(notice.contains("/agents cancel NAME"));
        assert!(notice.ends_with(&format!("Next page /agents {next} {last}")));
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn agents_list_separates_history_from_open_assignments() {
    use super::agents::CANCEL_HINT;

    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (mut chat, _) = session();
        chat.root_id = SessionId::new();
        chat.parent_id = Some(chat.root_id);
        let root = chat.id;
        let mut finished = child_record(root, AgentState::Complete);
        finished.assignment_event = 12;
        let working = child_record(chat.id, AgentState::Running);
        let (closed, active) = (finished.id, working.id);
        let assignment = working.assignment_event;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let list = read_request(&mut stream).await;
            assert!(matches!(list.action, ClientAction::ListAgents { .. }));
            reply(
                &mut stream,
                &list,
                ServerResult::Agents(vec![finished, working]),
            )
            .await;
            end_children(&mut stream).await;
            let inbox = read_request(&mut stream).await;
            reply(&mut stream, &inbox, ServerResult::AgentInbox(Vec::new())).await;
            for (id, name) in [(closed, "Kant"), (active, "Hume")] {
                reply_session_name(&mut stream, id, name).await;
                let mail = read_request(&mut stream).await;
                let items = if id == closed {
                    // Only a question reopening this assignment can be answered.
                    [(3, Some(12)), (2, Some(6)), (1, None)]
                        .into_iter()
                        .map(|(sequence, assignment)| {
                            let mut item = inbox_item(
                                root, closed, (MailKind::Question, AgentMailOrigin::Agent),
                                "Can you explain?", (sequence, MailState::Queued),
                            );
                            item.context.as_mut().unwrap().reopened_assignment = assignment;
                            item
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                reply(&mut stream, &mail, ServerResult::AgentInbox(items)).await;
                let run = read_request(&mut stream).await;
                reply(&mut stream, &run, ServerResult::ActiveRun(None)).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        worker.mailbox = Some(Box::new(MailboxSummary {
            active_agents: vec![ActiveAgent {
                agent_id: active, name: "Hume".into(), state: AgentState::Running, model: Some("fixture".into()),
                assignment_event: Some(assignment), effort: Some("high".into()), context_tokens: Some(65_536),
                started_at_ms: 3, model_wait_started_at_ms: None, phase: None, run_id: None
            }],
            ..Default::default()
        }));
        worker.agent_card = Some(AgentCard {
            objective: "Check results.".into(),
            state: AgentState::Complete,
            model: "fixture".into(),
            updated_at: 3,
        });
        agents_command(&mut worker, chat, "").await;
        let Some(Update::AgentNotice(notice)) = rx.recv().await else {
            panic!("expected the agent list");
        };
        assert_eq!(
            notice,
            format!(
                "Previous assignment · complete\nCheck results.\n\
                 Hume · {active} · running · fixture · high · 64K\nBuild the parser.\n\
                 Agent history\nKant · {closed} · complete · unread: 3 to it, 0 from it · 1 open question\nBuild the parser.\n{CANCEL_HINT}"
            )
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agents_list_shows_pause_cause_answering_mail_unread_and_open_questions() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let mut builder = child_record(root, AgentState::Paused);
        builder.pause_cause = Some(PauseCause::Parent);
        let child = builder.id;
        let record = builder.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let list = read_request(&mut stream).await;
            assert!(matches!(
                list.action,
                ClientAction::ListAgents { parent_id, .. } if parent_id == root
            ));
            reply(&mut stream, &list, ServerResult::Agents(vec![record])).await;
            end_children(&mut stream).await;
            let incoming = read_request(&mut stream).await;
            assert!(matches!(
                incoming.action,
                ClientAction::ReadAgentInbox { session_id, .. } if session_id == root
            ));
            reply(
                &mut stream,
                &incoming,
                ServerResult::AgentInbox(vec![
                    inbox_item(
                        child,
                        root,
                        (MailKind::Question, AgentMailOrigin::Agent),
                        "Keep the old API?",
                        (20, MailState::Pending),
                    ),
                    inbox_item(
                        child,
                        root,
                        (MailKind::Update, AgentMailOrigin::Agent),
                        "Started.",
                        (1, MailState::Read),
                    ),
                ]),
            )
            .await;
            reply_session_name(&mut stream, child, "Builder").await;
            let outgoing = read_request(&mut stream).await;
            assert!(matches!(
                outgoing.action,
                ClientAction::ReadAgentInbox { session_id, .. } if session_id == child
            ));
            reply(
                &mut stream,
                &outgoing,
                ServerResult::AgentInbox(vec![
                    inbox_item(
                        root,
                        child,
                        (MailKind::Update, AgentMailOrigin::User),
                        "Use the new API.",
                        (30, MailState::Queued),
                    ),
                    inbox_item(
                        root,
                        child,
                        (MailKind::Question, AgentMailOrigin::Agent),
                        "Which grammar?",
                        (
                            1,
                            MailState::Answered {
                                answer: MailId::new(),
                            },
                        ),
                    ),
                ]),
            )
            .await;
            // The paused child is answering mail in a one-turn run.
            let active = read_request(&mut stream).await;
            assert!(matches!(
                active.action,
                ClientAction::GetActiveRun { session_id } if session_id == child
            ));
            let run = Run {
                id: RunId::new(),
                session_id: child,
                branch_id: BranchId::new(),
                epoch: 1,
                state: RunState::Running,
                reason: None,
                pause_requested: false,
                pause_reason: None,
                final_response: None,
                attempt_started_at: None,
                model_retry: None,
            };
            let run_id = run.id;
            reply(&mut stream, &active, ServerResult::ActiveRun(Some(run))).await;
            let origin = read_request(&mut stream).await;
            assert!(matches!(
                origin.action,
                ClientAction::GetRunOrigin { run_id: id } if id == run_id
            ));
            reply(
                &mut stream,
                &origin,
                ServerResult::RunOrigin(Some(RunOrigin {
                    trigger: AgentTurnTrigger::Mailbox {
                        sequence: 1,
                        mail: None,
                    },
                    kind: AgentTurnKind::Answer,
                    mail_started: true,
                    sender: Some(root),
                    started_at: Some(40),
                    settled_at: None,
                })),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "").await;
        let Some(Update::AgentNotice(notice)) = rx.recv().await else {
            panic!("expected the agent list");
        };
        assert_eq!(
            notice.lines().collect::<Vec<_>>(),
            [
                format!(
                    "Builder · {child} · paused by this chat · answering mail · unread: 1 to it, 1 from it · 1 open question"
                )
                .as_str(),
                "Build the parser.",
                "Paused agents can reply. /agents cancel NAME stops the agent and its children.",
            ]
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agents_list_counts_only_direct_mail_across_full_and_short_pages() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let record = child_record(root, AgentState::Running);
        let child = record.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let list = read_request(&mut stream).await;
            assert!(matches!(list.action, ClientAction::ListAgents { parent_id, .. } if parent_id == root));
            let cancelled = child_record(root, AgentState::Cancelled);
            let sibling = cancelled.id;
            reply(&mut stream, &list, ServerResult::Agents(vec![record, cancelled])).await;
            end_children(&mut stream).await;

            let mail = |from, to, sequence, kind, state| {
                inbox_item(from, to, (kind, AgentMailOrigin::Agent), "Message", (sequence, state))
            };
            let recent = (4..=103).rev().map(|sequence| {
                mail(child, root, sequence, MailKind::Update, MailState::Pending)
            }).collect();
            // Older questions can be read but still open. Siblings,
            // grandchildren and notes to self belong to other conversations.
            let grandchild = SessionId::new();
            for (recipient, cursor, page) in [
                (root, None, recent),
                (root, Some(4), vec![mail(sibling, root, 3, MailKind::Question, MailState::Pending)]),
                (root, Some(3), vec![
                    mail(child, root, 2, MailKind::Update, MailState::Pending),
                    mail(child, root, 1, MailKind::Question, MailState::Read),
                ]),
                (child, None, vec![
                    mail(grandchild, child, 8, MailKind::Question, MailState::Pending),
                    mail(child, child, 7, MailKind::Update, MailState::Queued),
                ]),
                (child, Some(7), vec![
                    mail(root, child, 5, MailKind::Update, MailState::Queued),
                    mail(root, child, 2, MailKind::Question, MailState::Read),
                ]),
                (child, Some(2), vec![]),
            ] {
                if recipient == child && cursor.is_none() {
                    reply_session_name(&mut stream, child, "Builder").await;
                }
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::ReadAgentInbox {
                    session_id, after: 0, before, limit: 100, unread_only: true, newest_first: true,
                } if session_id == recipient && before == cursor));
                reply(&mut stream, &request, ServerResult::AgentInbox(page)).await;
            }
            let active = read_request(&mut stream).await;
            assert!(matches!(active.action, ClientAction::GetActiveRun { session_id } if session_id == child));
            reply(&mut stream, &active, ServerResult::ActiveRun(None)).await;

            // The sibling's pending question remains unread, but that
            // cancelled agent can no longer receive an answer.
            reply_session_name(&mut stream, sibling, "Reviewer").await;
            let inbox = read_request(&mut stream).await;
            assert!(matches!(inbox.action, ClientAction::ReadAgentInbox { session_id, .. } if session_id == sibling));
            reply(&mut stream, &inbox, ServerResult::AgentInbox(Vec::new())).await;
            let active = read_request(&mut stream).await;
            assert!(matches!(active.action, ClientAction::GetActiveRun { session_id } if session_id == sibling));
            reply(&mut stream, &active, ServerResult::ActiveRun(None)).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "").await;
        let Some(Update::AgentNotice(notice)) = rx.recv().await else {
            panic!("expected the agent list");
        };
        assert!(notice.contains("unread: 1 to it, 101 from it · 2 open questions"), "{notice}");
        let reviewer = notice.lines().find(|line| line.starts_with("Reviewer")).unwrap();
        assert!(reviewer.ends_with("unread: 0 to it, 1 from it"), "{reviewer}");
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agents_list_stops_at_the_page_budget_and_marks_incomplete_counts() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let record = child_record(root, AgentState::Running);
        let child = record.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let list = read_request(&mut stream).await;
            reply(&mut stream, &list, ServerResult::Agents(vec![record])).await;
            end_children(&mut stream).await;
            for sequence in (2..=super::agents::MAIL_PAGES as u64 + 1).rev() {
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::ReadAgentInbox { session_id, .. } if session_id == root));
                let item = inbox_item(
                    child, root, (MailKind::Question, AgentMailOrigin::Agent), "Ready?", (sequence, MailState::Pending),
                );
                reply(&mut stream, &request, ServerResult::AgentInbox(vec![item])).await;
            }
            reply_session_name(&mut stream, child, "Builder").await;
            let active = read_request(&mut stream).await;
            assert!(matches!(active.action, ClientAction::GetActiveRun { session_id } if session_id == child));
            reply(&mut stream, &active, ServerResult::ActiveRun(None)).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "").await;
        let Some(Update::AgentNotice(notice)) = rx.recv().await else {
            panic!("expected the agent list");
        };
        assert!(notice.contains("Builder") && notice.contains("inbox too large to count"), "{notice}");
        assert!(!notice.contains("unread:") && !notice.contains("open question"), "{notice}");
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agents_list_rejects_a_repeated_inbox_page() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let record = child_record(root, AgentState::Running);
        let child = record.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let list = read_request(&mut stream).await;
            reply(&mut stream, &list, ServerResult::Agents(vec![record])).await;
            end_children(&mut stream).await;
            let item = inbox_item(
                child,
                root,
                (MailKind::Update, AgentMailOrigin::Agent),
                "Started.",
                (5, MailState::Pending),
            );
            for cursor in [None, Some(5)] {
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::ReadAgentInbox {
                    session_id, before, ..
                } if session_id == root && before == cursor));
                reply(
                    &mut stream,
                    &request,
                    ServerResult::AgentInbox(vec![item.clone()]),
                )
                .await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "").await;
        assert_eq!(next_error(&mut rx).await, "Unexpected agent inbox page.");
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The next update that is an error, with its message.
async fn next_error(rx: &mut mpsc::Receiver<Update>) -> String {
    loop {
        match rx.recv().await {
            Some(Update::Error { message, .. }) => return message,
            Some(_) => {}
            None => panic!("no error was reported"),
        }
    }
}

/// The mail an agent command sends, with the chat it is sent as.
fn sent_mail(request: &ClientRequest) -> (&AgentControlRequest, &AgentSendArgs) {
    let ClientAction::AgentCommand(command) = &request.action else {
        panic!("expected mail: {:?}", request.action);
    };
    let AgentUserCommand::Send(message) = &command.command else {
        panic!("expected mail: {:?}", command.command);
    };
    (command, message)
}

#[tokio::test]
async fn agent_names_of_several_words_end_where_the_message_starts_and_duplicates_are_refused() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let parser = child_record(root, AgentState::Running);
        let first = child_record(root, AgentState::Waiting);
        let second = child_record(root, AgentState::Waiting);
        let parser_id = parser.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let children = [
                (parser, "Parser builder"),
                (first, "Agent"),
                (second, "Agent"),
            ];
            reply_children(&mut stream, root, &children).await;
            let request = read_request(&mut stream).await;
            let (command, message) = sent_mail(&request);
            assert_eq!(command.session_id, root);
            assert_eq!(
                (message.recipient, message.kind, message.body.as_str()),
                (Some(parser_id), MailKind::Update, "Keep the old API.")
            );
            let receipt = mail_receipt(command, parser_id, None, "Sent.");
            reply(&mut stream, &request, receipt).await;
            reply_session_name(&mut stream, parser_id, "Parser builder").await;
            // Two agents named Agent: the reply is refused, not sent.
            reply_children(&mut stream, root, &children).await;
            // The next request is the next command's, not an answer.
            let request = read_request(&mut stream).await;
            assert!(
                matches!(request.action, ClientAction::ListAgents { .. }),
                "{:?}",
                request.action
            );
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(
            &mut worker,
            chat.clone(),
            "tell parser BUILDER Keep the old API.",
        )
        .await;
        assert!(matches!(rx.recv().await, Some(Update::Accepted)));
        assert!(matches!(
            rx.recv().await,
            Some(Update::MailDelivery(notice)) if notice == "Sent to Parser builder."
        ));
        agents_command(&mut worker, chat.clone(), "reply Agent ok").await;
        let error = next_error(&mut rx).await;
        assert!(
            error.starts_with("Agent matches several agents: Agent ("),
            "{error}"
        );
        // Ask for the list again so the server sees what came next.
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            agents_command(&mut worker, chat, "activity"),
        )
        .await;
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_reply_to_a_short_id_names_that_message_and_is_never_sent_unbound() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let builder = SessionId::new();
        let tester = SessionId::new();
        let mut answered = inbox_item(
            builder,
            root,
            (MailKind::Question, AgentMailOrigin::Agent),
            "Drop the shim?",
            (
                10,
                MailState::Answered {
                    answer: MailId::new(),
                },
            ),
        );
        // Asked within the same minute: the IDs share their first eight
        // characters and differ at the end, which Quip shows.
        let id = |text: &str| text.parse::<MailId>().unwrap();
        answered.item.mail.id = id("0193f2a4-7c1e-7d3a-9b2f-1a2b3c4d5e6f");
        let mut open = inbox_item(
            tester,
            root,
            (MailKind::Question, AgentMailOrigin::Agent),
            "Which file?",
            (20, MailState::Pending),
        );
        open.item.mail.id = id("0193f2a4-7c2f-7e00-8a01-99aa00bb11cc");
        let answered_id = answered.item.mail.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            // Short pages can still hide both an older match and a second
            // match for an otherwise unique prefix.
            for _ in 0..3 {
                for (cursor, page) in [
                    (None, vec![open.clone()]),
                    (Some(20), vec![answered.clone()]),
                    (Some(10), vec![]),
                ] {
                    let request = read_request(&mut stream).await;
                    assert!(matches!(request.action, ClientAction::ReadAgentInbox {
                        session_id, before, unread_only: false, newest_first: true, ..
                    } if session_id == root && before == cursor));
                    reply(&mut stream, &request, ServerResult::AgentInbox(page)).await;
                }
            }
            // The answered question is named in full, so the daemon refuses
            // a second answer instead of binding it to another question.
            let request = read_request(&mut stream).await;
            let (_, message) = sent_mail(&request);
            assert_eq!(
                (message.recipient, message.reply_to, message.body.as_str()),
                (None, Some(answered_id), "Also drop the shim.")
            );
            reply_result(
                &mut stream,
                &request,
                Err(ProtocolError {
                    code: ErrorCode::Conflict,
                    message: "Not sent: 3c4d5e6f already has an answer.".into(),
                    detail: None,
                }),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        // An ID that names nothing is refused here, with how to answer.
        agents_command(&mut worker, chat.clone(), "reply 0badf00d Hello there.").await;
        assert!(
            next_error(&mut rx)
                .await
                .starts_with("No agent mail to this chat has the ID 0badf00d."),
        );
        // The start both questions share names neither.
        agents_command(&mut worker, chat.clone(), "reply 0193f2a4 Yes.").await;
        assert_eq!(
            next_error(&mut rx).await,
            "0193f2a4 names several messages: 00bb11cc, 3c4d5e6f. Use more of the ID."
        );
        agents_command(&mut worker, chat, "reply 3c4d5e6f Also drop the shim.").await;
        assert!(next_error(&mut rx).await.contains("already has an answer"));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_short_id_hit_is_not_enough_when_the_inbox_search_is_incomplete() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let sender = SessionId::new();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut cursor = None;
            for sequence in (2..=super::agents::MAIL_PAGES as u64 + 1).rev() {
                let request = read_request(&mut stream).await;
                assert!(matches!(request.action, ClientAction::ReadAgentInbox {
                    session_id, before, unread_only: false, newest_first: true, ..
                } if session_id == root && before == cursor));
                let mut item = inbox_item(
                    sender,
                    root,
                    (MailKind::Question, AgentMailOrigin::Agent),
                    "Ready?",
                    (sequence, MailState::Pending),
                );
                item.item.mail.id = if cursor.is_none() {
                    "0193f2a4-7c1e-7d3a-9b2f-1a2b3c4d5e6f".parse().unwrap()
                } else {
                    format!("0193f2a4-7c1e-7d3a-9b2f-{sequence:012x}")
                        .parse()
                        .unwrap()
                };
                cursor = Some(sequence);
                reply(&mut stream, &request, ServerResult::AgentInbox(vec![item])).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat, "reply 3c4d5e6f Yes.").await;
        assert_eq!(
            next_error(&mut rx).await,
            "Inbox too large to check this short ID. Use the full message ID."
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn agent_commands_reach_a_grandchild_as_its_parent() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        let root = chat.id;
        let builder = child_record(root, AgentState::Running);
        let mut tester = child_record(builder.id, AgentState::Running);
        tester.root_id = root;
        tester.depth = 2;
        let (builder_id, tester_id) = (builder.id, tester.id);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            // No direct agent is named Tester, so the level below is read.
            reply_children(&mut stream, root, &[(builder.clone(), "Builder")]).await;
            reply_children(&mut stream, builder_id, &[(tester.clone(), "Tester")]).await;
            let request = read_request(&mut stream).await;
            let (command, message) = sent_mail(&request);
            // The user asks as the tester's parent.
            assert_eq!(command.session_id, builder_id);
            assert_eq!(
                (message.recipient, message.kind, message.body.as_str()),
                (Some(tester_id), MailKind::Question, "Which file?")
            );
            let receipt = mail_receipt(command, tester_id, None, "Sent.");
            reply(&mut stream, &request, receipt).await;
            reply_session_name(&mut stream, tester_id, "Tester").await;

            // A full ID is followed up its parents to this chat.
            for record in [tester.clone(), builder.clone()] {
                let request = read_request(&mut stream).await;
                assert!(
                    matches!(request.action, ClientAction::GetAgent { agent_id } if agent_id == record.id),
                    "{:?}",
                    request.action
                );
                reply(&mut stream, &request, ServerResult::Agent(Box::new(record))).await;
            }
            reply_session_name(&mut stream, tester_id, "Tester").await;
            let request = read_request(&mut stream).await;
            let ClientAction::AgentCommand(command) = &request.action else {
                panic!("expected a pause: {:?}", request.action);
            };
            assert_eq!(command.session_id, builder_id);
            assert_eq!(
                command.command,
                AgentUserCommand::Pause {
                    agent_id: tester_id,
                    expected_revision: tester.revision,
                    stop: false,
                }
            );
            reply(
                &mut stream,
                &request,
                ServerResult::AgentCommand(Box::new(AgentOutcome {
                    command_id: command.id,
                    first_event: 1,
                    last_event: 2,
                    result: AgentCommandResult::Agent(Box::new(tester)),
                })),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker.attached = Some(chat.clone());
        agents_command(&mut worker, chat.clone(), "ask Tester Which file?").await;
        assert!(matches!(rx.recv().await, Some(Update::Accepted)));
        assert!(matches!(
            rx.recv().await,
            Some(Update::MailDelivery(notice)) if notice == "Sent to Tester."
        ));
        agents_command(&mut worker, chat, &format!("pause {tester_id}")).await;
        assert!(matches!(
            rx.recv().await,
            Some(Update::AgentNotice(notice)) if notice.starts_with("Tester pauses at its next boundary")
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The state the launch-setup test's daemon reports, with two models that
/// offer Qwen's levels.
fn launch_chat_models(session_id: SessionId, revision: u64) -> ChatModelState {
    let levels = vec![
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::High,
        ReasoningLevel::Xhigh,
    ];
    let model = |id: &str| ChatModel {
        id: id.into(),
        name: id.into(),
        provider: "oMLX".into(),
        thinking_levels: levels.clone(),
        ..ChatModel::default()
    };
    ChatModelState {
        turn_preferences: None,
        session_id,
        preferences: ChatModelPreferences {
            revision,
            ..ChatModelPreferences::default()
        },
        models: vec![model("qwen4-abliterated"), model("qwen4-standard")],
        display: DisplayProfile {
            model: "qwen4-abliterated".into(),
            thinking: "high".into(),
            context_tokens: 4_096,
            automatic_compaction: false,
            context_policy: None,
        },
        context_limit: 4_096,
        context_choices: vec![4_096],
        context_reason: String::new(),
        context_hint: String::new(),
        context_conservative: false,
        default_thinking: Some(ReasoningLevel::High),
        thinking_default: Some("high".into()),
        switch_thinking: Default::default(),
        switch_effort: Default::default(),
        providers: Vec::new(),
    }
}

#[tokio::test]
async fn observer_questions_require_daemon_support_before_submit_or_queue() {
    for queue in [false, true] {
        let (_directory, paths, listener) = fixture();
        let mut worker = worker(paths);
        let (chat, branch) = session();
        worker.attached = Some(chat.clone());
        let (updates, mut rx) = mpsc::channel(4);
        worker.updates = updates;
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let read = read_request(&mut stream).await;
            assert!(matches!(
                read.action,
                ClientAction::GetObserverSettings { .. }
            ));
            reply(&mut stream, &read, ServerResult::Nodes(Vec::new())).await;
            assert_eq!(stream.read_line(&mut String::new()).await.unwrap(), 0);
        });
        let text = "/observer What's left?".to_owned();
        let action = if queue {
            Action::QueueInput {
                session_id: chat.id,
                branch_id: branch.id,
                target: QueueTarget::Run(RunLease {
                    run_id: RunId::new(),
                    epoch: 1,
                }),
                literal: false,
                kind: QueuedInputKind::Steering,
                text: text.clone(),
                attachments: vec![],
            }
        } else {
            Action::Submit {
                review: None,
                check_goal: None,
                session: chat,
                branch,
                text: text.clone(),
                attachments: vec![],
                supersede: None,
                from_queue: None,
            }
        };
        worker.handle(action).await.unwrap();
        assert!(matches!(rx.try_recv(), Ok(Update::Error { draft: Some(s), .. }) if s == text));
        assert!(worker.pending.is_none());
        drop(worker);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn observer_settings_use_the_bound_remote_chat_and_leave_receipts_alone() {
    let (_directory, mut paths, listener) = fixture();
    paths.remote = true;
    let mut worker = worker(paths);
    let (chat, _) = session();
    let id = chat.id;
    worker.attached = Some(chat.clone());
    let settings = ObserverSettings {
        enabled: true,
        context_percent: 25,
    };
    let server = tokio::spawn(async move {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let bind = read_request(&mut stream).await;
        assert!(
            matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id)
        );
        reply(
            &mut stream,
            &bind,
            ServerResult::BoundSession {
                session: chat,
                ephemeral: false,
            },
        )
        .await;
        let read = read_request(&mut stream).await;
        assert!(matches!(
            read.action,
            ClientAction::GetObserverSettings { session_id } if session_id == id
        ));
        reply(
            &mut stream,
            &read,
            ServerResult::ObserverSettings(ObserverSettings::default()),
        )
        .await;
        let write = read_request(&mut stream).await;
        assert!(matches!(
            write.action,
            ClientAction::SetObserverSettings { session_id, settings: got }
                if session_id == id && got == settings
        ));
        reply(
            &mut stream,
            &write,
            ServerResult::ObserverSettings(settings),
        )
        .await;
    });
    let pause = CommandRequest::new(Command::RequestRunPause {
        lease: RunLease {
            run_id: RunId::new(),
            epoch: 1,
        },
    });
    worker.pending = Some(Pending {
        action: ClientAction::CancelTurn(Box::new(pause.clone())),
        after: After::RunControl,
    });
    for change in [None, Some(settings)] {
        let (reply, result) = oneshot::channel();
        worker
            .handle(Action::ObserverSettings {
                session_id: id,
                change,
                reply,
            })
            .await
            .unwrap();
        assert_eq!(result.await.unwrap().unwrap(), change.unwrap_or_default());
    }
    server.await.unwrap();
    worker.pending_attach = Some(SessionId::new());
    assert!(worker.observer_settings(id, None).await.is_err());
    assert!(matches!(worker.pending, Some(Pending {
        action: ClientAction::CancelTurn(request),
        after: After::RunControl,
    }) if *request == pause));
}

#[tokio::test]
async fn model_updates_have_their_own_reply_during_a_pending_receipt() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let read = read_request(&mut stream).await;
            assert!(matches!(read.action, ClientAction::GetChatModels { session_id } if session_id == id));
            let mut state = launch_chat_models(id, 3);
            reply(&mut stream, &read, ServerResult::ChatModels(state.clone())).await;
            let write = read_request(&mut stream).await;
            let ClientAction::SetChatModels(change) = &write.action else {
                panic!("expected a model update");
            };
            assert_eq!((change.session_id, change.expected_revision), (id, 3));
            assert_eq!(change.change, ChatModelChange::Thinking(ReasoningLevel::Low));
            state.preferences.revision = 4;
            state.preferences.thinking = Some(ReasoningLevel::Low);
            state.display.thinking = "low".into();
            reply(&mut stream, &write, ServerResult::ChatModels(state)).await;
        });
        let mut worker = worker(paths);
        let (tx, mut rx) = mpsc::channel(8);
        worker.updates = tx;
        worker.attached = Some(session);
        let pause = CommandRequest::new(Command::RequestRunPause {
            lease: RunLease { run_id: RunId::new(), epoch: 1 },
        });
        worker.pending = Some(Pending {
            action: ClientAction::CancelTurn(Box::new(pause.clone())),
            after: After::RunControl,
        });
        worker.handle(Action::ReadChatModels(id)).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::ChatModels {
            state: Some(state), change: None, error: None, ..
        }) if state.preferences.revision == 3));
        let change = Action::SetChatModels(ChatModelUpdate {
            session_id: id,
            expected_revision: 3,
            change: ChatModelChange::Thinking(ReasoningLevel::Low),
        });
        worker.handle(change).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::ChatModels {
            state: Some(state), change: Some(ChatModelChange::Thinking(ReasoningLevel::Low)), error: None, ..
        }) if state.preferences.revision == 4));
        server.await.unwrap();
        // Reads cannot cross into a different chat during a rebind.
        worker.pending_attach = Some(SessionId::new());
        worker.handle(Action::ReadChatModels(id)).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Update::ChatModels {
            state: None, error: Some(_), ..
        })));
        assert!(matches!(worker.pending, Some(Pending {
            action: ClientAction::CancelTurn(request),
            after: After::RunControl,
        }) if *request == pause));
    }).await.unwrap();
}

#[tokio::test]
async fn the_launch_flags_apply_to_the_first_chat_before_it_is_shown_and_only_once() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            // Extension listings and the inventory come on connections of
            // their own; the MCP view's is never answered.
            let others = tokio::spawn(async move {
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    tokio::spawn(async move {
                        let mut stream = BufReader::new(socket);
                        let request = read_request(&mut stream).await;
                        let result = match request.action {
                            ClientAction::ListExtensionCommands { .. } => ServerResult::ExtensionCommands(ExtensionCommandList::default()),
                            ClientAction::GetSessionResources { .. } => ServerResult::SessionResources(Default::default()),
                            _ => return std::future::pending().await,
                        };
                        reply(&mut stream, &request, result).await;
                    });
                }
            });
            let mut stream = BufReader::new(socket);
            for first in [true, false] {
                let bind = read_request(&mut stream).await;
                assert!(matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id));
                reply(&mut stream, &bind, ServerResult::BoundSession { session: session.clone(), ephemeral: false }).await;
                if first {
                    answer_saved_tools(&mut stream, id, ToolFlags::default()).await;
                    let read = read_request(&mut stream).await;
                    assert!(matches!(read.action, ClientAction::GetChatModels { session_id } if session_id == id));
                    reply(&mut stream, &read, ServerResult::ChatModels(launch_chat_models(id, 3))).await;
                    let write = read_request(&mut stream).await;
                    let ClientAction::SetChatModels(update) = &write.action else {
                        panic!("expected the launch flags' write, got {:?}", write.action);
                    };
                    assert_eq!((update.session_id, update.expected_revision), (id, 3));
                    assert_eq!(update.change, ChatModelChange::Batch(vec![
                        ChatModelChange::Model("qwen4-standard".into()),
                        ChatModelChange::Thinking(ReasoningLevel::Low),
                    ]));
                    reply(&mut stream, &write, ServerResult::ChatModels(launch_chat_models(id, 4))).await;
                }
                answer_trust(&mut stream, id).await;
                for step in 0..5 {
                    let request = read_request(&mut stream).await;
                    let result = match (&request.action, step) {
                        (ClientAction::GetBranch { .. }, 0) => ServerResult::Branch(branch.clone()),
                        (ClientAction::ReadBranch { .. }, 1) => ServerResult::Nodes(Vec::new()),
                        (ClientAction::GetActiveRun { .. }, 2) => ServerResult::ActiveRun(None),
                        (ClientAction::GetChatModels { .. }, 3) => ServerResult::ChatModels(launch_chat_models(id, 4)),
                        (ClientAction::GetQueuedInputs { .. }, 4) => ServerResult::QueuedInputs(Vec::new()),
                        _ => panic!("unexpected attach request {request:?}"),
                    };
                    reply(&mut stream, &request, result).await;
                }
            }
            others.abort();
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        // `minimal` is clamped to the chosen model's lowest level above off.
        worker.chat_flags = chat_flags::ChatFlags::launch(PreparedSetup {
            initial_id: None,
            models: chat_setup::ModelChoice {
                model: Some("qwen4-standard".into()),
                thinking: Some(ThinkingLevel::Minimal),
                scope: None,
            },
            name: None,
            tools: None,
            approve: None,
        }, Vec::new());
        worker.attach(id).await.unwrap();
        assert!(worker.chat_flags.target.is_none());
        worker.attach(id).await.unwrap();
        server.await.unwrap();
        drop(worker);
        let mut attached = 0;
        while let Some(update) = rx.recv().await {
            match update {
                Update::Attached { .. } => attached += 1,
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
        assert_eq!(attached, 2);
    })
    .await
    .expect("the launch flags must apply within the timeout");
}

#[tokio::test]
async fn a_refused_launch_flag_is_reported_after_the_chat_is_shown() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(&mut stream, &bind, ServerResult::BoundSession { session, ephemeral: false }).await;
            answer_saved_tools(&mut stream, id, ToolFlags::default()).await;
            let read = read_request(&mut stream).await;
            reply(&mut stream, &read, ServerResult::ChatModels(launch_chat_models(id, 3))).await;
            let write = read_request(&mut stream).await;
            assert!(matches!(write.action, ClientAction::SetChatModels(_)));
            reply_result(&mut stream, &write, Err(ProtocolError::new(ErrorCode::InvalidRequest, "fixture refusal"))).await;
            // The chat still opens on the same connection.
            answer_trust(&mut stream, id).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GetBranch { .. }));
            reply(&mut stream, &request, ServerResult::Branch(branch)).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::ReadBranch { .. }));
            reply(&mut stream, &request, ServerResult::Nodes(Vec::new())).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GetActiveRun { .. }));
            reply(&mut stream, &request, ServerResult::ActiveRun(None)).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags = chat_flags::ChatFlags::launch(PreparedSetup {
            initial_id: None,
            models: chat_setup::ModelChoice {
                model: Some("qwen4-standard".into()),
                thinking: None,
                scope: None,
            },
            name: None,
            tools: None,
            approve: None,
        }, Vec::new());
        // The fixture stops answering after the chat is shown.
        let _ = worker.attach(id).await;
        server.await.unwrap();
        assert!(totals_for(rx.recv().await, id));
        assert!(matches!(rx.recv().await, Some(Update::Attached { .. })));
        // The chat has no snapshot; the refusal that follows wins the status.
        assert!(
            matches!(rx.recv().await, Some(Update::Status(status)) if status == environment::NOT_BOUND)
        );
        assert!(
            matches!(rx.recv().await, Some(Update::Error { message, draft: None }) if message.contains("fixture refusal"))
        );
        assert!(worker.chat_flags.target.is_none());
    })
    .await
    .expect("a refused launch flag must not stop the chat from opening");
}

fn launch_model_setup() -> PreparedSetup {
    PreparedSetup {
        initial_id: None,
        models: chat_setup::ModelChoice {
            model: Some("qwen4-standard".into()),
            thinking: None,
            scope: None,
        },
        name: None,
        tools: None,
        approve: None,
    }
}

/// Answers the read of a chat's tool selection, which applying the launch
/// flags makes first, with `flags` saved.
async fn answer_saved_tools(
    stream: &mut BufReader<tokio::net::UnixStream>,
    id: SessionId,
    flags: ToolFlags,
) {
    let request = read_request(stream).await;
    assert!(
        matches!(request.action, ClientAction::GetChatTools { session_id } if session_id == id),
        "expected the tool selection read, got {:?}",
        request.action
    );
    let state = ChatToolsState {
        session_id: id,
        record: ToolFlagRecord {
            revision: u64::from(!flags.is_default()),
            flags,
        },
        ancestors: Vec::new(),
    };
    reply(stream, &request, ServerResult::ChatTools(state)).await;
}

/// Answers the requests that show a bound chat after its launch flags: its
/// trust, then its history and state. The inventory is read on a connection
/// of its own, which is never answered.
async fn answer_attach(
    stream: &mut BufReader<tokio::net::UnixStream>,
    id: SessionId,
    branch: &Branch,
) {
    answer_trust(stream, id).await;
    answer_shown(stream, id, branch).await;
}

/// Answers the requests that show a bound chat whose trust step passed.
pub(super) async fn answer_shown(
    stream: &mut BufReader<tokio::net::UnixStream>,
    id: SessionId,
    branch: &Branch,
) {
    answer_history(stream, branch).await;
    answer_attached_models_and_queue(stream, id).await;
}

async fn answer_history(stream: &mut BufReader<tokio::net::UnixStream>, branch: &Branch) {
    for step in 0..3 {
        let request = read_request(stream).await;
        let result = match (&request.action, step) {
            (ClientAction::GetBranch { .. }, 0) => ServerResult::Branch(branch.clone()),
            (ClientAction::ReadBranch { .. }, 1) => ServerResult::Nodes(Vec::new()),
            (ClientAction::GetActiveRun { .. }, 2) => ServerResult::ActiveRun(None),
            _ => panic!("unexpected attach request {request:?}"),
        };
        reply(stream, &request, result).await;
    }
}

async fn answer_attached_models_and_queue(
    stream: &mut BufReader<tokio::net::UnixStream>,
    id: SessionId,
) {
    for step in 0..2 {
        let request = read_request(stream).await;
        let result = match (&request.action, step) {
            (ClientAction::GetChatModels { .. }, 0) => {
                ServerResult::ChatModels(launch_chat_models(id, 3))
            }
            (ClientAction::GetQueuedInputs { .. }, 1) => ServerResult::QueuedInputs(Vec::new()),
            _ => panic!("unexpected attach request {request:?}"),
        };
        reply(stream, &request, result).await;
    }
}

#[tokio::test]
async fn a_launch_prompt_returns_to_the_editor_when_its_launch_flags_are_refused() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let prefix = "<file name=\"/tmp/launch.txt\">launch file</file>\n";
        let mut prompt = UserPrompt::new(
            prefix.into(),
            vec![Attachment::text("notes.txt".into(), "launch notes".into())],
        );
        prompt.append_invocation("a prompt for qwen4-standard only");
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, ToolFlags::default()).await;
            let read = read_request(&mut stream).await;
            assert!(matches!(read.action, ClientAction::GetChatModels { .. }));
            reply(
                &mut stream,
                &read,
                ServerResult::ChatModels(launch_chat_models(id, 3)),
            )
            .await;
            let write = read_request(&mut stream).await;
            assert!(matches!(write.action, ClientAction::SetChatModels(_)));
            reply_result(
                &mut stream,
                &write,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "fixture refusal",
                )),
            )
            .await;
            answer_attach(&mut stream, id, &branch).await;
            // Nothing is submitted: the connection closes with the worker.
            let mut line = String::new();
            assert_eq!(
                stream.read_line(&mut line).await.unwrap(),
                0,
                "unexpected request {line}"
            );
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags = chat_flags::ChatFlags::launch(launch_model_setup(), Vec::new());
        worker.deferred_prompt = Some((id, prompt.clone()));
        worker.attach(id).await.unwrap();
        assert!(
            worker.pending.is_none(),
            "the launch prompt must not start a turn"
        );
        assert!(worker.deferred_prompt.is_none() && worker.chat_flags.target.is_none());
        // Submitting the restored draft keeps the CLI file boundary.
        assert_eq!(worker.launch_prefix, Some((id, prefix.to_owned())));
        drop(worker);
        server.await.unwrap();
        assert!(totals_for(rx.recv().await, id));
        assert!(matches!(rx.recv().await, Some(Update::Attached { .. })));
        assert!(
            matches!(rx.recv().await, Some(Update::Status(status)) if status == environment::NOT_BOUND)
        );
        assert!(matches!(
            rx.recv().await,
            Some(Update::SubmittingAttachments(session_id, files))
                if session_id == id && files == prompt.attachments
        ));
        assert!(matches!(
            rx.recv().await,
            Some(Update::Error { message, draft: Some(draft) })
                if message.contains("fixture refusal") && draft == prompt.text
        ));
        while let Some(update) = rx.recv().await {
            match update {
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                Update::Accepted => panic!("unexpected acceptance"),
                _ => {}
            }
        }
    })
    .await
    .expect("a refused launch flag must keep its prompt");
}

#[tokio::test]
async fn launch_flags_apply_again_when_the_chat_was_not_shown() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            // The refusal is lost with a connection that closes before the
            // chat is shown.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session: session.clone(),
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, ToolFlags::default()).await;
            let read = read_request(&mut stream).await;
            reply(
                &mut stream,
                &read,
                ServerResult::ChatModels(launch_chat_models(id, 3)),
            )
            .await;
            let write = read_request(&mut stream).await;
            assert!(matches!(write.action, ClientAction::SetChatModels(_)));
            reply_result(
                &mut stream,
                &write,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "fixture refusal",
                )),
            )
            .await;
            answer_trust(&mut stream, id).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GetBranch { .. }));
            drop(stream);
            // The retry applies the flags before the chat is shown.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            assert!(
                matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id)
            );
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, ToolFlags::default()).await;
            let read = read_request(&mut stream).await;
            reply(
                &mut stream,
                &read,
                ServerResult::ChatModels(launch_chat_models(id, 3)),
            )
            .await;
            let write = read_request(&mut stream).await;
            let ClientAction::SetChatModels(update) = &write.action else {
                panic!("expected the launch flags' write, got {:?}", write.action);
            };
            assert_eq!(
                update.change,
                ChatModelChange::Model("qwen4-standard".into())
            );
            reply(
                &mut stream,
                &write,
                ServerResult::ChatModels(launch_chat_models(id, 4)),
            )
            .await;
            answer_attach(&mut stream, id, &branch).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags = chat_flags::ChatFlags::launch(launch_model_setup(), Vec::new());
        worker.deferred_prompt = Some((id, UserPrompt::from("launch prompt")));
        assert!(worker.attach(id).await.is_err());
        assert_eq!(worker.pending_attach, Some(id));
        assert!(worker.chat_flags.target.is_some() && worker.deferred_prompt.is_some());
        assert!(worker.pending.is_none());
        worker.refresh().await.unwrap();
        server.await.unwrap();
        assert!(worker.chat_flags.target.is_none() && worker.deferred_prompt.is_none());
        assert!(matches!(
            worker.pending.as_ref().map(|pending| &pending.action),
            Some(ClientAction::StartTurn(_))
        ));
        drop(worker);
        let mut attached = 0;
        while let Some(update) = rx.recv().await {
            match update {
                Update::Attached { .. } => attached += 1,
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
        assert_eq!(attached, 1);
    })
    .await
    .expect("the retried launch flags must apply within the timeout");
}

fn launch_tools_setup(tools: ToolFlags) -> PreparedSetup {
    PreparedSetup {
        tools: Some(tools),
        ..PreparedSetup::default()
    }
}

/// The launch chat is created with the launch flags' tool selection, in the
/// command that creates it, so applying the flags after it is bound neither
/// reads nor writes the selection.
#[tokio::test]
async fn the_launch_chat_is_created_with_the_launch_tool_selection() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let selection = ToolFlags {
            tools: Some(vec!["read".into()]),
            ..ToolFlags::default()
        };
        let expected = selection.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            let ClientAction::Execute(created) = &request.action else {
                panic!("expected the chat creation, got {:?}", request.action);
            };
            let Command::CreateSession { tools, .. } = &created.command else {
                panic!("expected the chat creation, got {:?}", created.command);
            };
            assert_eq!(tools.as_ref(), Some(&expected));
            reply(
                &mut stream,
                &request,
                ServerResult::Command(Box::new(CommandOutcome {
                    command_id: created.id,
                    first_event: 1,
                    last_event: 1,
                    result: CommandResult::Session(session.clone()),
                })),
            )
            .await;
            let bind = read_request(&mut stream).await;
            assert!(
                matches!(bind.action, ClientAction::BindSession { session_id } if session_id == id)
            );
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_attach(&mut stream, id, &branch).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags =
            chat_flags::ChatFlags::launch(launch_tools_setup(selection), Vec::new());
        worker
            .handle(Action::New {
                cwd: directory.path().to_owned(),
                prompt: None,
            })
            .await
            .unwrap();
        server.await.unwrap();
        assert!(worker.chat_flags.target.is_none());
        drop(worker);
        while let Some(update) = rx.recv().await {
            match update {
                Update::Warning(message) => panic!("unexpected warning: {message}"),
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("the launch chat must be created within the timeout");
}

/// Launch tool flags replace a different selection the chat saved, and the
/// warning that names both comes after the chat is shown.
#[tokio::test]
async fn launch_tool_flags_replace_a_saved_selection_with_a_warning_after_the_chat() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let saved = ToolFlags {
            exclude: vec!["foo".into()],
            ..ToolFlags::default()
        };
        let launch = ToolFlags {
            no_tools: Some(NoTools::All),
            ..ToolFlags::default()
        };
        let written = launch.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, saved).await;
            let write = read_request(&mut stream).await;
            let ClientAction::Execute(command) = &write.action else {
                panic!("expected the tool selection write, got {:?}", write.action);
            };
            assert_eq!(
                command.command,
                Command::SetChatTools {
                    session_id: id,
                    expected_revision: 1,
                    flags: written.clone(),
                }
            );
            reply(
                &mut stream,
                &write,
                ServerResult::Command(Box::new(CommandOutcome {
                    command_id: command.id,
                    first_event: 2,
                    last_event: 2,
                    result: CommandResult::ChatTools(ToolFlagRecord {
                        revision: 2,
                        flags: written,
                    }),
                })),
            )
            .await;
            answer_attach(&mut stream, id, &branch).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags = chat_flags::ChatFlags::launch(launch_tools_setup(launch), Vec::new());
        worker.attach(id).await.unwrap();
        server.await.unwrap();
        drop(worker);
        assert!(totals_for(rx.recv().await, id));
        assert!(matches!(rx.recv().await, Some(Update::Attached { .. })));
        assert!(
            matches!(rx.recv().await, Some(Update::Status(status)) if status == environment::NOT_BOUND)
        );
        assert!(matches!(
            rx.recv().await,
            Some(Update::Warning(message))
                if message == "Saved tool selection for this chat replaced: --exclude-tools foo \u{2192} --no-tools"
        ));
        while let Some(update) = rx.recv().await {
            match update {
                Update::Warning(message) => panic!("unexpected warning: {message}"),
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("the launch tool flags must apply within the timeout");
}

/// A chat opened at launch without any chat flag keeps its saved tool
/// selection, and the warning that names it and how to clear it comes after
/// the chat, as print mode writes it on stderr. Nothing is written.
#[tokio::test]
async fn a_chat_opened_without_launch_flags_names_the_selection_it_keeps() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, no_tools()).await;
            answer_attach(&mut stream, id, &branch).await;
        });
        // The client as `quip --session ID` starts it, with no chat flag.
        let (actions, receiver) = mpsc::channel(8);
        let (updates, mut rx) = mpsc::channel(64);
        let client = tokio::spawn(work(
            paths,
            Launch {
                mode: LaunchMode::Resume {
                    session: Some(id),
                    initial_prompt: None,
                },
                setup: PreparedSetup::default(),
                warnings: Vec::new(),
            },
            receiver,
            updates,
        ));
        let mut attached = false;
        let warning = loop {
            match rx.recv().await.expect("the client stopped") {
                Update::Attached { .. } => attached = true,
                Update::Warning(message) => {
                    assert!(attached, "the warning comes after the chat");
                    break message;
                }
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        };
        assert_eq!(
            warning,
            format!(
                "This chat keeps its saved tool selection: --no-tools. Run quip session tools {id} --reset to clear it."
            )
        );
        drop(actions);
        client.await.unwrap();
        server.await.unwrap();
    })
    .await
    .expect("the kept selection must be named within the timeout");
}

/// A launch chat made without any chat flag is created with no selection,
/// and nothing about its tools or models is read or written before it is
/// shown.
#[tokio::test]
async fn a_launch_chat_made_without_flags_sends_nothing_before_it_is_shown() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            let ClientAction::Execute(created) = &request.action else {
                panic!("expected the chat creation, got {:?}", request.action);
            };
            assert!(matches!(
                &created.command,
                Command::CreateSession { tools: None, .. }
            ));
            reply(
                &mut stream,
                &request,
                ServerResult::Command(Box::new(CommandOutcome {
                    command_id: created.id,
                    first_event: 1,
                    last_event: 1,
                    result: CommandResult::Session(session.clone()),
                })),
            )
            .await;
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_attach(&mut stream, id, &branch).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags = chat_flags::ChatFlags::launch(PreparedSetup::default(), Vec::new());
        worker
            .handle(Action::New {
                cwd: directory.path().to_owned(),
                prompt: None,
            })
            .await
            .unwrap();
        server.await.unwrap();
        drop(worker);
        while let Some(update) = rx.recv().await {
            match update {
                Update::Warning(message) => panic!("unexpected warning: {message}"),
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("the launch chat must be shown within the timeout");
}

/// Answers the write that replaces the chat's tool selection with `flags`
/// under `expected_revision`.
async fn answer_tools_write(
    stream: &mut BufReader<tokio::net::UnixStream>,
    id: SessionId,
    expected_revision: Revision,
    flags: ToolFlags,
) {
    let write = read_request(stream).await;
    let ClientAction::Execute(command) = &write.action else {
        panic!("expected the tool selection write, got {:?}", write.action);
    };
    assert_eq!(
        command.command,
        Command::SetChatTools {
            session_id: id,
            expected_revision,
            flags: flags.clone(),
        }
    );
    reply(
        stream,
        &write,
        ServerResult::Command(Box::new(CommandOutcome {
            command_id: command.id,
            first_event: 2,
            last_event: 2,
            result: CommandResult::ChatTools(ToolFlagRecord {
                revision: expected_revision + 1,
                flags,
            }),
        })),
    )
    .await;
}

const REPLACED_FOO: &str =
    "Saved tool selection for this chat replaced: --exclude-tools foo \u{2192} --no-tools";

fn exclude_foo() -> ToolFlags {
    ToolFlags {
        exclude: vec!["foo".into()],
        ..ToolFlags::default()
    }
}

fn no_tools() -> ToolFlags {
    ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    }
}

/// A selection the launch flags replaced is still named when a later launch
/// flag is refused: the chat opens with the new selection, and the warning
/// comes before the refusal.
#[tokio::test]
async fn a_replaced_selection_is_named_when_a_later_launch_flag_is_refused() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, exclude_foo()).await;
            answer_tools_write(&mut stream, id, 1, no_tools()).await;
            let read = read_request(&mut stream).await;
            reply(
                &mut stream,
                &read,
                ServerResult::ChatModels(launch_chat_models(id, 3)),
            )
            .await;
            let write = read_request(&mut stream).await;
            assert!(matches!(write.action, ClientAction::SetChatModels(_)));
            reply_result(
                &mut stream,
                &write,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "fixture refusal",
                )),
            )
            .await;
            answer_trust(&mut stream, id).await;
            for _ in 0..3 {
                let request = read_request(&mut stream).await;
                let result = match &request.action {
                    ClientAction::GetBranch { .. } => ServerResult::Branch(branch.clone()),
                    ClientAction::ReadBranch { .. } => ServerResult::Nodes(Vec::new()),
                    ClientAction::GetActiveRun { .. } => ServerResult::ActiveRun(None),
                    other => panic!("unexpected attach request {other:?}"),
                };
                reply(&mut stream, &request, result).await;
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags = chat_flags::ChatFlags::launch(PreparedSetup {
            tools: Some(no_tools()),
            ..launch_model_setup()
        }, Vec::new());
        // The fixture stops answering after the chat is shown.
        let _ = worker.attach(id).await;
        server.await.unwrap();
        assert!(totals_for(rx.recv().await, id));
        assert!(matches!(rx.recv().await, Some(Update::Attached { .. })));
        assert!(
            matches!(rx.recv().await, Some(Update::Status(status)) if status == environment::NOT_BOUND)
        );
        assert!(matches!(
            rx.recv().await,
            Some(Update::Warning(message)) if message == REPLACED_FOO
        ));
        assert!(matches!(
            rx.recv().await,
            Some(Update::Error { message, draft: None }) if message.contains("fixture refusal")
        ));
        assert!(worker.chat_flags.target.is_none() && worker.chat_flags.held.is_none());
    })
    .await
    .expect("a refused launch flag must not hide the replaced selection");
}

/// When the chat is not shown after the launch flags replaced its
/// selection, the retried bind finds the new selection saved and writes
/// nothing, and the warning still comes, once, when the chat is shown.
#[tokio::test]
async fn a_replaced_selection_is_named_after_a_retried_bind() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session: session.clone(),
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, exclude_foo()).await;
            answer_tools_write(&mut stream, id, 1, no_tools()).await;
            answer_trust(&mut stream, id).await;
            // The connection closes while the history is read.
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GetBranch { .. }));
            drop(stream);
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let bind = read_request(&mut stream).await;
            reply(
                &mut stream,
                &bind,
                ServerResult::BoundSession {
                    session,
                    ephemeral: false,
                },
            )
            .await;
            answer_saved_tools(&mut stream, id, no_tools()).await;
            answer_attach(&mut stream, id, &branch).await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags =
            chat_flags::ChatFlags::launch(launch_tools_setup(no_tools()), Vec::new());
        assert!(worker.attach(id).await.is_err());
        assert_eq!(worker.pending_attach, Some(id));
        worker.refresh().await.unwrap();
        server.await.unwrap();
        assert!(worker.chat_flags.target.is_none() && worker.chat_flags.held.is_none());
        drop(worker);
        let mut warnings = Vec::new();
        let mut attached = false;
        while let Some(update) = rx.recv().await {
            match update {
                Update::Attached { .. } => attached = true,
                Update::Warning(message) => {
                    assert!(attached, "the warning comes after the chat");
                    warnings.push(message);
                }
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
        assert_eq!(warnings, [REPLACED_FOO]);
    })
    .await
    .expect("the retried bind must show the chat within the timeout");
}

#[tokio::test]
async fn image_headers_are_read_one_chunk_each_during_a_pending_command() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let reference = |sha: char, byte_length: u64, media_type: &str| BlobRef {
            sha256: sha.to_string().repeat(64),
            byte_length,
            media_type: media_type.into(),
        };
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&64_u32.to_be_bytes());
        png.extend_from_slice(&32_u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        // A JPEG whose first segment runs past the first 64 KiB, so its frame
        // header is out of reach.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1, 0xff, 0xff];
        jpeg.resize(MAX_BLOB_CHUNK_BYTES as usize, 0);
        let sources = vec![
            reference('a', png.len() as u64, "image/png"),
            reference('b', 1_000_000, "image/jpeg"),
            // Upstream reads the header the media type names.
            reference('c', png.len() as u64, "image/jpeg"),
            reference('d', 40, "image/png"),
            reference('e', 40, "image/png"),
            reference('f', 40, "image/png"),
        ];
        let replies = sources.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for (index, source) in replies.iter().enumerate() {
                let request = read_request(&mut stream).await;
                let ClientAction::ReadBlob {
                    reference,
                    offset,
                    length,
                } = &request.action
                else {
                    panic!("expected a blob read");
                };
                assert_eq!(reference, source);
                assert_eq!(*offset, 0);
                assert_eq!(
                    u64::from(*length),
                    source.byte_length.min(u64::from(MAX_BLOB_CHUNK_BYTES))
                );
                let chunk = |bytes: &[u8]| ServerResult::BlobChunk {
                    reference: source.clone(),
                    offset: 0,
                    bytes: bytes.to_vec(),
                };
                match index {
                    0 | 2 => reply(&mut stream, &request, chunk(&png)).await,
                    1 => reply(&mut stream, &request, chunk(&jpeg)).await,
                    3 => {
                        let missing = ProtocolError {
                            code: ErrorCode::NotFound,
                            message: "blob not found".into(),
                            detail: None,
                        };
                        reply_result(&mut stream, &request, Err(missing)).await;
                    }
                    // The daemon goes away before answering the fifth read.
                    _ => return,
                }
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        let (session, branch) = session();
        worker.attached = Some(session.clone());
        worker.branch = Some(branch.clone());
        worker.pending = Some(start_pending(
            session,
            branch,
            Message::text(Role::User, "hello"),
            "hello".into(),
            None,
            None,
        ));
        worker
            .handle(Action::ImageDimensions(sources.clone()))
            .await
            .unwrap();
        let Some(Update::ImageDimensions(read)) = rx.recv().await else {
            panic!("expected image dimensions");
        };
        let size = quip_types::image::ImageDimensions {
            width: 64,
            height: 32,
        };
        assert_eq!(
            read,
            [
                (sources[0].sha256.clone(), Some(size)),
                (sources[1].sha256.clone(), None),
                (sources[2].sha256.clone(), None),
                (sources[3].sha256.clone(), None),
            ]
        );
        assert!(rx.try_recv().is_err());
        assert!(worker.pending.is_some());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn images_a_lost_connection_left_are_read_once_the_worker_reaches_the_daemon_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&64_u32.to_be_bytes());
        png.extend_from_slice(&32_u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let sources = ['a', 'b', 'c'].map(|sha| BlobRef {
            sha256: sha.to_string().repeat(64),
            byte_length: png.len() as u64,
            media_type: "image/png".into(),
        });
        let replies = sources.clone();
        let chunk = png.clone();
        let server = tokio::spawn(async move {
            // Per connection, the images read and whether the daemon answers before it goes away.
            let connections: [&[(usize, bool)]; 4] = [
                &[(0, true), (1, false)],
                &[(1, false)],
                &[(1, false)],
                &[(2, true)],
            ];
            for reads in connections {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                for &(index, answer) in reads {
                    let request = read_request(&mut stream).await;
                    let ClientAction::ReadBlob { reference, .. } = &request.action else {
                        panic!("expected a blob read");
                    };
                    assert_eq!(reference, &replies[index]);
                    if !answer {
                        break;
                    }
                    let result = ServerResult::BlobChunk {
                        reference: reference.clone(),
                        offset: 0,
                        bytes: chunk.clone(),
                    };
                    reply(&mut stream, &request, result).await;
                }
            }
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        let size = Some(quip_types::image::ImageDimensions {
            width: 64,
            height: 32,
        });
        worker
            .handle(Action::ImageDimensions(sources.to_vec()))
            .await
            .unwrap();
        let Some(Update::ImageDimensions(read)) = rx.recv().await else {
            panic!("expected image dimensions");
        };
        assert_eq!(read, [(sources[0].sha256.clone(), size)]);
        // Without a connection a poll has reached the daemon over, nothing is read again.
        worker.retry_image_dimensions().await;
        assert!(rx.try_recv().is_err());
        // The second lost connection keeps the image for the next poll; the third gives it up.
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.retry_image_dimensions().await;
        assert!(rx.try_recv().is_err());
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.retry_image_dimensions().await;
        let Some(Update::ImageDimensions(read)) = rx.recv().await else {
            panic!("expected image dimensions");
        };
        assert_eq!(read, [(sources[1].sha256.clone(), None)]);
        // The image after it is read on the next poll that reaches the daemon.
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.retry_image_dimensions().await;
        let Some(Update::ImageDimensions(read)) = rx.recv().await else {
            panic!("expected image dimensions");
        };
        assert_eq!(read, [(sources[2].sha256.clone(), size)]);
        worker.retry_image_dimensions().await;
        assert!(rx.try_recv().is_err());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

fn attach_image_reader(worker: &mut Worker) -> std::sync::Arc<(SessionId, BranchId)> {
    let (chat, branch) = session();
    let owner = std::sync::Arc::new((chat.id, branch.id));
    worker.attached = Some(chat);
    worker.branch = Some(branch);
    owner
}

/// A whole image is read in chunks of at most 64 KiB, each from where the last ended, and made
/// ready for the terminal off the worker. An image larger than an upload is not read, and one
/// the daemon refuses cannot be drawn.
#[tokio::test]
async fn whole_images_are_read_in_chunks_and_made_ready_for_the_terminal() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        // Noise, which a PNG cannot compress into one chunk.
        let mut state = 7_u32;
        let pixels: Vec<u8> = (0..200 * 200 * 3)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            })
            .collect();
        let mut png = Vec::new();
        ::image::RgbImage::from_raw(200, 200, pixels)
            .unwrap()
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        assert!(png.len() > MAX_BLOB_CHUNK_BYTES as usize);
        let source = |sha: char, byte_length: u64| BlobRef {
            sha256: sha.to_string().repeat(64),
            byte_length,
            media_type: "image/png".into(),
        };
        let whole = source('a', png.len() as u64);
        let refused = source('b', 10);
        let replies = (whole.clone(), refused.clone(), png.clone());
        let server = tokio::spawn(async move {
            let (whole, refused, png) = replies;
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut offset = 0;
            while offset < png.len() {
                let request = read_request(&mut stream).await;
                let ClientAction::ReadBlob {
                    reference,
                    offset: asked,
                    length,
                } = &request.action
                else {
                    panic!("expected a blob read");
                };
                assert_eq!((reference, *asked), (&whole, offset as u64));
                let end = offset + *length as usize;
                assert_eq!(
                    end - offset,
                    (png.len() - offset).min(MAX_BLOB_CHUNK_BYTES as usize)
                );
                let chunk = ServerResult::BlobChunk {
                    reference: whole.clone(),
                    offset: offset as u64,
                    bytes: png[offset..end].to_vec(),
                };
                reply(&mut stream, &request, chunk).await;
                offset = end;
            }
            let request = read_request(&mut stream).await;
            let ClientAction::ReadBlob { reference, .. } = &request.action else {
                panic!("expected a blob read");
            };
            assert_eq!(reference, &refused);
            let missing = ProtocolError {
                code: ErrorCode::NotFound,
                message: "blob not found".into(),
                detail: None,
            };
            reply_result(&mut stream, &request, Err(missing)).await;
        });
        let mut worker = worker(paths);
        let owner = attach_image_reader(&mut worker);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker
            .handle(Action::FetchImage(
                whole.clone(),
                ImageProtocol::Kitty,
                std::sync::Arc::downgrade(&owner),
            ))
            .await
            .unwrap();
        let Some(Update::ImageFetched(sha256, ImageProtocol::Kitty, Ok(prepared), _)) =
            rx.recv().await
        else {
            panic!("expected the image ready");
        };
        assert_eq!(sha256, whole.sha256);
        assert_eq!(
            prepared.dimensions,
            quip_types::image::ImageDimensions {
                width: 200,
                height: 200
            }
        );
        // A PNG goes to the terminal as it was stored.
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(prepared.base64.as_bytes())
                .unwrap(),
            png
        );
        let large = source('d', quip_types::MAX_UPLOAD_IMAGE_BYTES as u64 + 1);
        worker
            .handle(Action::FetchImage(
                large.clone(),
                ImageProtocol::Kitty,
                std::sync::Arc::downgrade(&owner),
            ))
            .await
            .unwrap();
        let Some(Update::ImageFetched(sha256, ImageProtocol::Kitty, Err(reason), _)) =
            rx.recv().await
        else {
            panic!("expected an image that cannot be drawn");
        };
        assert_eq!(sha256, large.sha256);
        assert_eq!(reason, "the image is larger than 16 MiB");
        worker
            .handle(Action::FetchImage(
                refused.clone(),
                ImageProtocol::Kitty,
                std::sync::Arc::downgrade(&owner),
            ))
            .await
            .unwrap();
        let Some(Update::ImageFetched(sha256, ImageProtocol::Kitty, Err(reason), _)) =
            rx.recv().await
        else {
            panic!("expected an image that cannot be drawn");
        };
        assert_eq!(
            (sha256, reason.as_str()),
            (refused.sha256.clone(), "blob not found")
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// A whole-image read that loses its connection reports nothing, so the client does not ask
/// for it again while the daemon is away. The worker reads it again once a poll has reached the
/// daemon, and gives it up as an image that cannot be drawn after the third loss in a row.
#[tokio::test]
async fn a_whole_image_read_that_loses_its_connection_waits_for_the_daemon() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut png = Vec::new();
        ::image::RgbImage::new(4, 2)
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        let source = |sha: char| BlobRef {
            sha256: sha.to_string().repeat(64),
            byte_length: png.len() as u64,
            media_type: "image/png".into(),
        };
        let (image, other) = (source('a'), source('b'));

        // No daemon listens: the read fails at once and reports nothing.
        let (_directory, paths, listener) = fixture();
        drop(listener);
        let mut away = worker(paths);
        let away_owner = attach_image_reader(&mut away);
        let (updates, mut rx) = mpsc::channel(8);
        away.updates = updates;
        away.handle(Action::FetchImage(
            image.clone(),
            ImageProtocol::Iterm2,
            std::sync::Arc::downgrade(&away_owner),
        ))
        .await
        .unwrap();
        away.retry_image_fetch().await;
        assert!(rx.try_recv().is_err());

        let (_directory, paths, listener) = fixture();
        let replies = (image.clone(), other.clone(), png.clone());
        let server = tokio::spawn(async move {
            let (image, other, png) = replies;
            // Per connection, the images read and whether the daemon answers before it goes away.
            let connections: [&[(&BlobRef, bool)]; 4] = [
                &[(&image, false)],
                &[(&image, true), (&other, false)],
                &[(&other, false)],
                &[(&other, false)],
            ];
            for reads in connections {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                for &(source, answer) in reads {
                    let request = read_request(&mut stream).await;
                    let ClientAction::ReadBlob { reference, .. } = &request.action else {
                        panic!("expected a blob read");
                    };
                    assert_eq!(reference, source);
                    if !answer {
                        break;
                    }
                    let chunk = ServerResult::BlobChunk {
                        reference: source.clone(),
                        offset: 0,
                        bytes: png.clone(),
                    };
                    reply(&mut stream, &request, chunk).await;
                }
            }
            listener
        });
        let mut worker = worker(paths);
        let owner = attach_image_reader(&mut worker);
        let (updates, mut rx) = mpsc::channel(8);
        worker.updates = updates;
        worker
            .handle(Action::FetchImage(
                image.clone(),
                ImageProtocol::Iterm2,
                std::sync::Arc::downgrade(&owner),
            ))
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        // Without a connection a poll has reached the daemon over, nothing is read again.
        worker.retry_image_fetch().await;
        assert!(rx.try_recv().is_err());
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.retry_image_fetch().await;
        // The read made again keeps the protocol it was asked for.
        let Some(Update::ImageFetched(sha256, ImageProtocol::Iterm2, Ok(prepared), _)) =
            rx.recv().await
        else {
            panic!("expected the image ready");
        };
        assert_eq!(sha256, image.sha256);
        assert_eq!(
            prepared.dimensions,
            quip_types::image::ImageDimensions {
                width: 4,
                height: 2
            }
        );
        // The next image loses its connection three times in a row and is given up.
        worker
            .handle(Action::FetchImage(
                other.clone(),
                ImageProtocol::Kitty,
                std::sync::Arc::downgrade(&owner),
            ))
            .await
            .unwrap();
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.retry_image_fetch().await;
        assert!(rx.try_recv().is_err());
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.retry_image_fetch().await;
        let Some(Update::ImageFetched(sha256, ImageProtocol::Kitty, Err(reason), _)) =
            rx.recv().await
        else {
            panic!("expected an image that cannot be drawn");
        };
        assert_eq!(
            (sha256, reason.as_str()),
            (
                other.sha256.clone(),
                "the connection to the daemon was lost while reading the image"
            )
        );
        // Nothing is left to read: a new connection carries no request.
        let listener = server.await.unwrap();
        worker.client = Some(connect(&worker.paths).await.unwrap());
        worker.retry_image_fetch().await;
        let (socket, _) = listener.accept().await.unwrap();
        drop(worker);
        let mut line = String::new();
        assert_eq!(
            BufReader::new(socket).read_line(&mut line).await.unwrap(),
            0
        );
        assert!(rx.try_recv().is_err());
    })
    .await
    .unwrap();
}

/// A clipboard that holds a write of `slow` until `release` fires, as a loaded `pbcopy` would.
fn slow_clipboard(
    clipboard: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    release: std::sync::Arc<tokio::sync::Notify>,
    slow: &'static [&'static str],
) -> impl Fn(String) -> std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>> {
    move |text| {
        let clipboard = clipboard.clone();
        let release = release.clone();
        Box::pin(async move {
            if slow.contains(&text.as_str()) {
                release.notified().await;
            }
            clipboard.lock().unwrap().push(text);
            Ok(())
        })
    }
}

#[tokio::test]
async fn copies_reach_the_clipboard_one_at_a_time_in_the_order_they_were_asked_for() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, _listener) = fixture();
        let (updates, mut rx) = mpsc::channel(8);
        let clipboard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut worker = worker(paths);
        worker.updates = updates.clone();
        worker.clipboard = clipboard::Queue::with_writer(
            updates,
            slow_clipboard(clipboard.clone(), release.clone(), &["word", "selected"]),
        );
        // A double click copies a word, and a triple click the line while that write hangs.
        // Neither holds the worker.
        worker
            .handle(Action::CopyText("word".into()))
            .await
            .unwrap();
        worker
            .handle(Action::CopyText("the whole line".into()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(clipboard.lock().unwrap().is_empty());
        release.notify_one();
        for _ in 0..2 {
            assert!(matches!(
                rx.recv().await,
                Some(Update::Copied(Ok(crate::terminal::Delivery::Clipboard)))
            ));
        }
        assert_eq!(*clipboard.lock().unwrap(), ["word", "the whole line"]);

        // Chat copies, such as Ctrl+X's, wait their turn behind a selection's.
        clipboard.lock().unwrap().clear();
        worker.copy_selection("selected".into()).await;
        let release_later = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(clipboard.lock().unwrap().is_empty());
            release.notify_one();
        };
        tokio::join!(
            worker.copy_text(Some("last reply".into()), "Copied", "Nothing"),
            release_later
        );
        assert!(matches!(
            rx.recv().await,
            Some(Update::Copied(Ok(crate::terminal::Delivery::Clipboard)))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(Update::Clipboard { message, copied: true }) if message == "Copied"
        ));
        assert_eq!(*clipboard.lock().unwrap(), ["selected", "last reply"]);

        // Without text, the empty message comes back and the clipboard is left alone.
        worker.copy_text(None, "Copied", "Nothing").await;
        assert!(matches!(
            rx.recv().await,
            Some(Update::Clipboard { message, copied: false }) if message == "Nothing"
        ));
        assert_eq!(clipboard.lock().unwrap().len(), 2);
    })
    .await
    .unwrap();
}

#[path = "network/gent_tests.rs"]
mod gent;

#[path = "network/summaries_tests.rs"]
mod summaries;

#[path = "network/totals_tests.rs"]
mod totals_tests;

#[path = "network/window_tests.rs"]
mod window_tests;

#[path = "network/names_tests.rs"]
mod names;

#[path = "network/patches_tests.rs"]
mod patches;

#[path = "network/chat_flags_tests.rs"]
mod chat_flags_tests;

#[path = "network/launch_prompt_tests.rs"]
mod launch_prompt_tests;

#[path = "network/reviewed_tests.rs"]
mod reviewed_tests;

#[path = "network/supersede_tests.rs"]
mod supersede_tests;

#[path = "network/interrupt_tests.rs"]
mod interrupt_tests;

#[path = "network/trust_tests.rs"]
mod project_trust;

#[path = "network/models_tests.rs"]
mod model_jobs;

#[path = "network/picker_tests.rs"]
mod picker_tests;

#[path = "network/latest_tests.rs"]
mod latest_tests;

/// The chats a fake daemon serves while a missing directory is answered or
/// the chat flags apply, and the refusals it gives the next commands, in
/// order.
#[derive(Default)]
struct DirectoryDaemon {
    waiting_trust: Option<ProjectTrustView>,
    // Simulate an always-trusted folder with a per-chat refusal.
    trust_by_default: bool,
    inherited: Option<InheritedFolder>,
    disconnect: Option<fn(&ClientAction) -> bool>,
    chats: Vec<(Session, Branch)>,
    ephemeral: Vec<SessionId>,
    refusals: VecDeque<ProtocolError>,
    /// Commands to commit and then close the connection without replying.
    hang_ups: usize,
    /// What an environment refresh's receipt reports.
    live_run: bool,
    descendants: Vec<SessionId>,
    /// Chats' saved tool selections; the others have none.
    tools: Vec<(SessionId, ToolFlags)>,
    /// The refusal the next tool selection read gets.
    tools_refusal: Option<ProtocolError>,
    /// Each chat model change, in order.
    model_changes: Vec<(SessionId, ChatModelChange)>,
    /// A moved preview and the saved first turn carry acknowledged settings.
    preferences: std::collections::HashMap<SessionId, ChatModelPreferences>,
    /// The refusal the next chat model change gets.
    models_refusal: Option<ProtocolError>,
    /// Each rename, in order.
    renames: Vec<(SessionId, String)>,
    /// Whether a turn starts. Otherwise a prompt is refused as unknown.
    accept_turns: bool,
    /// Each turn started, by chat, with its user message.
    turns: Vec<(SessionId, Message)>,
    /// The chats' unfinished runs; the other chats have none.
    runs: Vec<Run>,
    goal: Option<GoalCard>,
    /// Sub-agent records, by their chats' IDs.
    agents: Vec<AgentRecord>,
    /// Each mail the user sent, by the chat it was sent from.
    mail: Vec<(SessionId, AgentSendArgs)>,
    /// Refusals for the next requests of some kinds: the first request a
    /// pattern matches gets its refusal, once, in order.
    failures: Vec<Failure>,
}

/// A trusted parent governs the empty project until the preview receives
/// a session-only refusal. A newly added server follows that same grant.
#[derive(Default)]
struct InheritedFolder {
    disabled: Option<SessionId>,
    has_server: bool,
    on_readback: Option<fn(&mut ProjectTrustView)>,
}

impl InheritedFolder {
    fn view(&self, session: &Session) -> Box<ProjectTrustView> {
        let ServerResult::ProjectTrust(mut view) = quiet_trust(session.id) else {
            unreachable!()
        };
        let path = std::path::Path::new(&session.cwd)
            .parent()
            .unwrap()
            .display()
            .to_string();
        view.root.clone_from(&session.cwd);
        view.parent = Some(path.clone());
        view.saved = Some(SavedTrustDecision {
            path: path.clone(),
            trusted: true,
            inherited: true,
        });
        view.folder.source = DecisionSource::Inherited { path };
        if self.disabled == Some(session.id) {
            view.session_grant = Some(false);
            view.folder = FolderDecision {
                trusted: false,
                source: DecisionSource::Grant,
            };
            view.effective_trusted = false;
        }
        if self.has_server {
            view.manifest_digest = "sha256:server".into();
            view.resources.push(Self::server(view.folder.trusted));
        }
        view
    }

    fn server(admitted: bool) -> ProjectResourceInfo {
        ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "notes".into(),
            state: if admitted {
                ResourceTrustState::Approved
            } else {
                ResourceTrustState::Disabled
            },
            admitted,
        }
    }
}

/// A pattern of requests, and the refusal the first one it matches gets.
type Failure = (fn(&ClientAction) -> bool, ProtocolError);

type SharedDaemon = std::sync::Arc<std::sync::Mutex<DirectoryDaemon>>;

fn command_receipt(command: &CommandRequest, result: CommandResult) -> ServerResult {
    ServerResult::Command(Box::new(CommandOutcome {
        command_id: command.id,
        first_event: 1,
        last_event: 1,
        result,
    }))
}

fn new_chat(id: SessionId, branch_id: BranchId, cwd: &str, name: &str) -> (Session, Branch) {
    let (mut session, mut branch) = session();
    session.id = id;
    session.root_id = id;
    session.cwd = cwd.into();
    session.name = name.into();
    session.active_branch = branch_id;
    branch.id = branch_id;
    branch.session_id = id;
    (session, branch)
}

impl DirectoryDaemon {
    fn answer(&mut self, action: &ClientAction) -> Result<ServerResult, ProtocolError> {
        let missing = || ProtocolError::new(ErrorCode::NotFound, "not served by this fixture");
        let chat = |chats: &[(Session, Branch)], id: SessionId| {
            chats.iter().find(|(session, _)| session.id == id).cloned()
        };
        if let Some(at) = self.failures.iter().position(|(fails, _)| fails(action)) {
            return Err(self.failures.remove(at).1);
        }
        match action {
            ClientAction::BindSession { session_id } => {
                let (session, _) = chat(&self.chats, *session_id).ok_or_else(missing)?;
                if session.archived {
                    return Err(ProtocolError::new(
                        ErrorCode::NotFound,
                        format!(
                            "This chat was deleted. Restore it with quip session unarchive {}.",
                            session.id
                        ),
                    ));
                }
                let ephemeral = self.ephemeral.contains(session_id);
                Ok(ServerResult::BoundSession { session, ephemeral })
            }
            ClientAction::GetSession { session_id } => chat(&self.chats, *session_id)
                .map(|(session, _)| ServerResult::Session(session))
                .ok_or_else(missing),
            ClientAction::GetBranch { branch_id } => self
                .chats
                .iter()
                .find(|(_, branch)| branch.id == *branch_id)
                .map(|(_, branch)| ServerResult::Branch(branch.clone()))
                .ok_or_else(missing),
            ClientAction::ReadBranch { .. } => Ok(ServerResult::Nodes(Vec::new())),
            // The first chat in the list, the newest, stored there.
            ClientAction::LatestSessionAt { cwd } => Ok(ServerResult::SessionMatch(
                self.chats
                    .iter()
                    .map(|(session, _)| session)
                    .find(|session| {
                        !session.archived
                            && session.parent_id.is_none()
                            && std::path::Path::new(&session.cwd) == std::path::Path::new(cwd)
                    })
                    .cloned(),
            )),
            // Every chat, on the first page.
            ClientAction::ListSessionPage { before, .. } => Ok(ServerResult::Sessions(
                before
                    .is_none()
                    .then(|| self.chats.iter().map(|(session, _)| session.clone()))
                    .into_iter()
                    .flatten()
                    .collect(),
            )),
            ClientAction::GetProjectTrust { session_id } if self.inherited.is_some() => {
                let (session, _) = chat(&self.chats, *session_id).ok_or_else(missing)?;
                let folder = self.inherited.as_ref().unwrap();
                let mut view = folder.view(&session);
                if folder.disabled == Some(*session_id)
                    && let Some(change) = folder.on_readback
                {
                    change(&mut view);
                }
                Ok(ServerResult::ProjectTrust(view))
            }
            ClientAction::SetProjectTrust(update) if self.inherited.is_some() => {
                let (session, _) = chat(&self.chats, update.session_id).ok_or_else(missing)?;
                let folder = self.inherited.as_mut().unwrap();
                assert!(self.ephemeral.contains(&session.id));
                assert_eq!(update.choice, ProjectTrustChoice::UntrustSession);
                assert_eq!(update.root, session.cwd);
                assert_eq!(
                    update.expected_manifest_digest,
                    folder.view(&session).manifest_digest
                );
                folder.disabled = Some(session.id);
                Ok(ServerResult::ProjectTrust(folder.view(&session)))
            }
            ClientAction::SetProjectTrust(update) if self.trust_by_default => {
                assert_eq!(update.choice, ProjectTrustChoice::UntrustSession);
                let ServerResult::ProjectTrust(mut view) = quiet_trust(update.session_id) else {
                    unreachable!()
                };
                view.policy = DefaultProjectTrust::Always;
                view.effective_trusted = false;
                view.folder.trusted = false;
                view.session_grant = Some(false);
                self.waiting_trust = Some(*view.clone());
                Ok(ServerResult::ProjectTrust(view))
            }
            ClientAction::GetProjectTrust { session_id }
                if self.trust_by_default
                    && self
                        .waiting_trust
                        .as_ref()
                        .is_none_or(|v| v.session_id != *session_id) =>
            {
                let ServerResult::ProjectTrust(mut view) = quiet_trust(*session_id) else {
                    unreachable!()
                };
                view.policy = DefaultProjectTrust::Always;
                Ok(ServerResult::ProjectTrust(view))
            }
            ClientAction::GetProjectTrust { session_id } => self
                .waiting_trust
                .as_ref()
                .filter(|view| view.session_id == *session_id)
                .map(|view| ServerResult::ProjectTrust(Box::new(view.clone())))
                .ok_or_else(missing),
            ClientAction::GetGoalCard { .. } => Ok(ServerResult::GoalCard(self.goal.clone())),
            ClientAction::GetActiveRun { session_id } => Ok(ServerResult::ActiveRun(
                self.runs
                    .iter()
                    .find(|run| run.session_id == *session_id)
                    .cloned(),
            )),
            ClientAction::GetTurnPreview { .. } => Ok(ServerResult::TurnPreview(None)),
            ClientAction::GetAgent { agent_id } => self
                .agents
                .iter()
                .find(|agent| agent.id == *agent_id)
                .map(|agent| ServerResult::Agent(Box::new(agent.clone())))
                .ok_or_else(missing),
            ClientAction::AgentCommand(request) => {
                let AgentUserCommand::Send(args) = &request.command else {
                    return Err(missing());
                };
                self.mail.push((request.session_id, (**args).clone()));
                let to = args.recipient.ok_or_else(missing)?;
                Ok(mail_receipt(request, to, None, "Sent."))
            }
            ClientAction::GetQueuedInputs { .. } => Ok(ServerResult::QueuedInputs(Vec::new())),
            ClientAction::GetSessionResources { .. } => {
                Ok(ServerResult::SessionResources(Default::default()))
            }
            ClientAction::ListExtensionCommands { .. } => Ok(ServerResult::ExtensionCommands(
                ExtensionCommandList::default(),
            )),
            ClientAction::GetSessionNode {
                session_id,
                node_id,
            } => {
                let (_, branch) = chat(&self.chats, *session_id).ok_or_else(missing)?;
                Ok(ServerResult::SessionNode(Box::new(ConversationNode {
                    step_ms: None,
                    id: *node_id,
                    session_id: *session_id,
                    branch_id: branch.id,
                    parent: None,
                    payload: NodePayload::Message(Message::text(Role::Assistant, "earlier")),
                    created_at: 1,
                })))
            }
            ClientAction::GetChatModels { session_id } => {
                chat(&self.chats, *session_id).ok_or_else(missing)?;
                let mut state = launch_chat_models(*session_id, 1);
                if let Some(preferences) = self.preferences.get(session_id) {
                    state.preferences = preferences.clone();
                }
                Ok(ServerResult::ChatModels(state))
            }
            ClientAction::SetChatModels(update) => {
                if let Some(refusal) = self.models_refusal.take() {
                    return Err(refusal);
                }
                self.model_changes
                    .push((update.session_id, update.change.clone()));
                let mut state = launch_chat_models(update.session_id, 2);
                if self.ephemeral.contains(&update.session_id) {
                    match &update.change {
                        ChatModelChange::Context(tokens) => {
                            state.preferences.context_tokens = *tokens
                        }
                        ChatModelChange::Model(model) => {
                            state.preferences.model = Some(model.clone())
                        }
                        _ => {}
                    }
                    self.preferences
                        .insert(update.session_id, state.preferences.clone());
                }
                Ok(ServerResult::ChatModels(state))
            }
            ClientAction::GetChatTools { session_id } => {
                if let Some(refusal) = self.tools_refusal.take() {
                    return Err(refusal);
                }
                chat(&self.chats, *session_id).ok_or_else(missing)?;
                let flags = self
                    .tools
                    .iter()
                    .find(|(id, _)| id == session_id)
                    .map(|(_, flags)| flags.clone())
                    .unwrap_or_default();
                Ok(ServerResult::ChatTools(ChatToolsState {
                    session_id: *session_id,
                    record: ToolFlagRecord {
                        revision: u64::from(!flags.is_default()),
                        flags,
                    },
                    ancestors: Vec::new(),
                }))
            }
            ClientAction::SessionEnvironment(command) => {
                if let Some(refusal) = self.refusals.pop_front() {
                    return Err(refusal);
                }
                if let Command::RefreshSessionEnvironment {
                    session_id,
                    environment,
                    cwd,
                    ..
                } = &command.command
                {
                    let (session, _) = self
                        .chats
                        .iter_mut()
                        .find(|(session, _)| session.id == *session_id)
                        .ok_or_else(missing)?;
                    if let Some(cwd) = cwd {
                        session.cwd.clone_from(cwd);
                        if let Some(binding) = session.binding.as_mut() {
                            binding.cwd_override = None;
                        }
                    }
                    session.metadata_revision += 1;
                    session.environment = Some(*environment);
                    session.binding = Some(SessionBinding {
                        environment_revision: session.environment_revision() + 1,
                        environment_bound_at: 1,
                        environment_source: EnvironmentSource::Refreshed,
                        cwd_override: session
                            .binding
                            .as_ref()
                            .and_then(|binding| binding.cwd_override.clone()),
                    });
                    let session = session.clone();
                    return Ok(command_receipt(
                        command,
                        CommandResult::EnvironmentBound {
                            session,
                            descendants: self.descendants.clone(),
                            live_run: self.live_run,
                        },
                    ));
                }
                let Command::SetSessionCwdOverride {
                    session_id, cwd, ..
                } = &command.command
                else {
                    return Err(missing());
                };
                let (session, _) = self
                    .chats
                    .iter_mut()
                    .find(|(session, _)| session.id == *session_id)
                    .ok_or_else(missing)?;
                session.metadata_revision += 1;
                session.binding = Some(SessionBinding {
                    environment_revision: 1,
                    environment_bound_at: 1,
                    environment_source: EnvironmentSource::Created,
                    cwd_override: cwd.clone(),
                });
                let session = session.clone();
                Ok(command_receipt(
                    command,
                    CommandResult::EnvironmentBound {
                        session,
                        descendants: Vec::new(),
                        live_run: false,
                    },
                ))
            }
            ClientAction::StartFirstTurn(first) => {
                if let Some(refusal) = self.refusals.pop_front() {
                    return Err(refusal);
                }
                let Command::CreateSession {
                    id,
                    branch_id,
                    parent_id: None,
                    environment: Some(snapshot),
                    cwd,
                    name,
                    tools,
                } = &first.create
                else {
                    panic!("expected a captured root chat")
                };
                let Command::BeginTurn {
                    id: run_id,
                    session_id,
                    branch_id: branch,
                    expected_revision: 0,
                    message,
                    ..
                } = &first.turn.command
                else {
                    panic!("expected a first prompt")
                };
                assert_eq!((session_id, branch), (id, branch_id));
                assert!(chat(&self.chats, *id).is_none());
                let (mut saved, branch) = new_chat(*id, *branch_id, cwd, name);
                saved.environment = Some(*snapshot);
                let mut run = running_run(&saved);
                run.id = *run_id;
                self.chats.push((saved, branch));
                self.turns.push((*id, message.clone()));
                if let Some(flags) = tools {
                    self.tools.push((*id, flags.clone()));
                }
                let mut preferences = first.preferences.clone();
                preferences.revision = 1;
                self.preferences.insert(*id, preferences);
                if let Some(view) = self
                    .waiting_trust
                    .as_mut()
                    .filter(|v| v.session_id == first.draft)
                {
                    assert_eq!(first.trust, FirstTurnTrust::from(&*view));
                    view.session_id = *id;
                }
                Ok(command_receipt(&first.turn, CommandResult::Run(run)))
            }
            ClientAction::StartTurn(command) if self.accept_turns => {
                if let Some(refusal) = self.refusals.pop_front() {
                    return Err(refusal);
                }
                let Command::BeginTurn {
                    id,
                    session_id,
                    branch_id,
                    message,
                    ..
                } = &command.command
                else {
                    return Err(missing());
                };
                // As the store, which allows one unfinished turn per chat,
                // on whichever branch.
                if self
                    .runs
                    .iter()
                    .any(|run| run.session_id == *session_id && !run.state.is_terminal())
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Busy,
                        "session already has a live run",
                    ));
                }
                self.turns.push((*session_id, message.clone()));
                let run = Run {
                    id: *id,
                    session_id: *session_id,
                    branch_id: *branch_id,
                    epoch: 1,
                    state: RunState::Running,
                    reason: None,
                    pause_requested: false,
                    pause_reason: None,
                    final_response: None,
                    attempt_started_at: None,
                    model_retry: None,
                };
                Ok(command_receipt(command, CommandResult::Run(run)))
            }
            ClientAction::StartTurn(_)
            | ClientAction::ResumeTurn(_)
            | ClientAction::UserShell(_)
            | ClientAction::RunExtensionCommand(_) => {
                Err(self.refusals.pop_front().unwrap_or_else(missing))
            }
            ClientAction::OpenEphemeral {
                request: command, ..
            }
            | ClientAction::Execute(command) => {
                if let Some(refusal) = self.refusals.pop_front() {
                    return Err(refusal);
                }
                if let Command::NavigateTree { session_id, .. } = &command.command {
                    let (session, _) = chat(&self.chats, *session_id).ok_or_else(missing)?;
                    return Ok(command_receipt(command, CommandResult::Session(session)));
                }
                if let Command::SetChatTools {
                    session_id, flags, ..
                } = &command.command
                {
                    chat(&self.chats, *session_id).ok_or_else(missing)?;
                    self.tools.retain(|(id, _)| id != session_id);
                    self.tools.push((*session_id, flags.clone()));
                    return Ok(command_receipt(
                        command,
                        CommandResult::ChatTools(ToolFlagRecord {
                            revision: 2,
                            flags: flags.clone(),
                        }),
                    ));
                }
                if let Command::RenameSession {
                    session_id, name, ..
                } = &command.command
                {
                    let (mut session, _) = chat(&self.chats, *session_id).ok_or_else(missing)?;
                    self.renames.push((*session_id, name.clone()));
                    session.name = name.clone();
                    return Ok(command_receipt(command, CommandResult::Session(session)));
                }
                let (id, branch_id, cwd, name, environment, tools) = match &command.command {
                    Command::ForkSession {
                        source_session_id,
                        id,
                        branch_id,
                        cwd,
                        environment,
                        ..
                    } => {
                        let (source, _) =
                            chat(&self.chats, *source_session_id).ok_or_else(missing)?;
                        // A fork keeps the source chat's own selection.
                        let tools = self
                            .tools
                            .iter()
                            .find(|(id, _)| id == source_session_id)
                            .map(|(_, flags)| flags.clone());
                        (
                            *id,
                            *branch_id,
                            cwd.clone().unwrap_or(source.cwd),
                            source.name,
                            *environment,
                            tools,
                        )
                    }
                    Command::CreateSession {
                        id,
                        branch_id,
                        cwd,
                        name,
                        environment,
                        tools,
                        ..
                    } => (
                        *id,
                        *branch_id,
                        cwd.clone(),
                        name.clone(),
                        *environment,
                        tools.clone(),
                    ),
                    _ => return Err(missing()),
                };
                let (mut session, branch) = new_chat(id, branch_id, &cwd, &name);
                session.environment = environment;
                if matches!(action, ClientAction::OpenEphemeral { .. }) {
                    assert!(environment.is_none());
                    self.ephemeral.push(id);
                }
                self.chats.push((session.clone(), branch));
                if let Some(tools) = tools {
                    self.tools.push((id, tools));
                }
                Ok(command_receipt(command, CommandResult::Session(session)))
            }
            _ => Err(missing()),
        }
    }
}

/// Serves `daemon` on every connection and reports each request's action.
fn serve_directory(
    listener: UnixListener,
    daemon: SharedDaemon,
) -> mpsc::UnboundedReceiver<ClientAction> {
    let (seen, requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (daemon, seen) = (daemon.clone(), seen.clone());
            tokio::spawn(async move {
                let mut stream = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let request: ClientRequest = serde_json::from_str(&line).unwrap();
                    let _ = seen.send(request.action.clone());
                    let (result, hang_up) = {
                        let mut daemon = daemon.lock().unwrap();
                        if daemon
                            .disconnect
                            .is_some_and(|matches| matches(&request.action))
                        {
                            daemon.disconnect = None;
                            return;
                        }
                        let result = daemon.answer(&request.action);
                        let command = matches!(
                            request.action,
                            ClientAction::Execute(_) | ClientAction::SessionEnvironment(_)
                        );
                        let hang_up = command && result.is_ok() && daemon.hang_ups > 0;
                        daemon.hang_ups -= usize::from(hang_up);
                        (result, hang_up)
                    };
                    if hang_up {
                        return;
                    }
                    reply_result(&mut stream, &request, result).await;
                }
            });
        }
    });
    requests
}

fn drain<T>(rx: &mut mpsc::Receiver<T>) -> Vec<T> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn drain_seen(rx: &mut mpsc::UnboundedReceiver<ClientAction>) -> Vec<ClientAction> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn question(updates: &[Update]) -> Option<&DirectoryQuestion> {
    updates.iter().find_map(|update| match update {
        Update::DirectoryMissing(question) => Some(question.as_ref()),
        _ => None,
    })
}

fn shown(updates: &[Update]) -> Option<&Session> {
    updates.iter().find_map(|update| match update {
        Update::Attached { session, .. } => Some(session.as_ref()),
        _ => None,
    })
}

fn notices(updates: &[Update]) -> Vec<&str> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::StatusNotice(notice) => Some(notice.as_str()),
            _ => None,
        })
        .collect()
}

fn canonical(path: &std::path::Path) -> String {
    path.canonicalize().unwrap().to_str().unwrap().to_owned()
}

/// A worker attached to `here`, or to nothing at launch, with a daemon that
/// also serves a chat whose stored directory is gone.
struct DirectoryCase {
    _directory: tempfile::TempDir,
    worker: Worker,
    updates: mpsc::Receiver<Update>,
    seen: mpsc::UnboundedReceiver<ClientAction>,
    daemon: SharedDaemon,
    gone: Session,
    here: String,
}

async fn directory_case(startup: bool) -> DirectoryCase {
    let (directory, paths, listener) = fixture();
    let here = directory.path().join("here");
    std::fs::create_dir(&here).unwrap();
    let here = canonical(&here);
    let gone_path = directory.path().join("gone").display().to_string();
    let (gone, gone_branch) = new_chat(SessionId::new(), BranchId::new(), &gone_path, "old work");
    let (shown_chat, shown_branch) = new_chat(SessionId::new(), BranchId::new(), &here, "current");
    let daemon = SharedDaemon::default();
    daemon.lock().unwrap().chats = vec![
        (gone.clone(), gone_branch),
        (shown_chat.clone(), shown_branch),
    ];
    let seen = serve_directory(listener, daemon.clone());
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(64);
    worker.updates = updates;
    if !startup {
        worker.attached = Some(shown_chat);
    }
    DirectoryCase {
        _directory: directory,
        worker,
        updates: rx,
        seen,
        daemon,
        gone,
        here,
    }
}

impl DirectoryCase {
    /// Attaches the chat whose directory is gone and returns the question.
    async fn ask(&mut self) -> Box<DirectoryQuestion> {
        self.worker.attach(self.gone.id).await.unwrap();
        let updates = drain(&mut self.updates);
        assert!(
            shown(&updates).is_none(),
            "nothing is shown before the choice"
        );
        let Some(Update::DirectoryMissing(question)) = updates
            .into_iter()
            .find(|update| matches!(update, Update::DirectoryMissing(_)))
        else {
            panic!("expected a directory question");
        };
        drain_seen(&mut self.seen);
        question
    }

    async fn answer(&mut self, choice: DirectoryChoice) -> Vec<Update> {
        let question = self.ask().await;
        self.worker
            .handle(Action::AnswerDirectory { question, choice })
            .await
            .unwrap();
        drain(&mut self.updates)
    }

    fn snapshots(&self) -> usize {
        match std::fs::read_dir(self.worker.paths.state.join("environments")) {
            Ok(entries) => entries.count(),
            Err(_) => 0,
        }
    }
}

#[tokio::test]
async fn a_chat_whose_directory_is_gone_asks_at_launch_and_continue_runs_it_in_the_process_cwd() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(true).await;
        let process = canonical(&std::env::current_dir().unwrap());
        let question = case.ask().await;
        assert_eq!(
            question.title,
            format!("Session cwd does not exist: {}", case.gone.cwd)
        );
        assert_eq!(question.fallback, process);
        assert!(question.startup);
        assert!(case.worker.attached.is_none());

        case.worker
            .handle(Action::AnswerDirectory {
                question,
                choice: DirectoryChoice::Continue,
            })
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        let seen = drain_seen(&mut case.seen);
        assert!(matches!(&seen[0], ClientAction::GetSession { session_id } if *session_id == case.gone.id));
        assert!(matches!(&seen[1], ClientAction::SessionEnvironment(command)
            if command.command == Command::SetSessionCwdOverride {
                session_id: case.gone.id,
                expected_revision: case.gone.metadata_revision,
                cwd: Some(process.clone()),
                descendants: true,
            }));
        assert!(matches!(&seen[2], ClientAction::BindSession { session_id } if *session_id == case.gone.id));
        let session = shown(&updates).expect("the chat is shown");
        assert_eq!(session.cwd, case.gone.cwd);
        assert_eq!(session.effective_cwd(), process);
        assert!(notices(&updates).is_empty(), "no status shows at launch");
        assert!(question_absent(&updates));

        // The stored directory is still gone, so the next attach asks again.
        case.ask().await;
    })
    .await
    .unwrap();
}

fn question_absent(updates: &[Update]) -> bool {
    question(updates).is_none()
}

#[tokio::test]
async fn continue_in_a_chat_offers_the_shown_chats_directory_and_reports_it() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        let question = case.ask().await;
        assert_eq!(question.fallback, case.here);
        assert!(!question.startup);
        let updates = {
            case.worker
                .handle(Action::AnswerDirectory {
                    question,
                    choice: DirectoryChoice::Continue,
                })
                .await
                .unwrap();
            drain(&mut case.updates)
        };
        assert_eq!(shown(&updates).unwrap().effective_cwd(), case.here);
        assert_eq!(
            notices(&updates),
            [format!("Resumed session in {}", case.here)]
        );
        // The notice follows the chat it describes.
        let attached = updates
            .iter()
            .position(|update| matches!(update, Update::Attached { .. }))
            .unwrap();
        let notice = updates
            .iter()
            .position(|update| matches!(update, Update::StatusNotice(_)))
            .unwrap();
        assert!(attached < notice);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn fork_copies_the_active_path_into_the_fallback_with_this_clients_environment() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        let updates = case.answer(DirectoryChoice::Fork).await;
        let seen = drain_seen(&mut case.seen);
        let fork = seen
            .iter()
            .find_map(|action| match action {
                ClientAction::Execute(command) => Some(command.command.clone()),
                _ => None,
            })
            .unwrap();
        let Command::ForkSession {
            source_session_id,
            expected_revision,
            expected_context_revision,
            target,
            id,
            cwd,
            environment: Some(snapshot),
            ..
        } = fork
        else {
            panic!("expected a fork with a snapshot, got {fork:?}");
        };
        assert_eq!(source_session_id, case.gone.id);
        assert_eq!(expected_revision, case.gone.metadata_revision);
        assert_eq!(expected_context_revision, 2);
        assert_eq!(target, SessionForkTarget::ActiveLeaf);
        assert_eq!(cwd.as_deref(), Some(case.here.as_str()));
        let store = EnvironmentStore::open(&case.worker.paths.state).unwrap();
        assert!(!store.load(snapshot).unwrap().is_empty());
        let session = shown(&updates).unwrap();
        assert_eq!(session.id, id);
        assert_eq!(session.name, "old work");
        assert_eq!(
            notices(&updates),
            [format!("Forked into new session {id} in {}", case.here)]
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_fork_during_shutdown_shows_the_wait_and_reuses_the_same_command() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(ProtocolError::new(
                ErrorCode::Busy,
                SHUTDOWN_ADMISSION_CLOSED,
            ));
        let updates = case.answer(DirectoryChoice::Fork).await;
        assert!(updates.iter().any(|update| matches!(update,
            Update::Connection(Some(connection)) if connection.draining)));
        assert!(shown(&updates).is_none());
        assert!(case.worker.pending.is_some());
        while case.worker.pending.is_some() {
            tokio::time::sleep(Duration::from_millis(50)).await;
            case.worker.finish_pending().await.unwrap();
        }
        let commands: Vec<_> = drain_seen(&mut case.seen)
            .into_iter()
            .filter_map(|action| {
                if let ClientAction::Execute(command) = action {
                    Some(command)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0], commands[1]);
        let Command::ForkSession { id, .. } = commands[0].command else {
            panic!("expected a fork")
        };
        let updates = drain(&mut case.updates);
        assert_eq!(shown(&updates).unwrap().id, id);
        assert_eq!(case.snapshots(), 1);
        assert_eq!(case.daemon.lock().unwrap().chats.len(), 3);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refused_fork_discards_its_snapshot_and_reports_the_store_text() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (startup, refusal, expected) in [
            (
                true,
                "conflict: wait for the current response to finish before changing the session tree",
                "Error: wait for the current response to finish before changing the session tree",
            ),
            (
                false,
                "conflict: branch contains unresolved read-only imported history",
                "branch contains unresolved read-only imported history",
            ),
        ] {
            let mut case = directory_case(startup).await;
            case.daemon
                .lock()
                .unwrap()
                .refusals
                .push_back(ProtocolError::new(ErrorCode::Conflict, refusal));
            let updates = case.answer(DirectoryChoice::Fork).await;
            assert!(shown(&updates).is_none());
            assert!(updates.iter().any(|update| matches!(update,
                Update::DirectoryFailed { message, startup: actual }
                    if message == expected && *actual == startup)));
            assert_eq!(case.snapshots(), 0, "the refused fork's snapshot is gone");
            assert_eq!(case.worker.attached.is_none(), startup);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_fork_whose_reply_was_lost_keeps_its_snapshot_when_the_retry_is_unread() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (startup, unread) in [
            (
                false,
                ProtocolError::new(
                    ErrorCode::VersionMismatch,
                    "protocol 5 is unsupported; daemon uses 6; upgrade client/daemon together",
                ),
            ),
            (
                true,
                ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "the daemon cannot read this request; if Quip was updated, run `quip restart`",
                ),
            ),
        ] {
            let mut case = directory_case(startup).await;
            case.daemon.lock().unwrap().hang_ups = 1;
            // The daemon commits the fork, and its reply is lost.
            let updates = case.answer(DirectoryChoice::Fork).await;
            assert!(shown(&updates).is_none());
            assert!(case.worker.pending.is_some(), "the same command is retried");
            let fork = case.daemon.lock().unwrap().chats[2].0.clone();
            let snapshot = fork.environment.expect("the fork is bound to the snapshot");
            assert_eq!(case.snapshots(), 1);

            // A daemon on another build cannot read the retry, which says
            // nothing about the first attempt.
            case.daemon
                .lock()
                .unwrap()
                .refusals
                .push_back(unread.clone());
            case.worker.finish_pending().await.unwrap();
            let updates = drain(&mut case.updates);
            assert!(case.worker.pending.is_none());
            assert!(shown(&updates).is_none());
            let message = updates
                .iter()
                .find_map(|update| match update {
                    Update::DirectoryFailed {
                        message,
                        startup: actual,
                    } if *actual == startup => Some(message.clone()),
                    _ => None,
                })
                .expect("the outcome is reported");
            assert!(message.contains(&unread.message), "{message}");
            assert!(message.contains("The fork may already exist"), "{message}");
            assert_eq!(message.starts_with("Error: "), startup, "{message}");
            assert_eq!(case.snapshots(), 1, "the committed fork keeps its snapshot");
            let store = EnvironmentStore::open(&case.worker.paths.state).unwrap();
            assert!(!store.load(snapshot).unwrap().is_empty());
        }

        // The same refusal before any lost reply is definite.
        let mut case = directory_case(false).await;
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(ProtocolError::new(
                ErrorCode::VersionMismatch,
                "protocol 5 is unsupported; daemon uses 6; upgrade client/daemon together",
            ));
        let updates = case.answer(DirectoryChoice::Fork).await;
        assert!(updates.iter().any(|update| matches!(update,
            Update::DirectoryFailed { message, startup: false }
                if !message.contains("may already exist"))));
        assert_eq!(case.snapshots(), 0);

        // An internal error never shows that nothing was committed.
        let mut case = directory_case(false).await;
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(ProtocolError::new(ErrorCode::Internal, "storage failed"));
        let updates = case.answer(DirectoryChoice::Fork).await;
        assert!(updates.iter().any(|update| matches!(update,
            Update::DirectoryFailed { message, startup: false }
                if message.contains("storage failed") && message.contains("may already exist"))));
        assert_eq!(case.snapshots(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn forking_a_chat_with_nothing_to_copy_creates_an_empty_chat_with_its_name() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "invalid operation: nothing to clone yet",
            ));
        let updates = case.answer(DirectoryChoice::Fork).await;
        let commands: Vec<Command> = drain_seen(&mut case.seen)
            .into_iter()
            .filter_map(|action| match action {
                ClientAction::Execute(command) => Some(command.command),
                _ => None,
            })
            .collect();
        let [
            Command::ForkSession {
                environment: Some(forked),
                ..
            },
            Command::CreateSession {
                id,
                parent_id: None,
                cwd,
                name,
                environment: Some(created),
                tools: None,
                ..
            },
        ] = &commands[..]
        else {
            panic!("expected a fork, then a new chat: {commands:?}");
        };
        assert_eq!(forked, created, "the new chat keeps the captured snapshot");
        assert_eq!(cwd, &case.here);
        assert_eq!(name, "old work");
        assert_eq!(shown(&updates).unwrap().id, *id);
        assert_eq!(
            notices(&updates),
            [format!("Forked into new session {id} in {}", case.here)]
        );
        assert_eq!(case.snapshots(), 1);
    })
    .await
    .unwrap();
}

/// A chat with nothing to fork is replaced by a new chat with its own tool
/// selection, as a fork copies it, so it never comes back with every tool.
/// If the selection cannot be read, no chat is made.
#[tokio::test]
async fn an_empty_chat_replaced_in_another_directory_keeps_its_tool_selection() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let nothing_to_clone = || {
            ProtocolError::new(
                ErrorCode::InvalidRequest,
                "invalid operation: nothing to clone yet",
            )
        };
        let selection = ToolFlags {
            tools: Some(vec!["read".into()]),
            exclude: vec!["mcp__*".into()],
            ..ToolFlags::default()
        };
        let mut case = directory_case(false).await;
        {
            let mut daemon = case.daemon.lock().unwrap();
            daemon.tools.push((case.gone.id, selection.clone()));
            daemon.refusals.push_back(nothing_to_clone());
        }
        let updates = case.answer(DirectoryChoice::Fork).await;
        let seen = drain_seen(&mut case.seen);
        assert!(seen.iter().any(|action| matches!(action,
            ClientAction::GetChatTools { session_id } if *session_id == case.gone.id)));
        let commands: Vec<Command> = seen
            .into_iter()
            .filter_map(|action| match action {
                ClientAction::Execute(command) => Some(command.command),
                _ => None,
            })
            .collect();
        let [
            Command::ForkSession { .. },
            Command::CreateSession {
                id,
                name,
                tools: Some(tools),
                ..
            },
        ] = &commands[..]
        else {
            panic!("expected a fork, then a new chat with the selection: {commands:?}");
        };
        assert_eq!(tools, &selection);
        assert_eq!(name, "old work");
        assert_eq!(shown(&updates).unwrap().id, *id);
        assert_eq!(case.snapshots(), 1);

        let mut case = directory_case(false).await;
        {
            let mut daemon = case.daemon.lock().unwrap();
            daemon.tools.push((case.gone.id, selection.clone()));
            daemon.refusals.push_back(nothing_to_clone());
            daemon.tools_refusal = Some(ProtocolError::new(ErrorCode::Internal, "storage failed"));
        }
        let updates = case.answer(DirectoryChoice::Fork).await;
        assert!(shown(&updates).is_none());
        assert!(updates.iter().any(|update| matches!(update,
            Update::DirectoryFailed { message, startup: false }
                if message.contains("storage failed"))));
        let created = drain_seen(&mut case.seen).into_iter().any(|action| matches!(action,
            ClientAction::Execute(command) if matches!(command.command, Command::CreateSession { .. })));
        assert!(!created, "no chat is made without the selection");
        assert_eq!(case.snapshots(), 0, "the unused snapshot is gone");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_chat_changed_meanwhile_is_read_again_and_tried_once_more() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let stale = |current| {
            ProtocolError::new(
                ErrorCode::Conflict,
                format!("conflict: expected revision 1, current revision is {current}"),
            )
        };
        // One conflict: the chat is read again and the override set.
        let mut case = directory_case(false).await;
        case.daemon.lock().unwrap().refusals.push_back(stale(2));
        let updates = case.answer(DirectoryChoice::Continue).await;
        let seen = drain_seen(&mut case.seen);
        let overrides: Vec<CommandId> = seen
            .iter()
            .filter_map(|action| match action {
                ClientAction::SessionEnvironment(command) => Some(command.id),
                _ => None,
            })
            .collect();
        assert_eq!(overrides.len(), 2);
        assert_ne!(
            overrides[0], overrides[1],
            "a refused command is not replayed"
        );
        let reads = seen
            .iter()
            .filter(|action| matches!(action, ClientAction::GetSession { .. }))
            .count();
        assert_eq!(reads, 2);
        assert!(shown(&updates).is_some());

        // A second conflict is final, with the store's text.
        let mut case = directory_case(false).await;
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .extend([stale(2), stale(3)]);
        let updates = case.answer(DirectoryChoice::Fork).await;
        assert!(shown(&updates).is_none());
        assert!(updates.iter().any(|update| matches!(update,
            Update::DirectoryFailed { message, startup: false }
                if message == "expected revision 1, current revision is 3")));
        assert_eq!(case.snapshots(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ephemeral_and_deleted_chats_are_never_asked_about() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        case.daemon.lock().unwrap().ephemeral.push(case.gone.id);
        case.worker.attach(case.gone.id).await.unwrap();
        let updates = drain(&mut case.updates);
        assert!(question(&updates).is_none());
        assert_eq!(shown(&updates).unwrap().id, case.gone.id);

        let mut case = directory_case(false).await;
        case.daemon.lock().unwrap().chats[0].0.archived = true;
        let error = case.worker.attach(case.gone.id).await.unwrap_err();
        assert!(
            error.to_string().starts_with("This chat was deleted."),
            "{error}"
        );
        assert!(question(&drain(&mut case.updates)).is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_a_launch_into_a_chat_whose_directory_is_gone_draws_in_place() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let case = directory_case(true).await;
        let shown_chat = case.daemon.lock().unwrap().chats[1].0.id;
        let mut client = Client::connect(&case.worker.paths).await.unwrap();
        let resume = |id| LaunchMode::Resume {
            session: Some(id),
            initial_prompt: None,
        };
        assert!(asks_at_launch(&mut client, &resume(case.gone.id)).await);
        assert!(!asks_at_launch(&mut client, &resume(shown_chat)).await);
        // An unknown chat, the picker and the other launches start as usual.
        assert!(!asks_at_launch(&mut client, &resume(SessionId::new())).await);
        let picker = LaunchMode::Resume {
            session: None,
            initial_prompt: None,
        };
        assert!(!asks_at_launch(&mut client, &picker).await);
        let cwd = std::env::current_dir().unwrap();
        let continued = LaunchMode::Continue {
            cwd: cwd.clone(),
            initial_prompt: None,
        };
        assert!(!asks_at_launch(&mut client, &continued).await);
        assert!(
            !asks_at_launch(
                &mut client,
                &LaunchMode::New {
                    ephemeral: false,
                    cwd,
                    initial_prompt: None,
                }
            )
            .await
        );
        // A deleted chat is left to the bind, which says so.
        case.daemon.lock().unwrap().chats[0].0.archived = true;
        assert!(!asks_at_launch(&mut client, &resume(case.gone.id)).await);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn leaving_an_ephemeral_chat_asks_before_binding_so_cancel_keeps_it() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        let private = case.worker.attached.as_ref().unwrap().id;
        case.daemon.lock().unwrap().ephemeral.push(private);
        case.worker.private_scope = Some(private);
        case.worker.attach(case.gone.id).await.unwrap();
        assert!(question(&drain(&mut case.updates)).is_some());
        let seen = drain_seen(&mut case.seen);
        assert!(
            seen.iter()
                .all(|action| !matches!(action, ClientAction::BindSession { .. })),
            "{seen:?}"
        );
        assert_eq!(case.worker.private_scope, Some(private));
    })
    .await
    .unwrap();
}

#[test]
fn the_fallback_is_the_shown_chats_directory_then_the_process_cwd() {
    let root = tempfile::tempdir().unwrap();
    let (here, there) = (root.path().join("here"), root.path().join("there"));
    std::fs::create_dir(&here).unwrap();
    std::fs::create_dir(&there).unwrap();
    let gone = root.path().join("gone");
    let file = root.path().join("file");
    std::fs::write(&file, "").unwrap();
    let (mut chat, _) = session();
    chat.cwd = gone.display().to_string();
    assert_eq!(
        directory::fallback_directory(Some(&chat), Some(there.clone())),
        Some(canonical(&there))
    );
    chat.binding = Some(SessionBinding {
        environment_revision: 1,
        environment_bound_at: 1,
        environment_source: EnvironmentSource::Created,
        cwd_override: Some(here.display().to_string()),
    });
    assert_eq!(
        directory::fallback_directory(Some(&chat), Some(there.clone())),
        Some(canonical(&here))
    );
    assert_eq!(
        directory::fallback_directory(None, Some(there.clone())),
        Some(canonical(&there))
    );
    assert_eq!(
        directory::fallback_directory(None, Some(gone.clone())),
        None
    );
    assert_eq!(directory::fallback_directory(None, Some(file)), None);
    assert_eq!(directory::fallback_directory(None, None), None);
}

#[tokio::test]
async fn a_chat_whose_directory_is_back_drops_its_override_before_it_is_shown() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let overridden = |case: &DirectoryCase| SessionBinding {
            environment_revision: 1,
            environment_bound_at: 1,
            environment_source: EnvironmentSource::Created,
            cwd_override: Some(case.here.clone()),
        };
        let clears = |seen: &[ClientAction], id: SessionId| {
            seen.iter()
                .filter_map(|action| match action {
                    ClientAction::SessionEnvironment(command) => Some(command.command.clone()),
                    _ => None,
                })
                .inspect(|command| {
                    assert!(matches!(command, Command::SetSessionCwdOverride {
                        session_id, cwd: None, descendants: true, ..
                    } if *session_id == id));
                })
                .count()
        };
        for conflict in [false, true] {
            let mut case = directory_case(false).await;
            std::fs::create_dir(&case.gone.cwd).unwrap();
            {
                let mut daemon = case.daemon.lock().unwrap();
                daemon.chats[0].0.binding = Some(overridden(&case));
                if conflict {
                    daemon.refusals.push_back(ProtocolError::new(
                        ErrorCode::Conflict,
                        "conflict: expected revision 1, current revision is 2",
                    ));
                }
            }
            case.worker.attach(case.gone.id).await.unwrap();
            let updates = drain(&mut case.updates);
            let seen = drain_seen(&mut case.seen);
            assert_eq!(clears(&seen, case.gone.id), 1 + usize::from(conflict));
            assert!(question(&updates).is_none());
            assert_eq!(shown(&updates).unwrap().effective_cwd(), case.gone.cwd);
            assert!(
                notices(&updates).is_empty(),
                "the override is dropped silently"
            );
        }

        // Without an override nothing is sent, and a refusal is not reported.
        let mut case = directory_case(false).await;
        std::fs::create_dir(&case.gone.cwd).unwrap();
        case.worker.attach(case.gone.id).await.unwrap();
        assert_eq!(clears(&drain_seen(&mut case.seen), case.gone.id), 0);
        let mut case = directory_case(false).await;
        std::fs::create_dir(&case.gone.cwd).unwrap();
        {
            let mut daemon = case.daemon.lock().unwrap();
            daemon.chats[0].0.binding = Some(overridden(&case));
            daemon
                .refusals
                .push_back(ProtocolError::new(ErrorCode::InvalidRequest, "no"));
        }
        case.worker.attach(case.gone.id).await.unwrap();
        let updates = drain(&mut case.updates);
        assert_eq!(shown(&updates).unwrap().effective_cwd(), case.here);
        assert!(
            !updates
                .iter()
                .any(|update| matches!(update, Update::Error { .. }))
        );
    })
    .await
    .unwrap();
}

/// The daemon's refusal of a command in a chat whose directory is missing.
fn cwd_refusal(session: &Session) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::InvalidRequest,
        format!("Session cwd does not exist: {}", session.effective_cwd()),
    )
    .with_detail(ErrorDetail::MissingWorkingDirectory {
        session_id: session.id,
        cwd: session.cwd.clone(),
        cwd_override: session
            .binding
            .as_ref()
            .and_then(|binding| binding.cwd_override.clone()),
    })
}

#[tokio::test]
async fn a_command_refused_for_a_missing_directory_asks_with_the_process_cwd() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let process = canonical(&std::env::current_dir().unwrap());
        let mut case = directory_case(false).await;
        let shown_chat = case.worker.attached.clone().unwrap();
        let branch = case.daemon.lock().unwrap().chats[1].1.clone();
        case.worker.branch = Some(branch.clone());
        let mut moved = shown_chat.clone();
        moved.binding = Some(SessionBinding {
            environment_revision: 1,
            environment_bound_at: 1,
            environment_source: EnvironmentSource::Created,
            cwd_override: Some("/moved/away".into()),
        });
        let ask = |case: &mut DirectoryCase| {
            let updates = drain(&mut case.updates);
            assert!(
                !updates
                    .iter()
                    .any(|update| matches!(update, Update::Error { .. })),
                "the refusal becomes the question"
            );
            let Some(Update::DirectoryMissing(question)) = updates
                .into_iter()
                .find(|update| matches!(update, Update::DirectoryMissing(_)))
            else {
                panic!("expected a directory question");
            };
            question
        };

        // A prompt, whose override is the missing directory.
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(cwd_refusal(&moved));
        case.worker
            .handle(Action::Submit {
                review: None,
                check_goal: None,
                session: shown_chat.clone(),
                branch: branch.clone(),
                text: "draft text".into(),
                attachments: Vec::new(),
                supersede: None,
                from_queue: None,
            })
            .await
            .unwrap();
        let asked = ask(&mut case);
        assert_eq!(asked.title, "Session cwd does not exist: /moved/away");
        assert_eq!(asked.fallback, process);
        assert!(!asked.startup);
        assert_eq!(asked.session_id(), shown_chat.id);
        assert_eq!(asked.refused, Some(Refused::Turn("draft text".into())));
        assert!(case.worker.pending.is_none());

        // /run-resume.
        let run = Run {
            id: RunId::new(),
            session_id: shown_chat.id,
            branch_id: branch.id,
            epoch: 1,
            state: RunState::Paused,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            attempt_started_at: None,
            model_retry: None,
            final_response: None,
        };
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(cwd_refusal(&shown_chat));
        case.worker.handle(Action::Resume(run)).await.unwrap();
        assert_eq!(ask(&mut case).refused, Some(Refused::RunResume));

        // `!`, without a provisional job left behind.
        let request = UserShellRequest {
            id: CommandId::new(),
            session_id: shown_chat.id,
            branch_id: branch.id,
            command: "ls".into(),
            exclude_from_context: true,
        };
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(cwd_refusal(&shown_chat));
        case.worker
            .handle(Action::RunShell(request.clone()))
            .await
            .unwrap();
        assert_eq!(ask(&mut case).refused, Some(Refused::Shell(request)));
        assert!(case.worker.shell.is_none());

        // An extension command, answered on its own connection.
        let request = ExtensionCommandRequest {
            session_id: shown_chat.id,
            extension: "hello".into(),
            command: "hello".into(),
            arguments: "Ada".into(),
        };
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(cwd_refusal(&shown_chat));
        case.worker
            .handle(Action::RunExtensionCommand(request.clone()))
            .await
            .unwrap();
        let Some(Update::DirectoryMissing(asked)) = case.updates.recv().await else {
            panic!("expected a directory question");
        };
        assert_eq!(asked.refused, Some(Refused::Extension(request)));

        // Any other refusal, and an ephemeral chat, keep the error.
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "Session cwd does not exist: /x",
            ));
        case.worker
            .handle(Action::Submit {
                review: None,
                check_goal: None,
                session: shown_chat.clone(),
                branch: branch.clone(),
                text: "again".into(),
                attachments: Vec::new(),
                supersede: None,
                from_queue: None,
            })
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert!(question(&updates).is_none());
        assert!(updates.iter().any(|update| matches!(update,
            Update::Error { draft: Some(draft), .. } if draft == "again")));
        case.worker.private_scope = Some(shown_chat.id);
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(cwd_refusal(&shown_chat));
        case.worker
            .handle(Action::Submit {
                review: None,
                check_goal: None,
                session: shown_chat.clone(),
                branch: branch.clone(),
                text: "private".into(),
                attachments: Vec::new(),
                supersede: None,
                from_queue: None,
            })
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert!(question(&updates).is_none());
        assert!(updates.iter().any(|update| matches!(update,
            Update::Error { draft: Some(draft), .. } if draft == "private")));
    })
    .await
    .unwrap();
}

#[test]
fn a_refused_command_returns_as_the_text_the_user_typed() {
    let (session, branch) = session();
    let shell = |exclude_from_context| {
        Refused::Shell(UserShellRequest {
            id: CommandId::new(),
            session_id: session.id,
            branch_id: branch.id,
            command: "git status".into(),
            exclude_from_context,
        })
    };
    let extension = |arguments: &str| {
        Refused::Extension(ExtensionCommandRequest {
            session_id: session.id,
            extension: "tools".into(),
            command: "hello".into(),
            arguments: arguments.into(),
        })
    };
    assert_eq!(Refused::Turn("a prompt".into()).draft(), "a prompt");
    assert_eq!(Refused::RunResume.draft(), "/run-resume");
    assert_eq!(shell(false).draft(), "!git status");
    assert_eq!(shell(true).draft(), "!!git status");
    assert_eq!(extension("").draft(), "/hello");
    assert_eq!(extension(" Ada ").draft(), "/hello  Ada ");
}

/// The worker's updates from the shown chat's `Attached` on, and the
/// statuses among them.
fn statuses_after_attach(updates: &[Update]) -> Vec<&str> {
    let attached = updates
        .iter()
        .position(|update| matches!(update, Update::Attached { .. }))
        .expect("the chat is shown");
    updates[attached..]
        .iter()
        .filter_map(|update| match update {
            Update::Status(status) => Some(status.as_str()),
            _ => None,
        })
        .collect()
}

/// Shows the directory case's current chat, bound to `environment`.
async fn attach_bound(
    case: &mut DirectoryCase,
    id: SessionId,
    environment: Option<EnvironmentId>,
) -> Vec<Update> {
    case.daemon.lock().unwrap().chats[1].0.environment = environment;
    case.worker.attach(id).await.unwrap();
    drain(&mut case.updates)
}

#[tokio::test]
async fn a_chat_shown_without_a_usable_snapshot_file_says_how_to_bind_one() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        let here = case.daemon.lock().unwrap().chats[1].0.id;
        let state = case.worker.paths.state.clone();

        // No environment, as for an imported chat never bound.
        let updates = attach_bound(&mut case, here, None).await;
        assert_eq!(statuses_after_attach(&updates), [environment::NOT_BOUND]);
        assert_eq!(
            environment::NOT_BOUND,
            "This chat has no captured environment. Use /env refresh to bind this terminal's environment."
        );

        // A snapshot whose file is gone.
        let updates = attach_bound(&mut case, here, Some(EnvironmentId::new())).await;
        assert_eq!(
            statuses_after_attach(&updates),
            [environment::SNAPSHOT_MISSING]
        );
        assert_eq!(
            environment::SNAPSHOT_MISSING,
            "This chat's environment snapshot is missing. Use /env refresh to capture this terminal's environment."
        );

        // A snapshot that exists needs nothing.
        let snapshot = EnvironmentStore::open(&state)
            .unwrap()
            .save([("KEY".into(), "value".into())])
            .unwrap();
        let updates = attach_bound(&mut case, here, Some(snapshot)).await;
        assert!(statuses_after_attach(&updates).is_empty());

        // An ephemeral chat keeps its environment in the daemon.
        case.daemon.lock().unwrap().ephemeral.push(here);
        let updates = attach_bound(&mut case, here, None).await;
        assert!(statuses_after_attach(&updates).is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn moving_in_the_tree_of_a_continued_chat_asks_nothing() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        case.answer(DirectoryChoice::Continue).await;
        drain_seen(&mut case.seen);
        let session = case.worker.attached.clone().unwrap();
        assert_eq!(session.id, case.gone.id);
        let branch = case.worker.branch.clone().unwrap();
        let applied = |updates: &[Update], expected: Option<&str>| {
            updates.iter().any(|update| {
                matches!(update, Update::TreeApplied { session_id, draft, .. }
                    if *session_id == case.gone.id && draft.as_deref() == expected)
            })
        };

        // /tree navigation shows the same chat again, as the upstream navigateTree,
        // which never asks.
        let node = NodeId::new();
        case.worker.pending = Some(Pending {
            action: ClientAction::Execute(Box::new(CommandRequest::new(Command::NavigateTree {
                session_id: session.id,
                expected_revision: session.metadata_revision,
                expected_context_revision: branch.context_revision,
                node_id: node,
                branch_id: BranchId::new(),
            }))),
            after: After::Tree {
                mutation: TreeMutation::Navigate(node),
                draft: Some("edit me".into()),
            },
        });
        case.worker.finish_pending().await.unwrap();
        let updates = drain(&mut case.updates);
        assert!(question(&updates).is_none());
        assert_eq!(shown(&updates).unwrap().id, case.gone.id);
        assert!(applied(&updates, Some("edit me")));
        assert!(notices(&updates).is_empty());
        assert!(case.worker.deferred_tree.is_none());
        let seen = drain_seen(&mut case.seen);
        assert!(
            !seen
                .iter()
                .any(|action| matches!(action, ClientAction::SessionEnvironment(_))),
            "{seen:?}"
        );

        // So does a branch summary's jump.
        case.worker.deferred_tree = Some((session.id, TreeMutation::Navigate(node), None));
        case.worker.attach(session.id).await.unwrap();
        let updates = drain(&mut case.updates);
        assert!(question(&updates).is_none());
        assert!(applied(&updates, None));
        assert!(case.worker.deferred_tree.is_none());

        // Opening the chat again from /resume asks, as the upstream switchSession.
        case.ask().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn continuing_an_unbound_chat_whose_directory_is_gone_then_asks_for_a_binding() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        assert!(case.gone.environment.is_none());
        let updates = case.answer(DirectoryChoice::Continue).await;
        assert_eq!(
            notices(&updates),
            [format!("Resumed session in {}", case.here)]
        );
        // After the upstream status, so neither replaces the other.
        let notice = updates
            .iter()
            .position(|update| matches!(update, Update::StatusNotice(_)))
            .unwrap();
        let warning = updates
            .iter()
            .position(|update| matches!(update, Update::Status(status) if status == environment::NOT_BOUND))
            .unwrap();
        assert!(notice < warning);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_environment_refusal_shows_the_daemons_message_and_keeps_the_command() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        let shown_chat = case.worker.attached.clone().unwrap();
        let branch = case.daemon.lock().unwrap().chats[1].1.clone();
        case.worker.branch = Some(branch.clone());
        let message = "This chat's environment snapshot is missing, unreadable or invalid. Run /env refresh in the TUI or `quip session refresh-env ID`.";
        let refusal = || {
            ProtocolError::new(ErrorCode::InvalidRequest, message).with_detail(
                ErrorDetail::EnvironmentUnavailable {
                    session_id: shown_chat.id,
                    environment: Some(EnvironmentId::new()),
                    problem: EnvironmentProblem::Missing,
                },
            )
        };

        // A prompt returns to the editor with the message as the status.
        case.daemon.lock().unwrap().refusals.push_back(refusal());
        case.worker
            .handle(Action::Submit {
                review: None,
check_goal: None,
                session: shown_chat.clone(),
                branch: branch.clone(),
                text: "draft text".into(),
                attachments: Vec::new(),
                supersede: None,
                from_queue: None,
            })
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert!(question(&updates).is_none());
        assert!(
            updates.iter().any(|update| matches!(update,
                Update::Error { message: shown, draft: Some(draft) }
                    if shown == message && draft == "draft text"))
        );

        // So does `!`.
        let request = UserShellRequest {
            id: CommandId::new(),
            session_id: shown_chat.id,
            branch_id: branch.id,
            command: "ls".into(),
            exclude_from_context: false,
        };
        case.daemon.lock().unwrap().refusals.push_back(refusal());
        case.worker
            .handle(Action::RunShell(request.clone()))
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert!(
            updates.iter().any(|update| matches!(update,
                Update::ShellProblem { request: refused, message: shown }
                    if *refused == request && shown == message))
        );

        // An extension command reports it as its result.
        case.daemon.lock().unwrap().refusals.push_back(refusal());
        case.worker
            .handle(Action::RunExtensionCommand(ExtensionCommandRequest {
                session_id: shown_chat.id,
                extension: "hello".into(),
                command: "hello".into(),
                arguments: String::new(),
            }))
            .await
            .unwrap();
        let Some(Update::ExtensionCommand { result, .. }) = case.updates.recv().await else {
            panic!("expected the extension command's result");
        };
        assert_eq!(result.unwrap_err(), message);
    })
    .await
    .unwrap();
}

/// The refresh commands the fake daemon received, in order.
fn refreshes(seen: &[ClientAction]) -> Vec<(CommandId, Command)> {
    seen.iter()
        .filter_map(|action| match action {
            ClientAction::SessionEnvironment(command) => {
                Some((command.id, command.command.clone()))
            }
            _ => None,
        })
        .collect()
}

fn refreshed_status(updates: &[Update]) -> Option<&str> {
    updates.iter().find_map(|update| match update {
        Update::EnvironmentRefreshed(message) => Some(message.as_str()),
        _ => None,
    })
}

fn error_status(updates: &[Update]) -> Option<&str> {
    updates.iter().find_map(|update| match update {
        Update::Error {
            message,
            draft: None,
        } => Some(message.as_str()),
        _ => None,
    })
}

#[tokio::test]
async fn env_compares_the_chats_snapshot_with_this_process_by_count() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = directory_case(false).await;
        let id = case.worker.attached.as_ref().unwrap().id;
        let store = EnvironmentStore::open(&case.worker.paths.state).unwrap();
        let report = |case: &mut DirectoryCase| {
            drain(&mut case.updates)
                .into_iter()
                .find_map(|update| match update {
                    Update::Environment(report) => Some(*report),
                    _ => None,
                })
                .expect("the report arrives")
        };

        // The chat is read again: another client bound it meanwhile.
        let snapshot = store.capture_current().unwrap();
        case.daemon.lock().unwrap().chats[1].0.environment = Some(snapshot);
        case.worker
            .handle(Action::ShowEnvironment(id))
            .await
            .unwrap();
        let shown = report(&mut case);
        assert_eq!(shown.session.environment, Some(snapshot));
        assert_eq!(
            shown.snapshot,
            SnapshotState::Loaded {
                variables: std::env::vars_os().count(),
                differing: 0,
            }
        );

        case.daemon.lock().unwrap().chats[1].0.environment = Some(EnvironmentId::new());
        case.worker
            .handle(Action::ShowEnvironment(id))
            .await
            .unwrap();
        assert_eq!(
            report(&mut case).snapshot,
            SnapshotState::Unusable(EnvironmentProblem::Missing)
        );

        case.daemon.lock().unwrap().chats[1].0.environment = None;
        case.worker
            .handle(Action::ShowEnvironment(id))
            .await
            .unwrap();
        assert_eq!(report(&mut case).snapshot, SnapshotState::NotBound);
        assert_eq!(case.snapshots(), 1, "a report writes no snapshot");
    })
    .await
    .unwrap();
}

fn move_action(chat: &Session, path: std::path::PathBuf) -> Action {
    Action::Move {
        session_id: chat.id,
        revision: chat.metadata_revision,
        path,
        draft: "/move my project".into(),
    }
}

#[tokio::test]
async fn moving_a_chat_keeps_its_snapshot_and_reopens_the_destination_under_normal_trust() {
    let mut case = directory_case(false).await;
    let mut chat = case.worker.attached.clone().unwrap();
    let snapshot = EnvironmentId::new();
    chat.environment = Some(snapshot);
    case.worker.attached = Some(chat.clone());
    case.daemon.lock().unwrap().chats[1].0 = chat.clone();
    let destination = case._directory.path().join("my project");
    std::fs::create_dir(&destination).unwrap();
    let link = case._directory.path().join("alias");
    std::os::unix::fs::symlink(&destination, &link).unwrap();
    let target = canonical(&destination);
    case.worker.handle(move_action(&chat, link)).await.unwrap();
    let updates = drain(&mut case.updates);
    let seen = drain_seen(&mut case.seen);
    assert!(
        matches!(&refreshes(&seen)[..], [(_,Command::RefreshSessionEnvironment {
        session_id, environment, expected_revision, cwd:Some(cwd),descendants:false
    })] if *session_id==chat.id && *environment==snapshot && *expected_revision==chat.metadata_revision && cwd==&target)
    );
    assert!(seen.iter().any(
        |action| matches!(action,ClientAction::GetProjectTrust{session_id} if *session_id==chat.id)
    ));
    assert!(
        !seen
            .iter()
            .any(|action| matches!(action, ClientAction::SetProjectTrust(_)))
    );
    let moved = shown(&updates).unwrap();
    assert_eq!(moved.id, chat.id);
    assert_eq!(moved.active_branch, chat.active_branch);
    assert_eq!(moved.environment, Some(snapshot));
    assert_eq!(moved.cwd, target);
    assert!(refreshed_status(&updates).unwrap().contains(&target));
    assert_eq!(case.snapshots(), 0);
    assert_eq!(case.daemon.lock().unwrap().chats[0].0, case.gone);
    assert!(case.worker.pending.is_none());
}

#[tokio::test]
async fn a_move_notice_waits_for_the_destinations_trust_question() {
    let mut case = directory_case(false).await;
    let mut chat = case.worker.attached.clone().unwrap();
    chat.environment = Some(EnvironmentId::new());
    case.worker.attached = Some(chat.clone());
    let destination = case._directory.path().to_owned();
    let target = canonical(&destination);
    let ServerResult::ProjectTrust(mut view) = quiet_trust(chat.id) else {
        unreachable!()
    };
    view.root.clone_from(&target);
    view.prompt = Some(TrustPromptReason::FirstSeen);
    view.folder.trusted = false;
    view.effective_trusted = false;
    let digest = view.manifest_digest.clone();
    {
        let mut daemon = case.daemon.lock().unwrap();
        daemon.chats[1].0 = chat.clone();
        daemon.waiting_trust = Some(*view);
        daemon.live_run = true;
    }
    case.worker
        .handle(move_action(&chat, destination))
        .await
        .unwrap();
    let updates = drain(&mut case.updates);
    assert!(
        updates
            .iter()
            .any(|update| matches!(update, Update::TrustQuestion { .. }))
    );
    assert!(shown(&updates).is_none() && refreshed_status(&updates).is_none());
    case.worker
        .handle(Action::TrustCancel {
            session_id: chat.id,
            digest,
        })
        .await
        .unwrap();
    let updates = drain(&mut case.updates);
    assert_eq!(shown(&updates).unwrap().cwd, target);
    let message = refreshed_status(&updates).expect("move confirmation after trust");
    assert!(message.contains(&target) && message.contains("current turn"));
    assert!(
        !drain_seen(&mut case.seen)
            .iter()
            .any(|a| matches!(a, ClientAction::SetProjectTrust(_)))
    );
    case.worker.attach(chat.id).await.unwrap();
    assert!(refreshed_status(&drain(&mut case.updates)).is_none());
}

#[tokio::test]
async fn a_move_cannot_redirect_an_agent_out_of_its_assigned_workspace() {
    let mut case = directory_case(false).await;
    let mut chat = case.worker.attached.clone().unwrap();
    chat.parent_id = Some(case.gone.id);
    chat.root_id = case.gone.id;
    chat.environment = Some(EnvironmentId::new());
    case.worker.attached = Some(chat.clone());
    case.worker
        .handle(move_action(&chat, case._directory.path().to_owned()))
        .await
        .unwrap();
    assert!(
        matches!(&drain(&mut case.updates)[..], [Update::Error {message,draft:Some(draft)}] if message.contains("agent") && draft=="/move my project")
    );
    assert!(drain_seen(&mut case.seen).is_empty());
    assert_eq!(case.worker.attached, Some(chat));
}

#[tokio::test]
async fn moving_to_the_same_or_an_unusable_directory_writes_nothing() {
    let mut case = directory_case(false).await;
    let chat = case.worker.attached.clone().unwrap();
    let file = case._directory.path().join("file");
    std::fs::write(&file, "data").unwrap();
    case.worker
        .handle(move_action(&chat, case.here.clone().into()))
        .await
        .unwrap();
    assert!(
        matches!(&drain(&mut case.updates)[..], [Update::MoveUnchanged(text)] if text.contains("already"))
    );
    for path in [file, case._directory.path().join("not here")] {
        case.worker.handle(move_action(&chat, path)).await.unwrap();
        let updates = drain(&mut case.updates);
        assert!(matches!(updates.first(), Some(Update::Error { .. })));
    }
    assert!(drain_seen(&mut case.seen).is_empty());
    assert_eq!(case.worker.attached, Some(chat));
}

#[tokio::test]
async fn move_does_not_replace_a_newer_binding_or_discard_the_old_snapshot() {
    let mut case = directory_case(false).await;
    let mut chat = case.worker.attached.clone().unwrap();
    let store = EnvironmentStore::open(&case.worker.paths.state).unwrap();
    let snapshot = store.capture_current().unwrap();
    chat.environment = Some(snapshot);
    case.worker.attached = Some(chat.clone());
    case.daemon
        .lock()
        .unwrap()
        .refusals
        .push_back(ProtocolError::new(ErrorCode::Conflict, "chat changed"));
    case.worker
        .handle(move_action(&chat, case._directory.path().to_owned()))
        .await
        .unwrap();
    let updates = drain(&mut case.updates);
    assert!(
        matches!(updates.last(),Some(Update::Error {draft:Some(text),..}) if text=="/move my project")
    );
    assert_eq!(refreshes(&drain_seen(&mut case.seen)).len(), 1);
    assert!(store.load(snapshot).is_ok());
    assert_eq!(case.worker.attached, Some(chat));
    assert!(case.worker.pending.is_none());
}

#[tokio::test]
async fn env_refresh_binds_this_processs_environment_and_says_when_it_applies() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (live_run, descendants, expected) in [
            (
                false,
                0,
                "Environment refreshed (revision 2). It applies from the next turn.",
            ),
            (
                true,
                2,
                "Environment refreshed (revision 2). It applies after the current turn. Also updated 2 agent(s).",
            ),
        ] {
            let mut case = directory_case(false).await;
            let chat = case.worker.attached.clone().unwrap();
            {
                let mut daemon = case.daemon.lock().unwrap();
                daemon.live_run = live_run;
                daemon.descendants = (0..descendants).map(|_| SessionId::new()).collect();
            }
            case.worker
                .handle(Action::RefreshEnvironment(chat.id))
                .await
                .unwrap();
            let updates = drain(&mut case.updates);
            let seen = drain_seen(&mut case.seen);
            assert!(
                matches!(seen.first(), Some(ClientAction::GetSession { session_id }) if *session_id == chat.id),
                "the chat is read for its revision first"
            );
            let [
                (
                    _,
                    Command::RefreshSessionEnvironment {
                        session_id,
                        expected_revision: 1,
                        environment,
                        cwd: None,
                        descendants: true,
                    },
                ),
            ] = &refreshes(&seen)[..]
            else {
                panic!("expected one refresh: {seen:?}");
            };
            assert_eq!(*session_id, chat.id);
            let store = EnvironmentStore::open(&case.worker.paths.state).unwrap();
            assert_eq!(
                store.load(*environment).unwrap().len(),
                std::env::vars_os().count(),
                "the snapshot is this process's environment"
            );
            assert_eq!(refreshed_status(&updates), Some(expected));
            assert!(updates.iter().any(|update| matches!(update,
                Update::Session(session) if session.environment == Some(*environment))));
            assert_eq!(
                case.worker.attached.as_ref().unwrap().environment,
                Some(*environment)
            );
            assert!(case.worker.pending.is_none());
            assert_eq!(case.snapshots(), 1);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refused_refresh_deletes_its_snapshot_and_says_why() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let unusable_shell = ProtocolError::new(
            ErrorCode::InvalidRequest,
            "the new environment's SHELL is not an existing absolute file; the environment was not refreshed",
        )
        .with_detail(ErrorDetail::EnvironmentUnavailable {
            session_id: SessionId::new(),
            environment: Some(EnvironmentId::new()),
            problem: EnvironmentProblem::InvalidShell,
        });
        for (refusal, expected) in [
            (unusable_shell, environment::INVALID_SHELL),
            (
                ProtocolError::new(
                    ErrorCode::Conflict,
                    "conflict: restore this chat before refreshing its environment",
                ),
                "restore this chat before refreshing its environment",
            ),
            (
                ProtocolError::new(ErrorCode::NotFound, "session not found"),
                "session not found",
            ),
        ] {
            let mut case = directory_case(false).await;
            let id = case.worker.attached.as_ref().unwrap().id;
            case.daemon.lock().unwrap().refusals.push_back(refusal);
            case.worker
                .handle(Action::RefreshEnvironment(id))
                .await
                .unwrap();
            let updates = drain(&mut case.updates);
            assert_eq!(error_status(&updates), Some(expected));
            assert!(refreshed_status(&updates).is_none());
            assert_eq!(refreshes(&drain_seen(&mut case.seen)).len(), 1);
            assert_eq!(case.snapshots(), 0, "the refused snapshot is deleted");
            assert!(case.worker.pending.is_none());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refresh_meeting_a_changed_chat_reads_it_again_once() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let stale = |current| {
            ProtocolError::new(
                ErrorCode::Conflict,
                format!("conflict: expected revision 1, current revision is {current}"),
            )
        };
        // One conflict: the chat is read again and the same snapshot sent
        // in a new command.
        let mut case = directory_case(false).await;
        let id = case.worker.attached.as_ref().unwrap().id;
        case.daemon.lock().unwrap().refusals.push_back(stale(2));
        case.worker
            .handle(Action::RefreshEnvironment(id))
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        let seen = drain_seen(&mut case.seen);
        let sent = refreshes(&seen);
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0].0, sent[1].0, "a refused command is not replayed");
        let snapshot = |command: &Command| match command {
            Command::RefreshSessionEnvironment { environment, .. } => *environment,
            _ => panic!("expected a refresh"),
        };
        assert_eq!(snapshot(&sent[0].1), snapshot(&sent[1].1));
        let reads = seen
            .iter()
            .filter(|action| matches!(action, ClientAction::GetSession { .. }))
            .count();
        assert_eq!(reads, 2);
        assert_eq!(
            refreshed_status(&updates),
            Some("Environment refreshed (revision 2). It applies from the next turn.")
        );
        assert_eq!(case.snapshots(), 1);

        // A second conflict is final.
        let mut case = directory_case(false).await;
        let id = case.worker.attached.as_ref().unwrap().id;
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .extend([stale(2), stale(3)]);
        case.worker
            .handle(Action::RefreshEnvironment(id))
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert_eq!(error_status(&updates), Some(environment::CHAT_CHANGED));
        assert_eq!(refreshes(&drain_seen(&mut case.seen)).len(), 2);
        assert_eq!(case.snapshots(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refresh_whose_outcome_is_unknown_is_sent_again_and_keeps_its_snapshot() {
    tokio::time::timeout(Duration::from_secs(10), async {
        // The daemon commits the refresh and its reply is lost: the same
        // command goes again and its receipt comes back.
        let mut case = directory_case(false).await;
        let id = case.worker.attached.as_ref().unwrap().id;
        case.daemon.lock().unwrap().hang_ups = 1;
        case.worker
            .handle(Action::RefreshEnvironment(id))
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert!(refreshed_status(&updates).is_none());
        assert!(updates.iter().any(|update| matches!(update,
            Update::Status(status) if status.ends_with("Command receipt pending; reconnecting."))));
        assert!(case.worker.pending.is_some());
        case.worker.finish_pending().await.unwrap();
        let updates = drain(&mut case.updates);
        assert!(refreshed_status(&updates).is_some());
        let sent = refreshes(&drain_seen(&mut case.seen));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, sent[1].0, "the same command is sent again");
        assert_eq!(case.snapshots(), 1);

        // A daemon on another build cannot read the retry, which says
        // nothing about the first attempt.
        let mut case = directory_case(false).await;
        let id = case.worker.attached.as_ref().unwrap().id;
        case.daemon.lock().unwrap().hang_ups = 1;
        case.worker
            .handle(Action::RefreshEnvironment(id))
            .await
            .unwrap();
        let unread = ProtocolError::new(
            ErrorCode::VersionMismatch,
            "protocol 5 is unsupported; daemon uses 6; upgrade client/daemon together",
        );
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(unread.clone());
        case.worker.finish_pending().await.unwrap();
        let updates = drain(&mut case.updates);
        let message = error_status(&updates).expect("the outcome is reported");
        assert!(message.contains(&unread.message), "{message}");
        assert!(message.contains("The refresh may have committed"), "{message}");
        assert!(case.worker.pending.is_none());
        assert_eq!(case.snapshots(), 1, "the chat may be bound to it");

        // The same refusal before any lost reply is definite.
        let mut case = directory_case(false).await;
        let id = case.worker.attached.as_ref().unwrap().id;
        case.daemon.lock().unwrap().refusals.push_back(unread);
        case.worker
            .handle(Action::RefreshEnvironment(id))
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert!(!error_status(&updates).unwrap().contains("may have committed"));
        assert_eq!(case.snapshots(), 0);

        // An internal error never shows that nothing was committed.
        let mut case = directory_case(false).await;
        let id = case.worker.attached.as_ref().unwrap().id;
        case.daemon
            .lock()
            .unwrap()
            .refusals
            .push_back(ProtocolError::new(ErrorCode::Internal, "storage failed"));
        case.worker
            .handle(Action::RefreshEnvironment(id))
            .await
            .unwrap();
        let updates = drain(&mut case.updates);
        assert_eq!(
            error_status(&updates),
            Some("storage failed. The refresh may have committed; check /env before refreshing again.")
        );
        assert_eq!(case.snapshots(), 1);
    })
    .await
    .unwrap();
}

/// The owner's incident on December 11, 2026: an automatic update stopped
/// the daemon while a chat was open, and the chat printed `No such file or
/// directory (os error 2)`. A prompt sent while the daemon drains, and
/// while no daemon listens, stays pending with the service's state in the
/// progress row, and the same command goes to the daemon that starts next.
/// Writes the records of a user service updating the daemon to build
/// `1e0240e8`, as the service writes them before it stops the daemon.
pub(crate) fn record_update(paths: &RuntimePaths) {
    let service = paths.config.join("service");
    std::fs::create_dir_all(&service).unwrap();
    let digest = "b3eb849f5e13ec24cda96b188bc5336383677b16ea47004a5307f33457dbc899";
    std::fs::write(
        service.join("owner.json"),
        serde_json::json!({
            "current": {"installed": true, "enabled": true, "inhibited": false},
            "pending": "stopping",
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        service.join("update.json"),
        serde_json::json!({
            "candidate": {"executable": service.join("bin").join(digest).join("quip")},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        paths.config.join(format!("source-update-{digest}.rev")),
        "1e0240e8bf3d5156d7f26d8d4d7cbfc599012a06\n",
    )
    .unwrap();
}

#[tokio::test]
async fn a_prompt_sent_during_an_update_waits_for_the_next_daemon() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        record_update(&paths);
        let (session, branch) = session();
        let pending = prompt_pending(
            session.clone(),
            branch.clone(),
            &"during the update".into(),
            None,
            None,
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
        let socket = paths.socket();
        let (gone_tx, gone_rx) = oneshot::channel();
        let (back_tx, back_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            // The old daemon drains to stop, refusing the turn, and goes.
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let first = read_request(&mut stream).await;
            assert!(
                matches!(&first.action, ClientAction::StartTurn(command) if **command == *expected)
            );
            reply_result(
                &mut stream,
                &first,
                Err(ProtocolError::new(
                    ErrorCode::Busy,
                    SHUTDOWN_ADMISSION_CLOSED,
                )),
            )
            .await;
            drop(stream);
            drop(listener);
            std::fs::remove_file(&socket).unwrap();
            gone_tx.send(()).unwrap();
            // The next daemon takes the same command.
            back_rx.await.unwrap();
            let listener = UnixListener::bind(&socket).unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let retry = read_request(&mut stream).await;
            let ClientAction::StartTurn(command) = &retry.action else {
                panic!("expected the same turn again");
            };
            assert_eq!(**command, *expected);
            let run = Run {
                id: run_id,
                session_id: session.id,
                branch_id: branch.id,
                epoch: 1,
                state: RunState::Running,
                reason: None,
                pause_requested: false,
                pause_reason: None,
                final_response: None,
                attempt_started_at: None,
                model_retry: None,
            };
            reply(
                &mut stream,
                &retry,
                command_receipt(command, CommandResult::Run(run)),
            )
            .await;
        });
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(32);
        worker.updates = updates;
        worker.pending = Some(pending);

        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some());
        let Some(Update::Connection(Some(draining))) = rx.recv().await else {
            panic!("expected the connection state");
        };
        assert!(draining.draining);
        assert_eq!(draining.label(), "Updating Quip to 1e0240e8");

        gone_rx.await.unwrap();
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some());
        let Some(Update::Connection(Some(gone))) = rx.recv().await else {
            panic!("expected the connection state");
        };
        assert!(!gone.draining);
        assert_eq!(gone.since_ms, draining.since_ms);
        // Attempts wait with a growing delay instead of failing anew.
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some());
        assert!(rx.try_recv().is_err(), "no error while the daemon is away");

        back_tx.send(()).unwrap();
        while worker.pending.is_some() {
            tokio::time::sleep(Duration::from_millis(50)).await;
            worker.finish_pending().await.unwrap();
        }
        assert_eq!(worker.run.as_ref().unwrap().id, run_id);
        let updates = drain(&mut rx);
        assert!(
            updates
                .iter()
                .any(|update| matches!(update, Update::Connection(None))),
            "the outage ends with the first answer"
        );
        assert!(
            !updates
                .iter()
                .any(|update| matches!(update, Update::Error { .. })),
            "no error is shown"
        );
        server.await.unwrap();
    })
    .await
    .expect("the prompt must reach the next daemon");
}

#[tokio::test]
async fn a_newer_daemon_requests_a_client_upgrade_and_returns_the_unsent_draft() {
    let (_directory, paths, _listener) = fixture();
    let (session, _) = session();
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.attached = Some(session.clone());
    let refusal = ProtocolError::new(
        ErrorCode::VersionMismatch,
        format!(
            "protocol 3 is unsupported; daemon uses 9; upgrade client/daemon together{}",
            quip_runtime::NEWER_DAEMON_HINT
        ),
    );
    worker
        .error(refusal.clone().into(), Some("draft".into()))
        .await;
    assert!(
        matches!(rx.recv().await, Some(Update::Upgrade { draft: Some(text) }) if text=="draft")
    );
    let mut ordinary = refusal;
    ordinary.code = ErrorCode::InvalidRequest;
    worker.error(ordinary.into(), None).await;
    assert!(matches!(rx.recv().await, Some(Update::Error { .. })));
}

/// What the status line, a reply or an error says in `update`, if anything.
fn said(update: &Update) -> Option<&str> {
    match update {
        Update::Error { message, .. } => Some(message),
        Update::Status(message) => Some(message),
        Update::Capacity {
            status: Err(message),
            ..
        } => Some(message),
        Update::ChatModels {
            error: Some(message),
            ..
        } => Some(message),
        _ => None,
    }
}

/// What a worker attached to `session` emits for `actions` while no daemon
/// listens at its socket and the records say an update is installing, and
/// whether a prompt still waits to be sent. The terminal sends these when
/// the user presses Enter.
pub(crate) async fn during_an_update(
    paths: RuntimePaths,
    session: Session,
    branch: Branch,
    actions: Vec<Action>,
) -> (Vec<Update>, bool) {
    record_update(&paths);
    let _ = std::fs::remove_file(paths.socket());
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(64);
    worker.updates = updates;
    worker.attached = Some(session);
    worker.branch = Some(branch);
    for action in actions {
        if let Err(error) = worker.handle(action).await
            && !worker.connection_failed(&error).await
        {
            worker.error(error, None).await;
        }
    }
    (drain(&mut rx), worker.pending.is_some())
}

/// The owner's report after the first fix: pressing Enter during an update
/// sent the background capacity read the terminal makes, and its
/// connection error reached the status line above the update's progress
/// row. Background reads now say nothing while the daemon is away; reads
/// the user asked for name the service's state.
#[tokio::test]
async fn reads_during_an_update_name_the_update_instead_of_the_connection_error() {
    let (_directory, paths, listener) = fixture();
    drop(listener);
    let (session, branch) = session();
    let away = "Updating Quip to 1e0240e8… Try again when the daemon is back.";
    let (updates, pending) = during_an_update(
        paths,
        session.clone(),
        branch.clone(),
        vec![
            Action::ReadChatModels(session.id),
            Action::CapacityCheck,
            Action::Capacity(CapacityCommand::Status),
            Action::Submit {
                review: None,
                check_goal: None,
                session,
                branch,
                text: "during the update".into(),
                attachments: Vec::new(),
                supersede: None,
                from_queue: None,
            },
            Action::CapacityCheck,
        ],
    )
    .await;
    assert!(pending, "the prompt waits for the next daemon");
    let states: Vec<_> = updates
        .iter()
        .filter_map(|update| match update {
            Update::Connection(Some(view)) => Some(view.label()),
            _ => None,
        })
        .collect();
    assert_eq!(states, ["Updating Quip to 1e0240e8"]);
    let said: Vec<_> = updates.iter().filter_map(said).collect();
    // The chat model read and the probe status the user opened, in order;
    // neither background capacity read says anything.
    assert_eq!(said, [away, away]);
    assert!(updates.iter().any(|update| matches!(
        update,
        Update::Capacity {
            status: Err(_),
            requested: true,
            ..
        }
    )));
    assert!(
        !updates
            .iter()
            .any(|update| matches!(update, Update::Error { .. } | Update::Status(_))),
        "no error and no status line"
    );
}

/// A request on a connection of its own, as extension commands and
/// resource reads make, names the service's state too; a daemon nobody
/// starts keeps the error, with what to do.
#[tokio::test]
async fn side_requests_name_the_update_and_a_stopped_service_says_what_to_do() {
    let (_directory, paths, listener) = fixture();
    drop(listener);
    std::fs::remove_file(paths.socket()).unwrap();
    let missing = || {
        TuiError::Runtime(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "could not connect to the Quip daemon at /x/daemon.sock: No such file or directory (os error 2)",
        )))
    };
    let draining = TuiError::Runtime(RuntimeError::Remote(ProtocolError::new(
        ErrorCode::Busy,
        SHUTDOWN_ADMISSION_CLOSED,
    )));
    assert_eq!(
        away_from_tui(&paths, &TuiError::Message("other".into())),
        None
    );
    // No service: the error and the foreground daemon to start.
    assert_eq!(
        away_from_tui(&paths, &missing()).unwrap(),
        "could not connect to the Quip daemon at /x/daemon.sock: No such file or directory (os error 2); start `quip daemon run --endpoint <chat-completions-url>` first."
    );
    // A draining daemon is restarting, whatever the records say.
    assert_eq!(
        away_from_tui(&paths, &draining).unwrap(),
        "Restarting the daemon… Try again when the daemon is back."
    );
    record_update(&paths);
    assert_eq!(
        away_from_tui(&paths, &missing()).unwrap(),
        "Updating Quip to 1e0240e8… Try again when the daemon is back."
    );
}

#[tokio::test]
async fn an_active_goal_refusal_releases_the_command_slot_instead_of_reconnecting() {
    let (_directory, paths, listener) = fixture();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let request = read_request(&mut stream).await;
        assert!(matches!(request.action, ClientAction::ResumeTurn(_)));
        reply_result(
            &mut stream,
            &request,
            Err(ProtocolError::new(
                ErrorCode::Busy,
                "busy: this chat has an active goal; use its goal controls",
            )),
        )
        .await;
    });
    let mut worker = worker(paths);
    let (updates, mut received) = mpsc::channel(8);
    worker.updates = updates;
    worker.pending = Some(Pending {
        action: ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
            run_id: RunId::new(),
            expected_epoch: 2,
        }))),
        after: After::RunControl,
    });
    let result = worker.finish_pending().await;
    assert!(
        worker.pending.is_none(),
        "goal ownership is a definitive refusal"
    );
    result.unwrap();
    assert!(
        matches!(received.try_recv(), Ok(Update::Error {message, ..}) if message.contains("/goal resume"))
    );
    server.await.unwrap();
}

#[tokio::test]
async fn restored_literals_skip_template_and_skill_lookup_on_send_and_requeue() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for text in ["/skill:fixture go", "/review file"] {
            let (sent, _) = expand_twice_then_send(
                |session, branch| Action::Submit {
                    review: None,
                    check_goal: None,
                    session,
                    branch,
                    text: text.into(),
                    attachments: Vec::new(),
                    from_queue: Some(QueuedText::Literal),
                    supersede: None,
                },
                text,
                Vec::new(),
                Duration::ZERO,
            )
            .await;
            assert_eq!(turn_text(sent), text);
            let (sent, _) = expand_twice_then_send(
                |session, branch| Action::QueueInput {
                    session_id: session.id,
                    branch_id: branch.id,
                    target: QueueTarget::Run(RunLease {
                        run_id: RunId::new(),
                        epoch: 1,
                    }),
                    kind: QueuedInputKind::FollowUp,
                    literal: true,
                    text: text.into(),
                    attachments: Vec::new(),
                },
                text,
                Vec::new(),
                Duration::ZERO,
            )
            .await;
            assert_eq!(queued(sent), (text.into(), None));
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn anonymous_open_uses_the_original_socket_and_never_retries_a_lost_upload() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let mut app = worker(paths);
        let (old, source) = session();
        app.attached = Some(old);
        let (tx, mut rx) = mpsc::channel(32);
        app.updates = tx;
        let expected = source.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let open = read_request(&mut stream).await;
            let ClientAction::OpenAnonymous { request, source, .. } = &open.action else {
                panic!("missing anonymous open")
            };
            assert_eq!(source.as_ref(), Some(&expected));
            let Command::CreateSession { id, branch_id, environment: None, .. } = request.command else {
                panic!("expected creation without a stored environment")
            };
            let (mut chat, mut branch) = session();
            chat.id = id;
            chat.root_id = id;
            chat.active_branch = branch_id;
            branch.id = branch_id;
            branch.session_id = id;
            reply(&mut stream, &open, ServerResult::Command(Box::new(CommandOutcome {
                command_id: request.id, first_event: 1, last_event: 1,
                result: CommandResult::Session(chat.clone()),
            }))).await;
            let bound = read_request(&mut stream).await;
            assert!(matches!(bound.action, ClientAction::BindSession { session_id } if session_id == id));
            reply(&mut stream, &bound, ServerResult::BoundSession { session: chat, ephemeral: true }).await;
            answer_trust(&mut stream, id).await;
            for _ in 0..6 {
                let read = read_request(&mut stream).await;
                let response = match &read.action {
                    ClientAction::GetBranch { .. } => ServerResult::Branch(branch.clone()),
                    ClientAction::ReadBranch { .. } => ServerResult::Nodes(Vec::new()),
                    ClientAction::GetActiveRun { .. } => ServerResult::ActiveRun(None),
                    ClientAction::GetChatModels { .. } => ServerResult::ChatModels(launch_chat_models(id, 3)),
                    ClientAction::GetSessionResources { .. } => ServerResult::SessionResources(Default::default()),
                    ClientAction::GetQueuedInputs { .. } => ServerResult::QueuedInputs(Vec::new()),
                    _ => panic!("unexpected read while opening anonymous chat"),
                };
                reply(&mut stream, &read, response).await;
            }
            let upload = read_request(&mut stream).await;
            assert!(matches!(upload.action, ClientAction::StoreTextBlob { .. }));
            drop(stream);
            assert!(tokio::time::timeout(Duration::from_millis(150), listener.accept()).await.is_err());
        });
        app.handle(Action::Anonymous { cwd: "/".into(), source: Some(source) }).await.unwrap();
        let id = app.anonymous.unwrap();
        assert_eq!(app.private_scope, Some(id));
        assert_eq!(app.attached.as_ref().unwrap().id, id);
        assert!(matches!(rx.try_recv(), Ok(Update::AnonymousOpened(owner)) if owner == id));
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(
            |update| matches!(update, Update::Attached { ephemeral: true, session, .. } if session.id == id)
        ));
        let upload = ClientAction::StoreTextBlob { base64: "Zml4dHVyZQ==".into() };
        assert!(app.ask(upload.clone()).await.is_err());
        assert!(app.client.is_none());
        assert!(app.ask(upload).await.is_err());
        assert!(app.ask(ClientAction::BindSession { session_id: id }).await.is_err());
        assert!(app.pending.is_none() && app.pending_attach.is_none());
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn anonymous_lost_open_cannot_replay_and_refusal_preserves_the_previous_binding() {
    for refuse in [false, true] {
        let (_directory, paths, listener) = fixture();
        let (old, _) = session();
        let mut app = worker(paths);
        app.attached = Some(old.clone());
        let (tx, mut rx) = mpsc::channel(4);
        app.updates = tx;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let open = read_request(&mut stream).await;
            assert!(matches!(
                open.action,
                ClientAction::OpenAnonymous { source: None, .. }
            ));
            if refuse {
                reply_result(
                    &mut stream,
                    &open,
                    Err(ProtocolError::new(ErrorCode::Conflict, "source changed")),
                )
                .await;
            }
        });
        app.handle(Action::Anonymous {
            cwd: "/".into(),
            source: None,
        })
        .await
        .unwrap();
        server.await.unwrap();
        assert!(app.pending.is_none() && app.pending_attach.is_none());
        if refuse {
            assert!(app.anonymous.is_none() && app.client.is_some());
            assert_eq!(app.attached, Some(old));
            assert!(matches!(
                rx.try_recv(),
                Ok(Update::Error { draft: None, .. })
            ));
        } else {
            assert!(app.anonymous.is_some() && app.client.is_none());
            assert!(
                app.ask(ClientAction::GetActiveRun { session_id: old.id })
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn ssh_reconnect_binds_the_same_chat_and_preserves_uploads_and_receipts() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let (mut chat, branch) = session();
        chat.cwd = "/remote-only/unavailable-here".into();
        let mut worker = worker(paths);
        assert!(worker.directory_ready(&mut chat).await);
        worker.attached = Some(chat.clone());
        let document = Attachment::text("notes.txt".into(), "test document".into());
        let image_bytes = b"\x89PNG\r\n\x1a\nfixture";
        let image = Attachment::image("local.png".into(), image_bytes.to_vec()).unwrap();
        let prompt = UserPrompt::new("compare".into(), vec![document.clone(), image.clone()]);
        worker.pending = Some(prompt_pending(chat.clone(), branch.clone(), &prompt, None, None, None).unwrap());
        let server = tokio::spawn(async move {
            let mut original = None;
            for turn in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let bind = read_request(&mut stream).await;
                assert!(matches!(bind.action, ClientAction::BindSession { session_id } if session_id == chat.id));
                reply(&mut stream, &bind, ServerResult::BoundSession { session: chat.clone(), ephemeral: false }).await;
                if turn == 0 {
                    let text = read_request(&mut stream).await;
                    assert!(matches!(&text.action, ClientAction::StoreTextBlob { base64 } if *base64 == base64::engine::general_purpose::STANDARD.encode("test document")));
                    reply(&mut stream, &text, ServerResult::StoredBlob(document.item.source.clone())).await;
                    let picture = read_request(&mut stream).await;
                    assert!(matches!(&picture.action, ClientAction::StoreImageBlob { base64 } if *base64 == base64::engine::general_purpose::STANDARD.encode(image_bytes)));
                    reply(&mut stream, &picture, ServerResult::StoredBlob(image.item.source.clone())).await;
                }
                let request = read_request(&mut stream).await;
                let ClientAction::StartTurn(command) = &request.action else { panic!("expected one durable turn") };
                if turn == 0 {
                    original = Some(command.clone());
                    continue;
                }
                assert_eq!(original.as_ref(), Some(command));
                let Command::BeginTurn { id, .. } = command.command else { panic!("expected a begin turn") };
                reply(&mut stream, &request, ServerResult::Command(Box::new(CommandOutcome {
                    command_id: command.id, first_event: 1, last_event: 2,
                    result: CommandResult::Run(Run {
                        id, session_id: chat.id, branch_id: branch.id, epoch: 1, state: RunState::Running,
                        reason: None, pause_requested: false, pause_reason: None, final_response: None,
                        attempt_started_at: None, model_retry: None,
                    }),
                }))).await;
                // Drop the refresh after the receipt. The turn is no
                // longer pending, even if the next read needs a reconnect.
                let refresh = read_request(&mut stream).await;
                assert!(matches!(refresh.action, ClientAction::GetSession { session_id } if session_id == chat.id));
            }
        });
        // Each acknowledged file yields to the worker loop before the
        // next upload. Lose the connection on the turn itself.
        for _ in 0..2 {
            assert!(matches!(worker.pending.as_ref().map(|p| &p.after), Some(After::Upload { .. })));
            worker.finish_pending().await.unwrap();
            assert!(worker.link.connection().is_none());
        }
        assert!(matches!(worker.pending.as_ref().map(|p| &p.after), Some(After::Submit { .. })));
        worker.finish_pending().await.unwrap();
        assert!(worker.link.connection().is_some());
        assert!(worker.pending.is_some());
        while worker.link.hold().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let dropped = worker.finish_pending().await.unwrap_err();
        assert!(worker.is_outage(&dropped));
        assert!(worker.pending.is_none());
        assert!(worker.link.connection().is_none());
        assert!(worker.run.is_some());
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn a_stale_private_refresh_cannot_capture_a_snapshot() {
    let (_directory, paths, _listener) = fixture();
    let mut worker = worker(paths);
    let (updates, mut received) = mpsc::channel(8);
    worker.updates = updates;
    let (chat, _) = session();
    worker.private_scope = Some(chat.id);
    worker.attached = Some(chat.clone());
    for id in [chat.id, SessionId::new()] {
        worker.handle(Action::RefreshEnvironment(id)).await.unwrap();
        assert!(matches!(received.try_recv(), Ok(Update::Error { .. })));
    }
    assert!(!worker.paths.state.join("environments").exists());
    assert!(worker.client.is_none());
}

#[tokio::test]
async fn ssh_rejects_local_environment_capture() {
    let (_directory, mut paths, _listener) = fixture();
    paths.remote = true;
    let mut worker = worker(paths);
    let (updates, mut received) = mpsc::channel(8);
    worker.updates = updates;
    let (chat, _) = session();
    for action in [
        Action::Anonymous {
            cwd: worker.paths.state.clone(),
            source: None,
        },
        Action::New {
            cwd: worker.paths.state.clone(),
            prompt: None,
        },
        Action::RefreshEnvironment(chat.id),
        Action::ShowEnvironment(chat.id),
        Action::Move {
            session_id: chat.id,
            revision: chat.metadata_revision,
            path: worker.paths.state.clone(),
            draft: "/move".into(),
        },
    ] {
        worker.handle(action).await.unwrap();
        assert!(matches!(received.try_recv(), Ok(Update::Error { .. })));
    }
    assert!(!worker.paths.state.join("environments").exists());
    assert!(worker.client.is_none());
}

#[tokio::test]
async fn ssh_retries_the_picker_even_before_a_chat_is_attached() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let mut first = BufReader::new(first);
            assert!(matches!(
                read_request(&mut first).await.action,
                ClientAction::ListSessionPage { .. }
            ));
            drop(first);
            let (second, _) = listener.accept().await.unwrap();
            let mut second = BufReader::new(second);
            let query = read_request(&mut second).await;
            assert!(matches!(query.action, ClientAction::ListSessionPage { .. }));
            reply(&mut second, &query, ServerResult::Sessions(Vec::new())).await;
        });
        let mut worker = worker(paths);
        let error = worker.picker().await.unwrap_err();
        assert!(worker.connection_failed(&error).await);
        assert!(worker.link.retry_picker);
        while worker.link.hold().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        worker.refresh().await.unwrap();
        assert!(!worker.link.retry_picker);
        assert!(worker.link.connection().is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn fresh_only_defers_a_blank_local_launch_without_an_explicit_identity() {
    let mode = |ephemeral, initial_prompt| LaunchMode::New {
        ephemeral,
        cwd: "/".into(),
        initial_prompt,
    };
    let setup = PreparedSetup::default();
    assert!(
        fresh::State::launch(&mode(false, None), &setup, false)
            .id
            .is_some()
    );
    for other in [
        mode(true, None),
        mode(false, Some(UserPrompt::from("hello"))),
        LaunchMode::Resume {
            session: None,
            initial_prompt: None,
        },
        LaunchMode::Continue {
            cwd: "/".into(),
            initial_prompt: None,
        },
    ] {
        assert!(fresh::State::launch(&other, &setup, false).id.is_none());
    }
    let named = PreparedSetup {
        name: Some("named".into()),
        ..Default::default()
    };
    assert!(
        fresh::State::launch(&mode(false, None), &named, false)
            .id
            .is_some()
    );
    let reserved = PreparedSetup {
        initial_id: Some(SessionId::new()),
        ..named
    };
    assert!(
        fresh::State::launch(&mode(false, None), &reserved, false)
            .id
            .is_none()
    );
    assert!(
        fresh::State::launch(&mode(false, None), &setup, true)
            .id
            .is_none()
    );
}

#[tokio::test]
async fn fresh_launch_opens_in_memory_and_first_save_uses_a_different_connection() {
    tokio::time::timeout(Duration::from_secs(5),async {
        let (_dir,paths,listener)=fixture();
        let mode=LaunchMode::New{ephemeral:false,cwd:"/".into(),initial_prompt:None};
        let (_actions,receiver)=mpsc::channel(4);
        let (updates,_rx)=mpsc::channel(8);
        let client=tokio::spawn(work(paths.clone(),Launch{mode,setup:PreparedSetup{name:Some("Initial name".into()),..Default::default()},warnings:Vec::new()},receiver,updates));
        let mut stream=BufReader::new(listener.accept().await.unwrap().0);
        let open=read_request(&mut stream).await;
        let ClientAction::OpenEphemeral{request,..}=open.action else {panic!("expected an in-memory launch")};
        let Command::CreateSession{environment:None,name,..}=request.command else {panic!("expected no environment file")};
        assert_eq!(name,"Initial name");
        client.abort();
        let _=client.await;
        let (mut app, mut rx, mut original) = first_prompt_fixture(paths, &listener).await;
        let (draft, creation) = app.opened.unwrap();
        app.attached.as_mut().unwrap().name = "Draft title".into();
        let target = SessionId::new();
        let serve = async {
            answer_trust(&mut original, draft).await;
            release_first(&mut rx, target, UserPrompt::from("check"), false).await;
            let mut durable = BufReader::new(listener.accept().await.unwrap().0);
            let save = read_request(&mut durable).await;
            let ClientAction::StartFirstTurn(first) = save.action else {
                panic!("expected a single request on a separate connection")
            };
            assert_eq!((first.draft,first.creation), (draft,creation));
            assert!(matches!(first.create, Command::CreateSession {id, ref name, environment:Some(_),..}
                if id==target && name=="Draft title"));
            assert!(matches!(first.turn.command,Command::BeginTurn{session_id, ..} if session_id==target));
        };
        let (result, ()) = tokio::join!(app.handle(prepare_first(draft,target)), serve);
        result.unwrap();
        assert!(app.pending.is_some() && app.client.is_some());
        assert_eq!(app.opened, Some((draft, creation)));
    }).await.unwrap();
}

#[tokio::test]
async fn first_prompt_requires_the_acknowledged_model_revision_and_never_reapplies_it() {
    let (_dir, paths, listener) = fixture();
    let (mut app, mut rx, mut original) = first_prompt_fixture(paths, &listener).await;
    let draft = app.fresh.id.unwrap();
    let target = SessionId::new();
    let change = ChatModelChange::Context(Some(262_144));
    let set = ChatModelUpdate {
        session_id: draft,
        expected_revision: 7,
        change: change.clone(),
    };
    let acknowledge = async {
        let request = read_request(&mut original).await;
        assert!(matches!(&request.action, ClientAction::SetChatModels(update) if update == &set));
        let mut state = launch_chat_models(draft, 8);
        state.preferences.context_tokens = Some(262_144);
        reply(&mut original, &request, ServerResult::ChatModels(state)).await;
    };
    tokio::join!(
        app.chat_models(draft, Some(set.clone()), false),
        acknowledge
    );
    assert!(
        matches!(rx.try_recv(), Ok(Update::ChatModels{state:Some(state),..}) if state.preferences.revision == 8)
    );
    assert_eq!(app.fresh.changes, vec![change]);
    app.handle(prepare_first(draft, target)).await.unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(Update::FirstTurnRefused {target: refused, ..}) if refused == target)
    );
    assert!(app.blank_draft(draft) && app.pending.is_none());
    assert!(!app.paths.state.join("environments").exists());
    let daemon = SharedDaemon::default();
    let mut seen = serve_directory(listener, daemon);
    let ((), ()) = tokio::join!(
        submit_first_prompt(&mut app, &mut rx, target),
        answer_trust(&mut original, draft),
    );
    let sent = drain_seen(&mut seen);
    let first = only_first_prompt(&sent);
    assert_eq!(first.preferences.revision, 8);
    assert_eq!(first.preferences.context_tokens, Some(262_144));
    assert!(matches!(shown(&drain(&mut rx)), Some(shown) if shown.id == target));
    let saved = &app.chat_model_state.as_ref().unwrap().preferences;
    assert_eq!(saved.revision, 1);
    assert_eq!(saved.context_tokens, Some(262_144));
}

/// The fixture accepts only the opening client's connection. A public bind,
/// an unbound read and a replayed create all fail this check.
async fn draft_socket(
    listener: &UnixListener,
    id: SessionId,
    creation: CommandId,
) -> (BufReader<tokio::net::UnixStream>, ClientRequest) {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let bind = read_request(&mut socket).await;
    assert!(
        matches!(bind.action, ClientAction::BindEphemeral {session_id, creation: actual} if session_id==id && actual==creation)
    );
    (socket, bind)
}

async fn draft_request(
    listener: &UnixListener,
    session: &Session,
    creation: CommandId,
) -> (BufReader<tokio::net::UnixStream>, ClientRequest) {
    let (mut socket, bind) = draft_socket(listener, session.id, creation).await;
    reply(
        &mut socket,
        &bind,
        ServerResult::BoundSession {
            session: session.clone(),
            ephemeral: true,
        },
    )
    .await;
    let request = read_request(&mut socket).await;
    (socket, request)
}

#[tokio::test]
async fn idle_draft_lookup_and_reconnect_use_the_opening_id_without_replaying_creation() {
    let run = async {
        let (_dir, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let creation = CommandId::new();
        let mut app = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        app.updates = updates;
        app.attached = Some(session.clone());
        app.private_scope = Some(id);
        app.opened = Some((id, creation));
        app.fresh.id = Some(id);

        app.list_extension_commands(id, false);
        let (mut listing, request) = draft_request(&listener, &session, creation).await;
        assert!(
            matches!(request.action,ClientAction::ListExtensionCommands {session_id, reload:false} if session_id==id)
        );

        // While the list is still pending the foreground can reconnect.
        let serve = async {
            let (mut socket, request) = draft_request(&listener, &session, creation).await;
            assert!(
                matches!(request.action,ClientAction::GetSession {session_id} if session_id==id)
            );
            reply(
                &mut socket,
                &request,
                ServerResult::Session(session.clone()),
            )
            .await;
            socket
        };
        let (result, mut owner) = tokio::join!(app.session(id), serve);
        assert_eq!(result.unwrap(), session);

        app.read_resources(id).await;
        let (mut resources, request) = draft_request(&listener, &session, creation).await;
        assert!(
            matches!(request.action,ClientAction::GetSessionResources {session_id} if session_id==id)
        );
        let read = async {
            let request = read_request(&mut owner).await;
            assert!(
                matches!(request.action,ClientAction::GetSession {session_id} if session_id==id)
            );
            reply(&mut owner, &request, ServerResult::Session(session.clone())).await;
        };
        let (result, ()) = tokio::join!(app.session(id), read);
        assert_eq!(result.unwrap(), session);
        reply(
            &mut resources,
            &request,
            ServerResult::SessionResources(Default::default()),
        )
        .await;
        assert!(
            matches!(rx.recv().await,Some(Update::Resources{inventory,..}) if inventory.diagnostics.is_empty())
        );

        app.handle(Action::SessionStats(id)).await.unwrap();
        let serve = async {
            let (mut socket, request) = draft_request(&listener, &session, creation).await;
            assert!(
                matches!(request.action,ClientAction::GetSessionStats { session_id, aggregate_only: false } if session_id==id)
            );
            reply(
                &mut socket,
                &request,
                ServerResult::SessionStats(Default::default()),
            )
            .await;
        };
        let (report, ()) = tokio::join!(app.report.reading(), serve);
        assert!(
            matches!(report,Update::SessionStats{session_id,stats} if session_id==id && stats.total_messages==0)
        );

        app.client = None;
        // No public-ID fallback or upload on a rejected private reconnect.
        let reject = async {
            let (mut socket, request) = draft_socket(&listener, id, creation).await;
            reply_result(
                &mut socket,
                &request,
                Err(ProtocolError::new(ErrorCode::NotFound, "expired")),
            )
            .await;
            assert_eq!(socket.read_line(&mut String::new()).await.unwrap(), 0);
        };
        let (result, ()) = tokio::join!(
            app.ask(ClientAction::StoreTextBlob {
                base64: "ZGF0YQ==".into()
            }),
            reject
        );
        assert!(
            matches!(result, Err(TuiError::Runtime(RuntimeError::Remote(error))) if error.code==ErrorCode::NotFound)
        );
        app.forget_attached();
        assert_eq!(listing.read_line(&mut String::new()).await.unwrap(), 0);
        assert!(rx.try_recv().is_err());
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn unread_draft_binding_stops_mcp_polling_and_answers_commands() {
    let run = async {
        let (_dir, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let creation = CommandId::new();
        let mut app = worker(paths);
        let (updates, mut rx) = mpsc::channel(8);
        app.updates = updates;
        app.attached = Some(session);
        app.private_scope = Some(id);
        app.opened = Some((id, creation));
        app.mcp.set_cadence(mcp::Cadence {
            connecting: Duration::from_millis(10),
            keepalive: Duration::from_millis(20),
            ..Default::default()
        });
        app.mcp_attached(id);
        app.mcp_command(id, McpCommand::Login(None));
        // A queued command may arrive just after the startup reply, in which
        // case its own explicit request receives the same refusal.
        let answer = async {
            loop {
                let (mut socket, request) = draft_socket(&listener, id, creation).await;
                reply_result(&mut socket,&request,Err(ProtocolError::new(ErrorCode::InvalidRequest,
                    "the daemon cannot read this request; if Quip was updated, run `quip restart`"))).await;
            }
        };
        let command = async {
            loop {
                if let McpUpdate::Command { view, .. } = mcp_next(&mut rx, id).await {
                    assert!(view.unwrap_err().contains("quip restart"));
                    break;
                }
            }
        };
        tokio::select! {
            () = answer => unreachable!(),
            () = command => {}
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(120), listener.accept())
                .await
                .is_err()
        );
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn new_replaces_a_blank_draft_in_memory_and_forgets_its_model_changes() {
    let run = async {
        let (dir, paths, listener) = fixture();
        let mut app = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        app.updates = updates;
        let daemon = SharedDaemon::default();
        let mut seen = serve_directory(listener, daemon);
        let mut prior = None;
        for _ in 0..2 {
            app.handle(Action::New {
                cwd: dir.path().to_owned(),
                prompt: None,
            })
            .await
            .unwrap();
            let id = app.attached.as_ref().unwrap().id;
            assert_ne!(prior, Some(id));
            assert_eq!(app.fresh.id, Some(id));
            assert!(app.fresh.changes.is_empty());
            assert!(
                drain(&mut rx)
                    .iter()
                    .any(|update| matches!(update,Update::Fresh{id:created,..} if *created==id))
            );
            let sent = drain_seen(&mut seen);
            let creation=sent.iter().find_map(|action|match action {
                ClientAction::OpenEphemeral{request,..} if matches!(request.command,Command::CreateSession{id:created,environment:None,..} if created==id)=>Some(request.id),
                _=>None,
            }).unwrap();
            assert!(!sent.iter().any(|action|matches!(action,ClientAction::Execute(request) if matches!(request.command,Command::CreateSession{..}))));
            assert_eq!(app.opened, Some((id, creation)));
            app.fresh
                .changes
                .push(ChatModelChange::Context(Some(262_144)));
            prior = Some(id);
        }
        assert!(!dir.path().join("environments").exists());
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn moving_a_draft_checks_paths_replays_models_and_keeps_the_original_on_refusal() {
    let (dir, paths, listener) = fixture();
    let mut app = worker(paths);
    let (updates, mut rx) = mpsc::channel(128);
    app.updates = updates;
    let daemon = SharedDaemon::default();
    let mut seen = serve_directory(listener, daemon.clone());
    let source = dir.path().join("source");
    let target = dir.path().join("new path");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&target).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&source, &alias).unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    app.handle(Action::New {
        cwd: source,
        prompt: None,
    })
    .await
    .unwrap();
    drain(&mut rx);
    drain_seen(&mut seen);
    let chat = app.attached.as_ref().unwrap().clone();
    let opener = app.opened.unwrap();
    let context = ChatModelChange::Context(Some(262_144));
    app.fresh.changes.push(context.clone());
    app.handle(move_action(&chat, alias)).await.unwrap();
    assert!(app.blank_draft(chat.id));
    assert_eq!(app.opened, Some(opener));
    assert!(
        drain(&mut rx)
            .iter()
            .any(|u| matches!(u, Update::MoveUnchanged(_)))
    );
    let mut stale = chat.clone();
    stale.metadata_revision += 1;
    for act in [
        move_action(&chat, file),
        move_action(&chat, dir.path().join("missing")),
        move_action(&stale, target.clone()),
    ] {
        app.handle(act).await.unwrap();
        assert!(drain(&mut rx).iter().any(
            |u| matches!(u, Update::Error{draft:Some(draft),..} if draft=="/move my project")
        ));
    }
    assert!(!drain_seen(&mut seen).iter().any(|a| matches!(
        a,
        ClientAction::OpenEphemeral { .. } | ClientAction::Execute(_)
    )));
    daemon.lock().unwrap().models_refusal = Some(ProtocolError::new(
        ErrorCode::InvalidRequest,
        "model unavailable",
    ));
    app.handle(move_action(&chat, target.clone()))
        .await
        .unwrap();
    assert!(
        drain(&mut rx)
            .iter()
            .any(|u| matches!(u, Update::Error{draft:Some(draft),..} if draft=="/move my project"))
    );
    assert_eq!(app.opened, Some(opener));
    assert_eq!(app.session(chat.id).await.unwrap().id, chat.id);
    assert_eq!(app.fresh.id, Some(chat.id));
    app.trust = trust::State::new(Some(true));
    app.attached.as_mut().unwrap().name = "Keep my title".into();
    app.handle(move_action(&chat, target.clone()))
        .await
        .unwrap();
    let (id, creation) = app.opened.unwrap();
    assert_ne!(id, chat.id);
    assert_ne!(creation, opener.1);
    assert_eq!(app.fresh.id, Some(id));
    assert_eq!(app.private_scope, Some(id));
    assert!(app.fresh.previous.is_none());
    let shown = app.attached.as_ref().unwrap();
    assert_eq!(shown.name, "Keep my title");
    assert_eq!(shown.cwd, canonical(&target));
    assert!(shown.environment.is_none());
    assert_eq!(
        daemon.lock().unwrap().model_changes,
        vec![(id, context.clone())]
    );
    assert_eq!(app.fresh.changes, vec![context]);
    let updates = drain(&mut rx);
    assert!(
        updates
            .iter()
            .any(|u| matches!(u, Update::Fresh { id: owner, moved_from: Some(old), .. } if *owner == id && *old == chat.id))
    );
    assert!(
        refreshed_status(&updates)
            .unwrap()
            .contains(&canonical(&target))
    );
    let sent = drain_seen(&mut seen);
    assert_eq!(
        sent.iter()
            .filter(|a| matches!(a,ClientAction::GetProjectTrust{session_id} if *session_id==id))
            .count(),
        1
    );
    assert!(!sent.iter().any(|a| matches!(
        a,
        ClientAction::Execute(_) | ClientAction::SetProjectTrust(_)
    )));
    assert!(!app.paths.state.join("environments").exists());

    let ServerResult::ProjectTrust(mut view) = quiet_trust(id) else {
        unreachable!()
    };
    view.root = canonical(&target);
    view.session_grant = Some(false);
    view.effective_trusted = false;
    daemon.lock().unwrap().waiting_trust = Some(*view);
    let saved = SessionId::new();
    daemon.lock().unwrap().failures.push((
        |a| matches!(a, ClientAction::StartFirstTurn(_)),
        ProtocolError::new(ErrorCode::Conflict, "destination changed"),
    ));
    submit_first_prompt(&mut app, &mut rx, saved).await;
    assert_eq!(app.attached.as_ref().unwrap().id, id);
    assert_eq!(app.opened, Some((id, creation)));
    let sent = drain_seen(&mut seen);
    let first = only_first_prompt(&sent);
    assert!(
        matches!(&first.create, Command::CreateSession{id,cwd,name,environment:Some(_),..}
        if *id==saved && name=="Keep my title" && *cwd==canonical(&target))
    );
    assert_eq!(first.trust.session_grant, Some(false));
    assert_eq!(first.trust.root, canonical(&target));
    assert_eq!(first.preferences.context_tokens, Some(262_144));
    assert_first_refused(&mut rx, id, saved);
    assert!(
        daemon
            .lock()
            .unwrap()
            .chats
            .iter()
            .all(|(s, _)| s.environment.is_none())
    );
}

#[test]
fn moved_drafts_never_extend_launch_approval_to_another_folder() {
    for approval in [None, Some(true), Some(false)] {
        let mut state = trust::State::new(approval);
        let preview = SessionId::new();
        let saved = SessionId::new();
        state.moved_draft(preview);
        assert_eq!(
            state.approve_for(preview),
            approval.filter(|trusted| !*trusted)
        );
        state.moved_draft(saved);
        assert_eq!(
            state.approve_for(saved),
            approval.filter(|trusted| !*trusted)
        );
        assert_eq!(state.approve_for(SessionId::new()), approval);
        state.flags_applied(saved);
        assert_eq!(state.approve_for(saved), None);
    }
}

#[tokio::test]
async fn a_moved_named_draft_keeps_the_last_accepted_name_tools_and_destination_refusal() {
    let (dir, paths, listener) = fixture();
    let mut app = worker(paths);
    let (updates, mut rx) = mpsc::channel(128);
    app.updates = updates;
    app.chat_flags.setup.tools = Some(no_tools());
    let daemon = SharedDaemon::default();
    daemon.lock().unwrap().trust_by_default = true;
    let mut seen = serve_directory(listener, daemon.clone());
    let original = dir.path().join("source");
    std::fs::create_dir(&original).unwrap();
    app.handle(Action::New {
        cwd: original,
        prompt: None,
    })
    .await
    .unwrap();
    drain(&mut rx);
    app.trust = trust::State::new(Some(true));
    for name in ["First", "Last", "Refused"] {
        if name == "Refused" {
            daemon
                .lock()
                .unwrap()
                .refusals
                .push_back(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "invalid name",
                ));
        }
        app.handle(Action::Rename {
            session: app.attached.clone().unwrap(),
            name: name.into(),
            ephemeral: true,
        })
        .await
        .unwrap();
        drain(&mut rx);
    }
    let original = app.attached.clone().unwrap();
    assert_eq!(original.name, "Last");
    let refused = SessionId::new();
    daemon
        .lock()
        .unwrap()
        .refusals
        .push_back(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "refused creation",
        ));
    submit_first_prompt(&mut app, &mut rx, refused).await;
    assert!(app.blank_draft(original.id));
    assert_first_refused(&mut rx, original.id, refused);
    drain_seen(&mut seen);
    app.handle(move_action(&original, dir.path().to_owned()))
        .await
        .unwrap();
    let moved = app.attached.clone().unwrap();
    assert_ne!(moved.id, original.id);
    assert_eq!(moved.name, "Last");
    let ServerResult::ProjectTrust(mut view) = quiet_trust(moved.id) else {
        unreachable!()
    };
    view.policy = DefaultProjectTrust::Always;
    view.session_grant = Some(false);
    view.effective_trusted = false;
    daemon.lock().unwrap().waiting_trust = Some(*view);
    let saved = SessionId::new();
    drain(&mut rx);
    submit_first_prompt(&mut app, &mut rx, saved).await;
    let sent = drain_seen(&mut seen);
    let first = only_first_prompt(&sent);
    assert_eq!(first.draft, moved.id);
    assert_eq!(first.trust.session_grant, Some(false));
    assert!(!first.trust.effective_trusted);
    assert!(
        matches!(&first.create, Command::CreateSession {id, tools: Some(flags), ..} if *id == saved && *flags == no_tools())
    );
    assert!(matches!(shown(&drain(&mut rx)), Some(chat) if chat.id == saved));
    let shown = app.attached.as_ref().unwrap();
    assert_eq!(shown.cwd, canonical(dir.path()));
    assert_eq!(shown.name, "Last");
    let daemon = daemon.lock().unwrap();
    for id in [original.id, moved.id, saved] {
        assert!(daemon.tools.contains(&(id, no_tools())));
    }
    assert_eq!(
        daemon
            .chats
            .iter()
            .filter(|(s, _)| s.environment.is_some())
            .count(),
        1
    );
    assert_eq!(
        daemon.waiting_trust.as_ref().unwrap().session_grant,
        Some(false)
    );
}

#[tokio::test]
async fn no_approve_move_overrides_empty_inherited_trust_and_checks_the_negative_grant() {
    for case in [
        "disabled",
        "refused",
        "trusted",
        "missing grant",
        "admitted",
    ] {
        let (dir, paths, listener) = fixture();
        let mut app = worker(paths);
        let (updates, mut rx) = mpsc::channel(128);
        app.updates = updates;
        app.trust = trust::State::new(Some(false));
        let daemon = SharedDaemon::default();
        daemon.lock().unwrap().inherited = Some(InheritedFolder::default());
        let mut seen = serve_directory(listener, daemon.clone());
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        app.handle(Action::New {
            cwd: source,
            prompt: None,
        })
        .await
        .unwrap();
        let original = app.attached.clone().unwrap();
        let opener = app.opened;
        drain(&mut rx);
        // The normal empty-project launch keeps its original optimization.
        assert!(
            !drain_seen(&mut seen)
                .iter()
                .any(|a| matches!(a, ClientAction::SetProjectTrust(_)))
        );
        {
            let mut state = daemon.lock().unwrap();
            if case == "refused" {
                state.failures.push((
                    |a| matches!(a, ClientAction::SetProjectTrust(_)),
                    ProtocolError::new(ErrorCode::Conflict, "folder changed"),
                ));
            } else {
                state.inherited.as_mut().unwrap().on_readback = match case {
                    "trusted" => Some(|view| view.folder.trusted = true),
                    "missing grant" => Some(|view| view.session_grant = None),
                    "admitted" => Some(|view| view.resources.push(InheritedFolder::server(true))),
                    _ => None,
                };
            }
        }
        app.handle(move_action(&original, destination.clone()))
            .await
            .unwrap();
        let sent = drain_seen(&mut seen);
        let mut writes = sent.iter().filter_map(|a| match a {
            ClientAction::SetProjectTrust(update) => Some(update),
            _ => None,
        });
        let update = writes
            .next()
            .expect("a moved preview must disable the trusted folder");
        assert!(writes.next().is_none());
        assert_ne!(update.session_id, original.id);
        assert_eq!(update.choice, ProjectTrustChoice::UntrustSession);
        assert_eq!(update.root, canonical(&destination));
        assert_eq!(update.expected_manifest_digest, "sha256:empty");
        let updates = drain(&mut rx);
        if case != "disabled" {
            assert!(shown(&updates).is_none(), "{case}");
            assert!(!updates.iter().any(|u| matches!(
                u,
                Update::Fresh {
                    moved_from: Some(_),
                    ..
                }
            )));
            assert!(updates.iter().any(
                |u| matches!(u, Update::Error {draft:Some(text),..} if text == "/move my project")
            ));
            assert_eq!(app.opened, opener);
            assert!(app.blank_draft(original.id));
            assert!(app.pending_attach.is_none() && app.fresh.previous.is_none());
            assert_eq!(app.session(original.id).await.unwrap(), original);
            assert!(!sent.iter().any(|a| matches!(a,
                ClientAction::GetActiveRun{session_id}
                | ClientAction::GetSessionResources{session_id,..}
                | ClientAction::ListExtensionCommands{session_id,..} if *session_id == update.session_id)));
            continue;
        }
        let moved = shown(&updates).expect("the verified preview opens");
        assert_eq!(moved.id, update.session_id);
        assert!(app.blank_draft(moved.id));
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, Update::Trust { view, .. }
            if view.session_id == moved.id && view.policy == DefaultProjectTrust::Ask
            && view.session_grant == Some(false) && !view.folder.trusted))
        );
        daemon
            .lock()
            .unwrap()
            .inherited
            .as_mut()
            .unwrap()
            .has_server = true;
        let view = app.read_trust(moved.id).await.unwrap();
        assert_eq!(view.session_grant, Some(false));
        assert!(!view.folder.trusted && !view.effective_trusted);
        assert_eq!(view.resources.len(), 1);
        assert!(!view.resources[0].admitted);
        assert_eq!(view.resources[0].state, ResourceTrustState::Disabled);
        assert!(
            view.saved
                .is_some_and(|saved| saved.inherited && saved.trusted)
        );
        assert!(!app.paths.state.join("environments").exists());
    }
}

#[tokio::test]
async fn a_lost_draft_move_binding_keeps_the_original_opener_and_restores_the_command() {
    let (dir, paths, listener) = fixture();
    let mut app = worker(paths);
    let (updates, mut rx) = mpsc::channel(128);
    app.updates = updates;
    let daemon = SharedDaemon::default();
    let mut seen = serve_directory(listener, daemon.clone());
    let folder = dir.path().join("source");
    std::fs::create_dir(&folder).unwrap();
    app.handle(Action::New {
        cwd: folder,
        prompt: None,
    })
    .await
    .unwrap();
    let original = app.attached.clone().unwrap();
    let opener = app.opened;
    drain(&mut rx);
    drain_seen(&mut seen);
    daemon.lock().unwrap().disconnect = Some(|a| matches!(a, ClientAction::BindSession { .. }));
    app.handle(move_action(&original, dir.path().to_owned()))
        .await
        .unwrap();
    assert!(daemon.lock().unwrap().disconnect.is_none());
    assert!(
        drain(&mut rx)
            .iter()
            .any(|u| matches!(u,Update::Error{draft:Some(text),..} if text=="/move my project"))
    );
    assert_eq!(app.opened, opener);
    assert_eq!(app.private_scope, Some(original.id));
    assert_eq!(app.attached.as_ref(), Some(&original));
    assert!(app.blank_draft(original.id));
    assert!(app.pending_attach.is_none() && app.fresh.previous.is_none());
    assert_eq!(app.session(original.id).await.unwrap(), original);
    assert!(
        !drain_seen(&mut seen)
            .iter()
            .any(|a| matches!(a, ClientAction::Execute(_)))
    );
}

#[tokio::test]
async fn preflight_loss_returns_a_draft_before_capturing_a_snapshot() {
    let (dir, paths, listener) = fixture();
    let mut app = worker(paths);
    let (updates, mut rx) = mpsc::channel(128);
    app.updates = updates;
    let daemon = SharedDaemon::default();
    let mut seen = serve_directory(listener, daemon.clone());
    app.handle(Action::New {
        cwd: dir.path().to_owned(),
        prompt: None,
    })
    .await
    .unwrap();
    let id = app.fresh.id.unwrap();
    drain(&mut rx);
    drain_seen(&mut seen);
    daemon.lock().unwrap().disconnect = Some(|a| matches!(a, ClientAction::GetProjectTrust { .. }));
    let target = SessionId::new();
    let revision = app.chat_model_state.as_ref().unwrap().preferences.revision;
    app.handle(Action::PrepareFirstTurn {
        draft: id,
        target,
        revision: Some(revision),
    })
    .await
    .unwrap();
    assert!(daemon.lock().unwrap().disconnect.is_none());
    assert!(app.fresh.accepted.is_none() && app.pending.is_none());
    assert!(drain(&mut rx).iter().any(
        |u| matches!(u, Update::FirstTurnRefused { target: refused, .. } if *refused == target)
    ));
    assert!(!app.paths.state.join("environments").exists());
    assert!(!drain_seen(&mut seen).iter().any(|a| matches!(
        a,
        ClientAction::Execute(_) | ClientAction::StartFirstTurn(_)
    )));
}

#[tokio::test]
async fn a_named_draft_never_opens_project_watchers_on_a_refused_trust_transfer() {
    for approval in [None, Some(true)] {
        let (dir, paths, listener) = fixture();
        let mut app = worker(paths);
        let (updates, mut rx) = mpsc::channel(128);
        app.updates = updates;
        let daemon = SharedDaemon::default();
        daemon.lock().unwrap().trust_by_default = true;
        let mut seen = serve_directory(listener, daemon.clone());
        app.handle(Action::New {
            cwd: dir.path().to_owned(),
            prompt: None,
        })
        .await
        .unwrap();
        let original = app.attached.clone().unwrap();
        let id = original.id;
        app.handle(Action::Rename {
            session: original,
            name: "Keep".into(),
            ephemeral: true,
        })
        .await
        .unwrap();
        app.trust = trust::State::new(approval);
        let ServerResult::ProjectTrust(mut view) = quiet_trust(id) else {
            unreachable!()
        };
        view.policy = DefaultProjectTrust::Always;
        view.session_grant = Some(false);
        view.effective_trusted = false;
        view.folder.trusted = false;
        daemon.lock().unwrap().waiting_trust = Some(*view);
        drain(&mut rx);
        drain_seen(&mut seen);
        daemon.lock().unwrap().failures.push((
            |a| matches!(a, ClientAction::StartFirstTurn(_)),
            ProtocolError::new(ErrorCode::Conflict, "resources changed"),
        ));
        let saved = SessionId::new();
        submit_first_prompt(&mut app, &mut rx, saved).await;
        assert!(app.blank_draft(id) && app.pending_attach.is_none());
        assert_first_refused(&mut rx, id, saved);
        let sent = drain_seen(&mut seen);
        let first = only_first_prompt(&sent);
        assert_eq!(first.trust.session_grant, Some(false));
        assert!(!first.trust.effective_trusted);
        assert!(
            matches!(&first.create, Command::CreateSession {id, name, ..} if *id==saved && name=="Keep")
        );
        assert!(
            !sent
                .iter()
                .any(|a| matches!(a,ClientAction::GetActiveRun{session_id}
            |ClientAction::BindSession{session_id}
            |ClientAction::GetSessionResources{session_id,..}
            |ClientAction::ListExtensionCommands{session_id,..} if *session_id==saved))
        );
        let daemon = daemon.lock().unwrap();
        assert!(daemon.turns.is_empty());
        assert!(daemon.chats.iter().all(|(chat, _)| chat.id != saved));
    }
}

// Inventory, extension and MCP reads finish independently after a move.
// Only background replies for the current draft may cross its first Enter.
fn draft_lookup(update: &Update, draft: SessionId) -> bool {
    matches!(
        update,
        Update::Resources { session_id, .. }
            | Update::ExtensionCommands { session_id, .. }
            | Update::McpSession { session_id, .. } if *session_id == draft
    )
}

fn assert_first_refused(rx: &mut mpsc::Receiver<Update>, draft: SessionId, target: SessionId) {
    let updates = drain(rx);
    let mut replies = updates.iter().filter(|u| !draft_lookup(u, draft));
    assert!(matches!(
        replies.next(),
        Some(Update::FirstTurnRefused { target: id, .. }) if *id == target
    ));
    assert!(replies.next().is_none());
}

/// Drive the same trust and revision handshake as a real first Enter.
async fn submit_first_prompt(app: &mut Worker, rx: &mut mpsc::Receiver<Update>, target: SessionId) {
    let draft = app.fresh.id.unwrap();
    let branch = app.branch.as_ref().unwrap().id;
    let revision = app.chat_model_state.as_ref().unwrap().preferences.revision;
    assert!(app.blank_draft(draft));
    assert_eq!(app.attached.as_ref().unwrap().root_id, draft);
    assert_eq!(app.chat_model_state.as_ref().unwrap().session_id, draft);
    let send = app.handle(Action::PrepareFirstTurn {
        draft,
        target,
        revision: Some(revision),
    });
    let confirm = async {
        let update = loop {
            let update = rx.recv().await.expect("first prompt confirmation");
            if !draft_lookup(&update, draft) {
                break update;
            }
        };
        let Update::ConfirmFirstTurn {
            target: received,
            revision: checked,
            branch: owner,
            reply,
            ..
        } = update
        else {
            panic!("expected a checked first prompt")
        };
        assert_eq!((received, checked, owner), (target, revision, branch));
        assert!(
            reply
                .send(FirstInput::Prompt {
                    prompt: UserPrompt::from("check"),
                    literal: false
                })
                .is_ok()
        );
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(send, confirm)
    })
    .await
    .unwrap();
    result.unwrap();
}

fn only_first_prompt(sent: &[ClientAction]) -> &FirstTurnRequest {
    assert!(!sent.iter().any(|a| matches!(
        a,
        ClientAction::StartTurn(_)
            | ClientAction::Execute(_)
            | ClientAction::SetChatModels(_)
            | ClientAction::SetProjectTrust(_)
    )));
    let mut prompts = sent.iter().filter_map(|a| match a {
        ClientAction::StartFirstTurn(first) => Some(first.as_ref()),
        _ => None,
    });
    let first = prompts.next().expect("expected a first prompt");
    assert!(prompts.next().is_none());
    first
}

async fn first_prompt_fixture(
    paths: RuntimePaths,
    listener: &UnixListener,
) -> (
    Worker,
    mpsc::Receiver<Update>,
    BufReader<tokio::net::UnixStream>,
) {
    let mut app = worker(paths);
    let (session, branch) = session();
    let id = session.id;
    let (updates, rx) = mpsc::channel(32);
    app.updates = updates;
    app.fresh.id = Some(id);
    app.private_scope = Some(id);
    app.opened = Some((id, CommandId::new()));
    app.attached = Some(session);
    app.branch = Some(branch);
    app.chat_model_state = Some(Box::new(launch_chat_models(id, 7)));
    app.client = Some(connect(&app.paths).await.unwrap());
    let preview = BufReader::new(listener.accept().await.unwrap().0);
    (app, rx, preview)
}

fn prepare_first(draft: SessionId, target: SessionId) -> Action {
    Action::PrepareFirstTurn {
        draft,
        target,
        revision: Some(7),
    }
}

async fn release_first(
    rx: &mut mpsc::Receiver<Update>,
    target: SessionId,
    prompt: UserPrompt,
    literal: bool,
) {
    release_first_input(rx, target, FirstInput::Prompt { prompt, literal }).await;
}

async fn release_first_input(
    rx: &mut mpsc::Receiver<Update>,
    target: SessionId,
    input: FirstInput,
) -> BranchId {
    let Some(Update::ConfirmFirstTurn {
        branch,
        target: destination,
        revision: 7,
        reply,
        ..
    }) = rx.recv().await
    else {
        panic!("expected a checked draft")
    };
    assert_eq!(destination, target);
    assert!(reply.send(input).is_ok());
    branch
}

#[tokio::test]
async fn first_prompt_retries_the_same_turn_over_a_durable_socket_then_only_attaches() {
    let run = async {
        let (_dir, paths, listener) = fixture();
        let (mut app, mut rx, mut preview) = first_prompt_fixture(paths, &listener).await;
        let (draft, creation) = app.opened.unwrap();
        let target = SessionId::new();
        let prefix = "input prefix\n";
        app.launch_prefix = Some((draft, prefix.into()));
        app.attached.as_mut().unwrap().name = "Renamed".into();
        app.trust = trust::State::new(Some(false));
        app.chat_flags.setup.tools = Some(ToolFlags {
            no_tools: Some(NoTools::All),
            ..Default::default()
        });
        let flags = app.chat_flags.creation_tools();
        let preferences = app.chat_model_state.as_ref().unwrap().preferences.clone();
        let file = Attachment::text("notes.txt".into(), "example".into());
        let prompt = UserPrompt::new(format!("{prefix}/review first"), vec![file.clone()]);
        let mut expanded = UserPrompt::new(prefix.into(), vec![file.clone()]);
        expanded.append_invocation("expanded");
        let (expected, _) = expanded.prepare().unwrap();
        let serve = async {
            let read = read_request(&mut preview).await;
            assert!(
                matches!(read.action, ClientAction::GetProjectTrust { session_id } if session_id == draft)
            );
            let ServerResult::ProjectTrust(mut view) = quiet_trust(draft) else {
                unreachable!()
            };
            view.session_grant = Some(false);
            view.effective_trusted = false;
            view.folder = FolderDecision {
                trusted: false,
                source: DecisionSource::Grant,
            };
            reply(&mut preview, &read, ServerResult::ProjectTrust(view)).await;
            release_first(&mut rx, target, prompt, false).await;
            let expand = read_request(&mut preview).await;
            assert!(
                matches!(&expand.action, ClientAction::ExpandPromptTemplate { session_id, input, .. }
                if *session_id == draft && input == "/review first")
            );
            reply(
                &mut preview,
                &expand,
                ServerResult::ExpandedPrompt(Some("expanded".into())),
            )
            .await;
            let mut durable = BufReader::new(listener.accept().await.unwrap().0);
            let upload = read_request(&mut durable).await;
            assert!(matches!(upload.action, ClientAction::StoreTextBlob { .. }));
            reply(
                &mut durable,
                &upload,
                ServerResult::StoredBlob(file.item.source),
            )
            .await;
            let request = read_request(&mut durable).await;
            let ClientAction::StartFirstTurn(first) = request.action else {
                panic!("a standalone creation cannot save the first prompt")
            };
            assert_eq!((first.draft, first.creation), (draft, creation));
            assert_eq!(first.preferences, preferences);
            assert_eq!(first.trust.session_grant, Some(false));
            let Command::CreateSession {
                id,
                branch_id,
                name,
                environment: Some(environment),
                tools,
                ..
            } = &first.create
            else {
                panic!("expected a captured environment")
            };
            assert_eq!(*id, target);
            assert_eq!(name, "Renamed");
            assert_eq!(tools, &flags);
            let Command::BeginTurn {
                id: run_id,
                session_id,
                branch_id: active,
                message,
                expected_revision: 0,
                from_queue: None,
                supersede: None,
                ..
            } = &first.turn.command
            else {
                panic!("expected a new turn")
            };
            assert_eq!((*session_id, active), (target, branch_id));
            assert_eq!(message, &expected);
            drop(durable);
            (*run_id, *branch_id, *environment, first)
        };
        let (result, (run_id, branch, snapshot, first)) =
            tokio::join!(app.handle(prepare_first(draft, target)), serve);
        result.unwrap();
        let (mut saved, branch) = new_chat(target, branch, "/", "Renamed");
        saved.environment = Some(snapshot);
        let mut accepted = running_run(&saved);
        accepted.id = run_id;
        for attempt in 0..=4 {
            assert!(app.pending.is_some() && app.client.is_some());
            assert_eq!(app.opened, Some((draft, creation)));
            assert!(!EnvironmentStore::is_missing(&app.paths.state, snapshot));
            assert!(
                drain(&mut rx)
                    .iter()
                    .all(|update| matches!(update, Update::Status(_)))
            );
            let answer = async {
                let mut durable = BufReader::new(listener.accept().await.unwrap().0);
                let retry = read_request(&mut durable).await;
                assert!(
                    matches!(&retry.action, ClientAction::StartFirstTurn(actual) if actual == &first)
                );
                let mut run = accepted.clone();
                match attempt {
                    0 => {
                        reply_result(
                            &mut durable,
                            &retry,
                            Err(ProtocolError::new(ErrorCode::Internal, "fixture")),
                        )
                        .await;
                        return;
                    }
                    1 => {
                        reply_result(
                            &mut durable,
                            &retry,
                            Err(ProtocolError::new(ErrorCode::VersionMismatch, "older")),
                        )
                        .await;
                        return;
                    }
                    2 => run.id = RunId::new(),
                    3 => run.branch_id = BranchId::new(),
                    _ => {}
                }
                reply(
                    &mut durable,
                    &retry,
                    command_receipt(&first.turn, CommandResult::Run(run)),
                )
                .await;
                if attempt == 4 {
                    assert_eq!(preview.read_line(&mut String::new()).await.unwrap(), 0);
                    let mut bound = BufReader::new(listener.accept().await.unwrap().0);
                    let bind = read_request(&mut bound).await;
                    assert!(
                        matches!(bind.action, ClientAction::BindSession { session_id } if session_id == target)
                    );
                    reply(
                        &mut bound,
                        &bind,
                        ServerResult::BoundSession {
                            session: saved.clone(),
                            ephemeral: false,
                        },
                    )
                    .await;
                    answer_attach(&mut bound, target, &branch).await;
                }
            };
            let (result, ()) = tokio::join!(app.finish_pending(), answer);
            result.unwrap();
        }
        assert_eq!(app.attached, Some(saved));
        assert!(app.opened.is_none() && app.pending.is_none() && app.fresh.id.is_none());
        assert_eq!(app.trust.approve_for(target), None);
        let updates = drain(&mut rx);
        assert!(updates.iter().any(|u| matches!(u, Update::Attached { session, ephemeral: false, .. } if session.id == target)));
        assert!(
            !updates
                .iter()
                .any(|u| matches!(u, Update::FirstTurnRefused { .. }))
        );
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn first_prompt_refusal_or_close_keeps_the_draft_and_never_falls_back_to_creation() {
    let run = async {
        for case in ["model", "template", "upload", "close", "old", "conflict"] {
            let (_dir, paths, listener) = fixture();
            let (mut app, mut rx, mut preview) = first_prompt_fixture(paths, &listener).await;
            let (draft, creation) = app.opened.unwrap();
            let target = SessionId::new();
            if case == "model" {
                app.chat_model_state.as_mut().unwrap().preferences.revision += 1;
            }
            let serve = async {
                if case == "model" {
                    return;
                }
                answer_trust(&mut preview, draft).await;
                let file = Attachment::text("notes.txt".into(), "example".into());
                let prompt = UserPrompt::new("/review".into(), vec![file.clone()]);
                release_first(&mut rx, target, prompt, case != "template").await;
                if case == "template" {
                    let expand = read_request(&mut preview).await;
                    assert!(matches!(
                        expand.action,
                        ClientAction::ExpandPromptTemplate { .. }
                    ));
                    reply(&mut preview, &expand, ServerResult::ExpandedPrompt(None)).await;
                    return;
                }
                let mut durable = BufReader::new(listener.accept().await.unwrap().0);
                let upload = read_request(&mut durable).await;
                assert!(matches!(upload.action, ClientAction::StoreTextBlob { .. }));
                if case == "upload" {
                    return;
                }
                if case == "close" {
                    rx.close();
                }
                reply(
                    &mut durable,
                    &upload,
                    ServerResult::StoredBlob(file.item.source),
                )
                .await;
                if case == "close" {
                    assert_eq!(durable.read_line(&mut String::new()).await.unwrap(), 0);
                    return;
                }
                let request = read_request(&mut durable).await;
                assert!(matches!(request.action, ClientAction::StartFirstTurn(_)));
                let error = if case == "old" {
                    ProtocolError::new(
                        ErrorCode::InvalidRequest,
                        "the daemon cannot read this request",
                    )
                } else {
                    ProtocolError::new(ErrorCode::Conflict, "changed model")
                };
                reply_result(&mut durable, &request, Err(error)).await;
            };
            let (result, ()) = tokio::join!(app.handle(prepare_first(draft, target)), serve);
            result.unwrap();
            assert_eq!(app.opened, Some((draft, creation)));
            assert!(app.client.is_some() && app.blank_draft(draft));
            assert!(app.pending.is_none() && app.pending_attach.is_none());
            let snapshots = app.paths.state.join("environments");
            if snapshots.exists() {
                assert!(
                    std::fs::read_dir(snapshots).unwrap().next().is_none(),
                    "{case}"
                );
            }
            if case != "close" {
                let Some(Update::FirstTurnRefused {
                    target: rejected,
                    message,
                }) = rx.recv().await
                else {
                    panic!("missing first turn refusal: {case}")
                };
                assert_eq!(rejected, target);
                if case == "old" {
                    assert!(message.contains("quip restart"));
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_definitive_trust_refusal_after_a_lost_ack_releases_the_original_draft() {
    tokio::time::timeout(Duration::from_secs(5),async {
        let (_dir,paths,listener)=fixture();
        let (mut app,mut rx,mut preview)=first_prompt_fixture(paths,&listener).await;
        let opener=app.opened;
        let draft=opener.unwrap().0;
        let target=SessionId::new();
        let serve=async {
            answer_trust(&mut preview,draft).await;
            release_first_input(&mut rx,target,FirstInput::Create(GoalSpec{
                objective:"Review the folder".into(),
                criteria:vec!["Check the documentation".into()],
            })).await;
            let mut socket=BufReader::new(listener.accept().await.unwrap().0);
            let request=read_request(&mut socket).await;
            let ClientAction::StartFirstGoal(first)=request.action else{panic!("expected first goal")};
            first
        };
        let (result,first)=tokio::join!(app.handle(prepare_first(draft,target)),serve);
        result.unwrap();
        assert!(app.pending.is_some());
        assert!(drain(&mut rx).iter().all(|update|matches!(update,Update::Status(_))));
        let deny=async{
            let mut socket=BufReader::new(listener.accept().await.unwrap().0);
            let retry=read_request(&mut socket).await;
            assert!(matches!(&retry.action,ClientAction::StartFirstGoal(request) if request==&first));
            reply_result(&mut socket,&retry,Err(ProtocolError::new(ErrorCode::InvalidRequest,"trust store is full"))).await;
        };
        let (result,())=tokio::join!(app.finish_pending(),deny);
        result.unwrap();
        assert!(app.pending.is_none() && app.pending_attach.is_none());
        assert!(app.blank_draft(draft));
        assert_eq!(app.opened,opener);
        assert!(drain(&mut rx).iter().any(|update| matches!(update,Update::FirstTurnRefused{target:id,message} if *id==target && message.contains("trust store is full"))));
    }).await.unwrap();
}

#[tokio::test]
async fn first_goals_retry_only_the_original_request_then_only_the_saved_binding() {
    let run = async {
        for case in ["create", "queue", "replacement"] {
            let (_dir, paths, listener) = fixture();
            let (mut app, mut rx, mut preview) = first_prompt_fixture(paths, &listener).await;
            let (draft, creation) = app.opened.unwrap();
            let original = app.branch.as_ref().unwrap().id;
            let preferences = app.chat_model_state.as_ref().unwrap().preferences.clone();
            let target = SessionId::new();
            let queued = case != "create";
            let spec = GoalSpec {
                objective: "/review this work".into(),
                criteria: vec!["tests pass".into()],
            };
            let serve = async {
                answer_trust(&mut preview, draft).await;
                let input = if queued {
                    FirstInput::Queue(spec.clone())
                } else {
                    FirstInput::Create(spec.clone())
                };
                assert_eq!(release_first_input(&mut rx, target, input).await, original);
                let mut durable = BufReader::new(listener.accept().await.unwrap().0);
                let request = read_request(&mut durable).await;
                let ClientAction::StartFirstGoal(first) = request.action else {
                    panic!("expected a single first goal")
                };
                assert_eq!((first.draft, first.creation), (draft, creation));
                assert_eq!(first.preferences, preferences);
                assert_eq!(first.turn.session_id, target);
                match (queued, &first.turn.command) {
                    (false, GoalUserCommand::Create { spec: sent })
                    | (true, GoalUserCommand::Queue { spec: sent }) => assert_eq!(sent, &spec),
                    _ => panic!("wrong goal command"),
                }
                let Command::CreateSession {
                    id,
                    branch_id,
                    name,
                    environment: Some(snapshot),
                    ..
                } = &first.create
                else {
                    panic!("expected a captured environment")
                };
                assert_eq!(*id, target);
                assert_eq!(name, "chat");
                assert_ne!(*branch_id, original);
                (*branch_id, *snapshot, first)
            };
            let (result, (branch, snapshot, first)) =
                tokio::join!(app.handle(prepare_first(draft, target)), serve);
            result.unwrap();
            let (mut saved, branch) = new_chat(target, branch, "/", "chat");
            saved.environment = Some(snapshot);
            let goal_id = GoalId(first.turn.id.0);
            for accepted in [false, true] {
                assert!(app.pending.is_some() && app.client.is_some());
                assert_eq!(app.opened, Some((draft, creation)));
                assert!(!EnvironmentStore::is_missing(&app.paths.state, snapshot));
                assert!(
                    drain(&mut rx)
                        .iter()
                        .all(|u| matches!(u, Update::Status(_)))
                );
                let retry = async {
                    let mut durable = BufReader::new(listener.accept().await.unwrap().0);
                    let request = read_request(&mut durable).await;
                    assert!(
                        matches!(&request.action, ClientAction::StartFirstGoal(actual) if actual == &first)
                    );
                    reply(
                        &mut durable,
                        &request,
                        ServerResult::GoalCommand(GoalOperationOutcome {
                            command_id: if accepted {
                                first.turn.id
                            } else {
                                CommandId::new()
                            },
                            first_event: 1,
                            last_event: 3,
                        }),
                    )
                    .await;
                    if accepted {
                        assert_eq!(preview.read_line(&mut String::new()).await.unwrap(), 0);
                        let mut bound = BufReader::new(listener.accept().await.unwrap().0);
                        let bind = read_request(&mut bound).await;
                        assert!(
                            matches!(bind.action, ClientAction::BindSession {session_id} if session_id == target)
                        );
                        // Lose this binding before the daemon replies.
                    }
                };
                let (result, ()) = tokio::join!(app.finish_pending(), retry);
                assert_eq!(result.is_err(), accepted);
            }

            for lose_card in [true, false] {
                if lose_card && !queued {
                    continue;
                }
                assert!(app.pending.is_none() && app.opened.is_none());
                assert_eq!(app.pending_attach, Some(target));
                assert_eq!(app.fresh.goal.as_deref(), Some(&first.turn));
                assert!(!drain(&mut rx).iter().any(|u| matches!(
                    u,
                    Update::GoalStarted(..)
                        | Update::GoalNotice(_)
                        | Update::FirstTurnRefused { .. }
                )));
                let bind_only = async {
                    let mut bound = BufReader::new(listener.accept().await.unwrap().0);
                    let bind = read_request(&mut bound).await;
                    assert!(
                        matches!(bind.action, ClientAction::BindSession {session_id} if session_id == target)
                    );
                    reply(
                        &mut bound,
                        &bind,
                        ServerResult::BoundSession {
                            session: saved.clone(),
                            ephemeral: false,
                        },
                    )
                    .await;
                    answer_trust(&mut bound, target).await;
                    answer_history(&mut bound, &branch).await;
                    if queued {
                        let read = read_request(&mut bound).await;
                        assert!(
                            matches!(read.action, ClientAction::GetGoalCard {session_id} if session_id == target)
                        );
                        if lose_card {
                            return;
                        }
                        reply(
                            &mut bound,
                            &read,
                            ServerResult::GoalCard(Some(GoalCard {
                                id: Some(if case == "replacement" {
                                    GoalId::new()
                                } else {
                                    goal_id
                                }),
                                objective: spec.objective.clone(),
                                status: GoalStatusKind::Running,
                                blocked_on: None,
                            })),
                        )
                        .await;
                    }
                    answer_attached_models_and_queue(&mut bound, target).await;
                };
                let (result, ()) = tokio::join!(Box::pin(app.refresh()), bind_only);
                assert_eq!(result.is_err(), lose_card);
            }
            assert_eq!(app.attached, Some(saved));
            assert!(
                app.pending.is_none() && app.pending_attach.is_none() && app.fresh.goal.is_none()
            );
            let updates = drain(&mut rx);
            let mut relevant = updates.iter().filter(|u| {
                matches!(
                    u,
                    Update::Attached { .. }
                        | Update::GoalCard { .. }
                        | Update::GoalStarted(..)
                        | Update::GoalNotice(_)
                        | Update::FirstTurnRefused { .. }
                )
            });
            assert!(
                matches!(relevant.next(), Some(Update::Attached { session, ephemeral:false, .. }) if session.id == target)
            );
            if queued {
                assert!(
                    matches!(relevant.next(), Some(Update::GoalCard {session_id, ..}) if *session_id == target)
                );
            }
            if case != "replacement" {
                assert!(
                    matches!(relevant.next(), Some(Update::GoalStarted(session_id, id)) if *session_id == target && *id == goal_id)
                );
            }
            assert!(
                matches!(relevant.next(), Some(Update::GoalNotice(message)) if message.contains(&goal_id.to_string()))
            );
            assert!(relevant.next().is_none());
        }
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn deleted_first_goal_after_a_lost_bind_retries_only_the_picker() {
    let run = async {
        let (_dir, paths, listener) = fixture();
        let (mut app, mut rx, mut preview) = first_prompt_fixture(paths, &listener).await;
        let draft = app.opened.unwrap().0;
        let target = SessionId::new();
        let accept = async {
            answer_trust(&mut preview, draft).await;
            release_first_input(
                &mut rx,
                target,
                FirstInput::Create(GoalSpec {
                    objective: "accepted once".into(),
                    criteria: vec![],
                }),
            )
            .await;
            let mut durable = BufReader::new(listener.accept().await.unwrap().0);
            let request = read_request(&mut durable).await;
            let ClientAction::StartFirstGoal(first) = &request.action else {
                panic!("expected the first goal")
            };
            let Command::CreateSession {
                environment: Some(snapshot),
                ..
            } = first.create
            else {
                panic!("expected a captured environment")
            };
            reply(
                &mut durable,
                &request,
                ServerResult::GoalCommand(GoalOperationOutcome {
                    command_id: first.turn.id,
                    first_event: 1,
                    last_event: 3,
                }),
            )
            .await;
            assert_eq!(preview.read_line(&mut String::new()).await.unwrap(), 0);
            let mut bind = BufReader::new(listener.accept().await.unwrap().0);
            assert!(
                matches!(read_request(&mut bind).await.action, ClientAction::BindSession { session_id } if session_id == target)
            );
            // Lose the bind after the receipt has consumed the draft.
            snapshot
        };
        let (result, snapshot) =
            tokio::join!(Box::pin(app.handle(prepare_first(draft, target))), accept);
        assert!(result.is_err());
        let advice =
            format!("This chat was deleted. Restore it with quip session unarchive {target}.");
        for deleted in [false, true] {
            assert_eq!(app.pending_attach, Some(target));
            assert_eq!(app.fresh.accepted, Some(target));
            assert!(app.fresh.goal.is_some() && app.pending.is_none() && app.opened.is_none());
            let bind = async {
                let mut socket = BufReader::new(listener.accept().await.unwrap().0);
                let bind = read_request(&mut socket).await;
                assert!(
                    matches!(bind.action, ClientAction::BindSession { session_id } if session_id == target)
                );
                let message = if deleted {
                    advice.as_str()
                } else {
                    "Unknown chat"
                };
                reply_result(
                    &mut socket,
                    &bind,
                    Err(ProtocolError::new(ErrorCode::NotFound, message)),
                )
                .await;
                if deleted {
                    // Even a dropped picker read must never reopen the draft.
                    let mut picker = BufReader::new(listener.accept().await.unwrap().0);
                    assert!(matches!(
                        read_request(&mut picker).await.action,
                        ClientAction::ListSessionPage { .. }
                    ));
                }
            };
            let (result, ()) = tokio::join!(Box::pin(app.refresh()), bind);
            assert!(result.is_err());
        }
        assert!(app.link.retry_picker && app.pending_attach.is_none());
        assert!(app.fresh.accepted.is_none() && app.fresh.goal.is_none());
        assert!(app.attached.is_none() && app.branch.is_none() && app.private_scope.is_none());
        assert!(!EnvironmentStore::is_missing(&app.paths.state, snapshot));
        let (result, ()) = tokio::join!(Box::pin(app.refresh()), serve_empty_picker(&listener));
        result.unwrap();
        assert!(!app.link.retry_picker);
        app.refresh().await.unwrap();
        let updates = drain(&mut rx);
        let mut relevant = updates
            .iter()
            .filter(|update| !matches!(update, Update::ToolPatchSupport(_)));
        assert!(
            matches!(relevant.next(), Some(Update::FirstTurnDeleted { target: id, message }) if *id == target && message == &advice)
        );
        assert!(matches!(relevant.next(), Some(Update::Picker(rows)) if rows.is_empty()));
        assert!(relevant.next().is_none());
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_refused_first_goal_keeps_its_draft_and_opener() {
    let run = async {
        let (_dir, paths, listener) = fixture();
        let (mut app, mut rx, mut preview) = first_prompt_fixture(paths, &listener).await;
        let (draft, creation) = app.opened.unwrap();
        let target = SessionId::new();
        let serve = async {
            answer_trust(&mut preview, draft).await;
            release_first_input(
                &mut rx,
                target,
                FirstInput::Create(GoalSpec {
                    objective: "x".repeat(65 * 1024),
                    criteria: vec![],
                }),
            )
            .await;
            let mut durable = BufReader::new(listener.accept().await.unwrap().0);
            let request = read_request(&mut durable).await;
            let ClientAction::StartFirstGoal(first) = &request.action else {
                panic!("expected a single first goal")
            };
            let Command::CreateSession {
                environment: Some(snapshot),
                ..
            } = first.create
            else {
                panic!("expected a captured environment")
            };
            reply_result(
                &mut durable,
                &request,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "objective too long",
                )),
            )
            .await;
            snapshot
        };
        let (result, snapshot) = tokio::join!(app.handle(prepare_first(draft, target)), serve);
        result.unwrap();
        assert_eq!(app.opened, Some((draft, creation)));
        assert!(app.client.is_some() && app.blank_draft(draft));
        assert!(app.pending.is_none() && app.pending_attach.is_none());
        assert!(EnvironmentStore::is_missing(&app.paths.state, snapshot));
        assert!(
            matches!(drain(&mut rx).as_slice(), [Update::FirstTurnRefused{ target: refused, .. }] if *refused == target)
        );
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn first_shell_retries_start_or_cancel_then_only_inspects_after_a_lost_bind() {
    let run = async {
        for cancel_after_send in [false, true] {
            let (_dir, paths, listener) = fixture();
            let (mut app, mut rx, mut preview) = first_prompt_fixture(paths, &listener).await;
            let (draft, creation) = app.opened.unwrap();
            let target = SessionId::new();
            let cancel = CancellationToken::new();
            let original = UserShellRequest {
                id: CommandId::new(),
                session_id: draft,
                branch_id: app.branch.as_ref().unwrap().id,
                command: "echo one".into(),
                exclude_from_context: cancel_after_send,
            };
            let lose_receipt = async {
                answer_trust(&mut preview, draft).await;
                let input = FirstInput::Shell {
                    request: original.clone(),
                    cancel: cancel.clone(),
                };
                assert_eq!(
                    release_first_input(&mut rx, target, input).await,
                    original.branch_id
                );
                let mut durable = BufReader::new(listener.accept().await.unwrap().0);
                let ClientAction::StartFirstShell(first) = read_request(&mut durable).await.action
                else {
                    panic!("the shell must start together with its chat")
                };
                assert_eq!((first.draft, first.creation), (draft, creation));
                let Command::CreateSession {
                    id,
                    branch_id,
                    environment: Some(snapshot),
                    ..
                } = first.create
                else {
                    panic!("expected a captured environment")
                };
                assert_eq!(id, target);
                assert_ne!(branch_id, original.branch_id);
                assert_eq!(
                    first.turn,
                    UserShellRequest {
                        session_id: id,
                        branch_id,
                        ..original.clone()
                    }
                );
                let (mut saved, branch) = new_chat(id, branch_id, "/", "chat");
                saved.environment = Some(snapshot);
                (first, saved, branch)
            };
            let (result, (first, saved, branch)) = tokio::join!(
                Box::pin(app.handle(prepare_first(draft, target))),
                lose_receipt
            );
            result.unwrap();
            if cancel_after_send {
                cancel.cancel();
            }
            let running = UserShellRecord {
                request: first.turn.clone(),
                status: UserShellStatus::Running,
                output: String::new(),
                truncated: false,
                artifact: None,
                output_offset: 0,
                printed_bytes: None,
                output_raw_end: None,
            };
            for matching in [false, true] {
                assert!(app.pending.is_some() && app.shell.is_none());
                assert_eq!(app.opened, Some((draft, creation)));
                let retry = async {
                    let mut durable = BufReader::new(listener.accept().await.unwrap().0);
                    let request = read_request(&mut durable).await;
                    match (&request.action, cancel_after_send) {
                        (ClientAction::StartFirstShell(actual), false)
                        | (ClientAction::CancelFirstShell(actual), true) => {
                            assert_eq!(actual, &first)
                        }
                        _ => {
                            panic!("expected the original first shell envelope and current intent")
                        }
                    }
                    let mut reply_record = running.clone();
                    if !matching {
                        reply_record.request.command.push('!');
                    }
                    reply(
                        &mut durable,
                        &request,
                        ServerResult::UserShell(Some(Box::new(reply_record))),
                    )
                    .await;
                    if matching {
                        assert_eq!(preview.read_line(&mut String::new()).await.unwrap(), 0);
                        let mut bound = BufReader::new(listener.accept().await.unwrap().0);
                        assert!(matches!(read_request(&mut bound).await.action,
                            ClientAction::BindSession { session_id } if session_id == target));
                        // The saved binding is the only unresolved operation.
                    }
                };
                let (result, ()) = tokio::join!(Box::pin(app.finish_pending()), retry);
                assert_eq!(result.is_err(), matching);
            }
            assert_eq!(app.pending_attach, Some(target));
            assert!(app.pending.is_none() && app.opened.is_none() && app.shell.is_none());
            assert!(!drain(&mut rx).iter().any(|u| matches!(
                u,
                Update::Attached { .. } | Update::FirstTurnRefused { .. } | Update::Shell(_)
            )));
            let bind_only = async {
                let mut bound = BufReader::new(listener.accept().await.unwrap().0);
                let bind = read_request(&mut bound).await;
                assert!(
                    matches!(bind.action, ClientAction::BindSession { session_id } if session_id == target)
                );
                reply(
                    &mut bound,
                    &bind,
                    ServerResult::BoundSession {
                        session: saved.clone(),
                        ephemeral: false,
                    },
                )
                .await;
                answer_trust(&mut bound, target).await;
                answer_history(&mut bound, &branch).await;
                answer_attached_models_and_queue(&mut bound, target).await;
                let poll = read_request(&mut bound).await;
                // A cancellation receipt can still be Running. Once
                // acknowledged, only inspect the command until it settles.
                let expected = UserShellAction::Inspect {
                    scope: first.turn.scope(),
                    id: original.id,
                };
                let status = if cancel_after_send {
                    UserShellStatus::Cancelled
                } else {
                    UserShellStatus::Completed { exit_code: 0 }
                };
                assert!(
                    matches!(&poll.action, ClientAction::UserShell(action) if **action == expected)
                );
                let finished = UserShellRecord {
                    status,
                    ..running.clone()
                };
                reply(
                    &mut bound,
                    &poll,
                    ServerResult::UserShell(Some(Box::new(finished.clone()))),
                )
                .await;
                finished
            };
            let attach = async {
                Box::pin(app.refresh()).await.unwrap();
                app.poll_shell().await.unwrap();
            };
            let ((), finished) = tokio::join!(attach, bind_only);
            let updates = drain(&mut rx);
            let mut relevant = updates.iter().filter(|u| {
                matches!(
                    u,
                    Update::Attached { .. }
                        | Update::Shell(_)
                        | Update::FirstTurnRefused { .. }
                        | Update::ShellProblem { .. }
                )
            });
            assert!(
                matches!(relevant.next(), Some(Update::Attached {session, ephemeral:false, ..}) if **session == saved)
            );
            assert!(matches!(relevant.next(), Some(Update::Shell(record)) if **record == running));
            assert!(matches!(relevant.next(), Some(Update::Shell(record)) if **record == finished));
            assert!(relevant.next().is_none());
            assert!(app.shell.is_none() && app.pending_attach.is_none());
        }
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn escape_during_first_shell_start_cancels_immediately_and_keeps_an_unsaved_draft() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_dir, paths, listener) = fixture();
        let (mut app, mut rx, mut preview) = first_prompt_fixture(paths, &listener).await;
        let (draft, creation) = app.opened.unwrap();
        let target = SessionId::new();
        let original = UserShellRequest {
            id: CommandId::new(),
            session_id: draft,
            branch_id: app.branch.as_ref().unwrap().id,
            command: "echo never".into(),
            exclude_from_context: false,
        };
        let serve = async {
            answer_trust(&mut preview, draft).await;
            let cancel = CancellationToken::new();
            let input = FirstInput::Shell {
                request: original.clone(),
                cancel: cancel.clone(),
            };
            assert_eq!(
                release_first_input(&mut rx, target, input).await,
                original.branch_id
            );
            let mut start = BufReader::new(listener.accept().await.unwrap().0);
            let ClientAction::StartFirstShell(first) = read_request(&mut start).await.action else {
                panic!("expected a first shell submission")
            };
            assert_eq!((first.draft, first.creation), (draft, creation));
            assert_eq!(first.turn.id, original.id);
            assert_eq!(first.turn.session_id, target);
            let Command::CreateSession {
                environment: Some(snapshot),
                ..
            } = first.create
            else {
                panic!("expected a captured environment")
            };
            // Withhold the reply and leave the socket open. Escape must
            // interrupt the exchange without waiting for a refresh tick.
            cancel.cancel();
            assert_eq!(start.read_line(&mut String::new()).await.unwrap(), 0);
            let mut control = BufReader::new(listener.accept().await.unwrap().0);
            let cancel = read_request(&mut control).await;
            assert!(
                matches!(&cancel.action, ClientAction::CancelFirstShell(actual) if actual == &first)
            );
            reply(&mut control, &cancel, ServerResult::UserShell(None)).await;
            snapshot
        };
        let (result, snapshot) =
            tokio::join!(Box::pin(app.handle(prepare_first(draft, target))), serve);
        result.unwrap();
        assert_eq!(app.opened, Some((draft, creation)));
        assert!(app.client.is_some() && app.blank_draft(draft));
        assert!(app.shell.is_none() && app.pending.is_none() && app.pending_attach.is_none());
        assert!(EnvironmentStore::is_missing(&app.paths.state, snapshot));
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [Update::FirstTurnRefused { target: refused, .. }] if *refused == target
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_reduction_rechecks_the_lease_and_capacity_around_one_revision_checked_write() {
    for scenario in ["confirmed", "recovered", "changed lease", "ambiguous"] {
        tokio::time::timeout(Duration::from_secs(5), reduction_scenario(scenario))
            .await
            .unwrap();
    }
}

async fn reduction_scenario(scenario: &'static str) {
    use reduction::{Decision, Offer};
    let (_directory, paths, listener) = fixture();
    let (session, _) = session();
    let id = session.id;
    let mut state = launch_chat_models(id, 3);
    state.models[0].local = Some(Default::default());
    let mut run = running_run(&session);
    run.state = RunState::Blocked;
    run.reason = Some(
        ContextReduction {
            model: state.display.model.clone(),
            requested: 8192,
            suggested: 4096,
            revision: 3,
        }
        .reason(),
    );
    let decision = Decision {
        request: CommandId::new(),
        offer: Offer::new(&run, None, &state).unwrap(),
        tokens: 4096,
    };
    let request = decision.request;
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        if scenario == "recovered" {
            state.context_choices.push(8192);
            state.context_limit = 8192;
        }
        let read = read_request(&mut stream).await;
        assert!(
            matches!(read.action, ClientAction::GetChatModels {session_id} if session_id == id)
        );
        reply(&mut stream, &read, ServerResult::ChatModels(state.clone())).await;
        let card = read_request(&mut stream).await;
        assert!(matches!(card.action, ClientAction::GetGoalCard {session_id} if session_id == id));
        reply(&mut stream, &card, ServerResult::GoalCard(None)).await;
        let active = read_request(&mut stream).await;
        assert!(
            matches!(active.action, ClientAction::GetActiveRun {session_id} if session_id == id)
        );
        reply(
            &mut stream,
            &active,
            ServerResult::ActiveRun(Some(run.clone())),
        )
        .await;
        if scenario != "recovered" {
            let write = read_request(&mut stream).await;
            let ClientAction::SetChatModels(update) = &write.action else {
                panic!("expected the chosen context")
            };
            assert_eq!((update.session_id, update.expected_revision), (id, 3));
            assert_eq!(update.change, ChatModelChange::Context(Some(4096)));
            state.preferences.revision += 1;
            if scenario == "ambiguous" {
                reply(&mut stream, &write, ServerResult::ActiveRun(None)).await;
            } else {
                reply(&mut stream, &write, ServerResult::ChatModels(state.clone())).await;
                let active = read_request(&mut stream).await;
                assert!(
                    matches!(active.action, ClientAction::GetActiveRun {session_id} if session_id == id)
                );
                if scenario == "changed lease" {
                    run.epoch += 1;
                }
                reply(&mut stream, &active, ServerResult::ActiveRun(Some(run))).await;
            }
        }
        let check = read_request(&mut stream).await;
        assert!(
            matches!(check.action, ClientAction::GetChatModels {session_id} if session_id == id)
        );
        reply(&mut stream, &check, ServerResult::ChatModels(state)).await;
    });
    let mut worker = worker(paths);
    let (tx, mut rx) = mpsc::channel(8);
    worker.updates = tx;
    worker.attached = Some(session);
    worker
        .handle(Action::ReduceContext(Box::new(decision)))
        .await
        .unwrap();
    let Some(Update::ReducedContext {
        request: seen,
        result,
    }) = rx.recv().await
    else {
        panic!("expected a context reply")
    };
    assert_eq!(request, seen);
    assert_eq!(result.is_ok(), scenario == "confirmed", "{scenario}");
    if scenario == "ambiguous" {
        assert!(
            matches!(rx.recv().await, Some(Update::ChatModels {state: Some(readback), change: None, ..})
            if readback.preferences.revision == 4)
        );
    }
    assert!(worker.pending.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn draft_image_preparation_uses_the_clipboard_bytes_without_a_daemon() {
    let mut bytes = Vec::new();
    ::image::RgbImage::new(64, 32)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            ::image::ImageFormat::Png,
        )
        .unwrap();
    let file = Attachment::image("[Image 1]".to_owned(), bytes).unwrap();
    let source = file.item.source.clone();
    let (_directory, paths, listener) = fixture();
    drop(listener);
    let mut client = worker(paths);
    let (updates, mut rx) = mpsc::channel(2);
    client.updates = updates;
    let owner = std::sync::Arc::new((SessionId::new(), BranchId::new()));
    client
        .handle(Action::PrepareDraftImage(
            file,
            ImageProtocol::Kitty,
            std::sync::Arc::downgrade(&owner),
        ))
        .await
        .unwrap();
    let Some(Update::ImageFetched(id, ImageProtocol::Kitty, Ok(prepared), scope)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected a locally decoded picture")
    };
    assert!(scope.ptr_eq(&std::sync::Arc::downgrade(&owner)));
    assert_eq!(id, source.sha256);
    assert_eq!(prepared.dimensions.width, 64);
    assert_eq!(prepared.dimensions.height, 32);
}
/// A retry must still belong to the requesting frame, chat and branch.
/// Simulate a drop after the request, then reconnect a worker that no
/// longer owns that image. No byte may be sent on the fresh connection.
#[tokio::test]
async fn image_retries_stop_for_a_retired_draft_or_changed_binding() {
    tokio::time::timeout(Duration::from_secs(10), async {
        use std::sync::Arc;
        for change in ["draft", "branch", "chat", "switch"] {
            let (_directory, paths, listener) = fixture();
            let mut worker = worker(paths);
            let owner = attach_image_reader(&mut worker);
            let scope = Arc::downgrade(&owner);
            let (tx, mut rx) = mpsc::channel(8);
            worker.updates = tx;
            let source = BlobRef {
                sha256: "a".repeat(64),
                byte_length: 20,
                media_type: "image/png".into(),
            };
            let dropped = async {
                let (socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut BufReader::new(socket)).await;
                assert!(matches!(request.action, ClientAction::ReadBlob { .. }));
            };
            let (result, _) = tokio::join!(
                worker.handle(Action::FetchImage(
                    source,
                    ImageProtocol::Kitty,
                    scope.clone()
                )),
                dropped
            );
            result.unwrap();
            assert!(rx.try_recv().is_err());
            match change {
                "draft" => drop(owner),
                "branch" => worker.attached.as_mut().unwrap().active_branch = BranchId::new(),
                "chat" => worker.attached = Some(session().0),
                _ => worker.pending_attach = Some(SessionId::new()),
            }
            worker.client = Some(connect(&worker.paths).await.unwrap());
            worker.retry_image_fetch().await;
            worker.retry_image_fetch().await;
            if change != "draft" {
                assert!(
                    matches!(rx.try_recv(), Ok(Update::ImageReadStopped(old)) if old.ptr_eq(&scope))
                );
            }
            assert!(rx.try_recv().is_err());
            let (socket, _) = listener.accept().await.unwrap();
            drop(worker);
            assert_eq!(
                BufReader::new(socket)
                    .read_line(&mut String::new())
                    .await
                    .unwrap(),
                0
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn removing_a_draft_mid_read_retires_the_following_image_chunks() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let mut worker = worker(paths);
        let owner = attach_image_reader(&mut worker);
        let scope = std::sync::Arc::downgrade(&owner);
        let (tx, mut rx) = mpsc::channel(8);
        worker.updates = tx;
        let source = BlobRef {
            sha256: "a".repeat(64),
            byte_length: u64::from(MAX_BLOB_CHUNK_BYTES) + 1,
            media_type: "image/png".into(),
        };
        let response = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(matches!(&request.action,
                ClientAction::ReadBlob { reference, offset:0, length:MAX_BLOB_CHUNK_BYTES } if reference == &source));
            drop(owner);
            reply(&mut stream, &request, ServerResult::BlobChunk {
                reference: source.clone(),
                offset: 0,
                bytes: vec![0;MAX_BLOB_CHUNK_BYTES as usize],
            }).await;
            stream
        };
        let (result, mut stream) = tokio::join!(
            worker.handle(Action::FetchImage(source.clone(), ImageProtocol::Kitty, scope)),
            response
        );
        result.unwrap();
        assert!(worker.client.is_some());
        assert!(rx.try_recv().is_err());
        drop(worker);
        assert_eq!(stream.read_line(&mut String::new()).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn workspace_refusal_queues_the_same_input_once_across_a_lost_receipt() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = session();
        let (updates, mut received) = mpsc::channel(8);
        let mut client = worker(paths);
        client.attached = Some(chat.clone());
        client.branch = Some(branch.clone());
        client.updates = updates;
        let file = Attachment::text("notes.txt".into(), "contents".into()).item;
        let prompt = UserPrompt::new(
            "/review notes.txt".into(),
            vec![Attachment::stored(file.clone())],
        );
        client.pending = Some(
            prompt_pending(
                chat.clone(),
                branch.clone(),
                &prompt,
                Some("frozen template"),
                None,
                None,
            )
            .unwrap(),
        );
        let server = async {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let start = read_request(&mut stream).await;
            let ClientAction::StartTurn(request) = &start.action else {
                panic!()
            };
            let Command::BeginTurn { user_node_id, .. } = request.command else {
                panic!()
            };
            reply_result(
                &mut stream,
                &start,
                Err(ProtocolError::new(ErrorCode::Conflict, "busy")
                    .with_detail(ErrorDetail::WorkspaceBusy)),
            )
            .await;
            let first = read_request(&mut stream).await;
            let ClientAction::Execute(command) = &first.action else {
                panic!()
            };
            let Command::QueueWorkspaceInput {
                expected_metadata_revision,
                session_id,
                branch_id,
                expected_revision,
                input,
            } = &command.command
            else {
                panic!()
            };
            assert_eq!(command.id, request.id);
            assert_eq!(*expected_metadata_revision, chat.metadata_revision);
            assert_eq!(input.id, user_node_id);
            assert_eq!(
                (*session_id, *branch_id, *expected_revision),
                (chat.id, branch.id, branch.context_revision)
            );
            assert_eq!(input.text.complete(), Some("/review notes.txt"));
            assert_eq!(input.expanded, Some("frozen template".into()));
            assert_eq!(input.attachments, [file]);
            drop(stream);
            for id in [NodeId::new(), input.id] {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let retry = read_request(&mut stream).await;
                assert!(
                    matches!(&retry.action, ClientAction::Execute(replayed) if replayed == command)
                );
                let receipt = command_receipt(command, CommandResult::QueuedInput(id));
                reply(&mut stream, &retry, receipt).await;
                if id == input.id {
                    let _refresh = read_request(&mut stream).await;
                    while let Some(update) = received.recv().await {
                        match update {
                            Update::Status(_) => {}
                            Update::SteeringAccepted {
                                waiting_for_workspace: true,
                                input_id,
                                preview,
                                ..
                            } => {
                                assert_eq!(input_id, user_node_id);
                                assert_eq!(preview, prompt.text);
                                assert!(received.try_recv().is_err());
                                return;
                            }
                            _ => panic!("unexpected update before the queue receipt"),
                        }
                    }
                    panic!("missing receipt");
                }
            }
        };
        tokio::select! {
            () = server => {}
            () = async {
                for _ in 0..3 {
                    client.finish_pending().await.unwrap();
                    assert!(client.pending.is_some());
                }
            } => panic!("refresh must wait for the server")
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_read_after_a_queue_receipt_cannot_reject_the_next_send() {
    let (_directory, paths, listener) = fixture();
    let (chat, branch) = session();
    let mut client = worker(paths);
    client.attached = Some(chat);
    client.branch = Some(branch);
    let (updates, mut rx) = mpsc::channel(8);
    client.updates = updates;
    let server = async {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let refresh = read_request(&mut stream).await;
        reply_result(
            &mut stream,
            &refresh,
            Err(ProtocolError::new(
                ErrorCode::Conflict,
                "fixture read refused",
            )),
        )
        .await;
    };
    let (result, ()) = tokio::join!(client.refresh_while_editing(), server);
    result.unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(Update::Status(text)) if text.contains("fixture read refused"))
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn an_older_shared_child_refusal_returns_the_draft_and_releases_the_worker() {
    let (_directory, paths, listener) = fixture();
    let (chat, branch) = session();
    let mut client = worker(paths);
    client.attached = Some(chat.clone());
    client.pending = Some(prompt_pending(chat, branch, &"draft".into(), None, None, None).unwrap());
    let (updates, mut rx) = mpsc::channel(8);
    client.updates = updates;
    let server = async {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let first = read_request(&mut stream).await;
        reply_result(
            &mut stream,
            &first,
            Err(ProtocolError::new(
                ErrorCode::Busy,
                "a shared child is still working in this directory",
            )),
        )
        .await;
    };
    let (_, result) = tokio::join!(server, client.finish_pending());
    result.unwrap();
    assert!(client.pending.is_none());
    assert!(
        matches!(rx.try_recv(),Ok(Update::Error {message, draft:Some(text)})
        if text == "draft" && message.contains("shared agent") && !message.contains("reconnect"))
    );
}
