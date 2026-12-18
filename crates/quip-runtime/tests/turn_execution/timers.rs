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
