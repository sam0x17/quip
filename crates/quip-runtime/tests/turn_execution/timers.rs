//! Model timers release the turn and yield to user input without a shell.

use super::*;

const EARLY: &str = "The fixture is ready. Finish now.";
const LONG: u32 = 3600;

async fn timer(call: &mut TcpStream, seconds: u32) {
    let args = json!({"kind": "timer", "timeout_seconds": seconds});
    reply(call, &tool("timer", "agent_wait", args)).await;
}

async fn yielded(client: &mut Client, run: &Run) {
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
    let tools = invocations(client, run.id).await;
    let [wait] = tools.as_slice() else {
        panic!("expected one timer call");
    };
    assert_eq!(wait.name, "agent_wait");
    assert_eq!(wait.state, ToolState::Settled);
    let result = wait.outcome.as_ref().unwrap();
    assert!(!result.is_error);
    assert_eq!(result.structured_content["waiting"], true);
    assert_eq!(result.structured_content["dependency"], wait.arguments);
}

/// After shutdown, advance the scheduler past the former deadline without
/// making the test wait an hour. A retired timer must create no more mail.
fn no_late_wake(fixture: &Fixture, session: SessionId, accepted: MailSequence) {
    let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
    assert_eq!(store.agent_wait(session).unwrap(), None);
    let later = quip_runtime::now_ms() + u64::from(LONG + 1) * 1000;
    assert_eq!(store.send_due_agent_notices(later).unwrap(), None);
    assert_eq!(store.mailbox_cursor(session).unwrap().accepted, accepted);
    assert!(!store.agent_wake_pending(session).unwrap());
}

#[tokio::test]
async fn a_root_timer_without_children_wakes_once_across_restart() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let first = start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    let schema = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "agent_wait")
        .unwrap();
    let kinds = &schema["function"]["parameters"]["properties"]["kind"]["enum"];
    assert!(kinds.as_array().unwrap().contains(&json!("timer")));
    let before = quip_runtime::now_ms();
    timer(&mut call, 1).await;
    yielded(&mut client, &first).await;
    daemon.stop().await;

    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (call, body) = request(&listener).await;
    let resumed = active_run(&mut client, root.id).await;
    assert_ne!(resumed.id, first.id);
    let origin = run_origin(&mut client, resumed.id).await.unwrap();
    let wait = AgentWait::Timer { timeout_seconds: 1 };
    assert_eq!(origin.trigger, AgentTurnTrigger::WaitResolved { wait });
    assert!(origin.started_at.unwrap() >= before + 1000);
    let notice = newest_mail(&mut client, root.id).await;
    assert_eq!(
        notice.context.unwrap().event,
        Some(MailEvent::WaitTimedOut { wait })
    );
    assert_model_mail(&body, &notice.item.mail.body, AgentMailOrigin::System);
    assert!(list(&mut client, root.id).await.is_empty());
    acknowledge(&mut client, call, &resumed).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 1);
}

#[tokio::test]
async fn a_new_user_turn_cancels_the_pending_root_timer() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let first = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    timer(&mut call, LONG).await;
    yielded(&mut client, &first).await;
    root_is_idle(&mut client, &listener, root.id).await;

    let manual = start_turn(&mut client, &root).await;
    let (call, _) = request(&listener).await;
    assert_eq!(active_run(&mut client, root.id).await.id, manual.id);
    assert_eq!(run_origin(&mut client, manual.id).await, None);
    acknowledge(&mut client, call, &manual).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 0);
}

#[tokio::test]
async fn steering_queued_before_timer_registration_continues_the_same_run() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let first = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    jobs::queue_message(&mut client, &first, None, QueuedInputKind::Steering, EARLY).await;
    timer(&mut call, LONG).await;
    let (call, body) = request(&listener).await;
    assert_eq!(body["messages"].to_string().matches(EARLY).count(), 1);
    assert_eq!(active_run(&mut client, root.id).await.id, first.id);
    acknowledge(&mut client, call, &first).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 0);
}

#[tokio::test]
async fn a_chat_timer_is_refused_while_a_goal_is_blocked() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let spec = goals::create(root.id);
    let goal = GoalId(spec.id.0);
    goals::submit(&mut client, &spec).await;
    for _ in 0..3 {
        let (mut call, _) = request(&listener).await;
        say(&mut call, "No changes.").await;
    }
    let held = goals::await_status(&mut client, root.id, goal, GoalStatusKind::Blocked).await;

    let chat = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    timer(&mut call, LONG).await;
    let (call, body) = request(&listener).await;
    let refusal = known_refusal(&mut client, chat.id).await;
    assert!(refusal.contains("cannot schedule a timer while a goal is on hold"));
    assert!(body["messages"].to_string().contains(&refusal));
    acknowledge(&mut client, call, &chat).await;
    assert_eq!(
        goals::view(&mut client, root.id, goal).await.record,
        held.record
    );
    daemon.stop().await;

    let (daemon, mut client) = fixture.start(&endpoint).await;
    let clear = GoalRequest {
        id: CommandId::new(),
        session_id: root.id,
        command: GoalUserCommand::Cancel {
            target: GoalTarget {
                id: goal,
                revision: held.record.revision,
            },
        },
    };
    goals::submit(&mut client, &clear).await;
    goals::await_status(&mut client, root.id, goal, GoalStatusKind::Cancelled).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 0);
}

