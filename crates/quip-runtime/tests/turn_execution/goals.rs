use super::*;

pub(super) fn create(session_id: SessionId) -> GoalRequest {
    GoalRequest {
        id: CommandId::new(),
        session_id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: "Review the fixture and write a concise summary.".into(),
                criteria: vec!["Cover the fixture's result.".into()],
            },
        },
    }
}

pub(super) async fn submit(client: &mut Client, request: &GoalRequest) -> GoalOperationOutcome {
    let ServerResult::GoalCommand(outcome) =
        ask(client, ClientAction::GoalCommand(Box::new(request.clone()))).await
    else {
        panic!("expected goal receipt");
    };
    outcome
}

pub(super) async fn view(client: &mut Client, session_id: SessionId, id: GoalId) -> GoalView {
    let ServerResult::Goal(Some(view)) = ask(
        client,
        ClientAction::GetGoal {
            session_id,
            goal_id: Some(id),
        },
    )
    .await
    else {
        panic!("expected goal view");
    };
    *view
}

pub(super) async fn await_status(
    client: &mut Client,
    session: SessionId,
    goal: GoalId,
    status: GoalStatusKind,
) -> GoalView {
    bounded(async {
        loop {
            let current = view(client, session, goal).await;
            if current.record.checkpoint.status == status
                && current.record.checkpoint.attempt.is_none()
            {
                break current;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

pub(super) async fn say(stream: &mut TcpStream, text: &str) {
    reply(
        stream,
        &(delta(json!({"content": text}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
}

async fn pause_turn(client: &mut Client, lease: RunLease) -> Run {
    ask(
        client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease,
        }))),
    )
    .await;
    let stopped = finished_run(client, lease.run_id).await;
    assert_eq!(stopped.state, RunState::Paused);
    stopped
}

async fn chat_during_pause(
    client: &mut Client,
    listener: &TcpListener,
    session: &Session,
) -> (Run, TcpStream, GoalTarget) {
    let first = create(session.id);
    let goal = GoalId(first.id.0);
    submit(client, &first).await;
    let (call, _) = request(listener).await;
    let current = view(client, session.id, goal).await;
    let stopped = pause_turn(client, current.record.checkpoint.attempt.unwrap().lease).await;
    drop(call);
    let held = await_status(client, session.id, goal, GoalStatusKind::Paused).await;
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the chat branch");
    };
    let mut chat = prompt(session, branch.context_revision);
    let Command::BeginTurn { supersede, .. } = &mut chat.command else {
        unreachable!()
    };
    *supersede = Some(stopped.lease());
    let turn = receipt_run(&command(
        ask(client, ClientAction::StartTurn(Box::new(chat))).await,
    ));
    let (response, _) = request(listener).await;
    let target = GoalTarget {
        id: goal,
        revision: held.record.revision,
    };
    (turn, response, target)
}

/// Cancel the held goal while a user turn has the chat. The second goal
/// must keep its place in the queue until the chat is free.
pub(super) async fn queue_behind_user_turn(
    client: &mut Client,
    listener: &TcpListener,
    session: &Session,
) -> (Run, TcpStream, GoalId) {
    let (turn, response, target) = chat_during_pause(client, listener, session).await;
    let queued = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Queue {
            spec: GoalSpec {
                objective: "Check the second fixture.".into(),
                criteria: vec!["Cover the second result.".into()],
            },
        },
    };
    let next = GoalId(queued.id.0);
    submit(client, &queued).await;

    command(
        ask(
            client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueGoalInput {
                session_id: session.id,
                branch_id: session.active_branch,
                goal_id: target.id,
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::FollowUp,
                    text: "Only for the original goal.".into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }))),
        )
        .await,
    );
    submit(
        client,
        &GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: GoalUserCommand::Cancel { target },
        },
    )
    .await;
    assert_eq!(get_run(client, turn.id).await.state, RunState::Running);
    assert_eq!(
        view(client, session.id, next).await.record.slot,
        GoalSlot::Queued
    );
    (turn, response, next)
}

#[tokio::test]
async fn a_stopped_chat_turn_can_resume_or_yield_to_the_held_goal_after_restart() {
    for resume_chat in [true, false] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        let (turn, response, target) = chat_during_pause(&mut client, &listener, &session).await;
        let stopped = pause_turn(&mut client, turn.lease()).await;
        drop(response);
        drop(client);
        daemon.stop().await;

        let (daemon, mut client) = fixture.start(&endpoint).await;
        let held = view(&mut client, session.id, target.id).await;
        assert_eq!(held.stopped_chat_turn, Some(stopped.lease()));
        let resume = |lease| GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: GoalUserCommand::ResumeAfterChat {
                target,
                retry_item: None,
                lease,
            },
        };
        let stale = client
            .request(ClientAction::GoalCommand(Box::new(resume(turn.lease()))))
            .await;
        assert!(matches!(stale,Err(RuntimeError::Remote(e)) if e.code == ErrorCode::Conflict));
        assert_eq!(view(&mut client, session.id, target.id).await, held);
        assert_eq!(get_run(&mut client, turn.id).await, stopped);

        if resume_chat {
            let accepted = command(
                ask(
                    &mut client,
                    ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
                        run_id: turn.id,
                        expected_epoch: stopped.epoch,
                    }))),
                )
                .await,
            );
            assert_eq!(receipt_run(&accepted).id, turn.id);
            let (mut call, _) = request(&listener).await;
            say(&mut call, "The chat continued.").await;
            assert_eq!(
                finished_run(&mut client, turn.id).await.state,
                RunState::Completed
            );
            assert_eq!(
                view(&mut client, session.id, target.id).await.record,
                held.record
            );
            submit(
                &mut client,
                &GoalRequest {
                    id: CommandId::new(),
                    session_id: session.id,
                    command: GoalUserCommand::Resume {
                        target,
                        retry_item: None,
                    },
                },
            )
            .await;
        } else {
            let request = resume(stopped.lease());
            assert_eq!(
                submit(&mut client, &request).await,
                submit(&mut client, &request).await
            );
            assert_eq!(
                get_run(&mut client, turn.id).await.state,
                RunState::Cancelled
            );
        }
        let (mut call, body) = request(&listener).await;
        assert!(body.to_string().contains("Cover the fixture's result."));
        say(&mut call, &completion("Checked the fixture's result.", &[])).await;
        await_status(&mut client, session.id, target.id, GoalStatusKind::Complete).await;
        daemon.stop().await;
    }
}

fn queued_review(session_id: SessionId) -> GoalRequest {
    GoalRequest {
        id: CommandId::new(),
        session_id,
        command: GoalUserCommand::Queue {
            spec: GoalSpec {
                objective: "Review the recorded output.".into(),
                criteria: vec!["Include the preserved result.".into()],
            },
        },
    }
}

#[tokio::test]
async fn a_queued_goal_answers_inherited_steering_before_running_tools() {
    for input in [None, Some(QueuedInputKind::Steering)] {
        Box::pin(check_goal_handoff(input, Handoff::Queued)).await;
        Box::pin(check_goal_handoff(input, Handoff::CancelPrevious)).await;
    }
}

#[tokio::test]
async fn a_resumed_goal_still_owes_the_follow_up_delivered_at_handoff() {
    Box::pin(check_goal_handoff(
        Some(QueuedInputKind::FollowUp),
        Handoff::Resume,
    ))
    .await;
}

#[tokio::test]
async fn a_goal_handoff_preserves_the_prompt_when_the_first_response_is_cut_off() {
    Box::pin(check_goal_handoff(None, Handoff::Cutoff)).await;
}

#[derive(Clone, Copy)]
enum Handoff {
    Queued,
    CancelPrevious,
    Resume,
    Cutoff,
}

