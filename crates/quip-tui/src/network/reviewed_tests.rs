use super::*;
use crate::terminal::input::TurnStart;
use quip_types::secret_use::{Exchange, Reply};

fn prepare(worker: &mut Worker) -> (Action, oneshot::Receiver<TurnStart>, mpsc::Receiver<Update>) {
    let (sender, receiver) = oneshot::channel();
    let (updates, events) = mpsc::channel(8);
    let (session, branch) = session();
    worker.attached = Some(session.clone());
    worker.branch = Some(branch.clone());
    worker.input_queue = Some((branch.id, Vec::new()));
    worker.goal_card = Some(None);
    worker.updates = updates;
    let action = Action::Submit {
        review: Some(sender),
        check_goal: None,
        from_queue: None,
        supersede: None,
        attachments: Vec::new(),
        session,
        branch,
        text: "Check status".into(),
    };
    (action, receiver, events)
}

#[tokio::test]
async fn review_cannot_be_retargeted_or_used_to_flush_other_input() {
    for case in [
        "literal",
        "template",
        "borrowed",
        "unknown goal",
        "replace",
        "branch",
        "stale queue",
        "private",
        "fresh",
    ] {
        let (_dir, paths, _listener) = fixture();
        let mut worker = worker(paths);
        let (mut action, receiver, mut events) = prepare(&mut worker);
        let Action::Submit {
            session,
            branch,
            from_queue,
            supersede,
            check_goal,
            ..
        } = &mut action
        else {
            unreachable!()
        };
        match case {
            "literal" => *from_queue = Some(QueuedText::Literal),
            "template" => *from_queue = Some(QueuedText::Template),
            "borrowed" => {
                *from_queue = Some(QueuedText::Borrowed(QueuedDraftId {
                    goal_id: GoalId::new(),
                    input_id: NodeId::new(),
                }))
            }
            "unknown goal" => *check_goal = Some(QueuedInputKind::Steering),
            "replace" => {
                *supersede = Some(RunLease {
                    run_id: RunId::new(),
                    epoch: 1,
                })
            }
            "branch" => branch.context_revision += 1,
            "stale queue" => worker.input_queue = None,
            "private" => worker.private_scope = Some(session.id),
            "fresh" => worker.fresh.id = Some(session.id),
            _ => unreachable!(),
        }
        tokio::time::timeout(Duration::from_secs(2), worker.handle(action))
            .await
            .unwrap()
            .unwrap();
        assert!(receiver.await.is_err());
        assert!(
            matches!(events.try_recv(), Ok(Update::Error { draft: Some(draft), .. }) if draft == "Check status"),
            "{case}"
        );
        assert!(worker.pending.is_none() && worker.client.is_none());
    }
}

#[tokio::test]
async fn reviewed_submission_never_reenters_the_retry_queue() {
    for case in ["unsent", "refused", "lost", "internal"] {
        let (_dir, paths, _listener) = fixture();
        let mut worker = worker(paths);
        let (action, receiver, mut events) = prepare(&mut worker);
        let mut channel = Some(receiver);
        if case == "unsent" {
            drop(channel.take());
        }
        let terminal = async move {
            if let Some(receiver) = channel {
                let start = receiver.await.unwrap();
                assert!(
                    matches!(&start.request.command, Command::BeginTurn {message, ..}
                    if *message == Message::text(Role::User, "Check status"))
                );
                if case == "internal" {
                    assert!(
                        start
                            .reply
                            .send(Err(RuntimeError::Remote(ProtocolError::new(
                                ErrorCode::Internal,
                                "after commit",
                            ))))
                            .is_ok()
                    );
                } else if case == "refused" {
                    assert!(
                        start
                            .reply
                            .send(Err(RuntimeError::Remote(ProtocolError::new(
                                ErrorCode::Busy,
                                "retry the same command ID",
                            ))))
                            .is_ok()
                    );
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(worker.handle(action), terminal);
            result.unwrap();
        })
        .await
        .unwrap();
        let Ok(Update::Error { message, draft }) = events.try_recv() else {
            panic!("missing outcome")
        };
        if matches!(case, "lost" | "internal") {
            assert!(draft.is_none() && message.contains("outcome unknown"));
        } else {
            assert_eq!(draft.as_deref(), Some("Check status"));
        }
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none() && worker.client.is_none() && events.try_recv().is_err());
    }
}