#[tokio::test]
async fn steering_wakes_a_waiting_goal_before_its_timer() {
    timer_goal(true).await;
}

#[tokio::test]
async fn an_elapsed_timer_wakes_the_goal_that_set_it() {
    timer_goal(false).await;
}

async fn timer_goal(steer: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let spec = goals::create(root.id);
    let goal = GoalId(spec.id.0);
    goals::submit(&mut client, &spec).await;
    let (mut call, _) = request(&listener).await;
    let first = active_run(&mut client, root.id).await;
    timer(&mut call, if steer { LONG } else { 1 }).await;
    let waiting = goals::await_status(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 0);

    if steer {
        root_is_idle(&mut client, &listener, root.id).await;
        jobs::queue_message(
            &mut client,
            &first,
            Some(goal),
            QueuedInputKind::Steering,
            EARLY,
        )
        .await;
    }
    let (mut call, body) = request(&listener).await;
    if steer {
        assert_eq!(body["messages"].to_string().matches(EARLY).count(), 1);
    } else {
        let notice = newest_mail(&mut client, root.id).await;
        assert_model_mail(&body, &notice.item.mail.body, AgentMailOrigin::System);
    }
    say(&mut call, &goals::completion(RESULT, &[])).await;
    goals::await_status(&mut client, root.id, goal, GoalStatusKind::Complete).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, u64::from(!steer));
}

#[tokio::test]
async fn pausing_or_cancelling_a_goal_releases_its_timer_on_recovery() {
    for cancel in [false, true] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let root = fixture.session(&mut client).await;
        let spec = goals::create(root.id);
        let goal = GoalId(spec.id.0);
        goals::submit(&mut client, &spec).await;
        let (mut call, _) = request(&listener).await;
        timer(&mut call, LONG).await;
        let waiting =
            goals::await_status(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
        let target = GoalTarget {
            id: goal,
            revision: waiting.record.revision,
        };
        let operation = |command| GoalRequest {
            id: CommandId::new(),
            session_id: root.id,
            command,
        };
        let (stop, status) = if cancel {
            (
                GoalUserCommand::Cancel { target },
                GoalStatusKind::Cancelled,
            )
        } else {
            (GoalUserCommand::Pause { target }, GoalStatusKind::Paused)
        };
        goals::submit(&mut client, &operation(stop)).await;
        let held = goals::await_status(&mut client, root.id, goal, status).await;
        root_is_idle(&mut client, &listener, root.id).await;
        daemon.stop().await;
        no_late_wake(&fixture, root.id, 0);

        let (daemon, mut client) = fixture.start(&endpoint).await;
        let target = GoalTarget {
            id: goal,
            revision: held.record.revision,
        };
        let restart = if cancel {
            GoalUserCommand::Reopen { target }
        } else {
            GoalUserCommand::Resume {
                target,
                retry_item: None,
            }
        };
        goals::submit(&mut client, &operation(restart)).await;
        let (mut call, _) = request(&listener).await;
        say(&mut call, &goals::completion(RESULT, &[])).await;
        goals::await_status(&mut client, root.id, goal, GoalStatusKind::Complete).await;
        root_is_idle(&mut client, &listener, root.id).await;
        daemon.stop().await;
        no_late_wake(&fixture, root.id, 0);
    }
}

#[tokio::test]
async fn the_terminal_can_cancel_only_the_idle_timer_it_saw() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    timer(&mut call, LONG).await;
    yielded(&mut client, &run).await;
    let ServerResult::MailboxSummary(summary) = ask(
        &mut client,
        ClientAction::GetMailboxSummary {
            gent_secrets: false,
            session_id: root.id,
        },
    )
    .await
    else {
        panic!("expected the chat's pending work");
    };
    let timer = summary.timer.unwrap();
    assert_eq!(timer, invocations(&mut client, run.id).await[0].id);
    for (invocation, expected) in [
        (ToolInvocationId::new(), false),
        (timer, true),
        (timer, false),
    ] {
        let action = ClientAction::CancelTimer {
            session_id: root.id,
            invocation,
        };
        assert!(
            matches!(ask(&mut client, action).await, ServerResult::TimerCancelled(cancelled) if cancelled == expected)
        );
    }
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 0);
}