async fn check_goal_handoff(input: Option<QueuedInputKind>, handoff: Handoff) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = retry::start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let turn = settings::turn(&mut client, &session, "Check the result.").await;
    let (mut first, _) = request(&listener).await;
    let previous = if matches!(handoff, Handoff::CancelPrevious) {
        let previous = queued_review(session.id);
        submit(&mut client, &previous).await;
        Some(GoalId(previous.id.0))
    } else {
        None
    };
    let queued = queued_review(session.id);
    let goal = GoalId(queued.id.0);
    submit(&mut client, &queued).await;
    const QUESTION: &str = "Which result will you use?";
    if let Some(kind) = input {
        queue_modes::queue(&mut client, &session, &turn, kind, QUESTION).await;
    }
    let cutoff = matches!(handoff, Handoff::Cutoff);
    if cutoff {
        reply(
            &mut first,
            &(delta(json!({"reasoning_content":"unfinished"}), json!("length"))
                + "data: [DONE]\n\n"),
        )
        .await;
    } else {
        say(&mut first, "The first check finished.").await;
    }
    if let Some(id) = previous {
        // Cancel the first goal before it answers. Its objective and the
        // new one are both automatic, even if the chat also sent steering.
        let (pending, _) = memory::wire(&listener).await;
        let target = pause_attempt(&mut client, &session, id, pending).await;
        submit(
            &mut client,
            &GoalRequest {
                id: CommandId::new(),
                session_id: session.id,
                command: GoalUserCommand::Cancel { target },
            },
        )
        .await;
    }
    let (mut call, mut body) = memory::wire(&listener).await;
    if matches!(handoff, Handoff::Resume) {
        resume_after_pause(&mut client, &session, goal, call).await;
        (call, body) = memory::wire(&listener).await;
    }
    let lease = view(&mut client, session.id, goal)
        .await
        .record
        .checkpoint
        .attempt
        .unwrap()
        .lease;
    let transcript = body["messages"].to_string();
    assert_eq!(
        transcript.matches(QUESTION).count(),
        usize::from(input.is_some())
    );
    assert!(transcript.contains("Include the preserved result."));
    let path = "handoff.txt";
    let owes_reply = input.is_some() || cutoff;
    assert_eq!(
        transcript.contains("Reply in visible text before tools."),
        owes_reply
    );
    let attempt = if owes_reply {
        silent_tool("save", "write", json!({"path":path, "content":"result"}))
    } else {
        silent_tool("list", "ls", json!({}))
    };
    reply(&mut call, &attempt).await;
    let (mut next, body) = memory::wire(&listener).await;
    let calls = invocations(&mut client, lease.run_id).await;
    if owes_reply {
        assert!(
            !fixture.cwd.join(path).exists(),
            "silent write ran before reply"
        );
        assert!(calls.is_empty());
        assert!(body.to_string().contains("Reply in visible text"));
        assert_eq!(
            body["messages"].to_string().matches(QUESTION).count(),
            usize::from(input.is_some())
        );
        assert!(body["messages"].to_string().contains("Check the result."));
    } else {
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "ls");
        assert_eq!(calls[0].state, ToolState::Settled);
    }
    say(&mut next, &completion("I used the first result.", &[])).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

async fn pause_attempt(
    client: &mut Client,
    session: &Session,
    goal: GoalId,
    pending: TcpStream,
) -> GoalTarget {
    let lease = view(client, session.id, goal)
        .await
        .record
        .checkpoint
        .attempt
        .unwrap()
        .lease;
    pause_turn(client, lease).await;
    drop(pending);
    let paused = await_status(client, session.id, goal, GoalStatusKind::Paused).await;
    GoalTarget {
        id: goal,
        revision: paused.record.revision,
    }
}

async fn resume_after_pause(
    client: &mut Client,
    session: &Session,
    goal: GoalId,
    pending: TcpStream,
) {
    let target = pause_attempt(client, session, goal, pending).await;
    submit(
        client,
        &GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: GoalUserCommand::Resume {
                target,
                retry_item: None,
            },
        },
    )
    .await;
}

#[tokio::test]
async fn a_resumed_goal_does_not_repeat_a_direct_observer_answer() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    observer::enable(&mut client, session.id).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    let (mut first, _) = request(&listener).await;
    let lease = view(&mut client, session.id, goal)
        .await
        .record
        .checkpoint
        .attempt
        .unwrap()
        .lease;
    let run = get_run(&mut client, lease.run_id).await;
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "/observer What is left?",
    )
    .await;
    reply(&mut first, &silent_tool("list", "ls", json!({}))).await;
    let (mut review, body) = memory::wire(&listener).await;
    observer::check_observer(&body);
    say(&mut review, "REPLY Check the fixture.").await;
    let (pending, body) = memory::wire(&listener).await;
    assert!(
        body["messages"]
            .to_string()
            .contains("Observer: Check the fixture.")
    );
    resume_after_pause(&mut client, &session, goal, pending).await;
    let (mut resumed, body) = memory::wire(&listener).await;
    assert!(!body.to_string().contains("Reply in visible text"));
    reply(&mut resumed, &silent_tool("again", "ls", json!({}))).await;
    let (mut call, _) = request(&listener).await;
    assert_eq!(invocations(&mut client, lease.run_id).await.len(), 2);
    say(&mut call, &completion("Checked the fixture.", &[])).await;
    let (mut review, body) = memory::wire(&listener).await;
    observer::check_observer(&body);
    say(&mut review, "QUIET").await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_busy_chat_hands_off_to_a_queued_goal_once_unless_cleared() {
    for (clear, steer, with_tool) in [
        (false, false, true),
        (false, true, true),
        (true, true, true),
        (false, true, false),
    ] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        let turn = receipt_run(&command(
            ask(
                &mut client,
                ClientAction::StartTurn(Box::new(prompt(&session, 0))),
            )
            .await,
        ));
        let (mut response, _) = request(&listener).await;
        let queued = queued_review(session.id);
        let id = GoalId(queued.id.0);
        let first = submit(&mut client, &queued).await;
        assert_eq!(submit(&mut client, &queued).await, first);
        let waiting = view(&mut client, session.id, id).await;
        assert_eq!(waiting.record.slot, GoalSlot::Queued);
        if clear {
            let cancel = GoalRequest {
                id: CommandId::new(),
                session_id: session.id,
                command: GoalUserCommand::Cancel {
                    target: GoalTarget {
                        id,
                        revision: waiting.record.revision,
                    },
                },
            };
            submit(&mut client, &cancel).await;
            assert_eq!(submit(&mut client, &queued).await, first);
        }
        assert_eq!(get_run(&mut client, turn.id).await.state, RunState::Running);
        const LATER: &str = "Keep the status report concise.";
        if steer {
            queue_modes::queue(
                &mut client,
                &session,
                &turn,
                QueuedInputKind::Steering,
                LATER,
            )
            .await;
        }
        const FOLLOW: &str = "Include the output in the report.";
        if steer && !clear {
            queue_modes::queue(
                &mut client,
                &session,
                &turn,
                QueuedInputKind::FollowUp,
                FOLLOW,
            )
            .await;
        }
        if with_tool {
            reply(
                &mut response,
                &tool(
                    "result",
                    "write",
                    json!({
                        "path": "progress.txt", "content": "preserved"
                    }),
                ),
            )
            .await;
        } else {
            say(&mut response, "First response finished.").await;
        }
        let (mut next, body) = request(&listener).await;
        assert_eq!(
            body["messages"].to_string().matches(LATER).count(),
            usize::from(steer)
        );
        assert_eq!(
            body["messages"].to_string().matches(FOLLOW).count(),
            usize::from(steer && !clear)
        );
        assert_eq!(
            invocations(&mut client, turn.id).await.len(),
            usize::from(with_tool)
        );
        assert_eq!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "tool"),
            with_tool
        );
        assert_eq!(
            body.to_string().contains("Include the preserved result."),
            !clear
        );
        if clear {
            assert_eq!(get_run(&mut client, turn.id).await.state, RunState::Running);
            say(&mut next, "Output saved.").await;
            assert_eq!(
                finished_run(&mut client, turn.id).await.state,
                RunState::Completed
            );
            await_status(&mut client, session.id, id, GoalStatusKind::Cancelled).await;
        } else {
            assert_eq!(
                get_run(&mut client, turn.id).await.state,
                RunState::Completed
            );
            say(
                &mut next,
                &completion("Included the preserved result.", &[]),
            )
            .await;
            await_status(&mut client, session.id, id, GoalStatusKind::Complete).await;
        }
        daemon.stop().await;
    }
}