#[tokio::test]
async fn review_binding_requires_the_kernel_peer_and_both_local_roots() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        std::fs::create_dir_all(&paths.config).unwrap();
        let (chat, branch) = session();
        let mut client = Client::connect(&paths).await.unwrap();
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let identity = DaemonIdentity {
            instance_id: CommandId::new(),
            pid: std::process::id(),
            state_dir: paths.state.canonicalize().unwrap(),
            config_dir: paths.config.canonicalize().unwrap(),
            executable: "/fixture/quip".into(),
            service_id: None,
        };
        assert_eq!(client.local_review_peer(), Some(identity.pid));
        for change in ["proxy", "config", "state", "admission", "branch", "root", "daemon", "nil", "unexpected", "generation", "replacement", "closed", "secondary", "valid"] {
            let registration = CommandId::new();
            let mut status = LifecycleStatus {
                identity: identity.clone(),
                generation: 1,
                admission_open: true,
                operation: None,
                settings: None,
                goals_paused_at_startup: 0,
                update_busy: false,
            };
            let mut current = branch.clone();
            match change {
                "proxy" => status.identity.pid += 1,
                "config" => status.identity.config_dir = "/other".into(),
                "state" => status.identity.state_dir = "/other".into(),
                "admission" => status.admission_open = false,
                "branch" => current.id = BranchId::new(),
                "root" => current.session_id = SessionId::new(),
                "daemon" | "nil" | "unexpected" | "generation" | "replacement" | "closed" | "secondary" | "valid" => {}
                _ => unreachable!(),
            }
            let (binding, ()) = tokio::join!(
                ReviewBinding::capture_fixture(&mut client, &paths, &chat),
                async {
                    let inspect = read_request(&mut stream).await;
                    assert!(matches!(inspect.action, ClientAction::Lifecycle(LifecycleCommand::Inspect)));
                    reply(&mut stream, &inspect, ServerResult::Lifecycle(status.clone())).await;
                    if matches!(change, "proxy" | "config" | "state" | "admission") {
                        return;
                    }
                    let get = read_request(&mut stream).await;
                    assert!(matches!(get.action, ClientAction::GetBranch {branch_id} if branch_id == branch.id));
                    reply(&mut stream, &get, ServerResult::Branch(current)).await;
                    if matches!(change, "branch" | "root") {
                        return;
                    }
                    // No retry is answered. Every new capture must start with Inspect.
                    let register = read_request(&mut stream).await;
                    let expected = Exchange::Register {
                        root: chat.id,
                        branch: branch.id,
                        revision: branch.context_revision,
                    };
                    assert!(matches!(&register.action, ClientAction::SecretReview(action) if **action == expected));
                    let valid = identity.instance_id;
                    let response = match change {
                        "daemon" => Reply::Registered { daemon: CommandId::new(), registration },
                        "nil" => Reply::Registered { daemon: valid, registration: CommandId(Default::default()) },
                        "unexpected" => Reply::Recorded,
                        "generation" | "replacement" | "closed" | "secondary" | "valid" => Reply::Registered { daemon: valid, registration },
                        _ => unreachable!(),
                    };
                    reply(&mut stream, &register, ServerResult::SecretReview(Box::new(response))).await;
                    if matches!(change, "generation" | "replacement" | "closed" | "secondary" | "valid") {
                        let inspect = read_request(&mut stream).await;
                        assert!(matches!(inspect.action, ClientAction::Lifecycle(LifecycleCommand::Inspect)));
                        match change {
                            "generation" => status.generation += 1,
                            "replacement" => status.identity.instance_id = CommandId::new(),
                            "closed" => status.admission_open = false,
                            _ => {}
                        }
                        reply(&mut stream, &inspect, ServerResult::Lifecycle(status)).await;
                    }
                }
            );
            assert_eq!(binding.is_some(), matches!(change, "secondary" | "valid"), "{change}");
            if let Some(binding) = binding {
                assert_eq!(binding.identity, identity);
                assert_eq!(binding.branch, branch);
                assert_eq!(binding.registration, registration);
                assert!(!binding.cancelled.is_cancelled());
                let mut changed_paths = paths.clone();
                changed_paths.state = paths.config.clone();
                assert!(!binding.matches_paths(&changed_paths));
                let mut second = Client::connect(&paths).await.unwrap();
                let mut peer = BufReader::new(listener.accept().await.unwrap().0);
                let mut latest = LifecycleStatus {
                    identity: identity.clone(),
                    generation: 1,
                    admission_open: true,
                    operation: None,
                    settings: None,
                    goals_paused_at_startup: 0,
                    // Active work can delay an automatic update.
                    update_busy: true,
                };
                let (permit, ()) = tokio::join!(binding.checkpoint(&mut second), async {
                    let request = read_request(&mut peer).await;
                    assert!(matches!(request.action, ClientAction::Lifecycle(LifecycleCommand::Inspect)));
                    reply(&mut peer, &request, ServerResult::Lifecycle(latest.clone())).await;
                });
                let permit = permit.unwrap();
                assert!(permit.confirm().await);
                if change == "valid" {
                    drop(client);
                    assert!(binding.cancelled.is_cancelled());
                    assert!(!permit.confirm().await);
                    break;
                }
                latest.generation += 1;
                let (changed, ()) = tokio::join!(binding.checkpoint(&mut second), async {
                    let request = read_request(&mut peer).await;
                    reply(&mut peer, &request, ServerResult::Lifecycle(latest)).await;
                });
                assert!(changed.is_none());
                assert!(binding.cancelled.is_cancelled());
                assert!(!permit.confirm().await);
                assert!(binding.checkpoint(&mut second).await.is_none());
            }
        }
    }).await.unwrap();
}

