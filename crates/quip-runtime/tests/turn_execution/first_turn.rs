use super::project_trust::{choose, trust_view};
use super::*;

pub(super) async fn draft(fixture: &Fixture, owner: &mut Client) -> (Session, FirstTurnRequest) {
    let open = fixture.ephemeral_create();
    let ClientAction::OpenEphemeral { request, .. } = &open else {
        unreachable!()
    };
    let creation = request.id;
    let CommandResult::Session(mut session) = command(ask(owner, open).await).result else {
        panic!("expected a draft")
    };
    let draft = session.id;
    let view = trust_view(owner, draft).await;
    let view = choose(owner, &view, ProjectTrustChoice::UntrustSession).await;
    assert_eq!(view.session_grant, Some(false));
    let ServerResult::ChatModels(models) = ask(
        owner,
        ClientAction::SetChatModels(ChatModelUpdate {
            session_id: draft,
            expected_revision: 0,
            change: ChatModelChange::Model("fixture-qwen".into()),
        }),
    )
    .await
    else {
        panic!("expected a model")
    };
    session.id = SessionId::new();
    session.root_id = session.id;
    session.active_branch = BranchId::new();
    session.environment = Some(
        EnvironmentStore::open(&fixture.paths.state)
            .unwrap()
            .save([])
            .unwrap(),
    );
    let create = Command::CreateSession {
        id: session.id,
        branch_id: session.active_branch,
        parent_id: None,
        cwd: session.cwd.clone(),
        name: session.name.clone(),
        environment: session.environment,
        tools: None,
    };
    let first = FirstTurnRequest {
        draft,
        creation,
        create,
        trust: FirstTurnTrust::from(&view),
        preferences: models.preferences,
        turn: prompt(&session, 0),
    };
    (session, first)
}

fn start(first: &FirstTurnRequest) -> ClientAction {
    ClientAction::StartFirstTurn(Box::new(first.clone()))
}

async fn absent(observer: &mut Client, id: SessionId) {
    assert!(matches!(
        bounded(observer.request(ClientAction::GetSession { session_id: id })).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::NotFound,
            ..
        }))
    ));
}