#[tokio::test]
async fn cancelling_a_held_goal_promotes_its_queue_when_the_user_turn_finishes() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let (turn, mut response, next) = queue_behind_user_turn(&mut client, &listener, &session).await;
    say(&mut response, "Here is the result.").await;
    let (mut call, body) = request(&listener).await;
    assert!(body.to_string().contains("Cover the second result."));
    assert!(!body.to_string().contains("Only for the original goal."));
    assert_eq!(
        get_run(&mut client, turn.id).await.state,
        RunState::Completed
    );
    say(&mut call, &completion("Covered the second result.", &[])).await;
    await_status(&mut client, session.id, next, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn restart_recovers_an_idle_queue_but_leaves_a_paused_user_turn_alone() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let (turn, response, next) = queue_behind_user_turn(&mut client, &listener, &session).await;
    let stopped = pause_turn(&mut client, turn.lease()).await;
    drop(response);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(get_run(&mut client, turn.id).await, stopped);
    assert_eq!(
        view(&mut client, session.id, next).await.record.slot,
        GoalSlot::Queued
    );
    daemon.stop().await;

    // Reproduce a terminal turn committed before a daemon could process
    // its completion notification.
    {
        let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
        store
            .execute(
                &CommandRequest::new(Command::SetRunState {
                    lease: stopped.lease(),
                    state: RunState::Cancelled,
                    reason: None,
                }),
                quip_runtime::now_ms(),
            )
            .unwrap();
    }
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (mut call, body) = request(&listener).await;
    assert!(body.to_string().contains("Cover the second result."));
    say(&mut call, &completion("Covered the second result.", &[])).await;
    await_status(&mut client, session.id, next, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn detached_goal_continues_after_restart_then_stalls_after_three_unchanged_turns() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (first_daemon, mut submitter) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut submitter).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);

    let first = submit(&mut submitter, &request_spec).await;
    drop(submitter);
    let (mut first_call, body) = request(&listener).await;
    assert!(body.to_string().contains("Cover the fixture's result."));
    say(&mut first_call, "All done.").await;
    let mut observer = Client::connect(&fixture.paths).await.unwrap();
    let waiting = await_status(&mut observer, session.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 1);
    assert_eq!(submit(&mut observer, &request_spec).await, first);
    first_daemon.stop().await;

    let (second_daemon, mut observer) = fixture.start(&endpoint).await;
    let (mut second_call, _) = request(&listener).await;
    say(&mut second_call, "The work is finished.").await;
    let waiting = await_status(&mut observer, session.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 2);
    let (mut third_call, _) = request(&listener).await;
    say(&mut third_call, "That concludes the task.").await;
    let blocked = await_status(&mut observer, session.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(blocked.work_items[0].consecutive_unchanged, 3);
    assert!(blocked.reason.unwrap().contains("NoProgress"));
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    second_daemon.stop().await;
}

#[tokio::test]
async fn editing_an_exhausted_goal_cannot_restart_it_during_chat() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let goal_request = create(session.id);
    let id = GoalId(goal_request.id.0);
    submit(&mut client, &goal_request).await;
    for _ in 0..3 {
        let (mut call, _) = request(&listener).await;
        say(&mut call, "No changes.").await;
    }
    let blocked = await_status(&mut client, session.id, id, GoalStatusKind::Blocked).await;
    assert_eq!(blocked.work_items[0].consecutive_unchanged, 3);
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected a branch")
    };
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, branch.context_revision))),
        )
        .await,
    ));
    let (call, _) = request(&listener).await;
    let edit = || GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Edit {
            target: GoalTarget {
                id,
                revision: blocked.record.revision,
            },
            spec: GoalSpec {
                objective: "Check only the first file.".into(),
                criteria: vec![],
            },
        },
    };
    let stopped = pause_turn(&mut client, run.lease()).await;
    drop(call);
    let refused = client
        .request(ClientAction::GoalCommand(Box::new(edit())))
        .await;
    assert!(matches!(refused, Err(RuntimeError::Remote(e)) if e.code == ErrorCode::Conflict));
    assert_eq!(
        view(&mut client, session.id, id).await.record,
        blocked.record
    );
    command(
        ask(
            &mut client,
            ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
                run_id: run.id,
                expected_epoch: stopped.epoch,
            }))),
        )
        .await,
    );
    let (mut call, _) = request(&listener).await;
    say(&mut call, "The chat continued.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    submit(&mut client, &edit()).await;
    let (_call, body) = request(&listener).await;
    assert!(body.to_string().contains("Check only the first file."));
    daemon.stop().await;
}

#[tokio::test]
async fn turn_abort_pauses_goal_and_restart_does_not_schedule_it() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (first_daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;
    let (call, _) = request(&listener).await;
    let current = view(&mut client, session.id, goal).await;
    let lease = current.record.checkpoint.attempt.unwrap().lease;
    ask(
        &mut client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease,
        }))),
    )
    .await;
    drop(call);
    let paused = await_status(&mut client, session.id, goal, GoalStatusKind::Paused).await;
    assert!(paused.reason.as_deref().unwrap().contains("TurnAborted"));
    first_daemon.stop().await;
    let (second_daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(view(&mut client, session.id, goal).await, paused);
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    second_daemon.stop().await;
}

/// Interrupt a write before its result reaches the journal. Without a
/// matching assistant group there is nowhere to put a result, so the
/// orphan case must still refuse automatic recovery.
async fn lose_tool_result(
    fixture: &Fixture,
    mut daemon: Daemon,
    client: Client,
    call: TcpStream,
    lease: RunLease,
    with_group: bool,
) -> ToolInvocationId {
    // Drop the daemon supervisor before it can journal a provider result.
    let task = daemon.task.take().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    drop(daemon);
    drop(call);
    drop(client);
    let guard = bounded(async {
        loop {
            if let Ok(guard) = quip_runtime::StateGuard::acquire(&fixture.paths) {
                break guard;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
    let arguments = json!({"path": "fixture", "content": "effect"});
    if with_group {
        let run = store.get_run(lease.run_id).unwrap();
        let branch = store.get_branch(run.branch_id).unwrap();
        let mut message = Message::text(Role::Assistant, "Starting work.");
        message.content.extend([
            ContentBlock::tool_call("lost-tool", "write", arguments.clone()),
            ContentBlock::tool_call(
                "sibling",
                "write",
                json!({"path": "sibling", "content": "not started"}),
            ),
        ]);
        store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: run.session_id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(message),
                    lease: Some(lease),
                    consume_mail: None,
                }),
                quip_runtime::now_ms(),
            )
            .unwrap();
    }
    let invocation = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease,
            id: invocation,
            call_id: "lost-tool".into(),
            name: "write".into(),
            arguments,
            effect: EffectKind::Mutating,
        },
        Command::StartTool {
            lease,
            id: invocation,
        },
    ] {
        store
            .execute(&CommandRequest::new(command), quip_runtime::now_ms())
            .unwrap();
    }
    drop(store);
    drop(guard);
    invocation
}

#[tokio::test]
async fn restart_after_an_unsettled_tool_effect_blocks_the_goal_and_does_not_dispatch() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;
    let (call, _) = request(&listener).await;
    let current = view(&mut client, session.id, goal).await;
    let lease = current.record.checkpoint.attempt.unwrap().lease;

    let invocation = lose_tool_result(&fixture, daemon, client, call, lease, false).await;

    let (second_daemon, mut client) = fixture.start(&endpoint).await;
    let blocked = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    assert!(blocked.reason.as_deref().unwrap().contains("/goal resume"));
    let ServerResult::Tool(tool) = ask(
        &mut client,
        ClientAction::GetTool {
            tool_id: invocation,
        },
    )
    .await
    else {
        panic!("expected tool");
    };
    assert_eq!(tool.state, ToolState::OutcomeUnknown);
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    let resume = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Resume {
            target: GoalTarget {
                id: goal,
                revision: blocked.record.revision,
            },
            retry_item: None,
        },
    };
    let rejected = client
        .request(ClientAction::GoalCommand(Box::new(resume.clone())))
        .await;
    assert!(
        matches!(rejected, Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Conflict)
    );
    ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::ReconcileTool {
            id: invocation,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text(
                    "Confirmed the interrupted write's result.",
                )],
                is_error: false,
                structured_content: Value::Null,
            },
        }))),
    )
    .await;
    submit(&mut client, &resume).await;
    let (mut continued, _) = request(&listener).await;
    say(&mut continued, &completion("Inspected the result.", &[])).await;
    let done = await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    assert_eq!(done.record.slot, GoalSlot::History);
    second_daemon.stop().await;
}

