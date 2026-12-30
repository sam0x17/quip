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
    let timer = timer_summary(&mut client, root.id).await.timer.unwrap();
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

async fn timer_summary(client: &mut Client, session_id: SessionId) -> MailboxSummary {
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
    *summary
}

async fn scheduled(client: &mut Client, session_id: SessionId) -> Vec<WakeTimer> {
    let summary = timer_summary(client, session_id).await;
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

async fn arm_pair(
    client: &mut Client,
    listener: &TcpListener,
    root: &Session,
    (delay, seconds): (&str, u32),
    wait_seconds: u32,
) -> (WakeTimer, ToolInvocationId) {
    let run = start_turn(client, root).await;
    let (mut call, _) = request(listener).await;
    let mut args = json!({"action":"schedule","name":"build","prompt":EARLY});
    args[delay] = json!(seconds);
    reply(&mut call, &tool("schedule", "wake_timer", args)).await;
    let (mut call, _) = request(listener).await;
    let wake = scheduled(client, root.id).await.pop().unwrap();
    timer(&mut call, wait_seconds).await;
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
    let tools = invocations(client, run.id).await;
    let wait = tools.iter().find(|call| call.name == "agent_wait").unwrap();
    assert_eq!(
        wait.outcome.as_ref().unwrap().structured_content["waiting"],
        true
    );
    (wake, wait.id)
}

async fn arm_long_pair(client: &mut Client, listener: &TcpListener, root: &Session) -> WakeTimer {
    let (wake, wait) = arm_pair(client, listener, root, ("after_seconds", LONG / 2), LONG).await;
    root_is_idle(client, listener, root.id).await;
    assert_eq!(timer_summary(client, root.id).await.timer, Some(wait));
    wake
}

/// Advance a saved one-shot while another branch or an active goal holds
/// it. No wall-clock race between scheduling and installing the hold.
async fn restart_due(
    fixture: &Fixture,
    daemon: Daemon,
    endpoint: &str,
    wake: &WakeTimer,
) -> (Daemon, Client) {
    daemon.stop().await;
    {
        let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
        assert_eq!(
            store.send_due_agent_notices(wake.next_at - 1).unwrap(),
            Some(wake.next_at)
        );
        store.send_due_agent_notices(wake.next_at).unwrap();
    }
    fixture.start(endpoint).await
}

async fn finish_released_wake(
    client: &mut Client,
    listener: &TcpListener,
    root: &Session,
    timer: &WakeTimer,
) {
    let (call, body) = request(listener).await;
    let wake = active_run(client, root.id).await;
    assert_eq!(wake.branch_id, root.active_branch);
    let notice = newest_mail(client, root.id).await;
    let text = &notice.item.mail.body;
    assert!(text.contains(EARLY));
    assert!(text.contains(&format!("id={}", timer.invocation)));
    assert_model_mail(&body, text, AgentMailOrigin::System);
    assert!(timer_summary(client, root.id).await.wake_timers.is_empty());
    acknowledge(client, call, &wake).await;
    root_is_idle(client, listener, root.id).await;
}

#[tokio::test]
async fn a_scheduled_check_leaves_the_standalone_timer_cancellable() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let (wake, invocation) =
        arm_pair(&mut client, &listener, &root, ("after_seconds", 1), LONG).await;
    finish_released_wake(&mut client, &listener, &root, &wake).await;
    assert_eq!(
        timer_summary(&mut client, root.id).await.timer,
        Some(invocation)
    );
    let cancel = ClientAction::CancelTimer {
        session_id: root.id,
        invocation,
    };
    assert!(matches!(
        ask(&mut client, cancel).await,
        ServerResult::TimerCancelled(true)
    ));
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 1);
}

#[tokio::test]
async fn matching_recurring_and_standalone_timers_start_separate_turns_after_a_goal() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let spec = goals::create(root.id);
    let goal = GoalId(spec.id.0);
    goals::submit(&mut client, &spec).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, &goals::completion(RESULT, &[])).await;
    let done = goals::await_status(&mut client, root.id, goal, GoalStatusKind::Complete).await;
    root_is_idle(&mut client, &listener, root.id).await;

    let (wake, wait) = arm_pair(&mut client, &listener, &root, ("every_seconds", 1), 1).await;
    // Either deadline can win the first claim if both are due on one pass.
    let mut remaining = std::collections::HashSet::from([wait, wake.invocation]);
    let mut runs = std::collections::HashSet::new();
    for sequence in 1..=2 {
        let (call, body) = request(&listener).await;
        let run = active_run(&mut client, root.id).await;
        assert!(runs.insert(run.id));
        let origin = run_origin(&mut client, run.id).await.unwrap();
        assert!(origin.started_at.unwrap() >= wake.next_at);
        assert_eq!(mailbox(&mut client, root.id).await.accepted, sequence);
        let notice = newest_mail(&mut client, root.id).await;
        let text = &notice.item.mail.body;
        assert_model_mail(&body, text, AgentMailOrigin::System);
        let scheduled = text.contains(&format!("id={}", wake.invocation));
        assert_ne!(scheduled, text.contains(&format!("id={wait}")));
        let id = if scheduled { wake.invocation } else { wait };
        assert!(remaining.remove(&id), "repeated timer {id}");
        if scheduled {
            assert!(text.contains(&wake.name));
            assert!(text.contains(EARLY));
            let summary = timer_summary(&mut client, root.id).await;
            let next = &summary.wake_timers[0];
            assert_eq!(next.invocation, wake.invocation);
            assert!(next.next_at > wake.next_at);
            assert_eq!((next.next_at - wake.next_at) % 1000, 0);
            // Stop the recurrence before acknowledging this turn, even on
            // a loaded runner where the next tick may already be due.
            let cancel = ClientAction::CancelWakeTimer {
                session_id: root.id,
                invocation: wake.invocation,
            };
            assert!(matches!(
                ask(&mut client, cancel).await,
                ServerResult::WakeTimerCancelled(true)
            ));
        }
        acknowledge(&mut client, call, &run).await;
    }
    root_is_idle(&mut client, &listener, root.id).await;
    assert_eq!(
        goals::view(&mut client, root.id, goal).await.record,
        done.record
    );
    daemon.stop().await;
    no_late_wake(&fixture, root.id, 2);
}