async fn refused(client: &mut Client, first: &FirstTurnRequest) {
    let result = bounded(client.request(start(first))).await;
    assert!(
        matches!(
            result,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::Conflict | ErrorCode::InvalidRequest,
                ..
            }))
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn simultaneous_first_sends_have_one_receipt_and_one_model_request_even_after_restart() {
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (daemon, mut owner) = f.start(&endpoint).await;
    let (session, first) = draft(&f, &mut owner).await;
    let mut sender = Client::connect(&f.paths).await.unwrap();
    let mut other = Client::connect(&f.paths).await.unwrap();
    absent(&mut other, session.id).await;
    let slow = fault::FaultPlan::new()
        .at(
            "first_turn.prepare",
            fault::Action::Delay(Duration::from_millis(200)),
        )
        .scoped(f.paths.state.clone())
        .install();
    let (accepted, retry) = tokio::join!(
        ask(&mut sender, start(&first)),
        ask(&mut other, start(&first))
    );
    let receipt = command(accepted);
    assert_eq!(receipt, command(retry));
    assert_eq!(slow.hits("first_turn.prepare"), 1);
    drop(slow);
    let run = receipt_run(&receipt);
    assert_eq!(run.session_id, session.id);
    drop(sender);
    drop(owner);
    let (mut stream, _) = request(&listener).await;
    assert_eq!(command(ask(&mut other, start(&first)).await), receipt);
    assert_eq!(
        trust_view(&mut other, session.id).await.session_grant,
        Some(false)
    );
    let ServerResult::ChatModels(state) = ask(
        &mut other,
        ClientAction::GetChatModels {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("missing saved models")
    };
    assert_eq!(state.preferences, first.preferences);
    let mut changed = first.clone();
    changed.trust.session_grant = None;
    refused(&mut other, &changed).await;
    reply(
        &mut stream,
        &(delta(json!({"content":"once"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut other, run.id).await.state,
        RunState::Completed
    );
    let nodes = history(&mut other, session.active_branch).await;
    assert_eq!(
        nodes
            .iter()
            .filter(|n| matches!(&n.payload, NodePayload::Message(m) if m.role == Role::User))
            .count(),
        1
    );
    drop(other);
    daemon.stop().await;
    fs::rename(&f.cwd, f.cwd.with_file_name("moved")).unwrap();
    let (daemon, mut reader) = f.start(&endpoint).await;
    assert_eq!(command(ask(&mut reader, start(&first)).await), receipt);
    assert_eq!(history(&mut reader, session.active_branch).await, nodes);
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop(reader);
    daemon.stop().await;

    let (daemon, mut reader) = f.start_config(None).await;
    assert_eq!(command(ask(&mut reader, start(&first)).await), receipt);
    assert!(matches!(
        bounded(reader.request(start(&changed))).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    let mut fresh = first.clone();
    fresh.turn.id = CommandId::new();
    assert!(matches!(
        bounded(reader.request(start(&fresh))).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        }))
    ));
    assert_eq!(history(&mut reader, session.active_branch).await, nodes);
    drop(reader);
    daemon.stop().await;
}

#[tokio::test]
async fn changed_draft_refuses_before_any_chat_or_provider_request() {
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (daemon, mut owner) = f.start(&endpoint).await;
    let (target, first) = draft(&f, &mut owner).await;
    let mut sender = Client::connect(&f.paths).await.unwrap();
    refused(&mut owner, &first).await;
    for fault in 0..6 {
        let mut changed = first.clone();
        let Command::CreateSession {
            environment, tools, ..
        } = &mut changed.create
        else {
            unreachable!()
        };
        match fault {
            0 => changed.creation = CommandId::new(),
            1 => changed.preferences.revision += 1,
            2 => changed.trust.manifest_digest.push('x'),
            3 => {
                *environment = Some(
                    EnvironmentStore::open(&f.paths.state)
                        .unwrap()
                        .save([("SHELL".into(), "/missing".into())])
                        .unwrap(),
                )
            }
            4 => {
                *tools = Some(ToolFlags {
                    tools: Some(vec!["read".into()]),
                    ..Default::default()
                })
            }
            _ => changed.preferences.model = Some("different".into()),
        }
        refused(&mut sender, &changed).await;
        absent(&mut sender, target.id).await;
    }
    let view = trust_view(&mut owner, first.draft).await;
    choose(&mut owner, &view, ProjectTrustChoice::TrustSession).await;
    refused(&mut sender, &first).await;
    absent(&mut sender, target.id).await;
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop((owner, sender));
    daemon.stop().await;
}

#[tokio::test]
async fn another_memory_chat_owns_the_destination_until_its_opener_closes() {
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (daemon, mut owner) = f.start(&endpoint).await;
    let (target, first) = draft(&f, &mut owner).await;
    let mut other = Client::connect(&f.paths).await.unwrap();
    let mut sender = Client::connect(&f.paths).await.unwrap();
    let mut open = f.ephemeral_create();
    let ClientAction::OpenEphemeral {
        request: create, ..
    } = &mut open
    else {
        unreachable!()
    };
    let Command::CreateSession { id, .. } = &mut create.command else {
        unreachable!()
    };
    *id = target.id;
    let creation = create.id;
    let _ = command(ask(&mut other, open).await);
    refused(&mut sender, &first).await;
    absent(&mut sender, target.id).await;
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );

    // Wait for the old opener to leave before retrying the same request.
    drop(other);
    bounded(async {
        loop {
            let mut probe = Client::connect(&f.paths).await.unwrap();
            match probe
                .request(ClientAction::BindEphemeral {
                    session_id: target.id,
                    creation,
                })
                .await
            {
                Err(RuntimeError::Remote(error)) if error.code == ErrorCode::NotFound => break,
                Ok(ServerResult::BoundSession { .. }) => {}
                result => panic!("unexpected reply {result:?}"),
            }
            drop(probe);
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let accepted = command(ask(&mut sender, start(&first)).await);
    let run = receipt_run(&accepted);
    let (mut stream, _) = request(&listener).await;
    reply(
        &mut stream,
        &(delta(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut sender, run.id).await.state,
        RunState::Completed
    );
    drop((owner, sender));
    daemon.stop().await;
}

#[tokio::test]
async fn a_lost_commit_acknowledgement_still_dispatches_once_and_consumes_the_draft() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (daemon, mut owner) = f.start(&endpoint).await;
    let (session, first) = draft(&f, &mut owner).await;
    let mut sender = Client::connect(&f.paths).await.unwrap();
    let fault = FaultPlan::new()
        .at("journal.commit.after/first_turn", Action::Error(Errno::Eio))
        .scoped(f.paths.database())
        .at("first_turn.resolve", Action::Error(Errno::Eio))
        .on_hit(1)
        .scoped(f.paths.database())
        .install();
    let receipt = command(ask(&mut sender, start(&first)).await);
    assert_eq!(fault.hits("journal.commit.after"), 1);
    assert_eq!(fault.hits("first_turn.resolve"), 2);
    drop(fault);
    let run = receipt_run(&receipt);
    let (mut stream, _) = request(&listener).await;
    reply(
        &mut stream,
        &(delta(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut sender, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(command(ask(&mut sender, start(&first)).await), receipt);

    let mut second = first.clone();
    let mut destination = session.clone();
    destination.id = SessionId::new();
    destination.active_branch = BranchId::new();
    let Command::CreateSession { id, branch_id, .. } = &mut second.create else {
        unreachable!()
    };
    *id = destination.id;
    *branch_id = destination.active_branch;
    second.turn = prompt(&destination, 0);
    refused(&mut sender, &second).await;
    absent(&mut sender, destination.id).await;
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop((owner, sender));
    daemon.stop().await;
}

#[tokio::test]
async fn a_busy_project_lock_leaves_the_control_loop_responsive_and_the_draft_intact() {
    use std::os::unix::fs::OpenOptionsExt;
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (daemon, mut owner) = f.start(&endpoint).await;
    let (target, first) = draft(&f, &mut owner).await;
    let dir = f.paths.state.join("trust");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&file).unwrap();
    let mut sender = Client::connect(&f.paths).await.unwrap();
    let result = bounded(sender.request(start(&first))).await;
    assert!(
        matches!(
            result,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::Busy,
                ..
            }))
        ),
        "{result:?}"
    );
    absent(&mut sender, target.id).await;
    assert!(
        matches!(ask(&mut owner, ClientAction::GetChatModels { session_id:first.draft }).await,
        ServerResult::ChatModels(state) if state.preferences == first.preferences)
    );
    drop(file);
    let accepted = command(ask(&mut sender, start(&first)).await);
    let (mut stream, _) = request(&listener).await;
    reply(
        &mut stream,
        &(delta(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut sender, receipt_run(&accepted).id)
            .await
            .state,
        RunState::Completed
    );
    drop((owner, sender));
    daemon.stop().await;
}

#[tokio::test]
async fn promotion_fences_the_opener_bound_observers_and_late_mutations() {
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (daemon, mut owner) = f.start(&endpoint).await;
    let (target, first) = draft(&f, &mut owner).await;
    let mut side = Client::connect(&f.paths).await.unwrap();
    let bind = ClientAction::BindEphemeral {
        session_id: first.draft,
        creation: first.creation,
    };
    let ServerResult::BoundSession {
        session,
        ephemeral: true,
    } = ask(&mut side, bind.clone()).await
    else {
        panic!("expected draft")
    };
    let mut sender = Client::connect(&f.paths).await.unwrap();
    let slow = fault::FaultPlan::new()
        .at(
            "first_turn.prepare",
            fault::Action::Delay(Duration::from_millis(200)),
        )
        .scoped(f.paths.state.clone())
        .install();
    let start_source = ClientAction::StartTurn(Box::new(prompt(&session, 0)));
    let (accepted, stale) = tokio::join!(ask(&mut sender, start(&first)), async {
        bounded(async {
            while slow.hits("first_turn.prepare") == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        bounded(side.request(start_source.clone())).await
    });
    assert!(matches!(
        stale,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    assert!(matches!(
        bounded(owner.request(start_source)).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    assert!(matches!(
        bounded(sender.request(bind)).await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::NotFound,
            ..
        }))
    ));
    assert!(matches!(
        bounded(
            side.request(ClientAction::Execute(Box::new(CommandRequest::new(
                Command::RenameSession {
                    session_id: first.draft,
                    name: "changed".into(),
                    expected_revision: 0
                }
            ))))
        )
        .await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        }))
    ));
    assert!(matches!(
        ask(
            &mut owner,
            ClientAction::BindSession {
                session_id: target.id
            }
        )
        .await,
        ServerResult::BoundSession {
            ephemeral: false,
            ..
        }
    ));
    let run = receipt_run(&command(accepted));
    let (mut stream, _) = request(&listener).await;
    reply(
        &mut stream,
        &(delta(json!({"content":"once"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut sender, run.id).await.state,
        RunState::Completed
    );
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop((owner, side, sender));
    daemon.stop().await;
}

#[tokio::test]
async fn unreadable_first_receipt_stops_admission_until_recovery() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (mut daemon, mut owner) = f.start(&endpoint).await;
    let (target, first) = draft(&f, &mut owner).await;
    let mut sender = Client::connect(&f.paths).await.unwrap();
    let fault = FaultPlan::new()
        .at("journal.commit.after/first_turn", Action::Error(Errno::Eio))
        .scoped(f.paths.database())
        .at("first_turn.resolve", Action::Error(Errno::Eio))
        .scoped(f.paths.database())
        .install();
    assert!(bounded(sender.request(start(&first))).await.is_err());
    let failure = bounded(daemon.task.take().unwrap())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(failure, RuntimeError::State(ref reason) if reason.contains("Cannot verify the first submission")),
        "{failure:?}"
    );
    assert_eq!(fault.hits("first_turn.resolve"), 2);
    drop((fault, daemon, owner, sender));
    let (daemon, mut reader) = f.start(&endpoint).await;
    let receipt = command(ask(&mut reader, start(&first)).await);
    let run = receipt_run(&receipt);
    assert_eq!(run.session_id, target.id);
    assert_eq!(
        get_run(&mut reader, run.id).await.state,
        RunState::Interrupted
    );
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop(reader);
    daemon.stop().await;
}

fn initial_goal(first: &FirstTurnRequest, turn: GoalRequest) -> ClientAction {
    ClientAction::StartFirstGoal(Box::new(FirstTurnRequest {
        draft: first.draft,
        creation: first.creation,
        create: first.create.clone(),
        preferences: first.preferences.clone(),
        trust: first.trust.clone(),
        turn,
    }))
}

#[tokio::test]
async fn a_rejected_initial_goal_leaves_the_original_draft_available() {
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let (daemon, mut owner) = f.start(&endpoint).await;
    let (session, first) = draft(&f, &mut owner).await;
    let mut sender = Client::connect(&f.paths).await.unwrap();
    let mut long = goals::create(session.id);
    let GoalUserCommand::Create { spec } = &mut long.command else {
        unreachable!()
    };
    spec.objective = "x".repeat(65 * 1024);
    let mut stale = first.clone();
    stale.preferences.revision += 1;
    for action in [
        initial_goal(&first, long),
        initial_goal(&stale, goals::create(session.id)),
        initial_goal(&first, goals::create(SessionId::new())),
    ] {
        let result = bounded(sender.request(action)).await;
        assert!(
            matches!(
                result,
                Err(RuntimeError::Remote(ProtocolError {
                    code: ErrorCode::InvalidRequest | ErrorCode::Conflict,
                    ..
                }))
            ),
            "{result:?}"
        );
        absent(&mut sender, session.id).await;
    }
    assert_eq!(
        trust_view(&mut owner, first.draft).await.session_grant,
        Some(false)
    );
    let response = command(ask(&mut sender, start(&first)).await);
    let (mut stream, _) = request(&listener).await;
    goals::say(&mut stream, "done").await;
    assert_eq!(
        finished_run(&mut sender, receipt_run(&response).id)
            .await
            .state,
        RunState::Completed
    );
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop((owner, sender));
    daemon.stop().await;
}

#[tokio::test]
async fn a_first_goal_has_one_claim_and_replaying_never_restarts_a_paused_goal() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    for queue in [false, true] {
        let (listener, endpoint) = listener().await;
        let f = Fixture::new();
        let (daemon, mut owner) = f.start(&endpoint).await;
        let (session, first) = draft(&f, &mut owner).await;
        let mut sender = Client::connect(&f.paths).await.unwrap();
        let mut observer = Client::connect(&f.paths).await.unwrap();
        let mut submission = goals::create(session.id);
        if queue {
            let GoalUserCommand::Create { spec } = submission.command else {
                unreachable!()
            };
            submission.command = GoalUserCommand::Queue { spec };
        }
        let id = GoalId(submission.id.0);
        let action = initial_goal(&first, submission.clone());
        let fault = FaultPlan::new()
            .at(
                "journal.commit.after/goal.operation",
                Action::Error(Errno::Eio),
            )
            .on_hit(1)
            .scoped(f.paths.database())
            .install();
        let (accepted, retry) = tokio::join!(
            ask(&mut sender, action.clone()),
            ask(&mut observer, action.clone())
        );
        drop(fault);
        fn receipt(result: ServerResult) -> GoalOperationOutcome {
            let ServerResult::GoalCommand(receipt) = result else {
                panic!("expected a goal receipt");
            };
            receipt
        }
        let accepted = receipt(accepted);
        assert_eq!(accepted, receipt(retry));
        drop(owner);
        let (call, _) = request(&listener).await;
        let current = goals::view(&mut observer, session.id, id).await;
        let lease = current.record.checkpoint.attempt.unwrap().lease;
        ask(
            &mut observer,
            ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
                lease,
            }))),
        )
        .await;
        drop(call);
        let paused =
            goals::await_status(&mut observer, session.id, id, GoalStatusKind::Paused).await;
        let nodes = history(&mut observer, session.active_branch).await;
        assert_eq!(nodes.iter().filter(|node| matches!(&node.payload,NodePayload::Message(message) if message.role==Role::User)).count(),1);
        assert_eq!(receipt(ask(&mut sender, action.clone()).await), accepted);
        assert_eq!(
            goals::view(&mut observer, session.id, id).await.record,
            paused.record
        );
        assert!(matches!(
            bounded(sender.request(ClientAction::GoalCommand(Box::new(submission)))).await,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::Conflict,
                ..
            }))
        ));
        assert!(
            request_within(&listener, Duration::from_millis(100))
                .await
                .is_none()
        );
        drop((observer, sender));
        daemon.stop().await;
        let (daemon, mut reader) = f.start_config(None).await;
        assert_eq!(receipt(ask(&mut reader, action).await), accepted);
        assert_eq!(history(&mut reader, session.active_branch).await, nodes);
        drop(reader);
        daemon.stop().await;
    }
}