#[tokio::test]
async fn goal_resume_covers_a_lost_tool_result_without_repeating_the_group() {
    enum Interrupted {
        Goal,
        GoalThenChat,
        ChatDuringPause,
    }
    use Interrupted::*;
    for scenario in [Goal, GoalThenChat, ChatDuringPause] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        let (call, lease, goal, status) = if matches!(scenario, ChatDuringPause) {
            let (turn, response, target) =
                chat_during_pause(&mut client, &listener, &session).await;
            (response, turn.lease(), target.id, GoalStatusKind::Paused)
        } else {
            let spec = create(session.id);
            let goal = GoalId(spec.id.0);
            submit(&mut client, &spec).await;
            let (call, _) = request(&listener).await;
            let current = view(&mut client, session.id, goal).await;
            (
                call,
                current.record.checkpoint.attempt.unwrap().lease,
                goal,
                GoalStatusKind::Blocked,
            )
        };
        let lost = lose_tool_result(&fixture, daemon, client, call, lease, true).await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let held = await_status(&mut client, session.id, goal, status).await;
        let stopped = get_run(&mut client, lease.run_id).await;
        let calls = invocations(&mut client, stopped.id).await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].state, ToolState::OutcomeUnknown);
        assert!(
            request_within(&listener, Duration::from_millis(80))
                .await
                .is_none()
        );

        let target = GoalTarget {
            id: goal,
            revision: held.record.revision,
        };
        let resume = |retry_item| GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: if let Some(lease) = held.stopped_chat_turn {
                GoalUserCommand::ResumeAfterChat {
                    target,
                    retry_item,
                    lease,
                }
            } else {
                GoalUserCommand::Resume { target, retry_item }
            },
        };
        // A failure *after* recovery has to roll back both the result
        // and the cancellation of the stopped run.
        let invalid = client
            .request(ClientAction::GoalCommand(Box::new(resume(Some(999)))))
            .await;
        assert!(matches!(invalid, Err(RuntimeError::Remote(_))));
        assert_eq!(get_run(&mut client, stopped.id).await, stopped);
        assert_eq!(invocations(&mut client, stopped.id).await, calls);
        assert_eq!(view(&mut client, session.id, goal).await, held);

        if matches!(scenario, GoalThenChat) {
            let ServerResult::Branch(branch) = ask(
                &mut client,
                ClientAction::GetBranch {
                    branch_id: session.active_branch,
                },
            )
            .await
            else {
                panic!("expected chat branch")
            };
            let mut chat = prompt(&session, branch.context_revision);
            let Command::BeginTurn { supersede, .. } = &mut chat.command else {
                unreachable!()
            };
            *supersede = Some(stopped.lease());
            let turn = receipt_run(&command(
                ask(&mut client, ClientAction::StartTurn(Box::new(chat))).await,
            ));
            let (mut response, _) = request(&listener).await;
            say(&mut response, "Use the revised plan.").await;
            assert_eq!(
                finished_run(&mut client, turn.id).await.state,
                RunState::Completed
            );
            assert_eq!(
                view(&mut client, session.id, goal).await.record,
                held.record
            );
        }

        let resume = resume(None);
        assert_eq!(
            submit(&mut client, &resume).await,
            submit(&mut client, &resume).await
        );
        let (mut response, body) = request(&listener).await;
        let calls = invocations(&mut client, stopped.id).await;
        assert_eq!(calls.len(), 2);
        assert_eq!(
            get_run(&mut client, stopped.id).await.state,
            RunState::Cancelled
        );
        for call in &calls {
            assert_eq!(call.state, ToolState::Settled);
            assert!(call.result_node_id.is_some());
            let result = call.outcome.as_ref().unwrap();
            assert!(result.is_error);
            let [ContentBlock::Text { text, .. }] = &result.content[..] else {
                panic!("expected a tool diagnostic")
            };
            if call.id == lost {
                assert_eq!(result.structured_content["outcome_unknown"], true);
                assert!(text.contains("may have taken effect"));
                assert!(text.contains("Inspect the current state"));
            } else {
                assert_eq!(text, quip_store::SUPERSEDED_CALL);
            }
            let saved = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|msg| msg["role"] == "tool" && msg["tool_call_id"] == call.call_id)
                .collect::<Vec<_>>();
            assert_eq!(saved.len(), 1);
            assert!(saved[0]["content"].to_string().contains(text));
        }
        if matches!(scenario, GoalThenChat) {
            assert!(body.to_string().contains("Use the revised plan."));
        }
        assert!(!fixture.cwd.join("fixture").exists());
        assert!(!fixture.cwd.join("sibling").exists());
        say(&mut response, &completion("Checked the state.", &[])).await;
        await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
        daemon.stop().await;
    }
}

pub(super) fn completion(assessment: &str, checks: &[&str]) -> String {
    format!(
        "{assessment}\n```quip-goal\n{}\n```",
        json!({"revision": 1, "criteria": {"1": {"assessment": assessment, "checks": checks}}})
    )
}

#[tokio::test]
async fn session_card_prefers_the_active_goal_then_the_latest_finished_goal() {
    /// The card's goal, which the picker's request for many cards reads the
    /// same way.
    async fn card(client: &mut Client, session_id: SessionId) -> Option<GoalCard> {
        let ServerResult::SessionCard(card) =
            ask(client, ClientAction::GetSessionCard { session_id }).await
        else {
            panic!("expected session card");
        };
        let ServerResult::SessionCards { cards, more } = ask(
            client,
            ClientAction::ListSessionCards {
                ids: vec![session_id],
            },
        )
        .await
        else {
            panic!("expected session cards");
        };
        assert!(more.is_empty());
        assert_eq!(
            cards,
            [SessionCardEntry {
                session_id,
                card: card.clone()
            }]
        );
        card.goal
    }

    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    assert_eq!(card(&mut client, session.id).await, None);

    for (id, objective) in [
        ("ffffffff-ffff-4fff-bfff-ffffffffffff", "猫".repeat(600)),
        (
            "00000000-0000-4000-8000-000000000001",
            "Check again.".into(),
        ),
    ] {
        let mut goal_request = create(session.id);
        goal_request.id = id.parse().unwrap();
        let GoalUserCommand::Create { spec } = &mut goal_request.command else {
            unreachable!();
        };
        spec.objective.clone_from(&objective);
        let goal_id = GoalId(goal_request.id.0);
        let preview: String = objective.chars().take(512).collect();
        submit(&mut client, &goal_request).await;
        let (mut call, _) = request(&listener).await;
        assert_eq!(
            card(&mut client, session.id).await,
            Some(GoalCard {
                id: Some(goal_id),
                objective: preview.clone(),
                status: GoalStatusKind::Running,
                blocked_on: None,
            })
        );
        say(&mut call, &completion("Checked the fixture's result.", &[])).await;
        await_status(&mut client, session.id, goal_id, GoalStatusKind::Complete).await;
        assert_eq!(
            card(&mut client, session.id).await,
            Some(GoalCard {
                id: Some(goal_id),
                objective: preview,
                status: GoalStatusKind::Complete,
                blocked_on: None,
            })
        );
    }
    daemon.stop().await;
}

#[tokio::test]
async fn explicit_assessment_can_complete_a_goal_with_no_executable_check() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;
    let (mut call, _) = request(&listener).await;
    say(
        &mut call,
        &completion("The summary states the fixture's result: 42.", &[]),
    )
    .await;
    let done = await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    assert_eq!(done.record.slot, GoalSlot::History);
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_file_change_keeps_work_moving_and_requires_a_real_verification_receipt() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &silent_tool(
            "write-fixture",
            "write",
            json!({
                "path": "summary.txt", "content": "The result was 42."
            }),
        ),
    )
    .await;
    let (mut conclusion, _) = request(&listener).await;
    say(&mut conclusion, &completion("Wrote the summary.", &[])).await;

    let (mut followup, body) = request(&listener).await;
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["role"], "user");
    assert!(
        messages
            .last()
            .unwrap()
            .to_string()
            .contains("goal is still active")
    );
    assert!(
        messages[0]
            .to_string()
            .contains("Quip rejected your completion report")
    );
    assert!(messages[0].to_string().contains("entire command exactly"));
    let continued = view(&mut client, session.id, goal).await;
    assert_eq!(continued.work_items[0].consecutive_unchanged, 0);
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("summary.txt")).unwrap(),
        "The result was 42."
    );
    say(
        &mut followup,
        &completion("The tests passed.", &["cargo test"]),
    )
    .await;
    let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 1);
    daemon.stop().await;
}

/// Answers a model request with an error status and an OpenAI-style error
/// body.
async fn refuse(stream: &mut TcpStream, status: &str, kind: &str, message: &str) {
    let body = json!({"error": {"message": message, "type": kind}}).to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    bounded(stream.write_all(response.as_bytes()))
        .await
        .unwrap();
    bounded(stream.shutdown()).await.unwrap();
}

pub(super) async fn unavailable(stream: &mut TcpStream) {
    refuse(
        stream,
        "503 Service Unavailable",
        "server_error",
        "The server is busy; try again shortly.",
    )
    .await;
}