#[tokio::test]
async fn locally_scheduled_timers_reach_the_model_after_a_transfer_and_downtime() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let original = fixture.session(&mut client).await;
    daemon.stop().await;
    let copy = {
        let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
        let blobs = quip_store::BlobStore::open(fixture.paths.state.join("blobs")).unwrap();
        let mut bytes = Vec::new();
        let now = quip_runtime::now_ms();
        store
            .export_session_jsonl(original.id, &blobs, &mut bytes, now)
            .unwrap();
        let export = quip_store::inspect_session_export(&bytes[..]).unwrap();
        let (copy, applied) = store
            .import_session_export(
                &bytes[..],
                &blobs,
                quip_store::SessionImportRequest {
                    export: &export,
                    cwd: &original.cwd,
                    environment: original.environment.unwrap(),
                },
                now,
            )
            .unwrap();
        assert!(applied);
        copy
    };
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (wake, wait) = arm_pair(&mut client, &listener, &copy, ("every_seconds", 300), 300).await;
    daemon.stop().await;
    {
        // Mark both due before restart. No terminal input or polling
        // may be required for either request to reach the provider.
        let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
        store
            .send_due_agent_notices(quip_runtime::now_ms() + 780_000)
            .unwrap();
    }
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let (call, body) = request(&listener).await;
    let once = active_run(&mut client, copy.id).await;
    let notice = newest_mail(&mut client, copy.id).await;
    assert!(notice.item.mail.body.contains(&format!("id={wait}")));
    assert_model_mail(&body, &notice.item.mail.body, AgentMailOrigin::System);
    acknowledge(&mut client, call, &once).await;
    let (call, body) = request(&listener).await;
    let repeated = active_run(&mut client, copy.id).await;
    assert_ne!(once.id, repeated.id);
    let notice = newest_mail(&mut client, copy.id).await;
    let text = &notice.item.mail.body;
    assert!(text.contains(&format!("id={}", wake.invocation)));
    assert!(text.contains(&wake.name) && text.contains(EARLY));
    assert_model_mail(&body, text, AgentMailOrigin::System);
    acknowledge(&mut client, call, &repeated).await;
    root_is_idle(&mut client, &listener, copy.id).await;
    let pending = scheduled(&mut client, copy.id).await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].invocation, wake.invocation);
    assert!(pending[0].next_at > wake.next_at);
    assert_eq!(mailbox(&mut client, copy.id).await.accepted, 2);
    assert_eq!(mailbox(&mut client, original.id).await.accepted, 0);
    daemon.stop().await;
}

async fn hold_in_goal(
    client: &mut Client,
    listener: &TcpListener,
    root: &Session,
) -> (WakeTimer, GoalId) {
    let wake = arm_long_pair(client, listener, root).await;
    let spec = goals::create(root.id);
    let goal = GoalId(spec.id.0);
    goals::submit(client, &spec).await;
    let (mut call, _) = request(listener).await;
    timer(&mut call, LONG).await;
    goals::await_status(client, root.id, goal, GoalStatusKind::Waiting).await;
    (wake, goal)
}

#[tokio::test]
async fn cancelling_a_blocking_wait_releases_an_already_due_wake_timer() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = fixture.session(&mut client).await;
    let (wake, goal) = hold_in_goal(&mut client, &listener, &root).await;
    let (daemon, mut client) = restart_due(&fixture, daemon, &endpoint, &wake).await;
    let operation = |command| GoalRequest {
        id: CommandId::new(),
        session_id: root.id,
        command,
    };
    for status in [GoalStatusKind::Waiting, GoalStatusKind::Paused] {
        let held = goals::await_status(&mut client, root.id, goal, status).await;
        root_is_idle(&mut client, &listener, root.id).await;
        assert_eq!(mailbox(&mut client, root.id).await.accepted, 0);
        let target = GoalTarget {
            id: goal,
            revision: held.record.revision,
        };
        let command = if status == GoalStatusKind::Waiting {
            GoalUserCommand::Pause { target }
        } else {
            GoalUserCommand::Cancel { target }
        };
        goals::submit(&mut client, &operation(command)).await;
    }
    finish_released_wake(&mut client, &listener, &root, &wake).await;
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
        let (wake, goal_id) = hold_in_goal(&mut client, &listener, &root).await;
        let (daemon, mut client) = restart_due(&fixture, daemon, &endpoint, &wake).await;

        // Cancelling the goal leaves its queued follow-up as the only hold.
        let session_id = root.id;
        let branch_id = root.active_branch;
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
        finish_released_wake(&mut client, &listener, &root, &wake).await;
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
        let wake = arm_long_pair(&mut client, &listener, &root).await;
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
        let (daemon, mut client) = restart_due(&fixture, daemon, &endpoint, &wake).await;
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
        finish_released_wake(&mut client, &listener, &root, &wake).await;
        daemon.stop().await;
        no_late_wake(&fixture, root.id, 1);
    }
}