#[tokio::test]
async fn review_binding_expires_on_rebind_or_lost_exchange() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (chat, _) = session();
        for rebind in [true, false] {
            let mut client = Client::connect(&paths).await.unwrap();
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let lost = CancellationToken::new();
            client.hold_review_binding(lost.clone().drop_guard());
            let action = if rebind {
                ClientAction::BindSession {
                    session_id: chat.id,
                }
            } else {
                ClientAction::GetSession {
                    session_id: chat.id,
                }
            };
            // A successful same-session bind must still revoke before any
            // response. An ordinary read keeps its guard until interrupted.
            tokio::select! {
                _ = client.request(action) => panic!("unexpected reply"),
                () = async {
                    let _request = read_request(&mut stream).await;
                    assert_eq!(lost.is_cancelled(), rebind);
                } => (),
            }
            assert!(client.needs_reconnect());
            assert!(lost.is_cancelled());
        }
    })
    .await
    .unwrap();
}

type Stream = BufReader<tokio::net::UnixStream>;

async fn inspect_primary(stream: &mut Stream, status: &LifecycleStatus) {
    let inspect = read_request(stream).await;
    assert!(matches!(
        inspect.action,
        ClientAction::Lifecycle(LifecycleCommand::Inspect)
    ));
    reply(stream, &inspect, ServerResult::Lifecycle(status.clone())).await;
}

async fn registered(
    worker: &mut Worker,
    listener: &UnixListener,
    status: &LifecycleStatus,
    registration: CommandId,
) -> (ReviewBinding, Stream) {
    let chat = worker.attached.as_ref().unwrap();
    let branch = worker.branch.as_ref().unwrap();
    let mut client = Client::connect(&worker.paths).await.unwrap();
    let mut stream = BufReader::new(listener.accept().await.unwrap().0);
    let (binding, ()) = tokio::join!(
        ReviewBinding::capture_fixture(&mut client, &worker.paths, chat),
        async {
            inspect_primary(&mut stream, status).await;
            let get = read_request(&mut stream).await;
            assert!(
                matches!(get.action, ClientAction::GetBranch { branch_id } if branch_id == branch.id)
            );
            reply(&mut stream, &get, ServerResult::Branch(branch.clone())).await;
            let register = read_request(&mut stream).await;
            assert!(
                matches!(&register.action, ClientAction::SecretReview(action) if matches!(**action, Exchange::Register { .. }))
            );
            let receipt = Reply::Registered {
                daemon: status.identity.instance_id,
                registration,
            };
            reply(
                &mut stream,
                &register,
                ServerResult::SecretReview(Box::new(receipt)),
            )
            .await;
            inspect_primary(&mut stream, status).await;
        }
    );
    let binding = binding.unwrap();
    worker.review_lifetime = Some(reviewed::Primary::new(&binding));
    worker.client = Some(client);
    (binding, stream)
}