pub(super) async fn retry_after(stream: &mut TcpStream, seconds: u64) {
    refuse(
        stream,
        &format!("503 Service Unavailable\r\nRetry-After: {seconds}"),
        "server_error",
        "Slow down",
    )
    .await;
}

/// With retries off, a backend that keeps answering 503 costs a goal one
/// request per attempt: each failed attempt is an attempt without progress
/// under the goal's 1 s and 5 s backoff, and the third blocks the goal with
/// the failure in its reason, not at once as a dependency.
#[tokio::test]
async fn a_goal_whose_model_keeps_failing_transiently_backs_off_then_blocks() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;

    for unchanged in 1..=2 {
        let (mut call, _) = request(&listener).await;
        unavailable(&mut call).await;
        let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
        assert!(waiting.reason.as_deref().unwrap().contains("Backoff"));
        let item = &waiting.work_items[0];
        assert_eq!(item.consecutive_unchanged, unchanged);
        assert!(item.eligible_at.is_some());
        let failure = item.last_failure.as_deref().unwrap();
        assert!(failure.contains("try again shortly"), "{failure}");
    }
    let (mut call, _) = request(&listener).await;
    unavailable(&mut call).await;
    let blocked = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(blocked.work_items[0].consecutive_unchanged, 3);
    let reason = blocked.reason.unwrap();
    assert!(reason.contains("NoProgress"), "{reason}");
    assert!(reason.contains("; last model failure: "), "{reason}");
    assert!(reason.contains("try again shortly"), "{reason}");

    // The run keeps the typed record of its final transient failure.
    let runs = ask(
        &mut client,
        ClientAction::ListRuns {
            session_id: Some(session.id),
            after: None,
            limit: 8,
        },
    )
    .await;
    let ServerResult::Runs(runs) = runs else {
        panic!("expected runs");
    };
    assert_eq!(runs.len(), 1, "every attempt resumes the one goal run");
    let retry = runs[0].model_retry.clone().unwrap();
    assert_eq!(
        retry.status,
        ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: true
        }
    );
    assert_eq!(retry.attempt, 0);
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err(),
        "a blocked goal sends no fourth request"
    );
    daemon.stop().await;
}

/// A file the attempt wrote before its model request failed is progress:
/// the streak and the last failure start again, and the goal goes on at
/// once.
#[tokio::test]
async fn a_file_write_before_a_transient_failure_resets_the_goal_streak() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;

    let (mut call, _) = request(&listener).await;
    unavailable(&mut call).await;
    let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 1);
    assert!(waiting.work_items[0].last_failure.is_some());

    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &silent_tool(
            "write-fixture",
            "write",
            json!({"path": "summary.txt", "content": "The result was 42."}),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    unavailable(&mut call).await;

    let (mut followup, _) = request(&listener).await;
    let continued = view(&mut client, session.id, goal).await;
    assert_eq!(continued.record.checkpoint.status, GoalStatusKind::Running);
    assert_eq!(continued.work_items[0].consecutive_unchanged, 0);
    assert_eq!(continued.work_items[0].last_failure, None);
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("summary.txt")).unwrap(),
        "The result was 42."
    );
    unavailable(&mut followup).await;
    let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 1);
    daemon.stop().await;
}

/// A refused credential is not transient: the goal blocks on it at once
/// after one request, as before, and charges nothing.
#[tokio::test]
async fn a_refused_credential_still_blocks_the_goal_at_once() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;

    let (mut call, _) = request(&listener).await;
    refuse(
        &mut call,
        "401 Unauthorized",
        "invalid_request_error",
        "Incorrect API key provided.",
    )
    .await;
    let blocked = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    let reason = blocked.reason.unwrap();
    assert!(reason.contains("Dependency"), "{reason}");
    assert!(!reason.contains("last model failure"), "{reason}");
    assert_eq!(blocked.work_items[0].consecutive_unchanged, 0);
    assert_eq!(blocked.work_items[0].last_failure, None);
    let retry = client
        .request(ClientAction::GoalCommand(Box::new(GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: GoalUserCommand::Resume {
                target: GoalTarget {
                    id: goal,
                    revision: blocked.record.revision,
                },
                retry_item: None,
            },
        })))
        .await;
    assert!(matches!(retry, Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Conflict));
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    daemon.stop().await;
}

/// With retries on, the retries inside a goal attempt are not attempts: a
/// backend that keeps answering 503 costs each attempt one request and two
/// retries, so the goal makes nine requests, under its 1 s and 5 s backoff
/// between attempts, before it blocks with the last failure and how often
/// it was retried.
#[tokio::test]
async fn with_retries_on_a_goal_whose_model_keeps_failing_makes_nine_requests() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = retry::start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;

    for unchanged in 1..=3 {
        for _ in 0..3 {
            let (mut call, _) = request(&listener).await;
            unavailable(&mut call).await;
        }
        let status = if unchanged < 3 {
            GoalStatusKind::Waiting
        } else {
            GoalStatusKind::Blocked
        };
        let view = await_status(&mut client, session.id, goal, status).await;
        let item = &view.work_items[0];
        assert_eq!(item.consecutive_unchanged, unchanged);
        let failure = item.last_failure.as_deref().unwrap();
        assert!(failure.contains("try again shortly"), "{failure}");
        assert!(failure.ends_with(" (after 2 retries)"), "{failure}");
        if status == GoalStatusKind::Blocked {
            let reason = view.reason.unwrap();
            assert!(reason.contains("NoProgress"), "{reason}");
            assert!(reason.contains("(after 2 retries)"), "{reason}");
        }
    }
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err(),
        "a blocked goal sends no tenth request"
    );
    daemon.stop().await;
}

/// A retry that succeeds inside a goal attempt leaves no trace in the
/// goal's accounting: the attempt counts once, by what its answer did, and
/// carries no model failure.
#[tokio::test]
async fn a_retry_that_succeeds_inside_a_goal_attempt_is_not_an_attempt() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = retry::start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;

    let (mut call, _) = request(&listener).await;
    unavailable(&mut call).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "All done.").await;
    let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    let item = &waiting.work_items[0];
    assert_eq!(item.consecutive_unchanged, 1);
    assert_eq!(item.last_failure, None);
    daemon.stop().await;
}