async fn scheduled(client: &mut Client, session_id: SessionId) -> Vec<WakeTimer> {
    let ServerResult::MailboxSummary(summary) = ask(
        client,
        ClientAction::GetMailboxSummary {
            gent_secrets: false,
            session_id,
        },
    )
    .await
    else {
        panic!("expected a mailbox summary");
    };
    assert!(
        summary.timer.is_none(),
        "a scheduled check cannot park the chat"
    );
    summary.wake_timers
}

#[tokio::test]
async fn wake_timer_keeps_the_composer_free_and_survives_another_turn_and_restart() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let run = start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    assert!(
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "wake_timer")
    );
    let args = json!({"action":"schedule","name":"monitor","prompt":"Check the fixture.","every_seconds":840});
    reply(&mut call, &tool("schedule", "wake_timer", args)).await;
    let (call, _) = request(&listener).await;
    assert_eq!(active_run(&mut client, root.id).await.id, run.id);
    let timers = scheduled(&mut client, root.id).await;
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].every_seconds, Some(840));
    assert_eq!(
        timers[0].invocation,
        invocations(&mut client, run.id).await[0].id
    );
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, root.id).await;

    let manual = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &tool("list", "wake_timer", json!({"action":"list"})),
    )
    .await;
    let (call, _) = request(&listener).await;
    acknowledge(&mut client, call, &manual).await;
    let listed = invocations(&mut client, manual.id).await;
    assert_eq!(
        listed[0].outcome.as_ref().unwrap().structured_content["timers"],
        json!(timers)
    );
    daemon.stop().await;

    let (daemon, mut client) = fixture.start(&endpoint).await;
    assert_eq!(scheduled(&mut client, root.id).await, timers);
    for (invocation, expected) in [
        (ToolInvocationId::new(), false),
        (timers[0].invocation, true),
        (timers[0].invocation, false),
    ] {
        let action = ClientAction::CancelWakeTimer {
            session_id: root.id,
            invocation,
        };
        assert!(
            matches!(ask(&mut client, action).await, ServerResult::WakeTimerCancelled(cancelled) if cancelled == expected)
        );
    }
    assert!(scheduled(&mut client, root.id).await.is_empty());
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 0);
}

#[tokio::test]
async fn a_due_wake_timer_fires_once_after_the_current_turn_finishes() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let prompt = "Read the new build report.";
    let args = json!({"action":"schedule","name":"build","prompt":prompt,"after_seconds":1});
    reply(&mut call, &tool("once", "wake_timer", args)).await;
    let (call, _) = request(&listener).await;
    let timers = scheduled(&mut client, root.id).await;
    let due = timers[0].next_at;
    sleep(Duration::from_millis(
        due.saturating_sub(quip_runtime::now_ms()) + 25,
    ))
    .await;
    assert_eq!(active_run(&mut client, root.id).await.id, run.id);
    assert_eq!(scheduled(&mut client, root.id).await, timers);
    acknowledge(&mut client, call, &run).await;
    let (call, body) = request(&listener).await;
    let check = active_run(&mut client, root.id).await;
    assert_ne!(run.id, check.id);
    assert!(
        run_origin(&mut client, check.id)
            .await
            .unwrap()
            .started_at
            .unwrap()
            >= due
    );
    let notice = newest_mail(&mut client, root.id).await;
    assert!(notice.item.mail.body.contains(prompt));
    assert_model_mail(&body, &notice.item.mail.body, AgentMailOrigin::System);
    assert!(scheduled(&mut client, root.id).await.is_empty());
    acknowledge(&mut client, call, &check).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 1);
}

/// The short reminder expires behind a long agent_wait. Once it is due,
/// only clearing the wait or changing branches can make progress here.
async fn due_behind_wait(
    client: &mut Client,
    listener: &TcpListener,
    root: &Session,
) -> ToolInvocationId {
    let run = start_turn(client, root).await;
    let (mut call, _) = request(listener).await;
    let args = json!({"action":"schedule","name":"build","prompt":EARLY,"after_seconds":1});
    reply(&mut call, &tool("once", "wake_timer", args)).await;
    let (mut call, _) = request(listener).await;
    timer(&mut call, LONG).await;
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
    let ServerResult::MailboxSummary(summary) = ask(
        client,
        ClientAction::GetMailboxSummary {
            gent_secrets: false,
            session_id: root.id,
        },
    )
    .await
    else {
        panic!("expected a mailbox summary");
    };
    let due = summary.wake_timers[0].next_at;
    sleep(Duration::from_millis(
        due.saturating_sub(quip_runtime::now_ms()),
    ))
    .await;
    root_is_idle(client, listener, root.id).await;
    assert_eq!(mailbox(client, root.id).await.accepted, 0);
    summary.timer.expect("expected a blocking agent_wait")
}