fn primary_status(paths: &RuntimePaths) -> LifecycleStatus {
    std::fs::create_dir_all(&paths.config).unwrap();
    LifecycleStatus {
        identity: DaemonIdentity {
            instance_id: CommandId::new(),
            pid: std::process::id(),
            state_dir: paths.state.canonicalize().unwrap(),
            config_dir: paths.config.canonicalize().unwrap(),
            executable: "/fixture/quip".into(),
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

#[tokio::test]
async fn review_binding_expires_when_the_worker_forgets_its_chat() {
    let (_dir, paths, listener) = fixture();
    let status = primary_status(&paths);
    let mut worker = worker(paths);
    let (_, _, _events) = prepare(&mut worker);
    let (binding, _peer) = registered(&mut worker, &listener, &status, CommandId::new()).await;
    assert!(worker.forget_attached().is_some());
    assert!(binding.cancelled.is_cancelled());
}

#[tokio::test]
async fn primary_checks_read_the_registered_socket_and_never_retry() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for case in ["current", "advanced", "daemon", "metadata", "branch", "generation", "interrupted"] {
            let (_dir, paths, listener) = fixture();
            let mut status = primary_status(&paths);
            let mut worker = worker(paths);
            let (_, _, mut events) = prepare(&mut worker);
            let (binding, mut stream) = registered(&mut worker, &listener, &status, CommandId::new()).await;
            let mut chat = worker.attached.clone().unwrap();
            let mut expected = binding.branch.clone();
            if case == "advanced" {
                expected.context_revision += 1;
                expected.head = Some(NodeId::new());
                worker.branch = Some(expected.clone());
            }
            let (tx, mut rx) = mpsc::channel(1);
            let serve = async {
                if case == "daemon" {
                    status.identity.instance_id = CommandId::new();
                }
                inspect_primary(&mut stream, &status).await;
                if case == "daemon" {
                    return Some(stream);
                }
                let get = read_request(&mut stream).await;
                assert!(matches!(get.action, ClientAction::GetSession { session_id } if session_id == chat.id));
                if case == "interrupted" {
                    return None;
                }
                if case == "metadata" {
                    chat.metadata_revision += 1;
                }
                reply(&mut stream, &get, ServerResult::Session(chat)).await;
                if case == "metadata" {
                    return Some(stream);
                }
                let get = read_request(&mut stream).await;
                assert!(matches!(get.action, ClientAction::GetBranch { branch_id } if branch_id == expected.id));
                let mut branch = expected.clone();
                if case == "branch" {
                    branch.head = Some(NodeId::new());
                }
                reply(&mut stream, &get, ServerResult::Branch(branch)).await;
                if case == "branch" {
                    return Some(stream);
                }
                if case == "generation" {
                    status.generation += 1;
                }
                inspect_primary(&mut stream, &status).await;
                // A reply does not end the primary connection. Darwin
                // needs the peer to stay open for the final PID check.
                Some(stream)
            };
            let (valid, (), _peer) = tokio::join!(
                verify_primary(&tx, &binding, &expected),
                async { worker.handle(rx.recv().await.unwrap()).await.unwrap() },
                serve
            );
            assert_eq!(valid, matches!(case, "current" | "advanced"), "{case}");
            assert_eq!(binding.cancelled.is_cancelled(), !valid);
            assert_eq!(worker.client.is_none(), case == "interrupted");
            assert!(!worker.command_pending() && events.try_recv().is_err() && rx.try_recv().is_err());
        }
    }).await.unwrap();
}