/// A delay beyond the per-request policy ends that attempt immediately.
/// The goal must wait for the provider even across a daemon restart.
#[tokio::test]
async fn retry_after_beyond_the_model_cap_defers_the_next_goal_attempt() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = retry::start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let create = create(session.id);
    let goal = GoalId(create.id.0);
    submit(&mut client, &create).await;
    let (mut call, _) = request(&listener).await;
    let earliest = quip_runtime::now_ms() + 60_000;
    retry_after(&mut call, 60).await;
    let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    let item = &waiting.work_items[0];
    assert_eq!(item.consecutive_unchanged, 1);
    let deadline = item.eligible_at.unwrap();
    assert!(deadline >= earliest);
    let ServerResult::Runs(runs) = ask(
        &mut client,
        ClientAction::ListRuns {
            session_id: Some(session.id),
            after: None,
            limit: 8,
        },
    )
    .await
    else {
        panic!("expected runs")
    };
    let record = runs[0].model_retry.as_ref().unwrap();
    assert_eq!(record.retry_not_before(), Some(deadline));
    assert_eq!(record.attempt, 0);
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = retry::start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let restored = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(restored.work_items[0].eligible_at, Some(deadline));
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn an_empty_goal_reply_retries_on_the_same_attempt_and_can_finish() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    let (mut first, _) = request(&listener).await;
    let lease = view(&mut client, session.id, goal)
        .await
        .record
        .checkpoint
        .attempt
        .unwrap()
        .lease;
    reply(
        &mut first,
        &(delta(
            json!({"reasoning_content":"unfinished private deliberation"}),
            json!("stop"),
        ) + "data: [DONE]\n\n"),
    )
    .await;
    let (mut again, body) = request(&listener).await;
    assert_eq!(
        view(&mut client, session.id, goal)
            .await
            .record
            .checkpoint
            .attempt
            .unwrap()
            .lease,
        lease
    );
    assert!(body.to_string().contains("last reply was empty"));
    assert!(!body.to_string().contains("unfinished private deliberation"));
    say(&mut again, &completion("The fixture returned 42.", &[])).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_goal_recovers_automatically_with_steering_on_the_same_lease() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;
    let (mut first, _) = request(&listener).await;
    let current = view(&mut client, session.id, goal).await;
    let lease = current.record.checkpoint.attempt.unwrap().lease;
    let steering = "Include the monthly chart.";
    command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
                session_id: session.id,
                branch_id: session.active_branch,
                lease,
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::Steering,
                    text: steering.into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }))),
        )
        .await,
    );
    reply(
        &mut first,
        &(delta(
            json!({"reasoning_content": "discard the unfinished response"}),
            json!("length"),
        ) + "data: [DONE]\n\n"),
    )
    .await;
    let (mut next, body) = request(&listener).await;
    let retry = view(&mut client, session.id, goal).await;
    assert_eq!(retry.record.checkpoint.attempt.unwrap().lease, lease);
    assert_eq!(body.to_string().matches(steering).count(), 1);
    assert!(!body.to_string().contains("discard the unfinished response"));
    assert!(body.to_string().contains("smaller steps"));
    let path = "unanswered.txt";
    reply(
        &mut next,
        &silent_tool("blocked", "write", json!({"path":path, "content":"wrong"})),
    )
    .await;
    let (mut corrected, body) = memory::wire(&listener).await;
    assert!(body.to_string().contains("Reply in visible text"));
    assert_eq!(body.to_string().matches(steering).count(), 1);
    assert!(!fixture.cwd.join(path).exists());
    assert!(invocations(&mut client, lease.run_id).await.is_empty());
    say(
        &mut corrected,
        &completion("Checked the fixture's result.", &[]),
    )
    .await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn repeated_output_cutoffs_stop_until_explicit_resume_even_after_restart() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;
    let mut initial = None;
    for i in 0..3 {
        let (mut call, body) = request(&listener).await;
        initial.get_or_insert(
            view(&mut client, session.id, goal)
                .await
                .record
                .checkpoint
                .attempt
                .unwrap()
                .lease,
        );
        assert!(!body.to_string().contains("unaccepted fragment"));
        if i == 2 {
            assert!(body.to_string().contains("smallest possible next step"));
        }
        reply(
            &mut call,
            &(delta(json!({"content":"unaccepted fragment"}), json!("length"))
                + "data: [DONE]\n\n"),
        )
        .await;
    }
    let lease = initial.unwrap();
    let blocked = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    assert!(
        blocked.reason.as_deref().unwrap().contains("length limit"),
        "{:?}",
        blocked.reason
    );
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let current = view(&mut client, session.id, goal).await;
    assert_eq!(current.record.checkpoint.status, GoalStatusKind::Blocked);
    let resume = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Resume {
            target: GoalTarget {
                id: goal,
                revision: current.record.revision,
            },
            retry_item: None,
        },
    };
    // Older terminals tried the generic command first and retried Busy
    // forever. A restarted, updated daemon must free that command slot.
    let refused = client
        .request(ClientAction::ResumeTurn(Box::new(CommandRequest::new(
            Command::ResumeRun {
                run_id: lease.run_id,
                expected_epoch: lease.epoch + 1,
            },
        ))))
        .await;
    assert!(matches!(refused, Err(RuntimeError::Remote(error))
        if error.code == ErrorCode::Conflict && error.message.contains("/goal resume")));
    let applied = submit(&mut client, &resume).await;
    let (mut next, body) = request(&listener).await;
    let retry = view(&mut client, session.id, goal)
        .await
        .record
        .checkpoint
        .attempt
        .unwrap()
        .lease;
    assert_eq!(retry.run_id, lease.run_id);
    // Blocking fences the old lease, resuming acquires the next one.
    assert_eq!(retry.epoch, lease.epoch + 2);
    assert_eq!(applied, submit(&mut client, &resume).await);
    assert!(!body.to_string().contains("unaccepted fragment"));
    assert!(body.to_string().contains("smaller steps"));
    say(&mut next, &completion("Checked the fixture's result.", &[])).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

/// A stale terminal tries to steer a goal just after its last executor
/// stopped. The rejection and guarded start cross the real daemon socket.
#[tokio::test]
async fn held_turn_replaces_only_the_exact_stopped_goal_attempt() {
    for status in [GoalStatusKind::Paused, GoalStatusKind::Blocked] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let chat = fixture.session(&mut client).await;
        let first = create(chat.id);
        let goal = GoalId(first.id.0);
        submit(&mut client, &first).await;
        let (mut call, _) = request(&listener).await;
        let current = view(&mut client, chat.id, goal).await;
        let lease = current.record.checkpoint.attempt.unwrap().lease;
        if status == GoalStatusKind::Paused {
            pause_turn(&mut client, lease).await;
        } else {
            for attempt in 0..3 {
                reply(
                    &mut call,
                    &(delta(json!({"reasoning_content":"cut off"}), json!("length"))
                        + "data: [DONE]\n\n"),
                )
                .await;
                // The first two cutoffs retry internally.
                if attempt == 2 {
                    break;
                }
                (call, _) = request(&listener).await;
            }
        }
        drop(call);
        let held = await_status(&mut client, chat.id, goal, status).await;
        let stopped = get_run(&mut client, lease.run_id).await;
        let input = QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::Steering,
            text: "Check only the legend.".into(),
            expanded: None,
            attachments: Vec::new(),
        };
        let refused = CommandRequest::new(Command::QueueGoalInput {
            session_id: chat.id,
            branch_id: chat.active_branch,
            goal_id: goal,
            input: input.clone(),
        });
        let Err(RuntimeError::Remote(problem)) = client
            .request(ClientAction::Execute(Box::new(refused.clone())))
            .await
        else {
            panic!("expected a refusal")
        };
        assert_eq!(problem.code, ErrorCode::Conflict);
        let Some(ErrorDetail::GoalOnHold {
            target,
            status: actual,
            context_revision,
            stopped_goal,
        }) = problem.detail
        else {
            panic!("expected held state")
        };
        assert_eq!(actual, status);
        assert_eq!(
            target,
            GoalTarget {
                id: goal,
                revision: held.record.revision
            }
        );
        assert_eq!(stopped_goal, Some(stopped.lease()));
        let message = input.clone().into_message().unwrap();
        let start = |supersede| ClientAction::StartHeldTurn {
            target,
            request: Box::new(CommandRequest {
                id: refused.id,
                step_ms: None,
                command: Command::BeginTurn {
                    id: RunId::new(),
                    session_id: chat.id,
                    branch_id: chat.active_branch,
                    expected_revision: context_revision,
                    user_node_id: input.id,
                    message: message.clone(),
                    from_queue: None,
                    supersede,
                },
            }),
        };
        for stale in [None, Some(lease)] {
            assert!(
                matches!(client.request(start(stale)).await,Err(RuntimeError::Remote(problem)) if problem.code == ErrorCode::Conflict)
            );
        }
        let action = start(stopped_goal);
        let outcome = command(ask(&mut client, action.clone()).await);
        let turn = receipt_run(&outcome);
        assert_eq!(command(ask(&mut client, action.clone()).await), outcome);
        let (mut response, body) = request(&listener).await;
        assert_eq!(
            body.to_string().matches("Check only the legend.").count(),
            1
        );
        say(&mut response, "The legend is correct.").await;
        assert_eq!(
            finished_run(&mut client, turn.id).await.state,
            RunState::Completed
        );
        assert_eq!(
            get_run(&mut client, lease.run_id).await.state,
            RunState::Cancelled
        );
        assert_eq!(view(&mut client, chat.id, goal).await, held);
        assert_eq!(command(ask(&mut client, action).await), outcome);
        drop(client);
        daemon.stop().await;
    }
}

/// Steering follows the chat across a stopped goal and a restart. A
/// resumed goal sees the later exchange and each delivered input once.
#[tokio::test]
async fn a_user_turn_can_run_before_resuming_an_output_blocked_goal() {
    chat_while_held(Some("length")).await;
}

#[tokio::test]
async fn a_user_turn_can_run_before_resuming_a_paused_goal() {
    chat_while_held(None).await;
}

#[tokio::test]
async fn a_user_turn_can_run_before_resuming_an_empty_reply_goal() {
    chat_while_held(Some("stop")).await;
}

