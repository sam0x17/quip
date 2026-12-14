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

#[tokio::test]
async fn restart_after_an_unsettled_tool_effect_blocks_the_goal_and_does_not_dispatch() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (mut daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let request_spec = create(session.id);
    let goal = GoalId(request_spec.id.0);
    submit(&mut client, &request_spec).await;
    let (call, _) = request(&listener).await;
    let current = view(&mut client, session.id, goal).await;
    let lease = current.record.checkpoint.attempt.unwrap().lease;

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
    let invocation = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease,
            id: invocation,
            call_id: "lost-tool".into(),
            name: "write".into(),
            arguments: json!({"path": "fixture", "content": "effect"}),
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

    let (second_daemon, mut client) = fixture.start(&endpoint).await;
    let blocked = await_status(&mut client, session.id, goal, GoalStatusKind::Blocked).await;
    assert!(
        blocked
            .reason
            .as_deref()
            .unwrap()
            .contains("UncertainEffect")
    );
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
        &tool(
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

    let (mut followup, _) = request(&listener).await;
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
        &tool(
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
    say(&mut next, &completion("Checked the fixture's result.", &[])).await;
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