async fn finish_released_wake(client: &mut Client, listener: &TcpListener, root: &Session) {
    let (call, body) = request(listener).await;
    let wake = active_run(client, root.id).await;
    assert_eq!(wake.branch_id, root.active_branch);
    let notice = newest_mail(client, root.id).await;
    assert!(notice.item.mail.body.contains(EARLY));
    assert_model_mail(&body, &notice.item.mail.body, AgentMailOrigin::System);
    assert!(scheduled(client, root.id).await.is_empty());
    acknowledge(client, call, &wake).await;
    root_is_idle(client, listener, root.id).await;
}

#[tokio::test]
async fn cancelling_a_blocking_wait_releases_an_already_due_wake_timer() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let invocation = due_behind_wait(&mut client, &listener, &root).await;
    let cancel = ClientAction::CancelTimer {
        session_id: root.id,
        invocation,
    };
    assert!(matches!(
        ask(&mut client, cancel).await,
        ServerResult::TimerCancelled(true)
    ));
    finish_released_wake(&mut client, &listener, &root).await;
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 1);
}

#[tokio::test]
async fn restoring_the_last_queued_input_releases_an_already_due_wake_timer() {
    let execute = |cmd| ClientAction::Execute(Box::new(CommandRequest::new(cmd)));
    for take_all in [false, true] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let root = fixture.session(&mut client).await;
        due_behind_wait(&mut client, &listener, &root).await;

        // Starting a goal retires the ordinary wait. Cancelling it
        // leaves its queued follow-up as the only hold on the wake.
        let session_id = root.id;
        let branch_id = root.active_branch;
        let spec = goals::create(session_id);
        let goal_id = GoalId(spec.id.0);
        goals::submit(&mut client, &spec).await;
        let (mut call, _) = request(&listener).await;
        timer(&mut call, LONG).await;
        let waiting =
            goals::await_status(&mut client, session_id, goal_id, GoalStatusKind::Waiting).await;
        let input = QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::FollowUp,
            text: "Only for the goal.".into(),
            expanded: None,
            attachments: vec![],
        };
        let queue = Command::QueueGoalInput {
            session_id,
            branch_id,
            goal_id,
            input: input.clone(),
        };
        command(ask(&mut client, execute(queue)).await);
        let cancel = GoalRequest {
            id: CommandId::new(),
            session_id,
            command: GoalUserCommand::Cancel {
                target: GoalTarget {
                    id: goal_id,
                    revision: waiting.record.revision,
                },
            },
        };
        goals::submit(&mut client, &cancel).await;
        root_is_idle(&mut client, &listener, session_id).await;
        assert_eq!(scheduled(&mut client, session_id).await.len(), 1);

        let take = if take_all {
            Command::TakeQueuedInputs {
                session_id,
                branch_id,
                max_bytes: 1024,
            }
        } else {
            Command::TakeQueuedInput {
                session_id,
                branch_id,
                id: input.id,
                max_bytes: 1024,
            }
        };
        assert_eq!(
            command(ask(&mut client, execute(take)).await).result,
            CommandResult::TakenInputs(vec![input])
        );
        finish_released_wake(&mut client, &listener, &root).await;
        daemon.stop().await;
        no_late_wake(&fixture, session_id, 1);
    }
}

#[tokio::test]
async fn returning_to_the_branch_releases_an_already_due_wake_timer() {
    let execute = |cmd| ClientAction::Execute(Box::new(CommandRequest::new(cmd)));
    for via_tree in [false, true] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let root = fixture.session(&mut client).await;
        due_behind_wait(&mut client, &listener, &root).await;
        // Leaving the branch retires agent_wait and hides the reminder.
        let other = BranchId::new();
        let fork = Command::ForkBranch {
            session_id: root.id,
            id: other,
            from: None,
        };
        ask(&mut client, execute(fork)).await;
        let leave = Command::SelectBranch {
            session_id: root.id,
            expected_revision: root.metadata_revision,
            branch_id: other,
        };
        let CommandResult::Session(away) = command(ask(&mut client, execute(leave)).await).result
        else {
            panic!("expected a branch switch");
        };
        assert!(scheduled(&mut client, root.id).await.is_empty());
        root_is_idle(&mut client, &listener, root.id).await;
        let back = if via_tree {
            let nodes = history(&mut client, root.active_branch).await;
            Command::NavigateTree {
                session_id: root.id,
                expected_revision: away.metadata_revision,
                expected_context_revision: 0,
                node_id: nodes.last().unwrap().id,
                branch_id: BranchId::new(),
            }
        } else {
            Command::SelectBranch {
                session_id: root.id,
                expected_revision: away.metadata_revision,
                branch_id: root.active_branch,
            }
        };
        ask(&mut client, execute(back)).await;
        finish_released_wake(&mut client, &listener, &root).await;
        daemon.stop().await;
        no_late_wake(&fixture, root.id, 1);
    }
}