async fn chat_while_held(finish: Option<&str>) {
    let pause = finish.is_none();
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    let (mut call, _) = request(&listener).await;
    let live = view(&mut client, session.id, goal).await;
    let lease = live.record.checkpoint.attempt.unwrap().lease;
    if !pause {
        for _ in 0..2 {
            reply(
                &mut call,
                &(delta(
                    json!({"reasoning_content":"cut off"}),
                    json!(finish.unwrap()),
                ) + "data: [DONE]\n\n"),
            )
            .await;
            (call, _) = request(&listener).await;
        }
    }
    let steer = "Also add a chart.";
    command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
                session_id: session.id,
                branch_id: session.active_branch,
                lease,
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::Steering,
                    text: steer.into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }))),
        )
        .await,
    );
    let state = if pause {
        submit(
            &mut client,
            &GoalRequest {
                id: CommandId::new(),
                session_id: session.id,
                command: GoalUserCommand::Pause {
                    target: GoalTarget {
                        id: goal,
                        revision: live.record.revision,
                    },
                },
            },
        )
        .await;
        drop(call);
        GoalStatusKind::Paused
    } else {
        reply(
            &mut call,
            &(delta(
                json!({"reasoning_content":"cut off"}),
                json!(finish.unwrap()),
            ) + "data: [DONE]\n\n"),
        )
        .await;
        GoalStatusKind::Blocked
    };
    let held = await_status(&mut client, session.id, goal, state).await;
    let stopped = get_run(&mut client, lease.run_id).await;
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let resume = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Resume {
            target: GoalTarget {
                id: goal,
                revision: held.record.revision,
            },
            retry_item: None,
        },
    };
    let later = "Also check the legend.";
    let queue_goal = |goal_id| {
        ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueGoalInput {
            session_id: session.id,
            branch_id: session.active_branch,
            goal_id,
            input: QueuedInput {
                id: NodeId::new(),
                kind: QueuedInputKind::FollowUp,
                text: later.into(),
                expanded: None,
                attachments: Vec::new(),
            },
        })))
    };
    let invalid = client.request(queue_goal(GoalId::new())).await;
    assert!(matches!(invalid,Err(RuntimeError::Remote(e)) if e.code == ErrorCode::Conflict));
    let chat_steer = "Spell out the project name.";
    for (text, supersede) in [
        (
            "Before we resume, rename the project.",
            Some(stopped.lease()),
        ),
        ("Explain the new name.", None),
    ] {
        let ServerResult::Branch(branch) = ask(
            &mut client,
            ClientAction::GetBranch {
                branch_id: session.active_branch,
            },
        )
        .await
        else {
            panic!()
        };
        let start = ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: session.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, text),
            from_queue: None,
            supersede,
        })));
        let accepted = command(ask(&mut client, start.clone()).await);
        let side = receipt_run(&accepted);
        assert_ne!(side.id, stopped.id);
        assert_eq!(accepted, command(ask(&mut client, start).await));
        let (mut response, body) = request(&listener).await;
        assert!(body.to_string().contains(text));
        assert_eq!(
            body.to_string().matches(steer).count(),
            usize::from(supersede.is_none())
        );
        assert!(!body.to_string().contains("smaller steps"));
        assert_eq!(view(&mut client, session.id, goal).await, held);
        let refused = client
            .request(ClientAction::GoalCommand(Box::new(resume.clone())))
            .await;
        assert!(matches!(refused,Err(RuntimeError::Remote(e)) if e.code == ErrorCode::Conflict));
        assert!(!body.to_string().contains(later));
        if supersede.is_some() {
            let steering =
                ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
                    session_id: session.id,
                    branch_id: branch.id,
                    lease: side.lease(),
                    input: QueuedInput {
                        id: NodeId::new(),
                        kind: QueuedInputKind::Steering,
                        text: chat_steer.into(),
                        expanded: None,
                        attachments: Vec::new(),
                    },
                })));
            command(ask(&mut client, steering).await);
            say(&mut response, "One suggestion.").await;
            let (again, body) = request(&listener).await;
            assert!(body.to_string().contains(chat_steer));
            assert_eq!(body.to_string().matches(steer).count(), 1);
            let rendered = body.to_string();
            assert!(rendered.find(steer) < rendered.find(chat_steer));
            let ServerResult::QueuedInputs(pending) = ask(
                &mut client,
                ClientAction::GetQueuedInputs {
                    session_id: session.id,
                    branch_id: branch.id,
                },
            )
            .await
            else {
                panic!("queued inputs")
            };
            assert!(pending.is_empty(), "{pending:?}");
            response = again;
        }
        say(&mut response, "Here is a better name.").await;
        assert_eq!(
            finished_run(&mut client, side.id).await.state,
            RunState::Completed
        );
        assert_eq!(view(&mut client, session.id, goal).await, held);
        if supersede.is_some() {
            // Between ordinary prompts there is no run to queue against.
            let queued = queue_goal(goal);
            let accepted = command(ask(&mut client, queued.clone()).await);
            assert_eq!(accepted, command(ask(&mut client, queued).await));
        }
    }
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(view(&mut client, session.id, goal).await, held);
    submit(&mut client, &resume).await;
    let (mut next, body) = request(&listener).await;
    assert!(body.to_string().contains("Here is a better name."));
    assert!(body.to_string().contains("Explain the new name."));
    assert_eq!(body.to_string().matches(chat_steer).count(), 1);
    assert_eq!(body.to_string().matches(steer).count(), 1);
    if !pause {
        assert!(body.to_string().contains("smaller steps"));
    }
    assert!(!body.to_string().contains(later));
    say(&mut next, "I checked the chart.").await;
    let (mut next, body) = request(&listener).await;
    assert_eq!(body.to_string().matches(later).count(), 1);
    assert_eq!(body.to_string().matches(steer).count(), 1);
    say(&mut next, &completion("Confirmed the result.", &[])).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

/// A chat can receive another message after the first answer ends the
/// attempt. The original job is still running and will wake it on exit.
#[tokio::test]
async fn steering_wakes_a_goal_between_attempts_while_the_same_job_runs() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let helper = fixture.paths.config.with_file_name("job-helper");
    write_executable(
        &helper,
        r#"#!/bin/sh
[ "$1" = "__job-spool" ] && exec /bin/cat
/bin/cat >/dev/null
read release < gate && echo gate-released
"#,
    );
    let gate = fixture.cwd.join("gate");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    let mut release = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate)
        .unwrap();
    let config = ExecutionConfig::qwen(&endpoint, "fixture-qwen", helper, 65_536, 4096).unwrap();
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture.session(&mut client).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    let (mut call, _) = request(&listener).await;
    let args = json!({"command": "check", "background": true, "timeout": 30});
    reply(&mut call, &silent_tool("check", "bash", args)).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "The check is running.").await;
    let first = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    assert!(first.reason.as_deref().unwrap().starts_with("Job"));

    let queue = |kind, text: &str| {
        ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueGoalInput {
            session_id: session.id,
            branch_id: session.active_branch,
            goal_id: goal,
            input: QueuedInput {
                id: NodeId::new(),
                kind,
                text: text.into(),
                expanded: None,
                attachments: Vec::new(),
            },
        })))
    };
    let later = "When done, explain the result.";
    let now = "Should I supply more samples?";
    command(ask(&mut client, queue(QueuedInputKind::FollowUp, later)).await);
    assert!(
        request_within(&listener, Duration::from_millis(200))
            .await
            .is_none()
    );
    command(ask(&mut client, queue(QueuedInputKind::Steering, now)).await);
    let (mut call, body) = request(&listener).await;
    assert_eq!(body.to_string().matches(now).count(), 1);
    assert!(!body.to_string().contains(later));
    say(&mut call, "The existing samples are enough.").await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(body.to_string().matches(later).count(), 1);
    say(&mut call, "I'll explain when the check finishes.").await;
    let waiting = await_status(&mut client, session.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.reason, first.reason);
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 0);

    std::io::Write::write_all(&mut release, b"go\n").unwrap();
    let (mut call, body) = request(&listener).await;
    assert!(body.to_string().contains("gate-released"));
    assert_eq!(body.to_string().matches(now).count(), 1);
    assert_eq!(body.to_string().matches(later).count(), 1);
    say(&mut call, &completion("The check passed.", &[])).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

/// Give shell calls explicit success receipts without executing model commands.
/// The ordinary turn fixture's helper is the test binary itself.
async fn start_with_checks(fixture: &Fixture, endpoint: &str) -> (Daemon, Client) {
    let helper = fixture.paths.config.with_file_name("check-helper");
    write_executable(
        &helper,
        "#!/bin/sh\n/bin/cat >/dev/null\nprintf 'checked\\n'\n",
    );
    let config = ExecutionConfig::qwen(endpoint, "fixture-qwen", helper, 65_536, 4096).unwrap();
    fixture.start_config(Some(config)).await
}