#[tokio::test]
async fn primary_holds_refresh_until_the_dedicated_receipt_is_checked() {
    tokio::time::timeout(Duration::from_secs(20), async {
        for case in ["receipt", "cancel", "timeout", "destination", "disconnect"] {
            let (_dir, paths, listener) = fixture();
            let status = primary_status(&paths);
            let mut worker = worker(paths);
            let (_, _, mut updates) = prepare(&mut worker);
            let (binding, mut stream) =
                registered(&mut worker, &listener, &status, CommandId::new()).await;
            let mut session = worker.attached.clone().unwrap();
            let mut advanced = binding.branch.clone();
            advanced.context_revision += 1;
            let (tx, mut actions) = mpsc::channel(1);
            let mut dispatch = Box::pin(async {
                worker.handle(actions.recv().await.unwrap()).await.unwrap();
                // A fast turn has already finished at the next refresh.
                worker.emit(Update::Branch(advanced.clone())).await;
                worker.emit(Update::Run(None)).await;
            });
            let hold = tokio::select! {
                biased;
                () = &mut dispatch => panic!("refresh overtook the dedicated receipt"),
                (hold, ()) = async {
                    tokio::join!(hold_primary(&tx, &binding, &binding.branch), async {
                        inspect_primary(&mut stream, &status).await;
                        let get = read_request(&mut stream).await;
                        assert!(matches!(get.action, ClientAction::GetSession { session_id } if session_id == session.id));
                        reply(&mut stream, &get, ServerResult::Session(session.clone())).await;
                        let get = read_request(&mut stream).await;
                        assert!(matches!(get.action, ClientAction::GetBranch { branch_id } if branch_id == binding.branch.id));
                        reply(&mut stream, &get, ServerResult::Branch(binding.branch.clone())).await;
                        inspect_primary(&mut stream, &status).await;
                    })
                } => hold.unwrap(),
            };
            assert!(futures_util::poll!(&mut dispatch).is_pending());
            assert!(updates.try_recv().is_err());
            match case {
                "receipt" => {
                    assert!(hold.finish());
                    dispatch.await;
                }
                "cancel" => {
                    drop(hold);
                    dispatch.await;
                }
                "timeout" => {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(11)).await;
                    dispatch.await;
                    tokio::time::resume();
                    assert!(!hold.finish());
                }
                "destination" | "disconnect" => {
                    let changed = async {
                        let get = read_request(&mut stream).await;
                        assert!(matches!(get.action, ClientAction::GetSession { session_id } if session_id == session.id));
                        if case == "disconnect" {
                            drop(stream);
                            return;
                        }
                        session.metadata_revision += 1;
                        reply(&mut stream, &get, ServerResult::Session(session)).await;
                    };
                    tokio::join!(dispatch, changed);
                    assert!(!hold.finish());
                }
                _ => unreachable!(),
            }
            assert_eq!(binding.cancelled.is_cancelled(), case != "receipt", "{case}");
            assert!(matches!(updates.try_recv(), Ok(Update::Branch(branch)) if branch == advanced));
            assert!(matches!(updates.try_recv(), Ok(Update::Run(None))));
            assert!(updates.try_recv().is_err());
            assert!(!worker.command_pending() && actions.try_recv().is_err());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn primary_checks_reject_unrelated_or_stale_workers_before_io() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for case in [
            "witness",
            "pending",
            "attachment",
            "branch",
            "reconnect",
            "registration",
            "full",
            "closed",
        ] {
            let (_dir, paths, listener) = fixture();
            let status = primary_status(&paths);
            let mut worker = worker(paths);
            let (_, _, mut events) = prepare(&mut worker);
            let (mut binding, _peer) =
                registered(&mut worker, &listener, &status, CommandId::new()).await;
            let (tx, mut rx) = mpsc::channel(1);
            let mut other = None;
            let mut replacement = None;
            match case {
                "witness" => {
                    // A second capture repeats even the registration ID.
                    let mut second = super::worker(worker.paths.clone());
                    second.attached.clone_from(&worker.attached);
                    second.branch.clone_from(&worker.branch);
                    let (different, socket) =
                        registered(&mut second, &listener, &status, binding.registration).await;
                    other = Some((second, different));
                    replacement = Some(socket);
                }
                "pending" => worker.pending_attach = Some(binding.branch.session_id),
                "attachment" => worker.attached.as_mut().unwrap().metadata_revision += 1,
                "branch" => worker.branch.as_mut().unwrap().context_revision += 1,
                "reconnect" => {
                    worker.client = Some(Client::connect(&worker.paths).await.unwrap());
                    replacement = Some(BufReader::new(listener.accept().await.unwrap().0));
                }
                "registration" => binding.registration = CommandId::new(),
                "full" => assert!(tx.try_send(Action::Picker).is_ok()),
                "closed" => rx.close(),
                _ => unreachable!(),
            }
            let caller = other.as_ref().map_or(&binding, |(_, other)| other);
            assert_eq!(caller.cancelled.is_cancelled(), case == "reconnect");
            let mut probe = Box::pin(verify_primary(&tx, caller, &caller.branch));
            let valid = match futures_util::poll!(&mut probe) {
                std::task::Poll::Ready(valid) => valid,
                std::task::Poll::Pending => {
                    assert!(matches!(
                        case,
                        "pending" | "attachment" | "branch" | "witness"
                    ));
                    worker.handle(rx.try_recv().unwrap()).await.unwrap();
                    probe.await
                }
            };
            assert!(!valid, "{case}");
            assert!(caller.cancelled.is_cancelled() && events.try_recv().is_err());
            if case == "witness" {
                assert!(!binding.cancelled.is_cancelled());
            }
            drop(replacement);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn primary_checks_expire_in_queue_or_during_a_read() {
    for case in ["queued", "cancelled", "expired"] {
        let (_dir, paths, listener) = fixture();
        let status = primary_status(&paths);
        let mut worker = worker(paths);
        let (_, _, mut events) = prepare(&mut worker);
        let (binding, _peer) = registered(&mut worker, &listener, &status, CommandId::new()).await;
        let (tx, mut rx) = mpsc::channel(1);
        tokio::time::pause();
        let mut probe = Box::pin(verify_primary(&tx, &binding, &binding.branch));
        assert!(futures_util::poll!(&mut probe).is_pending());
        let action = rx.try_recv().unwrap();
        let mut dispatch = Box::pin(worker.handle(action));
        if case != "queued" {
            assert!(futures_util::poll!(&mut dispatch).is_pending());
        }
        if case == "cancelled" {
            drop(probe);
        } else {
            tokio::time::advance(Duration::from_secs(4)).await;
            assert!(!probe.await);
        }
        dispatch.await.unwrap();
        tokio::time::resume();
        assert!(binding.cancelled.is_cancelled());
        assert!(!worker.command_pending() && events.try_recv().is_err());
        assert_eq!(worker.client.is_some(), case == "queued");
    }
}

#[cfg(feature = "review-installed")]
#[tokio::test]
async fn review_installed_never_falls_back_to_a_scripted_daemon() {
    let (_dir, paths, listener) = fixture();
    std::fs::create_dir_all(&paths.config).unwrap();
    let (chat, _) = session();
    let mut client = Client::connect(&paths).await.unwrap();
    let mut stream = BufReader::new(listener.accept().await.unwrap().0);
    let status = LifecycleStatus {
        identity: DaemonIdentity {
            instance_id: CommandId::new(),
            pid: std::process::id(),
            state_dir: paths.state.canonicalize().unwrap(),
            config_dir: paths.config.canonicalize().unwrap(),
            executable: "/fixture/quip".into(),
            // Fails eligibility before any service manager or disk probe.
            service_id: None,
        },
        generation: 0,
        admission_open: true,
        operation: None,
        settings: None,
        goals_paused_at_startup: 0,
        update_busy: false,
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        let capture = async {
            assert!(
                ReviewBinding::capture(&mut client, &paths, &chat)
                    .await
                    .is_none()
            );
            drop(client);
        };
        let daemon = async {
            let request = read_request(&mut stream).await;
            assert!(matches!(
                request.action,
                ClientAction::Lifecycle(LifecycleCommand::Inspect)
            ));
            reply(&mut stream, &request, ServerResult::Lifecycle(status)).await;
            assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        };
        tokio::join!(capture, daemon);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn primary_reports_a_reviewed_turn_ending_between_polls() {
    use super::summaries::{
        active_run, attached_worker, drain, get_branch, get_session, mailbox, queued_inputs,
        read_branch, serve,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_dir, paths, listener) = fixture();
        let status = primary_status(&paths);
        let (chat, branch) = session();
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        let (_binding, mut stream) =
            registered(&mut worker, &listener, &status, CommandId::new()).await;
        assert!(worker.run.is_none());
        let steps = vec![
            get_session(&chat),
            get_branch(&branch, 2),
            read_branch(&[]),
            active_run(None),
            get_branch(&branch, 2),
            queued_inputs(),
            mailbox(),
            get_session(&chat),
            get_branch(&branch, 2),
            active_run(None),
            mailbox(),
        ];
        let ((), ()) = tokio::join!(serve(&mut stream, steps), async {
            worker.refresh().await.unwrap();
            let updates = drain(&mut rx);
            let changed = updates
                .iter()
                .position(|event| matches!(event, Update::Branch(_)))
                .unwrap();
            let idle = updates
                .iter()
                .position(|event| matches!(event, Update::Run(None)))
                .unwrap();
            assert!(idle > changed);
            worker.refresh().await.unwrap();
            assert!(
                !drain(&mut rx)
                    .iter()
                    .any(|event| matches!(event, Update::Run(_)))
            );
        });
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reviewed_answer_and_immediate_reuse_share_the_same_branch_revision() {
    use super::summaries::{
        active_run, attached_worker, drain, get_branch, get_session, mailbox, queued_inputs,
        read_branch, read_newer, serve,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_dir, paths, listener) = fixture();
        let status = primary_status(&paths);
        let (chat, branch) = session();
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        worker.goal_card = Some(None);
        let (binding, mut stream) =
            registered(&mut worker, &listener, &status, CommandId::new()).await;
        let node = |parent| ConversationNode {
            id: NodeId::new(),
            parent,
            session_id: chat.id,
            branch_id: branch.id,
            created_at: 1,
            step_ms: None,
            payload: NodePayload::Message(Message::text(Role::Assistant, "Checked.")),
        };
        let mut page = vec![node(None)];
        for _ in 1..6 {
            page.push(node(page.last().map(|item| item.id)));
        }
        let head = |n: usize| Branch {
            head: Some(page[n - 1].id),
            context_revision: n as u64 + 1,
            ..branch.clone()
        };
        let sample = |n| get_branch(&head(n), head(n).context_revision);
        // The head moves twice on the first poll, then once between
        // reading the revision and the page on both subsequent polls.
        let steps = vec![
            get_session(&chat),
            sample(1),
            read_branch(&page[..2]),
            sample(3),
            get_session(&chat),
            sample(3),
            read_branch(&page[..4]),
            sample(4),
            active_run(None),
            sample(4),
            queued_inputs(),
            mailbox(),
        ];
        tokio::join!(serve(&mut stream, steps), async {
            worker.refresh().await.unwrap();
            assert_eq!(worker.branch.as_ref(), Some(&binding.branch));
            assert!(drain(&mut rx).is_empty());
            worker.refresh().await.unwrap();
        });
        let check = |updates: Vec<Update>, expected: &Branch| {
            let mut updates = updates.iter();
            assert!(updates.any(
                |change| matches!(change, Update::History { branch, nodes, .. }
                    if branch == expected && nodes.last().map(|n| n.id) == branch.head)
            ));
            assert!(updates.any(|change| matches!(change, Update::Branch(b) if b == expected)));
            assert!(updates.any(|change| matches!(change, Update::Run(None))));
        };
        check(drain(&mut rx), &head(4));
        // A consistent incremental read is still stale when the final
        // answer lands just before the run sample. Do not show it as idle.
        tokio::join!(
            serve(
                &mut stream,
                vec![
                    get_session(&chat),
                    sample(5),
                    read_newer(&page[..5]),
                    active_run(None),
                    sample(6),
                ]
            ),
            async { worker.refresh().await.unwrap() }
        );
        assert_eq!(worker.branch.as_ref(), Some(&head(4)));
        assert!(drain(&mut rx).is_empty());
        let after = head(6);
        tokio::join!(
            serve(
                &mut stream,
                vec![
                    get_session(&chat),
                    sample(5),
                    read_newer(&page),
                    sample(6),
                    active_run(None),
                    sample(6),
                    mailbox()
                ]
            ),
            async { worker.refresh().await.unwrap() }
        );
        check(drain(&mut rx), &after);
        let (tx, mut actions) = mpsc::channel(1);
        let (valid, (), ()) = tokio::join!(
            verify_primary(&tx, &binding, &after),
            async { worker.handle(actions.recv().await.unwrap()).await.unwrap() },
            async {
                inspect_primary(&mut stream, &status).await;
                serve(&mut stream, vec![get_session(&chat), sample(6)]).await;
                inspect_primary(&mut stream, &status).await;
            }
        );
        assert!(valid && !binding.cancelled.is_cancelled());
    })
    .await
    .unwrap();
}