#[tokio::test]
async fn a_recheck_after_no_progress_keeps_feedback_and_cites_only_fresh_calls() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = start_with_checks(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    let (mut call, _) = request(&listener).await;
    let path = "private-fixture.txt";
    reply(
        &mut call,
        &silent_tool("write", "write", json!({"path":path, "content":"42"})),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    // A formatter can invalidate the version captured by the write tool.
    fs::write(fixture.cwd.join(path), "42\n").unwrap();
    let old = "cd . && test -f private-fixture.txt";
    reply(
        &mut call,
        &silent_tool("old", "bash", json!({"command":old})),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &completion("Checked.", &[old])).await;

    let report = |last: usize| {
        let body = json!({"revision":1, "criteria":{"1":{"assessment":"Verified.", "checks":{"last":last}}}});
        format!("Checked.\n```quip-goal\n{body}\n```")
    };
    for attempt in 0..3 {
        let (mut call, body) = request(&listener).await;
        let system = body["messages"][0].to_string();
        assert!(system.contains("Quip rejected your completion report"));
        assert!(!system.contains(path));
        if attempt == 0 {
            assert!(system.contains("a file changed"));
            // Even an exact command from a prior attempt is stale.
            say(&mut call, &completion("Checked.", &[old])).await;
        } else if attempt == 1 {
            say(&mut call, &report(1)).await;
        } else {
            say(
                &mut call,
                &completion("Checked.", &["test -f private-fixture.txt"]),
            )
            .await;
        }
    }
    let blocked = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    assert!(blocked.reason.as_deref().unwrap().contains("NoProgress"));
    submit(
        &mut client,
        &GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: GoalUserCommand::Resume {
                target: GoalTarget {
                    id: goal,
                    revision: blocked.record.revision,
                },
                retry_item: None,
            },
        },
    )
    .await;
    let (mut call, body) = request(&listener).await;
    let system = body["messages"][0].to_string();
    assert!(system.contains("Quip rejected your completion report"));
    assert!(system.contains("Earlier attempts do not count"));
    assert!(!system.contains(path));
    let last = "cd . && test -s private-fixture.txt";
    reply(
        &mut call,
        &silent_tool("first", "bash", json!({"command":old})),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &silent_tool("second", "bash", json!({"command":last})),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    // Real local models sometimes use a standard JSON fence for this exact report.
    say(&mut call, &report(2).replace("quip-goal", "json")).await;
    let done = await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;

    let store = quip_store::Store::open(fixture.paths.database()).unwrap();
    let blobs = quip_store::BlobStore::open(fixture.paths.state.join("blobs")).unwrap();
    let detail = store
        .goal_revision(goal, done.record.revision)
        .unwrap()
        .detail
        .unwrap();
    let audit: Value = serde_json::from_reader(blobs.open_reader(&detail).unwrap()).unwrap();
    let checks = audit["proof"]["verification"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["command"], old);
    assert_eq!(checks[1]["command"], last);
    assert!(checks[0]["sequence"].as_u64().unwrap() < checks[1]["sequence"].as_u64().unwrap());
    assert_ne!(checks[0]["invocation"], checks[1]["invocation"]);
    assert!(checks.iter().all(|check| check["passed"] == true));
}

#[tokio::test]
async fn a_check_before_pause_cannot_verify_the_resumed_attempt_on_the_same_run() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = start_with_checks(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &silent_tool("before", "bash", json!({"command":"test 42 = 42"})),
    )
    .await;
    let (pending, _) = request(&listener).await;
    let current = view(&mut client, session.id, goal).await;
    let before = current.record.checkpoint.attempt.unwrap().lease;
    pause_turn(&mut client, before).await;
    drop(pending);
    let paused = await_status(&mut client, session.id, goal, GoalStatusKind::Paused).await;
    submit(
        &mut client,
        &GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: GoalUserCommand::Resume {
                target: GoalTarget {
                    id: goal,
                    revision: paused.record.revision,
                },
                retry_item: None,
            },
        },
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let current = view(&mut client, session.id, goal).await;
    let resumed = current.record.checkpoint.attempt.unwrap().lease;
    assert_eq!(resumed.run_id, before.run_id);
    assert!(resumed.epoch > before.epoch);
    let check = completion("Checked.", &["test 42 = 42"]);
    say(&mut call, &check).await;
    let (mut call, body) = request(&listener).await;
    assert!(
        body["messages"][0]
            .to_string()
            .contains("Quip rejected your completion report")
    );
    reply(
        &mut call,
        &silent_tool("after", "bash", json!({"command":"test 42 = 42"})),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &check).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_partial_command_citation_is_rejected_then_an_exact_recheck_succeeds() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = start_with_checks(&fixture, &endpoint).await;
    let session = fixture.session(&mut client).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    let (mut first, _) = request(&listener).await;
    reply(
        &mut first,
        &silent_tool("combined", "bash", json!({"command":"pwd; test 42 = 42"})),
    )
    .await;
    let (mut report, _) = request(&listener).await;
    let check = completion("The fixture returned 42.", &["test 42 = 42"]);
    say(&mut report, &check).await;

    let (mut retry, body) = request(&listener).await;
    assert!(
        body["messages"][0]
            .to_string()
            .contains("entire command exactly")
    );
    reply(
        &mut retry,
        &silent_tool("recheck", "bash", json!({"command":"test 42 = 42"})),
    )
    .await;
    let (mut corrected, body) = request(&listener).await;
    assert_eq!(
        body["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    say(&mut corrected, &check).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn repeated_empty_goal_replies_have_a_bounded_retry_budget() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let spec = create(session.id);
    let goal = GoalId(spec.id.0);
    submit(&mut client, &spec).await;
    for i in 0..3 {
        let (mut call, body) = request(&listener).await;
        assert_eq!(body.to_string().contains("last reply was empty"), i != 0);
        reply(
            &mut call,
            &(delta(json!({"reasoning_content":"no answer"}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
    }
    let blocked = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    assert!(
        blocked
            .reason
            .as_deref()
            .unwrap()
            .contains("no answer or tool calls")
    );
    assert!(
        timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );
    assert!(blocked.reason.as_deref().unwrap().contains("/goal resume"));
    let resume = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Resume {
            target: GoalTarget {
                id: goal,
                revision: blocked.record.revision,
            },
            retry_item: None,
        },
    };
    let receipt = submit(&mut client, &resume).await;
    let (mut next, body) = request(&listener).await;
    assert_eq!(submit(&mut client, &resume).await, receipt);
    assert!(body.to_string().contains("smaller steps"));
    say(&mut next, &completion("Checked the result.", &[])).await;
    await_status(&mut client, session.id, goal, GoalStatusKind::Complete).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_stop_after_tool_survives_disconnect_and_prevents_the_second_call() {
    for cancel in [false, true] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = start_with_checks(&fixture, &endpoint).await;
        let session = fixture.session(&mut client).await;
        let spec = create(session.id);
        let goal = GoalId(spec.id.0);
        submit(&mut client, &spec).await;
        let (mut call, _) = request(&listener).await;
        let current = view(&mut client, session.id, goal).await;
        let lease = current.record.checkpoint.attempt.unwrap().lease;
        let request = GoalRequest {
            id: CommandId::new(),
            session_id: session.id,
            command: GoalUserCommand::StopAfterTool {
                target: GoalTarget {
                    id: goal,
                    revision: current.record.revision,
                },
                lease,
                cancel,
            },
        };
        let receipt = submit(&mut client, &request).await;
        drop(client);
        let write = |index, path: &str| {
            json!({
                "index":index, "id":path, "type":"function",
                "function":{"name":"write","arguments":json!({"path":path,"content":"done"}).to_string()}
            })
        };
        let calls = json!({"tool_calls":[write(0,"first.txt"),write(1,"second.txt")]});
        reply(
            &mut call,
            &(delta(calls, json!("tool_calls")) + "data: [DONE]\n\n"),
        )
        .await;
        let mut observer = Client::connect(&fixture.paths).await.unwrap();
        let status = if cancel {
            GoalStatusKind::Cancelled
        } else {
            GoalStatusKind::Paused
        };
        await_status(&mut observer, session.id, goal, status).await;
        assert_eq!(
            fs::read_to_string(fixture.cwd.join("first.txt")).unwrap(),
            "done"
        );
        assert!(!fixture.cwd.join("second.txt").exists());
        assert_eq!(submit(&mut observer, &request).await, receipt);
        daemon.stop().await;
    }
}
